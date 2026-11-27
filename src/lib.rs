pub mod config;
pub mod demo;
pub mod git;
pub mod hollow;
pub mod init;
pub mod lang;
pub mod mcp;
pub mod mutant;
pub mod report;
pub mod runner;
pub mod schemata;

use crate::config::RunOptions;
use crate::git::{DiffScope, is_test_file, resolve_diff};
use crate::hollow::HollowFinding;
use crate::mutant::{LanguageId, Mutant, MutantOutcome, MutantStatus, select_mutants};
use crate::report::{ReportInput, RunReport};
use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn glob_matches(pattern: &str, path: &str) -> bool {
    let pat = pattern.trim();
    if pat.is_empty() {
        return false;
    }
    if let Some(rest) = pat.strip_prefix("**/") {
        // `**/*.stories.tsx` must match BOTH root-level `Foo.stories.tsx` and nested `a/b/Foo.stories.tsx`!
        return glob_matches(rest, path) || glob_matches(&pat[2..], path);
    }
    if !pat.contains('*') {
        let clean = pat.trim_end_matches('/');
        return path == clean || path.starts_with(&format!("{clean}/"));
    }
    let parts: Vec<&str> = pat.split('*').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        return true;
    }
    let mut pos = 0;
    for (idx, part) in parts.iter().enumerate() {
        if idx == 0 && !pat.starts_with('*') {
            if !path.starts_with(part) {
                return false;
            }
            pos = part.len();
        } else if let Some(found) = path[pos..].find(part) {
            pos += found + part.len();
        } else {
            return false;
        }
    }
    if !pat.ends_with('*')
        && !pat.ends_with('/')
        && let Some(last) = parts.last()
    {
        return path.ends_with(last);
    }
    true
}

fn is_ignored(rel_path: &str, ignore_globs: &[String]) -> bool {
    ignore_globs.iter().any(|pat| glob_matches(pat, rel_path))
}

fn scope_from_explicit_files(repo_dir: &Path, files: &[String]) -> Result<DiffScope> {
    let mut changed_lines: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
    for raw in files {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let path = Path::new(trimmed);
        let full = if path.is_absolute() {
            path.to_path_buf()
        } else {
            repo_dir.join(path)
        };
        if !full.exists() {
            anyhow::bail!("file not found: {}", full.display());
        }
        let rel = full
            .strip_prefix(repo_dir)
            .unwrap_or(&full)
            .to_string_lossy()
            .replace('\\', "/");
        let content =
            std::fs::read_to_string(&full).with_context(|| format!("read {}", full.display()))?;
        let line_count = content.lines().count();
        let set = changed_lines.entry(rel).or_default();
        for ln in 1..=line_count {
            set.insert(ln);
        }
    }
    let label = if files.len() == 1 {
        format!("file: {}", files[0])
    } else {
        format!("{} explicit file(s)", files.len())
    };
    Ok(DiffScope {
        label,
        changed_lines,
        tampering_findings: Vec::new(),
    })
}

pub fn run_static_audit_only(repo_dir: &Path, range: Option<&str>) -> Result<Vec<HollowFinding>> {
    let repo_root = git::find_repo_root(repo_dir).unwrap_or_else(|_| repo_dir.to_path_buf());
    let scope = resolve_diff(&repo_root, range, false, false)?;
    let mut findings = scope.tampering_findings;

    for (rel_path, lines) in &scope.changed_lines {
        if lines.is_empty() {
            continue;
        }
        let Some(lang_id) = LanguageId::from_path(rel_path) else {
            continue;
        };
        if !is_test_file(rel_path) && lang_id != LanguageId::Rust {
            continue;
        }
        let full = repo_root.join(rel_path);
        if let Ok(src) = std::fs::read_to_string(&full)
            && let Ok(mut file_findings) = lang::audit_hollow_tests(rel_path, lang_id, &src, lines)
        {
            findings.append(&mut file_findings);
        }
    }

    findings.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then(a.file.cmp(&b.file))
            .then(a.line.cmp(&b.line))
    });
    Ok(findings)
}

fn prepare_isolated_copy(repo_dir: &Path) -> Result<(tempfile::TempDir, PathBuf)> {
    let tmp = tempfile::tempdir().context("create isolated temp workspace")?;
    let dst_root = tmp.path().to_path_buf();
    copy_dir_safe(repo_dir, &dst_root, true)?;
    Ok((tmp, dst_root))
}

