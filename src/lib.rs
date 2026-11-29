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

use crate::config::{AcceptedSurvivorsFile, FileConfig, RunOptions};
use crate::git::{DiffScope, is_test_file, resolve_diff};
use crate::hollow::{AuditReport, FindingSeverity, HollowFinding};
use crate::mutant::{LanguageId, Mutant, MutantOutcome, MutantStatus, select_mutants_filtered};
use crate::report::{ReportInput, RunReport};
use anyhow::{Context, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const DEFAULT_IGNORE_GLOBS: &[&str] = &[
    "*.config.js",
    "*.config.ts",
    "*.config.mjs",
    "*.config.cjs",
    "*.config.mts",
    "*.config.cts",
    "**/*.config.js",
    "**/*.config.ts",
    "**/*.config.mjs",
    "**/*.config.cjs",
    "**/*.config.mts",
    "**/*.config.cts",
    "conftest.py",
    "**/conftest.py",
    "build.rs",
    "**/build.rs",
    "benches/**",
    "examples/**",
    "migrations/**",
    "**/migrations/**",
    "scripts/**",
    "**/__mocks__/**",
    "**/__fixtures__/**",
    "**/fixtures/**",
    "**/testutil/**",
    "**/testutils/**",
    "**/test_helpers/**",
    "**/*.pb.go",
    "**/*_generated.go",
    "**/*.gen.ts",
    "**/*.generated.ts",
    "**/*.stories.*",
];

fn match_segment(pat: &str, seg: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let s: Vec<char> = seg.chars().collect();
    let (mut pi, mut si) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_si = 0usize;

    while si < s.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_si = si;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_si += 1;
            si = star_si;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn match_path_segments(pat_segs: &[&str], path_segs: &[&str]) -> bool {
    if pat_segs.is_empty() {
        return path_segs.is_empty();
    }
    if pat_segs[0] == "**" {
        // `**` matches 0 segments or consumes 1 segment and recurses
        return match_path_segments(&pat_segs[1..], path_segs)
            || (!path_segs.is_empty() && match_path_segments(pat_segs, &path_segs[1..]));
    }
    if path_segs.is_empty() {
        return false;
    }
    match_segment(pat_segs[0], path_segs[0]) && match_path_segments(&pat_segs[1..], &path_segs[1..])
}

fn expand_brace_globs(pattern: &str) -> Vec<String> {
    if let Some(open) = pattern.find('{')
        && let Some(rel_close) = pattern[open + 1..].find('}')
    {
        let close = open + 1 + rel_close;
        let prefix = &pattern[..open];
        let body = &pattern[open + 1..close];
        let suffix = &pattern[close + 1..];
        let mut out = Vec::new();
        for alt in body.split(',') {
            let expanded = format!("{prefix}{alt}{suffix}");
            out.extend(expand_brace_globs(&expanded));
        }
        return out;
    }
    vec![pattern.to_string()]
}

/// Segment-aware glob matcher: `*` matches within a single path segment (never crossing `/`),
/// `?` matches one character, `{a,b}` expands alternatives, and `**` matches zero or more path segments.
pub fn glob_matches(pattern: &str, path: &str) -> bool {
    let pat = pattern.trim().replace('\\', "/");
    let path_norm = path.trim().replace('\\', "/");
    if pat.is_empty() || path_norm.is_empty() {
        return false;
    }
    if pat.contains('{') && pat.contains('}') {
        return expand_brace_globs(&pat)
            .iter()
            .any(|sub| glob_matches(sub, &path_norm));
    }
    if !pat.contains('*') && !pat.contains('?') {
        let clean = pat.trim_end_matches('/');
        return path_norm == clean || path_norm.starts_with(&format!("{clean}/"));
    }
    let pat_segs: Vec<&str> = pat.split('/').filter(|s| !s.is_empty()).collect();
    let path_segs: Vec<&str> = path_norm.split('/').filter(|s| !s.is_empty()).collect();
    match_path_segments(&pat_segs, &path_segs)
}

fn is_ignored(rel_path: &str, ignore_globs: &[String]) -> bool {
    ignore_globs.iter().any(|pat| glob_matches(pat, rel_path))
}

pub fn is_default_ignored_path(rel_path: &str) -> bool {
    is_default_ignored(rel_path)
}

fn is_default_ignored(rel_path: &str) -> bool {
    DEFAULT_IGNORE_GLOBS
        .iter()
        .any(|pat| glob_matches(pat, rel_path))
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
        config_base_rev: None,
        warnings: Vec::new(),
    })
}

#[derive(Debug, Clone)]
pub struct WholeRepoAuditOptions {
    pub dir: PathBuf,
    pub paths: Vec<String>,
    pub fail_on_hollow: bool,
    pub fail_under: Option<f64>,
    pub include_suppressions: bool,
}

