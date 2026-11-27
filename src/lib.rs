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
use crate::mutant::{LanguageId, select_mutants};
use crate::report::{ReportInput, RunReport};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::time::Instant;

fn is_ignored(rel_path: &str, ignore_globs: &[String]) -> bool {
    ignore_globs
        .iter()
        .any(|pat| !pat.is_empty() && rel_path.starts_with(pat.trim_end_matches('*')))
}

pub fn run_static_audit_only(repo_dir: &Path, range: Option<&str>) -> Result<Vec<HollowFinding>> {
    let scope = resolve_diff(repo_dir, range, false, false)?;
    let mut findings = scope.tampering_findings;

    for (rel_path, lines) in &scope.changed_lines {
        if lines.is_empty() || !is_test_file(rel_path) {
            continue;
        }
        let Some(lang_id) = LanguageId::from_path(rel_path) else {
            continue;
        };
        let full = repo_dir.join(rel_path);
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

    for entry in std::fs::read_dir(repo_dir).context("read repo root for isolated copy")? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(
            name_str.as_ref(),
            ".git" | ".brakecheck" | "target" | "dist" | "build" | ".next"
        ) {
            continue;
        }
        let src = entry.path();
        let dst = dst_root.join(&name);
        if matches!(name_str.as_ref(), "node_modules" | ".venv" | "venv") && src.is_dir() {
            #[cfg(unix)]
            std::os::unix::fs::symlink(&src, &dst)?;
            #[cfg(windows)]
            std::os::windows::fs::symlink_dir(&src, &dst)?;
        } else if src.is_dir() {
            copy_dir_recursive(&src, &dst)?;
        } else {
            std::fs::copy(&src, &dst)?;
        }
    }

    Ok((tmp, dst_root))
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(
            name_str.as_ref(),
            ".git" | "node_modules" | "target" | ".venv" | "__pycache__"
        ) {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        if from.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

pub fn run_pipeline(opts: &RunOptions) -> Result<RunReport> {
    let t0 = Instant::now();

    // Always auto-recover if a previous in-place run was hard-killed
    let _ = schemata::recover_if_needed(&opts.repo_dir);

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
            // In Rust, unit tests often live inline in `#[cfg(test)] mod tests` inside source files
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
    let _guard: Option<schemata::SchemataGuard>;

    if opts.isolated {
        let (tmp, dir) = prepare_isolated_copy(&opts.repo_dir)?;
        _guard = Some(schemata::apply_in_place(&dir, &selected)?);
        _iso_tmp = Some(tmp);
        work_dir = dir;
    } else {
        _iso_tmp = None;
        work_dir = opts.repo_dir.clone();
        _guard = Some(schemata::apply_in_place(&work_dir, &selected)?);
    }

    let plan = runner::prepare_plan(&work_dir, &selected, opts.cmd.as_deref())?;
    let runner_label = plan.label().to_string();
    let (baseline_ms, outcomes) = runner::run_mutants(
        &plan,
        &selected,
        opts.workers,
        opts.timeout_factor,
        opts.min_timeout_ms,
    )?;

    // Explicitly restore original files before printing report
    if let Some(g) = _guard {
        g.restore_now()?;
    }

    Ok(RunReport::build(ReportInput {
        repo: repo_name,
        diff_range: scope.label,
        runner: runner_label,
        source_files,
        test_files,
        total_candidates,
        outcomes,
        hollow_findings,
        baseline_ms,
        total_ms: t0.elapsed().as_millis() as u64,
        workers: opts.workers,
        fail_under: opts.fail_under,
        fail_on_hollow: opts.fail_on_hollow,
    }))
}