fn copy_dir_safe(src_dir: &Path, dst_dir: &Path, is_root: bool) -> Result<()> {
    std::fs::create_dir_all(dst_dir)?;
    for entry in std::fs::read_dir(src_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let skip_anywhere = matches!(
            name_str.as_ref(),
            ".git"
                | ".brakecheck"
                | "__pycache__"
                | ".pytest_cache"
                | ".mypy_cache"
                | ".ruff_cache"
        );
        let skip_top_level_build = is_root
            && matches!(
                name_str.as_ref(),
                "target" | "dist" | "build" | ".next" | ".nuxt" | ".turbo" | "coverage"
            );
        if skip_anywhere || skip_top_level_build {
            continue;
        }
        let from = entry.path();
        let to = dst_dir.join(&name);

        let meta = match std::fs::symlink_metadata(&from) {
            Ok(m) => m,
            Err(_) => continue,
        };

        if meta.file_type().is_symlink() {
            if let Ok(target) = std::fs::read_link(&from)
                && from.exists()
            {
                #[cfg(unix)]
                let _ = std::os::unix::fs::symlink(&target, &to);
                #[cfg(windows)]
                {
                    if from.is_dir() {
                        let _ = std::os::windows::fs::symlink_dir(&target, &to);
                    } else {
                        let _ = std::os::windows::fs::symlink_file(&target, &to);
                    }
                }
            }
            continue;
        }

        if meta.is_dir() {
            if matches!(name_str.as_ref(), "node_modules" | ".venv" | "venv") {
                if is_root {
                    let has_workspace = src_dir.join("pnpm-workspace.yaml").exists()
                        || std::fs::read_to_string(src_dir.join("package.json"))
                            .map(|s| s.contains("\"workspaces\""))
                            .unwrap_or(false);
                    if (name_str == "node_modules" && has_workspace)
                        || matches!(name_str.as_ref(), ".venv" | "venv")
                    {
                        eprintln!(
                            "brakecheck: note: --isolated symlinks `{}` to the original repo; editable installs or workspace links may resolve to uninstrumented files (omit --isolated for atomic in-place instrumentation)",
                            name_str
                        );
                    }
                }
                #[cfg(unix)]
                let _ = std::os::unix::fs::symlink(&from, &to);
                #[cfg(windows)]
                let _ = std::os::windows::fs::symlink_dir(&from, &to);
            } else {
                copy_dir_safe(&from, &to, false)?;
            }
        } else if meta.is_file() {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// Binary-search quarantine for compile/type-broken mutants:
/// If a group's schemata fails to compile or fails baseline while uninstrumented code passes,
/// recursively bisect to isolate and mark only the bad mutant(s) as `CompileError` (unviable)
/// instead of aborting the whole PR!
fn bisect_viable_mutants(
    work_dir: &Path,
    family: &str,
    proj_root: &Path,
    mutants: &[Mutant],
    opts: &RunOptions,
    unviable: &mut Vec<Mutant>,
    viable: &mut Vec<Mutant>,
) -> Result<()> {
    if mutants.is_empty() {
        return Ok(());
    }

    let try_subset = |subset: &[Mutant]| -> Result<bool> {
        let mut g = schemata::apply_in_place(work_dir, subset)?;
        let ok = match runner::prepare_plan_for_group(
            work_dir,
            family,
            proj_root,
            subset,
            opts.cmd.as_deref(),
            opts.all_tests,
        ) {
            Ok(plan) => {
                let (st, _, _) = runner::execute_plan(
                    &plan,
                    None,
                    Duration::from_secs(opts.baseline_timeout_secs.max(5)),
                );
                st == MutantStatus::Survived
            }
            Err(_) => false,
        };
        g.restore_now()?;
        Ok(ok)
    };

    if try_subset(mutants)? {
        viable.extend_from_slice(mutants);
        return Ok(());
    }

    if mutants.len() == 1 {
        unviable.push(mutants[0].clone());
        return Ok(());
    }

    let mid = mutants.len() / 2;
    bisect_viable_mutants(
        work_dir,
        family,
        proj_root,
        &mutants[..mid],
        opts,
        unviable,
        viable,
    )?;
    bisect_viable_mutants(
        work_dir,
        family,
        proj_root,
        &mutants[mid..],
        opts,
        unviable,
        viable,
    )?;
    Ok(())
}

pub fn run_pipeline(opts: &RunOptions) -> Result<RunReport> {
    let t0 = Instant::now();

    let scope = if !opts.files.is_empty() {
        scope_from_explicit_files(&opts.repo_dir, &opts.files)?
    } else {
        resolve_diff(
            &opts.repo_dir,
            opts.range.as_deref(),
            opts.staged,
            opts.uncommitted,
        )?
    };

    let repo_name = opts
        .repo_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("repo")
        .to_string();

    let mut source_files = 0usize;
    let mut test_files = 0usize;
    let mut candidates = Vec::new();
    let mut hollow_findings = if opts.no_hollow {
        Vec::new()
    } else {
        scope.tampering_findings.clone()
    };

    for (rel_path, lines) in &scope.changed_lines {
        if lines.is_empty() || is_ignored(rel_path, &opts.ignore_globs) {
            continue;
        }
        let Some(lang_id) = LanguageId::from_path(rel_path) else {
            continue;
        };
        let full = opts.repo_dir.join(rel_path);
        let Ok(src) = std::fs::read_to_string(&full) else {
            continue;
        };

        if is_test_file(rel_path) {
            test_files += 1;
            if !opts.no_hollow
                && let Ok(mut file_findings) =
                    lang::audit_hollow_tests(rel_path, lang_id, &src, lines)
            {
                hollow_findings.append(&mut file_findings);
            }
        } else {
            source_files += 1;
            if lang_id == LanguageId::Rust
                && !opts.no_hollow
                && let Ok(mut inline_findings) =
                    lang::audit_hollow_tests(rel_path, lang_id, &src, lines)
            {
                hollow_findings.append(&mut inline_findings);
            }
            let mut file_mutants = lang::collect_mutants(rel_path, lang_id, &src, lines)?;
            candidates.append(&mut file_mutants);
        }
    }

    hollow_findings.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then(a.file.cmp(&b.file))
            .then(a.line.cmp(&b.line))
    });

    let (selected, total_candidates) = select_mutants(candidates, opts.max_mutants);

    // Dry-run mode: touch ZERO files and execute ZERO tests!
    if opts.dry_run {
        let preview_outcomes: Vec<MutantOutcome> = selected
            .into_iter()
            .map(|m| MutantOutcome {
                id: m.id,
                file: m.file,
                line: m.line,
                column: m.column,
                kind: m.kind,
                impact: m.impact,
                original: m.original,
                replacement: m.display_replacement,
                hint: m.hint,
                status: MutantStatus::Survived,
                duration_ms: 0,
            })
            .collect();
        return Ok(RunReport::build(ReportInput {
            repo: repo_name,
            diff_range: scope.label,
            runner: "dry-run".to_string(),
            source_files,
            test_files,
            total_candidates,
            outcomes: preview_outcomes,
            hollow_findings,
            baseline_ms: 0,
            total_ms: t0.elapsed().as_millis() as u64,
            workers: opts.workers,
            fail_under: None,
            fail_on_hollow: opts.fail_on_hollow,
            dry_run: true,
        }));
    }

    if selected.is_empty() {
        return Ok(RunReport::build(ReportInput {
            repo: repo_name,
            diff_range: scope.label,
            runner: "none".to_string(),
            source_files,
            test_files,
            total_candidates,
            outcomes: Vec::new(),
            hollow_findings,
            baseline_ms: 0,
            total_ms: t0.elapsed().as_millis() as u64,
            workers: opts.workers,
            fail_under: opts.fail_under,
            fail_on_hollow: opts.fail_on_hollow,
            dry_run: false,
        }));
    }

    let _iso_tmp: Option<tempfile::TempDir>;
    let work_dir: PathBuf;

    if opts.isolated {
        let (tmp, dir) = prepare_isolated_copy(&opts.repo_dir)?;
        _iso_tmp = Some(tmp);
        work_dir = dir;
    } else {
        _iso_tmp = None;
        work_dir = opts.repo_dir.clone();
    }

    let groups = runner::partition_mutant_groups(&work_dir, &selected, opts.cmd.as_deref());
    let mut all_outcomes = Vec::with_capacity(selected.len());
    let mut runner_labels = Vec::new();
    let mut total_baseline_ms = 0u64;

    for (family, proj_root, group_mutants) in groups {
        // Fast path: instrument the whole group once and run!
        let mut guard = schemata::apply_in_place(&work_dir, &group_mutants)?;
        let fast_attempt = runner::prepare_plan_for_group(
            &work_dir,
            &family,
            &proj_root,
            &group_mutants,
            opts.cmd.as_deref(),
            opts.all_tests,
        )
        .and_then(|plan| {
            let label = plan.label().to_string();
            let res = runner::run_mutants(
                &plan,
                &group_mutants,
                opts.workers,
                opts.timeout_factor,
                opts.min_timeout_ms,
                opts.baseline_timeout_secs,
            )?;
            Ok((label, res))
        });
        guard.restore_now()?;

        match fast_attempt {
            Ok((label, (base_ms, mut outcomes))) => {
                runner_labels.push(label);
                total_baseline_ms += base_ms;
                all_outcomes.append(&mut outcomes);
            }
            Err(first_err) => {
                // Check if the UNINSTRUMENTED baseline actually passes.
                // If uninstrumented fails too, surface the real test failure immediately!
                let clean_plan = runner::prepare_plan_for_group(
                    &work_dir,
                    &family,
                    &proj_root,
                    &group_mutants,
                    opts.cmd.as_deref(),
                    opts.all_tests,
                );
                let (uninstrumented_ok, clean_label) = match clean_plan {
                    Ok(ref p) => {
                        let (st, _, _) = runner::execute_plan(
                            p,
                            None,
                            Duration::from_secs(opts.baseline_timeout_secs.max(5)),
                        );
                        (st == MutantStatus::Survived, Some(p.label().to_string()))
                    }
                    Err(_) => (false, None),
                };
                if !uninstrumented_ok {
                    return Err(first_err);
                }

                // Uninstrumented passes -> at least 1 mutant caused a compile/type error!
                // Bisect to quarantine only the offending mutant(s), then run the viable ones cleanly.
                let mut unviable = Vec::new();
                let mut viable = Vec::new();
                bisect_viable_mutants(
                    &work_dir,
                    &family,
                    &proj_root,
                    &group_mutants,
                    opts,
                    &mut unviable,
                    &mut viable,
                )?;

                for bad in unviable {
                    all_outcomes.push(MutantOutcome {
                        id: bad.id,
                        file: bad.file,
                        line: bad.line,
                        column: bad.column,
                        kind: bad.kind,
                        impact: bad.impact,
                        original: bad.original,
                        replacement: bad.display_replacement,
                        hint: bad.hint,
                        status: MutantStatus::CompileError,
                        duration_ms: 0,
                    });
                }

                if !viable.is_empty() {
                    let mut g2 = schemata::apply_in_place(&work_dir, &viable)?;
                    let plan2 = runner::prepare_plan_for_group(
                        &work_dir,
                        &family,
                        &proj_root,
                        &viable,
                        opts.cmd.as_deref(),
                        opts.all_tests,
                    )?;
                    runner_labels.push(plan2.label().to_string());
                    let (base_ms, mut outcomes) = runner::run_mutants(
                        &plan2,
                        &viable,
                        opts.workers,
                        opts.timeout_factor,
                        opts.min_timeout_ms,
                        opts.baseline_timeout_secs,
                    )?;
                    g2.restore_now()?;
                    total_baseline_ms += base_ms;
                    all_outcomes.append(&mut outcomes);
                } else if let Some(lbl) = clean_label {
                    runner_labels.push(lbl);
                }
            }
        }
    }

    all_outcomes.sort_by_key(|o| (o.impact, o.id));

    Ok(RunReport::build(ReportInput {
        repo: repo_name,
        diff_range: scope.label,
        runner: if runner_labels.is_empty() {
            "none".to_string()
        } else {
            runner_labels.join(" + ")
        },
        source_files,
        test_files,
        total_candidates,
        outcomes: all_outcomes,
        hollow_findings,
        baseline_ms: total_baseline_ms,
        total_ms: t0.elapsed().as_millis() as u64,
        workers: opts.workers,
        fail_under: opts.fail_under,
        fail_on_hollow: opts.fail_on_hollow,
        dry_run: false,
    }))
}

#[cfg(test)]
mod tests {
    use super::glob_matches;

    #[test]
    fn glob_matches_root_level_double_star_and_exact_dir_prefix() {
        assert!(glob_matches("**/*.stories.tsx", "Button.stories.tsx"));
        assert!(glob_matches(
            "**/*.stories.tsx",
            "src/ui/Button.stories.tsx"
        ));
        assert!(!glob_matches("**/*.stories.tsx", "src/ui/Button.tsx"));

        assert!(glob_matches("src/a", "src/a"));
        assert!(glob_matches("src/a", "src/a/foo.ts"));
        assert!(!glob_matches("src/a", "src/ab.ts"));
        assert!(glob_matches("src/generated/", "src/generated/types.ts"));
    }
}