fn collect_repo_files_for_audit(repo_root: &Path) -> Vec<String> {
    if let Ok(out) = std::process::Command::new("git")
        .args([
            "-c",
            "core.quotePath=false",
            "-C",
            &repo_root.to_string_lossy(),
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .output()
        && out.status.success()
    {
        let mut files: Vec<String> = out
            .stdout
            .split(|&b| b == 0)
            .filter(|slice| !slice.is_empty())
            .map(|slice| String::from_utf8_lossy(slice).replace('\\', "/"))
            .collect();
        files.sort();
        files.dedup();
        return files;
    }

    let mut files = Vec::new();
    fn walk(cur: &Path, root: &Path, out: &mut Vec<String>) {
        let Ok(rd) = std::fs::read_dir(cur) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            if p.is_dir() {
                if matches!(
                    name.as_str(),
                    ".git"
                        | ".brakecheck"
                        | "node_modules"
                        | ".venv"
                        | "venv"
                        | "target"
                        | "dist"
                        | "build"
                        | ".next"
                        | ".nuxt"
                        | "__pycache__"
                        | "coverage"
                        | "vendor"
                ) {
                    continue;
                }
                walk(&p, root, out);
            } else if p.is_file()
                && let Ok(rel) = p.strip_prefix(root)
            {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    walk(repo_root, repo_root, &mut files);
    files.sort();
    files
}

fn path_matches_audit_filter(rel: &str, filters: &[String]) -> bool {
    if filters.is_empty() {
        return true;
    }
    filters.iter().any(|raw| {
        let norm = raw
            .trim()
            .replace('\\', "/")
            .trim_start_matches("./")
            .to_string();
        if norm.is_empty() || norm == "." {
            return true;
        }
        glob_matches(&norm, rel)
    })
}

fn resolve_audit_filter_groups(
    start_dir: &Path,
    repo_root: &Path,
    raw_paths: &[String],
) -> Result<Vec<(String, Vec<String>)>> {
    let repo_canon = std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let start_canon = std::fs::canonicalize(start_dir).unwrap_or_else(|_| start_dir.to_path_buf());
    let start_rel = start_canon
        .strip_prefix(&repo_canon)
        .ok()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .filter(|s| !s.is_empty());

    let mut out = Vec::new();
    for raw in raw_paths {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let is_glob = trimmed.contains('*') || trimmed.contains('?') || trimmed.contains('{');
        if is_glob {
            let norm = trimmed
                .replace('\\', "/")
                .trim_start_matches("./")
                .to_string();
            let mut pats = Vec::new();
            if let Some(ref sub) = start_rel
                && !norm.starts_with(&format!("{sub}/"))
                && norm != *sub
            {
                pats.push(format!("{sub}/{norm}"));
            }
            pats.push(norm);
            out.push((trimmed.to_string(), pats));
            continue;
        }
        let p = Path::new(trimmed);
        let candidate = if p.is_absolute() {
            p.to_path_buf()
        } else {
            let from_start = start_canon.join(p);
            if from_start.exists() {
                from_start
            } else {
                repo_canon.join(p)
            }
        };
        if !candidate.exists() {
            anyhow::bail!("audit path not found: {}", trimmed);
        }
        let canon = std::fs::canonicalize(&candidate)
            .with_context(|| format!("resolve {}", candidate.display()))?;
        let rel = canon.strip_prefix(&repo_canon).map_err(|_| {
            anyhow::anyhow!(
                "audit path '{}' is outside repository root '{}'",
                trimmed,
                repo_canon.display()
            )
        })?;
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        let pat = if rel_str.is_empty() {
            ".".to_string()
        } else {
            rel_str
        };
        out.push((trimmed.to_string(), vec![pat]));
    }
    Ok(out)
}

/// Whole-repo (or path-filtered) sub-second static test-integrity audit across JS/TS, Python, Go, and Rust.
/// Runs with zero test execution and zero file modifications.
pub fn run_whole_repo_audit(opts: &WholeRepoAuditOptions) -> Result<AuditReport> {
    let t0 = Instant::now();
    let start_dir = std::fs::canonicalize(&opts.dir).unwrap_or_else(|_| opts.dir.clone());
    let repo_root = git::find_repo_root(&start_dir).unwrap_or_else(|_| start_dir.clone());
    let fc = FileConfig::load(&repo_root).unwrap_or_default();

    let explicit_filters = !opts.paths.is_empty();
    let filter_groups = if explicit_filters {
        resolve_audit_filter_groups(&start_dir, &repo_root, &opts.paths)?
    } else {
        Vec::new()
    };
    let mut effective_filters: Vec<String> = filter_groups
        .iter()
        .flat_map(|(_, pats)| pats.iter().cloned())
        .collect();
    // If invoked from a subdirectory with no explicit paths, scope to that subdirectory automatically.
    if !explicit_filters
        && let Ok(sub) = start_dir.strip_prefix(&repo_root)
        && !sub.as_os_str().is_empty()
    {
        effective_filters.push(sub.to_string_lossy().replace('\\', "/"));
    }

    let all_files = collect_repo_files_for_audit(&repo_root);
    let supported_test_pool: Vec<(String, LanguageId, bool)> = all_files
        .into_iter()
        .filter(|rel| !is_ignored(rel, &fc.ignore))
        .filter_map(|rel| {
            let lang_id = LanguageId::from_path(&rel)?;
            let is_test = is_test_file(&rel);
            if is_test || lang_id == LanguageId::Rust {
                Some((rel, lang_id, is_test))
            } else {
                None
            }
        })
        .collect();

    // Verify every explicit path/glob matched at least 1 candidate file (no silent misses in mixed args).
    for (raw, pats) in &filter_groups {
        let hit = supported_test_pool
            .iter()
            .any(|(rel, _, _)| path_matches_audit_filter(rel, pats));
        if !hit {
            anyhow::bail!(
                "audit path/pattern '{}' matched 0 supported test files",
                raw
            );
        }
    }

    let candidate_files: Vec<(String, LanguageId, bool)> = supported_test_pool
        .into_iter()
        .filter(|(rel, _, _)| path_matches_audit_filter(rel, &effective_filters))
        .collect();

    let per_file: Vec<(usize, usize, usize, Vec<HollowFinding>)> = candidate_files
        .par_iter()
        .filter_map(|(rel, lang_id, is_test)| {
            let full = repo_root.join(rel);
            let src = std::fs::read_to_string(&full).ok()?;
            // Fast pre-filter for non-test `.rs` files without any inline tests or ignore directives.
            if !*is_test
                && *lang_id == LanguageId::Rust
                && !src.contains("#[test")
                && !src.contains("::test")
                && !src.contains("#[cfg(test)]")
                && !src.contains("#[ignore")
                && (!opts.include_suppressions || !src.contains("brakecheck"))
            {
                return None;
            }
            let res = lang::audit_file_full(rel, *lang_id, &src, opts.include_suppressions).ok()?;
            let has_tests_or_findings =
                *is_test || res.tests_scanned > 0 || !res.findings.is_empty();
            if !has_tests_or_findings {
                return None;
            }
            let lines = if *is_test {
                src.lines().count()
            } else {
                res.inline_test_lines
            };
            Some((1usize, res.tests_scanned, lines, res.findings))
        })
        .collect();

    let mut files_scanned = 0usize;
    let mut tests_scanned = 0usize;
    let mut test_lines = 0usize;
    let mut findings = Vec::new();
    for (f_cnt, t_cnt, l_cnt, mut fs) in per_file {
        files_scanned += f_cnt;
        tests_scanned += t_cnt;
        test_lines += l_cnt;
        findings.append(&mut fs);
    }

    findings.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then(a.file.cmp(&b.file))
            .then(a.line.cmp(&b.line))
    });

    let mut high_count = 0usize;
    let mut medium_count = 0usize;
    let mut low_count = 0usize;
    let mut by_kind: BTreeMap<String, usize> = BTreeMap::new();
    for f in &findings {
        match f.severity {
            FindingSeverity::High => high_count += 1,
            FindingSeverity::Medium => medium_count += 1,
            FindingSeverity::Low => low_count += 1,
        }
        *by_kind.entry(f.kind.as_str().to_string()).or_default() += 1;
    }

    let penalty = (high_count as f64) + (medium_count as f64) * 0.5;
    let health_score_pct = if tests_scanned == 0 && high_count == 0 && medium_count == 0 {
        100.0
    } else {
        let denom = (tests_scanned as f64).max(penalty).max(1.0);
        (((denom - penalty) / denom * 100.0).clamp(0.0, 100.0) * 10.0).round() / 10.0
    };

    let hollow_ok = !opts.fail_on_hollow || high_count == 0;
    let score_ok = opts
        .fail_under
        .map(|min| health_score_pct >= min)
        .unwrap_or(true);

    let repo_name = repo_root
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("repo")
        .to_string();
    let scope = if effective_filters.is_empty() {
        "entire repo".to_string()
    } else {
        effective_filters.join(", ")
    };

    Ok(AuditReport {
        repo: repo_name,
        scope,
        files_scanned,
        tests_scanned,
        test_lines,
        total_ms: t0.elapsed().as_millis() as u64,
        high_count,
        medium_count,
        low_count,
        health_score_pct,
        gate_passed: hollow_ok && score_ok,
        fail_under: opts.fail_under,
        by_kind,
        findings,
    })
}

pub fn run_static_audit_only(repo_dir: &Path, range: Option<&str>) -> Result<Vec<HollowFinding>> {
    let repo_root = git::find_repo_root(repo_dir).unwrap_or_else(|_| repo_dir.to_path_buf());
    let fc = FileConfig::load(&repo_root).unwrap_or_default();
    let scope = resolve_diff(&repo_root, range, false, false, fc.base.as_deref())?;
    let mut findings = scope.tampering_findings;

    for (rel_path, lines) in &scope.changed_lines {
        if lines.is_empty() || is_ignored(rel_path, &fc.ignore) {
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

/// Best-effort discovery of the nearest matching test file for a given source file.
fn find_nearest_test(repo_dir: &Path, rel_source: &str) -> Option<String> {
    let p = Path::new(rel_source);
    let stem = p.file_stem()?.to_str()?;
    let ext = p.extension()?.to_str()?;
    let parent = p.parent().unwrap_or_else(|| Path::new(""));

    if ext == "rs" {
        if let Ok(src) = std::fs::read_to_string(repo_dir.join(rel_source))
            && src.contains("#[cfg(test)]")
        {
            return Some(format!("{rel_source} (#[cfg(test)])"));
        }
        let int_test = format!("tests/{stem}.rs");
        if repo_dir.join(&int_test).exists() {
            return Some(int_test);
        }
        return None;
    }

    if ext == "go" {
        let same_dir = parent.join(format!("{stem}_test.go"));
        if repo_dir.join(&same_dir).exists() {
            return Some(same_dir.to_string_lossy().replace('\\', "/"));
        }
        return None;
    }

    let candidates: Vec<PathBuf> = if ext == "py" {
        vec![
            parent.join(format!("test_{stem}.py")),
            parent.join(format!("{stem}_test.py")),
            PathBuf::from("tests").join(format!("test_{stem}.py")),
            PathBuf::from("tests").join(format!("{stem}_test.py")),
            parent.join("tests").join(format!("test_{stem}.py")),
        ]
    } else {
        vec![
            parent.join(format!("{stem}.test.{ext}")),
            parent.join(format!("{stem}.spec.{ext}")),
            parent.join("__tests__").join(format!("{stem}.test.{ext}")),
            parent.join("__tests__").join(format!("{stem}.spec.{ext}")),
            PathBuf::from("tests").join(format!("{stem}.test.{ext}")),
            PathBuf::from("tests").join(format!("{stem}.spec.{ext}")),
        ]
    };

    for c in candidates {
        if repo_dir.join(&c).exists() {
            return Some(c.to_string_lossy().replace('\\', "/"));
        }
    }
    None
}

fn has_js_workspace_monorepo(repo_dir: &Path) -> bool {
    repo_dir.join("pnpm-workspace.yaml").exists()
        || std::fs::read_to_string(repo_dir.join("package.json"))
            .map(|s| s.contains("\"workspaces\""))
            .unwrap_or(false)
}

/// RAII shadow workspace registered with the process signal handler so SIGINT/SIGTERM
/// never leak temporary copies in `/tmp`.
struct ShadowWorkspace {
    _tmp: tempfile::TempDir,
    path: PathBuf,
}

impl ShadowWorkspace {
    fn new(tmp: tempfile::TempDir) -> Self {
        let path = tmp.path().to_path_buf();
        schemata::register_shadow_dir(path.clone());
        Self { _tmp: tmp, path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ShadowWorkspace {
    fn drop(&mut self) {
        schemata::unregister_shadow_dir(&self.path);
    }
}

fn link_shared_dep_dir(from: &Path, to: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(from, to)
            .with_context(|| format!("symlink {} -> {}", to.display(), from.display()))?;
        Ok(())
    }
    #[cfg(windows)]
    {
        // Use a Windows directory junction (`mklink /J`), which works without Administrator
        // privileges or Developer Mode (unlike `symlink_dir`).
        let status = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &to.to_string_lossy(),
                &from.to_string_lossy(),
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .with_context(|| format!("create directory junction for {}", from.display()))?;
        if !status.success() {
            anyhow::bail!("mklink /J failed for {}", from.display());
        }
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        anyhow::bail!("unsupported platform for linking {}", from.display())
    }
}

fn prepare_isolated_copy(
    repo_dir: &Path,
    needed_top_dirs: &BTreeSet<String>,
) -> Result<(ShadowWorkspace, PathBuf, usize)> {
    let tmp = tempfile::tempdir().context("create isolated temp workspace")?;
    let ws = ShadowWorkspace::new(tmp);
    let dst_root = ws.path().to_path_buf();
    let mut file_count = 0usize;
    copy_dir_safe(
        repo_dir,
        repo_dir,
        &dst_root,
        true,
        needed_top_dirs,
        &mut file_count,
    )?;
    Ok((ws, dst_root, file_count))
}

fn copy_dir_safe(
    repo_root: &Path,
    src_dir: &Path,
    dst_dir: &Path,
    is_root: bool,
    needed_top_dirs: &BTreeSet<String>,
    file_count: &mut usize,
) -> Result<()> {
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
            )
            && !needed_top_dirs.contains(name_str.as_ref());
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
            if let Ok(raw_target) = std::fs::read_link(&from)
                && from.exists()
            {
                // Preserve in-repo relative symlinks, but resolve links pointing outside the repo
                // to absolute paths so they don't break inside `/tmp/...`!
                let resolved_target = if raw_target.is_relative() {
                    let abs_joined = src_dir.join(&raw_target);
                    if let Ok(canon) = std::fs::canonicalize(&abs_joined)
                        && !canon.starts_with(repo_root)
                    {
                        canon
                    } else {
                        raw_target
                    }
                } else {
                    raw_target
                };
                #[cfg(unix)]
                let _ = std::os::unix::fs::symlink(&resolved_target, &to);
                #[cfg(windows)]
                {
                    if from.is_dir() {
                        let _ = std::os::windows::fs::symlink_dir(&resolved_target, &to);
                    } else {
                        let _ = std::os::windows::fs::symlink_file(&resolved_target, &to);
                    }
                }
            }
            continue;
        }

        if meta.is_dir() {
            if matches!(name_str.as_ref(), "node_modules" | ".venv" | "venv") {
                link_shared_dep_dir(&from, &to)?;
            } else {
                copy_dir_safe(repo_root, &from, &to, false, needed_top_dirs, file_count)?;
            }
        } else if meta.is_file() {
            std::fs::copy(&from, &to)?;
            *file_count += 1;
        }
    }
    Ok(())
}

#[derive(Debug, Serialize, Deserialize)]
struct CachedRun {
    runner: String,
    baseline_ms: u64,
    outcomes: Vec<MutantOutcome>,
    warnings: Vec<String>,
}

fn cache_dir() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg).join("brakecheck").join("v3");
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA")
        && !local.is_empty()
    {
        return PathBuf::from(local).join("brakecheck").join("v3");
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
        && !home.is_empty()
    {
        return PathBuf::from(home)
            .join(".cache")
            .join("brakecheck")
            .join("v3");
    }
    std::env::temp_dir().join("brakecheck-cache-v3")
}

/// Compute a cache fingerprint covering the brakecheck binary/options AND all repo inputs:
/// - In git repos: `HEAD` commit + `git status --porcelain=v1 -uall` + full content of every
///   dirty/staged/untracked file (including fixtures, snapshots, lockfiles, and configs!).
/// - In non-git `--files` dirs: all non-ignored files (including JSON/fixtures/configs) up to
///   500 files / 32 MiB total.
fn compute_run_fingerprint(
    repo_dir: &Path,
    mutants: &[Mutant],
    opts: &RunOptions,
) -> Option<String> {
    const MAX_HASH_BYTES: usize = 32 * 1024 * 1024;
    let mut hasher = Sha256::new();
    hasher.update(env!("CARGO_PKG_VERSION").as_bytes());
    hasher.update(b"\0");
    if let Ok(exe) = std::env::current_exe()
        && let Ok(meta) = std::fs::metadata(exe)
    {
        hasher.update(meta.len().to_le_bytes());
        if let Ok(mtime) = meta.modified()
            && let Ok(dur) = mtime.duration_since(std::time::UNIX_EPOCH)
        {
            hasher.update(dur.as_secs().to_le_bytes());
            hasher.update(dur.subsec_nanos().to_le_bytes());
        }
    }
    hasher.update(b"\0");
    hasher.update(if opts.all_tests { b"1" } else { b"0" });
    hasher.update(b"\0");
    hasher.update(opts.timeout_factor.to_bits().to_le_bytes());
    hasher.update(opts.min_timeout_ms.to_le_bytes());
    hasher.update(opts.baseline_timeout_secs.to_le_bytes());
    hasher.update(b"\0");
    for c in &opts.cmds {
        hasher.update(c.as_bytes());
        hasher.update(b"\0");
    }
    for m in mutants {
        hasher.update(m.key.as_bytes());
        hasher.update(b":");
        hasher.update(m.id.to_le_bytes());
        hasher.update(b"\0");
    }
    if let Ok(accept_bytes) = std::fs::read(repo_dir.join(AcceptedSurvivorsFile::FILENAME)) {
        hasher.update(b"accept:");
        hasher.update(&accept_bytes);
        hasher.update(b"\0");
    }

    let git_head = std::process::Command::new("git")
        .args(["-C", &repo_dir.to_string_lossy(), "rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success());

    if let Some(head_out) = git_head {
        hasher.update(b"git-head:");
        hasher.update(&head_out.stdout);
        hasher.update(b"\0");

        let status_out = std::process::Command::new("git")
            .args([
                "-c",
                "core.quotePath=false",
                "-C",
                &repo_dir.to_string_lossy(),
                "status",
                "--porcelain=v1",
                "-uall",
            ])
            .output()
            .ok()
            .filter(|o| o.status.success())?;
        hasher.update(b"git-status:");
        hasher.update(&status_out.stdout);
        hasher.update(b"\0");

        let mut hashed_bytes = 0usize;
        for line in String::from_utf8_lossy(&status_out.stdout).lines() {
            if line.len() < 4 {
                continue;
            }
            let raw_path = &line[3..];
            let rel = raw_path
                .split(" -> ")
                .last()
                .unwrap_or(raw_path)
                .trim_matches('"');
            let full = repo_dir.join(rel);
            hasher.update(rel.as_bytes());
            hasher.update(b"\0");
            if full.is_file() {
                let bytes = std::fs::read(&full).ok()?;
                hashed_bytes += bytes.len();
                if hashed_bytes > MAX_HASH_BYTES {
                    return None;
                }
                hasher.update(&bytes);
            }
            hasher.update(b"\0");
        }
    } else {
        // Non-git `--files` run: hash ALL files (code, fixtures, configs, snapshots) up to cap.
        let mut all_files = Vec::new();
        fn collect_all(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) -> bool {
            if depth > 8 || out.len() > 500 {
                return false;
            }
            let Ok(rd) = std::fs::read_dir(dir) else {
                return true;
            };
            for e in rd.flatten() {
                let p = e.path();
                let name = e.file_name().to_string_lossy().to_string();
                if p.is_dir() {
                    if !matches!(
                        name.as_str(),
                        ".git"
                            | ".brakecheck"
                            | "node_modules"
                            | ".venv"
                            | "venv"
                            | "target"
                            | "__pycache__"
                    ) && !collect_all(&p, depth + 1, out)
                    {
                        return false;
                    }
                } else if p.is_file() {
                    out.push(p);
                    if out.len() > 500 {
                        return false;
                    }
                }
            }
            true
        }
        if !collect_all(repo_dir, 0, &mut all_files) {
            return None;
        }
        all_files.sort();
        let mut hashed_bytes = 0usize;
        for f in &all_files {
            let rel = f
                .strip_prefix(repo_dir)
                .unwrap_or(f)
                .to_string_lossy()
                .replace('\\', "/");
            hasher.update(rel.as_bytes());
            hasher.update(b"\0");
            let bytes = std::fs::read(f).ok()?;
            hashed_bytes += bytes.len();
            if hashed_bytes > MAX_HASH_BYTES {
                return None;
            }
            hasher.update(&bytes);
            hasher.update(b"\0");
        }
    }

    let d = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in d {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Some(hex)
}

fn load_cached_run(fp: &str) -> Option<CachedRun> {
    let path = cache_dir().join(format!("{fp}.json"));
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn save_cached_run(fp: &str, entry: &CachedRun) {
    let dir = cache_dir();
    if std::fs::create_dir_all(&dir).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        if let Ok(json) = serde_json::to_string(entry) {
            let _ = std::fs::write(dir.join(format!("{fp}.json")), json);
        }
    }
}

/// Binary-search quarantine for compile/type-broken mutants:
/// If a group's schemata fails to compile or fails baseline while uninstrumented code passes,
/// recursively bisect to isolate and mark only the bad mutant(s) as `CompileError` (unviable).
#[allow(clippy::too_many_arguments)]
fn bisect_viable_mutants(
    orig_repo_dir: &Path,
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
            orig_repo_dir,
            work_dir,
            family,
            proj_root,
            subset,
            &opts.cmds,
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
        orig_repo_dir,
        work_dir,
        family,
        proj_root,
        &mutants[..mid],
        opts,
        unviable,
        viable,
    )?;
    bisect_viable_mutants(
        orig_repo_dir,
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
    let explicit_files_mode = !opts.files.is_empty();
    // Warnings known before any mutant runs; every report path below carries them.
    let mut pre_warnings: Vec<String> = Vec::new();

    // A previous in-place run that was killed hard leaves instrumented sources behind. Put the
    // originals back before anything reads, diffs or copies them.
    let restored = schemata::recover_stale_run(&opts.repo_dir)?;
    if restored > 0 {
        pre_warnings.push(format!(
            "Restored {restored} file(s) left instrumented by an interrupted in-place run before starting."
        ));
    }

    let scope = if explicit_files_mode {
        scope_from_explicit_files(&opts.repo_dir, &opts.files)?
    } else {
        resolve_diff(
            &opts.repo_dir,
            opts.range.as_deref(),
            opts.staged,
            opts.uncommitted,
            opts.config_base.as_deref(),
        )?
    };
    pre_warnings.extend(scope.warnings.iter().cloned());

    // A branch or PR diff that edits `.brakecheck.toml` must not pick its own gate: read the
    // verdict-relevant settings from the base revision. Command-line flags still apply on top.
    let trusted_opts;
    let opts = if let Some(base_rev) = scope.config_base_rev.as_deref() {
        let mut parse_note = "";
        let base_fc = match git::read_file_at_rev(&opts.repo_dir, base_rev, FileConfig::FILENAME) {
            Some(raw) => toml::from_str::<FileConfig>(&raw).unwrap_or_else(|_| {
                parse_note =
                    " The base revision's file did not parse, so built-in defaults were used.";
                FileConfig::default()
            }),
            None => FileConfig::default(),
        };
        let mut adjusted = opts.clone();
        adjusted.apply_gate_config(&base_fc);
        let short_rev = if base_rev.len() == 40 && base_rev.chars().all(|c| c.is_ascii_hexdigit()) {
            &base_rev[..12]
        } else {
            base_rev
        };
        let note = format!(
            "`.brakecheck.toml` is changed in this diff, so its gate settings (cmd, ignore, max_mutants, fail_under, fail_on_hollow, all_tests, timeouts) were read from the base revision ({short_rev}) instead. The new values apply once merged; command-line flags still override.{parse_note}"
        );
        // Also on stderr: if the run fails before a report exists (say the base revision's test
        // command no longer works), this is the only place the reason is visible.
        eprintln!("brakecheck: note: {note}");
        pre_warnings.push(note);
        trusted_opts = adjusted;
        &trusted_opts
    } else {
        opts
    };

    let repo_name = opts
        .repo_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("repo")
        .to_string();

    let mut source_files = 0usize;
    let mut test_files = 0usize;
    let mut tests_audited = 0usize;
    let mut candidates = Vec::new();
    let mut generated_skipped: Vec<String> = Vec::new();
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
                && let Ok(mut audit_res) =
                    lang::audit_hollow_tests_detailed(rel_path, lang_id, &src, lines, false)
            {
                tests_audited += audit_res.tests_scanned;
                hollow_findings.append(&mut audit_res.findings);
            }
        } else {
            // Skip default-excluded non-production files (config files, conftest.py, build.rs, benches,
            // examples, migrations, scripts, generated files) unless explicitly passed via `--files` or `--no-default-ignore`.
            if !explicit_files_mode && !opts.no_default_ignore && is_default_ignored(rel_path) {
                continue;
            }
            source_files += 1;
            if lang::is_generated_source(&src) && !lang::is_file_suppressed(&src) {
                generated_skipped.push(rel_path.clone());
            }
            if lang_id == LanguageId::Rust
                && !opts.no_hollow
                && let Ok(mut inline_res) =
                    lang::audit_hollow_tests_detailed(rel_path, lang_id, &src, lines, false)
            {
                tests_audited += inline_res.tests_scanned;
                hollow_findings.append(&mut inline_res.findings);
            }
            let mut file_mutants = lang::collect_mutants(rel_path, lang_id, &src, lines)?;
            if !file_mutants.is_empty() {
                // Compute occurrence indices across the ENTIRE file (not only changed lines)
                // so stable mutant keys stay identical between diff runs, `--files`, `--only`,
                // and `.brakecheck-accept.toml`!
                let line_count = src.lines().count().max(1);
                let is_whole_file = lines.len() >= line_count;
                if is_whole_file {
                    mutant::assign_stable_keys(&mut file_mutants);
                } else {
                    let all_lines: BTreeSet<usize> = (1..=line_count).collect();
                    if let Ok(mut full_mutants) =
                        lang::collect_mutants(rel_path, lang_id, &src, &all_lines)
                    {
                        mutant::assign_stable_keys(&mut full_mutants);
                        let key_map: BTreeMap<(usize, usize, &'static str, String), String> =
                            full_mutants
                                .into_iter()
                                .map(|m| {
                                    (
                                        (m.start_byte, m.end_byte, m.kind.as_str(), m.replacement),
                                        m.key,
                                    )
                                })
                                .collect();
                        for m in &mut file_mutants {
                            if let Some(k) = key_map.get(&(
                                m.start_byte,
                                m.end_byte,
                                m.kind.as_str(),
                                m.replacement.clone(),
                            )) {
                                m.key = k.clone();
                            }
                        }
                    }
                    mutant::assign_stable_keys(&mut file_mutants);
                }
            }
            candidates.append(&mut file_mutants);
        }
    }

    hollow_findings.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then(a.file.cmp(&b.file))
            .then(a.line.cmp(&b.line))
    });

    if !generated_skipped.is_empty() {
        let shown: Vec<&str> = generated_skipped
            .iter()
            .take(5)
            .map(String::as_str)
            .collect();
        let more = generated_skipped.len().saturating_sub(shown.len());
        pre_warnings.push(format!(
            "{} changed file(s) were not mutated because their header marks them as generated code: {}{}",
            generated_skipped.len(),
            shown.join(", "),
            if more > 0 {
                format!(" (+{more} more)")
            } else {
                String::new()
            }
        ));
    }

    // Assign stable keys before filtering `.brakecheck-accept.toml` so occurrence indices stay invariant.
    mutant::assign_stable_keys(&mut candidates);

    // Filter out explicitly accepted equivalent/intentional survivors from `.brakecheck-accept.toml`
    // unless the user specifically targeted them with `--only`.
    let accepted_file = AcceptedSurvivorsFile::load(&opts.repo_dir)?;
    let mut accepted_count = 0usize;
    if opts.only.is_empty() && !accepted_file.accept.is_empty() {
        let before = candidates.len();
        candidates.retain(|m| !accepted_file.is_accepted(&m.key, &m.file));
        accepted_count = before.saturating_sub(candidates.len());
    }

    let (selected, total_candidates) =
        select_mutants_filtered(candidates, opts.max_mutants, &opts.only);

    // Dry-run mode: touch ZERO files and execute ZERO tests!
    if opts.dry_run {
        let preview_outcomes: Vec<MutantOutcome> = selected
            .into_iter()
            .map(|m| {
                let nt = find_nearest_test(&opts.repo_dir, &m.file);
                MutantOutcome {
                    id: m.id,
                    key: m.key,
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
                    covered: None,
                    nearest_test: nt,
                }
            })
            .collect();
        return Ok(RunReport::build(ReportInput {
            repo: repo_name,
            diff_range: scope.label,
            runner: "dry-run".to_string(),
            source_files,
            test_files,
            tests_audited,
            total_candidates,
            accepted_count,
            outcomes: preview_outcomes,
            hollow_findings,
            warnings: pre_warnings,
            baseline_ms: 0,
            total_ms: t0.elapsed().as_millis() as u64,
            workers: opts.workers,
            fail_under: None,
            fail_on_hollow: opts.fail_on_hollow,
            dry_run: true,
            cache_hit: false,
        }));
    }

    if selected.is_empty() {
        if !opts.only.is_empty() {
            anyhow::bail!(
                "no mutant matched --only {:?}; run `brakecheck --dry-run` to list current mutant keys",
                opts.only
            );
        }
        return Ok(RunReport::build(ReportInput {
            repo: repo_name,
            diff_range: scope.label,
            runner: "none".to_string(),
            source_files,
            test_files,
            tests_audited,
            total_candidates,
            accepted_count,
            outcomes: Vec::new(),
            hollow_findings,
            warnings: pre_warnings,
            baseline_ms: 0,
            total_ms: t0.elapsed().as_millis() as u64,
            workers: opts.workers,
            fail_under: opts.fail_under,
            fail_on_hollow: opts.fail_on_hollow,
            dry_run: false,
            cache_hit: false,
        }));
    }

    // Sound fingerprint cache lookup (invalidated whenever any source or test file changes!)
    let fingerprint = if !opts.no_cache {
        compute_run_fingerprint(&opts.repo_dir, &selected, opts)
    } else {
        None
    };
    if let Some(ref fp) = fingerprint
        && let Some(cached) = load_cached_run(fp)
    {
        return Ok(RunReport::build(ReportInput {
            repo: repo_name,
            diff_range: scope.label,
            runner: cached.runner,
            source_files,
            test_files,
            tests_audited,
            total_candidates,
            accepted_count,
            outcomes: cached.outcomes,
            hollow_findings,
            warnings: pre_warnings.into_iter().chain(cached.warnings).collect(),
            baseline_ms: cached.baseline_ms,
            total_ms: t0.elapsed().as_millis() as u64,
            workers: opts.workers,
            fail_under: opts.fail_under,
            fail_on_hollow: opts.fail_on_hollow,
            dry_run: false,
            cache_hit: true,
        }));
    }

    // Decide whether to use isolated shadow workspaces (default) or atomic in-place mode.
    // JS workspace monorepos use pnpm/npm workspace symlinks inside `node_modules` that point
    // back to the original repo, so automatically use atomic in-place mode for those.
    let has_js_mutants = selected.iter().any(|m| m.language.family() == "js");
    let use_isolated = if opts.isolated
        && has_js_mutants
        && has_js_workspace_monorepo(&opts.repo_dir)
    {
        eprintln!(
            "brakecheck: note: detected JS workspace monorepo; using atomic in-place instrumentation so workspace package symlinks resolve cleanly"
        );
        false
    } else {
        opts.isolated
    };

    let needed_top_dirs: BTreeSet<String> = scope
        .changed_lines
        .keys()
        .filter_map(|p| p.split('/').next().map(String::from))
        .collect();

    let _iso_tmp: Option<ShadowWorkspace>;
    let work_dir: PathBuf;
    let copied_file_count: usize;
    let mut use_isolated = use_isolated;

    if use_isolated {
        match prepare_isolated_copy(&opts.repo_dir, &needed_top_dirs) {
            Ok((ws, dir, count)) => {
                _iso_tmp = Some(ws);
                work_dir = dir;
                copied_file_count = count;
            }
            Err(err) => {
                eprintln!(
                    "brakecheck: note: isolated shadow copy unavailable ({err:#}); falling back to atomic in-place instrumentation"
                );
                use_isolated = false;
                _iso_tmp = None;
                work_dir = opts.repo_dir.clone();
                copied_file_count = usize::MAX;
            }
        }
    } else {
        _iso_tmp = None;
        work_dir = opts.repo_dir.clone();
        copied_file_count = usize::MAX;
    }

    let groups = runner::partition_mutant_groups(&work_dir, &selected, &opts.cmds);
    let mut all_outcomes = Vec::with_capacity(selected.len());
    let mut all_warnings = Vec::new();
    let mut runner_labels = Vec::new();
    let mut total_baseline_ms = 0u64;

    // Effective workers:
    // - In isolated mode with <= 2000 files, each worker gets its own isolated copy (parallel + zero H1 collisions!)
    // - In shared-tree mode (in-place or huge isolated repo > 2000 files), default to 1 worker unless user passed `-j N`!
    let can_per_worker_isolate = use_isolated && copied_file_count <= 2000;
    let effective_workers = if can_per_worker_isolate || opts.workers_explicit {
        opts.workers.max(1)
    } else {
        1
    };

    for (family, proj_root, group_mutants) in groups {
        let mut guard = schemata::apply_in_place(&work_dir, &group_mutants)?;
        let fast_attempt = runner::prepare_plan_for_group(
            &opts.repo_dir,
            &work_dir,
            &family,
            &proj_root,
            &group_mutants,
            &opts.cmds,
            opts.all_tests,
        )
        .and_then(|plan| {
            let label = plan.label().to_string();
            let worker_slots = effective_workers.min(group_mutants.len()).max(1);
            let mut _worker_tmps: Vec<ShadowWorkspace> = Vec::new();
            let worker_plans =
                if can_per_worker_isolate && worker_slots > 1 && !plan.has_browser_e2e() {
                    let mut v = Vec::with_capacity(worker_slots);
                    v.push(plan.clone());
                    for _ in 1..worker_slots {
                        if let Ok((wtmp, wdir, _)) =
                            prepare_isolated_copy(&work_dir, &needed_top_dirs)
                        {
                            v.push(plan.rebased(&work_dir, &wdir));
                            _worker_tmps.push(wtmp);
                        }
                    }
                    Some(v)
                } else {
                    None
                };
            let res = runner::run_mutants(
                &plan,
                worker_plans,
                &group_mutants,
                effective_workers,
                opts.timeout_factor,
                opts.min_timeout_ms,
                opts.baseline_timeout_secs,
            )?;
            Ok((label, res))
        });
        guard.restore_now()?;

        match fast_attempt {
            Ok((label, (base_ms, mut outcomes, mut warnings))) => {
                runner_labels.push(label);
                total_baseline_ms += base_ms;
                all_outcomes.append(&mut outcomes);
                all_warnings.append(&mut warnings);
            }
            Err(first_err) => {
                // Check if the UNINSTRUMENTED baseline actually passes.
                let clean_plan = runner::prepare_plan_for_group(
                    &opts.repo_dir,
                    &work_dir,
                    &family,
                    &proj_root,
                    &group_mutants,
                    &opts.cmds,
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
                    // If running in an isolated shadow copy, check whether tests pass in the real repo
                    // (e.g. tests that shell out to `git` or read repo-relative paths outside the shadow copy).
                    if use_isolated
                        && let Ok(real_proj) = proj_root
                            .strip_prefix(&work_dir)
                            .map(|r| opts.repo_dir.join(r))
                        && let Ok(real_plan) = runner::prepare_plan_for_group(
                            &opts.repo_dir,
                            &opts.repo_dir,
                            &family,
                            &real_proj,
                            &group_mutants,
                            &opts.cmds,
                            opts.all_tests,
                        )
                    {
                        let (real_st, _, _) = runner::execute_plan(
                            &real_plan,
                            None,
                            Duration::from_secs(opts.baseline_timeout_secs.max(5)),
                        );
                        if real_st == MutantStatus::Survived {
                            return Err(first_err.context(
                                "baseline tests pass in the real repo outside the isolated shadow copy (tests may depend on .git or repo-relative paths); rerun with --in-place",
                            ));
                        }
                    }
                    return Err(first_err);
                }

                // Uninstrumented passes -> bisect to quarantine only the offending mutant(s)!
                let mut unviable = Vec::new();
                let mut viable = Vec::new();
                bisect_viable_mutants(
                    &opts.repo_dir,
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
                        key: bad.key,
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
                        covered: None,
                        nearest_test: None,
                    });
                }

                if !viable.is_empty() {
                    let mut g2 = schemata::apply_in_place(&work_dir, &viable)?;
                    let plan2 = runner::prepare_plan_for_group(
                        &opts.repo_dir,
                        &work_dir,
                        &family,
                        &proj_root,
                        &viable,
                        &opts.cmds,
                        opts.all_tests,
                    )?;
                    runner_labels.push(plan2.label().to_string());
                    let worker_slots = effective_workers.min(viable.len()).max(1);
                    let mut _worker_tmps: Vec<ShadowWorkspace> = Vec::new();
                    let worker_plans =
                        if can_per_worker_isolate && worker_slots > 1 && !plan2.has_browser_e2e() {
                            let mut v = Vec::with_capacity(worker_slots);
                            v.push(plan2.clone());
                            for _ in 1..worker_slots {
                                if let Ok((wtmp, wdir, _)) =
                                    prepare_isolated_copy(&work_dir, &needed_top_dirs)
                                {
                                    v.push(plan2.rebased(&work_dir, &wdir));
                                    _worker_tmps.push(wtmp);
                                }
                            }
                            Some(v)
                        } else {
                            None
                        };
                    let (base_ms, mut outcomes, mut warnings) = runner::run_mutants(
                        &plan2,
                        worker_plans,
                        &viable,
                        effective_workers,
                        opts.timeout_factor,
                        opts.min_timeout_ms,
                        opts.baseline_timeout_secs,
                    )?;
                    g2.restore_now()?;
                    total_baseline_ms += base_ms;
                    all_outcomes.append(&mut outcomes);
                    all_warnings.append(&mut warnings);
                } else if let Some(lbl) = clean_label {
                    runner_labels.push(lbl);
                }
            }
        }
    }

    // Populate `nearest_test` for survivors so coding agents know which test file to edit!
    for o in &mut all_outcomes {
        if o.status == MutantStatus::Survived && o.nearest_test.is_none() {
            o.nearest_test = find_nearest_test(&opts.repo_dir, &o.file);
        }
    }

    all_outcomes.sort_by_key(|o| (o.impact, o.id));
    let runner_label = if runner_labels.is_empty() {
        "none".to_string()
    } else {
        runner_labels.join(" + ")
    };

    let has_unviable = all_outcomes
        .iter()
        .any(|o| o.status == MutantStatus::CompileError);
    if let Some(ref fp) = fingerprint
        && !has_unviable
        && !all_outcomes.is_empty()
    {
        save_cached_run(
            fp,
            &CachedRun {
                runner: runner_label.clone(),
                baseline_ms: total_baseline_ms,
                outcomes: all_outcomes.clone(),
                warnings: all_warnings.clone(),
            },
        );
    }

    Ok(RunReport::build(ReportInput {
        repo: repo_name,
        diff_range: scope.label,
        runner: runner_label,
        source_files,
        test_files,
        tests_audited,
        total_candidates,
        accepted_count,
        outcomes: all_outcomes,
        hollow_findings,
        warnings: pre_warnings.into_iter().chain(all_warnings).collect(),
        baseline_ms: total_baseline_ms,
        total_ms: t0.elapsed().as_millis() as u64,
        workers: effective_workers,
        fail_under: opts.fail_under,
        fail_on_hollow: opts.fail_on_hollow,
        dry_run: false,
        cache_hit: false,
    }))
}

#[cfg(test)]
mod tests {
    use super::glob_matches;

    #[test]
    fn glob_matches_segments_double_star_and_single_star_boundaries() {
        assert!(glob_matches("**/*.stories.tsx", "Button.stories.tsx"));
        assert!(glob_matches(
            "**/*.stories.tsx",
            "src/ui/Button.stories.tsx"
        ));
        assert!(!glob_matches("**/*.stories.tsx", "src/ui/Button.tsx"));

        // Single `*` must NOT cross `/`
        assert!(glob_matches("src/*.ts", "src/foo.ts"));
        assert!(!glob_matches("src/*.ts", "src/sub/foo.ts"));

        // Mid-pattern `**`
        assert!(glob_matches("src/**/test.ts", "src/test.ts"));
        assert!(glob_matches("src/**/test.ts", "src/a/b/test.ts"));
        assert!(!glob_matches("src/**/test.ts", "lib/a/test.ts"));

        // Exact dir prefix
        assert!(glob_matches("src/a", "src/a"));
        assert!(glob_matches("src/a", "src/a/foo.ts"));
        assert!(!glob_matches("src/a", "src/ab.ts"));
        assert!(glob_matches("src/generated/", "src/generated/types.ts"));
    }
}
