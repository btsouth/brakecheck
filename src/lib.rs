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
use crate::git::{is_test_file, resolve_diff};
use crate::hollow::HollowFinding;
use crate::mutant::{select_mutants, LanguageId};
use crate::report::{ReportInput, RunReport};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Simple glob matching supporting `*`, `**`, and directory prefixes.
fn glob_matches(pattern: &str, path: &str) -> bool {
    let pat = pattern.trim();
    if pat.is_empty() {
        return false;
    }
    if !pat.contains('*') {
        return path.starts_with(pat) || path == pat.trim_end_matches('/');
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
    if !pat.ends_with('*') && !pat.ends_with('/') {
        if let Some(last) = parts.last() {
            return path.ends_with(last);
        }
    }
    true
}

fn is_ignored(rel_path: &str, ignore_globs: &[String]) -> bool {
    ignore_globs.iter().any(|pat| glob_matches(pat, rel_path))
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
        if matches!(
            name_str.as_ref(),
            ".git" | ".brakecheck" | "target" | "dist" | "build" | ".next" | "__pycache__"
        ) {
            continue;
        }
        let from = entry.path();
        let to = dst_dir.join(&name);

        // Use symlink_metadata so symlink loops never recurse infinitely and dangling symlinks never crash!
        let meta = match std::fs::symlink_metadata(&from) {
            Ok(m) => m,
            Err(_) => continue,
        };

        if meta.file_type().is_symlink() {
            // Re-create symlink as-is if target exists, skip dangling symlinks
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
                // Symlink dependency directories (works at root AND nested workspace packages)
                #[cfg(unix)]
                let _ = std::os::unix::fs::symlink(&from, &to);
                #[cfg(windows)]
                let _ = std::os::windows::fs::symlink_dir(&from, &to);
            } else if is_root || name_str != ".git" {
                copy_dir_safe(&from, &to, false)?;
            }
        } else if meta.is_file() {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

pub fn run_pipeline(opts: &RunOptions) -> Result<RunReport> {
    let t0 = Instant::now();

    let scope = resolve_diff(
        &opts.repo_dir,
        opts.range.as_deref(),
        opts.staged,
        opts.uncommitted,
    )?;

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
        }));
    }

    // Prepare execution directory (in-place atomic schemata OR isolated shadow copy)
    let _iso_tmp: Option<tempfile::TempDir>;
    let work_dir: PathBuf;
    let mut guard: Option<schemata::SchemataGuard>;

    if opts.isolated {
        let (tmp, dir) = prepare_isolated_copy(&opts.repo_dir)?;
        guard = Some(schemata::apply_in_place(&dir, &selected)?);
        _iso_tmp = Some(tmp);
        work_dir = dir;
    } else {
        _iso_tmp = None;
        work_dir = opts.repo_dir.clone();
        guard = Some(schemata::apply_in_place(&work_dir, &selected)?);
    }

    // Partition mutants by (language family, sub-project root) so multi-language repos & monorepos
    // run every mutant against its own test runner!
    let groups = runner::partition_mutant_groups(&work_dir, &selected, opts.cmd.as_deref());
    let mut all_outcomes = Vec::with_capacity(selected.len());
    let mut runner_labels = Vec::new();
    let mut total_baseline_ms = 0u64;

    for (family, proj_root, group_mutants) in groups {
        let plan = runner::prepare_plan_for_group(
            &work_dir,
            &family,
            &proj_root,
            &group_mutants,
            opts.cmd.as_deref(),
        )?;
        runner_labels.push(plan.label().to_string());
        let (base_ms, mut outcomes) = runner::run_mutants(
            &plan,
            &group_mutants,
            opts.workers,
            opts.timeout_factor,
            opts.min_timeout_ms,
            opts.baseline_timeout_secs,
        )?;
        total_baseline_ms += base_ms;
        all_outcomes.append(&mut outcomes);
    }

    all_outcomes.sort_by_key(|o| (o.impact, o.id));

    if let Some(mut g) = guard.take() {
        g.restore_now()?;
    }

    Ok(RunReport::build(ReportInput {
        repo: repo_name,
        diff_range: scope.label,
        runner: runner_labels.join(" + "),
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
    }))
}
