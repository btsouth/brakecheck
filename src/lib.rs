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
use crate::hollow::{
    AcceptedHollowFinding, AuditReport, FindingSeverity, HollowFinding, apply_finding_accepts,
    scope_finding_keys,
};
use crate::mutant::{LanguageId, Mutant, MutantOutcome, MutantStatus, select_mutants_with_summary};
use crate::report::{ReportInput, RunReport};
use anyhow::{Context, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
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

/// Benchmarks are neither tests nor shipped code, so their mutants always survive. Skipped like the
/// default ignores above (and kept with them by `--files` and `--no-default-ignore`), but counted
/// apart so the summary can say how many there were.
const BENCHMARK_GLOBS: &[&str] = &[
    // `benches/` is Cargo's folder name. At the top level it has always been ignored whatever it
    // holds; deeper down only Rust files count, since `src/benches/` can be product code elsewhere.
    "benches/**",
    "**/benches/**/*.rs",
    "**/*.bench.{ts,tsx,js,jsx,mjs}",
    "**/bench_*.py",
    "**/*_bench.py",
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

/// Diff-mode `--include` / `--exclude`: keep a changed file when it matches any include (or none
/// were given) and no exclude. Patterns are repo-relative paths or globs, as in `ignore`.
fn passes_path_filter(rel_path: &str, include: &[String], exclude: &[String]) -> bool {
    (include.is_empty() || include.iter().any(|p| glob_matches(p, rel_path)))
        && !exclude.iter().any(|p| glob_matches(p, rel_path))
}

fn is_ignored(rel_path: &str, ignore_globs: &[String]) -> bool {
    ignore_globs.iter().any(|pat| glob_matches(pat, rel_path))
}

/// Default ignores for the `--files <dir>` walk. A folder the user named that is itself a
/// benchmark folder is taken at their word: the benchmark patterns do not apply inside it.
pub fn is_default_ignored_in_dir(rel_path: &str, named_dir_is_benchmarks: bool) -> bool {
    is_on_default_ignore_list(rel_path) || (!named_dir_is_benchmarks && is_benchmark_file(rel_path))
}

/// True when a repo-relative folder is, or sits inside, a `benches` folder.
pub fn is_benchmark_dir(rel_dir: &str) -> bool {
    rel_dir
        .replace('\\', "/")
        .split('/')
        .any(|seg| seg == "benches")
}

fn is_on_default_ignore_list(rel_path: &str) -> bool {
    DEFAULT_IGNORE_GLOBS
        .iter()
        .any(|pat| glob_matches(pat, rel_path))
}

fn is_default_ignored(rel_path: &str) -> bool {
    is_on_default_ignore_list(rel_path) || is_benchmark_file(rel_path)
}

fn is_benchmark_file(rel_path: &str) -> bool {
    BENCHMARK_GLOBS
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
        format!("{} explicit files", files.len())
    };
    Ok(DiffScope {
        label,
        snapshot: git::DiffSnapshot::Worktree,
        changed_lines,
        deletion_paths: BTreeMap::new(),
        baseline: None,
        tampering_findings: Vec::new(),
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
            // `file_type` does not follow symlinks: a directory symlink is not walked (as git
            // lists it), so a link back up the tree cannot loop. File symlinks are kept.
            let Ok(ft) = e.file_type() else {
                continue;
            };
            if ft.is_dir() {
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
                        | ".tox"
                        | "site-packages"
                ) {
                    continue;
                }
                walk(&p, root, out);
            } else if (ft.is_file() || (ft.is_symlink() && p.is_file()))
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
    schemata::recover_before_run(&repo_root)?;
    let collected = collect_whole_repo_findings(opts, &start_dir, &repo_root)?;
    let CollectedAudit {
        files_scanned,
        tests_scanned,
        test_lines,
        findings,
        effective_filters,
    } = collected;

    let accept_file = AcceptedSurvivorsFile::load(&repo_root)?;
    let split = apply_finding_accepts(findings, &accept_file.accept_finding);
    let findings = split.kept;
    let accepted_findings = split.accepted;
    // An entry may point outside a path filter, so only an unfiltered audit reports unused ones.
    let unused_accepts = if effective_filters.is_empty() {
        split.unused
    } else {
        Vec::new()
    };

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
        accepted_count: accepted_findings.len(),
        accepted_findings,
        unused_accepts,
    })
}

struct CollectedAudit {
    files_scanned: usize,
    tests_scanned: usize,
    test_lines: usize,
    /// Sorted and keyed; no accepts applied.
    findings: Vec<HollowFinding>,
    effective_filters: Vec<String>,
}

/// Find the acceptable finding with `key` in a whole-repo audit of `repo_root`, for
/// `brakecheck accept --finding`. Runs no recovery and takes no lock, so a mutation run in
/// progress is left alone.
pub fn find_acceptable_finding(repo_root: &Path, key: &str) -> Result<Option<HollowFinding>> {
    let k = key.trim().to_ascii_lowercase();
    let opts = WholeRepoAuditOptions {
        dir: repo_root.to_path_buf(),
        paths: Vec::new(),
        fail_on_hollow: false,
        fail_under: None,
        include_suppressions: false,
    };
    let collected = collect_whole_repo_findings(&opts, repo_root, repo_root)?;
    Ok(collected
        .findings
        .into_iter()
        .find(|f| f.kind.is_acceptable() && f.key.as_deref() == Some(k.as_str())))
}

fn collect_whole_repo_findings(
    opts: &WholeRepoAuditOptions,
    start_dir: &Path,
    repo_root: &Path,
) -> Result<CollectedAudit> {
    let start_dir = start_dir.to_path_buf();
    let repo_root = repo_root.to_path_buf();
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

    let audit_ctx = lang::AuditContext::on_disk(&repo_root);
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
            let res =
                lang::audit_file_full(rel, *lang_id, &src, opts.include_suppressions, &audit_ctx)
                    .ok()?;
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
    scope_finding_keys(&mut findings);

    Ok(CollectedAudit {
        files_scanned,
        tests_scanned,
        test_lines,
        findings,
        effective_filters,
    })
}

/// Key diff-audit findings as a whole-repo audit keys them. The diff audit only sees tests on
/// changed lines. Check the whole file in the same snapshot for duplicates before accepting a key.
fn assign_diff_finding_keys(findings: &mut [HollowFinding], ctx: &lang::AuditContext) {
    let files: std::collections::BTreeSet<String> = findings
        .iter()
        .filter(|f| f.kind.is_acceptable())
        .map(|f| f.file.clone())
        .collect();
    let mut by_file: BTreeMap<String, Vec<HollowFinding>> = BTreeMap::new();
    for rel in files {
        let Some(lang_id) = LanguageId::from_path(&rel) else {
            continue;
        };
        let Some(src) = ctx.read(&rel) else {
            continue;
        };
        let Ok(res) = lang::audit_file_full(&rel, lang_id, &src, false, ctx) else {
            continue;
        };
        let mut full = res.findings;
        let mut scoped = full.clone();
        scope_finding_keys(&mut scoped);
        for (original, public) in full.iter_mut().zip(scoped) {
            if public.key.is_none() {
                original.key = None;
            }
        }
        by_file.insert(rel, full);
    }
    for f in findings.iter_mut() {
        f.key = if f.kind.is_acceptable() {
            by_file
                .get(&f.file)
                .and_then(|full| {
                    // Exactly one row may match. Two same-named tests on one line look alike
                    // here, and guessing could hand an unaccepted test the accepted one's key.
                    let mut same = full.iter().filter(|g| {
                        g.kind == f.kind
                            && g.test_name == f.test_name
                            && g.line == f.line
                            && g.detail == f.detail
                            && f.key.as_ref().is_none_or(|key| g.key.as_ref() == Some(key))
                    });
                    match (same.next(), same.next()) {
                        (Some(g), None) => Some(g),
                        _ => None,
                    }
                })
                .and_then(|g| g.key.clone())
        } else {
            None
        };
    }
    scope_finding_keys(findings);
}

/// A deletion-only hunk has no new line to audit. Compare full-file findings in both
/// snapshots to catch newly hollow tests without reporting existing findings next to a deletion.
fn audit_changed_file(
    rel: &str,
    lang_id: LanguageId,
    source: &str,
    added: &BTreeSet<usize>,
    audit_ctx: &lang::AuditContext,
    deletion_baseline: Option<(&lang::AuditContext, &str)>,
) -> Result<hollow::FileAuditResult> {
    let mut result =
        lang::audit_hollow_tests_detailed(rel, lang_id, source, added, false, audit_ctx)?;
    let Some((baseline, old_rel)) = deletion_baseline else {
        return Ok(result);
    };
    let Some(old_source) = baseline.read(old_rel) else {
        return Ok(result);
    };
    let old = lang::audit_file_full(old_rel, lang_id, &old_source, false, baseline)?;
    let new = lang::audit_file_full(rel, lang_id, source, false, audit_ctx)?;
    fn counts(findings: &[HollowFinding]) -> BTreeMap<&str, usize> {
        let mut result = BTreeMap::new();
        for key in findings.iter().filter_map(|f| f.key.as_deref()) {
            *result.entry(key).or_default() += 1;
        }
        result
    }
    let old_counts = counts(&old.findings);
    let increased: BTreeSet<String> = counts(&new.findings)
        .into_iter()
        .filter(|(key, count)| *count > old_counts.get(key).copied().unwrap_or_default())
        .map(|(key, _)| key.to_string())
        .collect();
    let mut emitted: BTreeSet<(String, usize)> = result
        .findings
        .iter()
        .filter_map(|f| f.key.as_ref().map(|key| (key.clone(), f.line)))
        .collect();
    // If identical declarations gained an occurrence, show all their locations. The full-file
    // check above the report boundary clears their keys so none can inherit an acceptance.
    for f in new.findings {
        if let Some(key) = &f.key
            && increased.contains(key)
            && emitted.insert((key.clone(), f.line))
        {
            result.findings.push(f);
        }
    }
    result.tests_scanned = new.tests_scanned;
    Ok(result)
}

/// Findings of the diff audit without `all`/`paths` (MCP `audit_tests`), with accepts applied.
#[derive(Debug, Clone, Default)]
pub struct StaticAuditResult {
    pub findings: Vec<HollowFinding>,
    pub accepted_findings: Vec<AcceptedHollowFinding>,
}

pub fn run_static_audit_only(repo_dir: &Path, range: Option<&str>) -> Result<StaticAuditResult> {
    let repo_root = git::find_repo_root(repo_dir).unwrap_or_else(|_| repo_dir.to_path_buf());
    schemata::recover_before_run(&repo_root)?;
    let mut scope = resolve_diff(&repo_root, range, false, false)?;
    let fc: FileConfig = scope.snapshot.read_toml(&repo_root, ".brakecheck.toml")?;
    let mut findings = std::mem::take(&mut scope.tampering_findings);
    let audit_ctx = lang::AuditContext::for_diff(&repo_root, &scope.snapshot);
    let baseline = scope
        .baseline
        .as_ref()
        .map(|s| lang::AuditContext::for_diff(&repo_root, s));

    for (rel_path, lines) in &scope.changed_lines {
        let deletion_baseline = baseline
            .as_ref()
            .zip(scope.deletion_paths.get(rel_path).map(String::as_str));
        if (lines.is_empty() && deletion_baseline.is_none()) || is_ignored(rel_path, &fc.ignore) {
            continue;
        }
        let Some(lang_id) = LanguageId::from_path(rel_path) else {
            continue;
        };
        if !is_test_file(rel_path) && lang_id != LanguageId::Rust {
            continue;
        }
        if let Some(src) = audit_ctx.read(rel_path)
            && let Ok(mut audit) = audit_changed_file(
                rel_path,
                lang_id,
                &src,
                lines,
                &audit_ctx,
                deletion_baseline,
            )
        {
            findings.append(&mut audit.findings);
        }
    }

    findings.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then(a.file.cmp(&b.file))
            .then(a.line.cmp(&b.line))
    });
    assign_diff_finding_keys(&mut findings, &audit_ctx);
    let accept_file: AcceptedSurvivorsFile = scope
        .snapshot
        .read_toml(&repo_root, AcceptedSurvivorsFile::FILENAME)?;
    let split = apply_finding_accepts(findings, &accept_file.accept_finding);
    Ok(StaticAuditResult {
        findings: split.kept,
        accepted_findings: split.accepted,
    })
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

/// Finds `nearest_test` for survivors: the fixed conventions in `find_nearest_test` first, then a
/// test file in the same package whose name matches the source file (`test_calc.py`,
/// `calc.test.ts`, `tests/calc.rs`). Nested layouts like `pkg/app/calc.py` tested by
/// `pkg/tests/unit/test_calc.py` are the common case the fixed conventions miss. Answers are
/// cached per source file, since this runs once per survivor.
struct NearestTests<'a> {
    repo_dir: &'a Path,
    /// Test files and the other (source) files of the repo, listed once.
    files: std::cell::OnceCell<(Vec<String>, Vec<String>)>,
    answers: std::cell::RefCell<HashMap<String, Option<String>>>,
    package_roots: std::cell::RefCell<HashMap<String, String>>,
}

impl<'a> NearestTests<'a> {
    fn new(repo_dir: &'a Path) -> Self {
        Self {
            repo_dir,
            files: std::cell::OnceCell::new(),
            answers: std::cell::RefCell::new(HashMap::new()),
            package_roots: std::cell::RefCell::new(HashMap::new()),
        }
    }

    fn find(&self, rel_source: &str) -> Option<String> {
        if let Some(cached) = self.answers.borrow().get(rel_source) {
            return cached.clone();
        }
        let answer = find_nearest_test(self.repo_dir, rel_source).or_else(|| {
            let (tests, sources) = self.files.get_or_init(|| {
                collect_repo_files_for_audit(self.repo_dir)
                    .into_iter()
                    .partition(|f| is_test_file(f))
            });
            pick_test_by_name(rel_source, tests, sources, &|rel| self.package_root(rel))
        });
        self.answers
            .borrow_mut()
            .insert(rel_source.to_string(), answer.clone());
        answer
    }

    /// The nearest ancestor directory of `rel_file` holding a package manifest, or `""` (the
    /// repo root) when there is none.
    fn package_root(&self, rel_file: &str) -> String {
        let dir = rel_file.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        if let Some(root) = self.package_roots.borrow().get(dir) {
            return root.clone();
        }
        const MARKERS: &[&str] = &[
            "Cargo.toml",
            "package.json",
            "pyproject.toml",
            "setup.py",
            "setup.cfg",
            "go.mod",
        ];
        let mut cur = dir;
        let root = loop {
            if cur.is_empty() {
                break String::new();
            }
            let abs = self.repo_dir.join(cur);
            if MARKERS.iter().any(|m| abs.join(m).is_file()) {
                break cur.to_string();
            }
            cur = cur.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        };
        self.package_roots
            .borrow_mut()
            .insert(dir.to_string(), root.clone());
        root
    }
}

/// Picks the test file whose name matches `rel_source` by convention, among test files in the
/// same package (`package_root` gives the same answer for both) and outside vendored code. With
/// several matches the one sharing the longest directory prefix with the source wins; a tie, or
/// several matches with no shared directory, gives `None` rather than a guess. Go is left out: a
/// `_test.go` file only tests the package in its own directory, which `find_nearest_test` checks.
fn pick_test_by_name(
    rel_source: &str,
    test_files: &[String],
    source_files: &[String],
    package_root: &dyn Fn(&str) -> String,
) -> Option<String> {
    let p = Path::new(rel_source);
    let stem = p.file_stem()?.to_str()?.to_ascii_lowercase();
    let ext = p.extension()?.to_str()?;
    if matches!(stem.as_str(), "__init__" | "mod" | "index" | "main" | "lib") {
        return None;
    }
    const JS: &[&str] = &["ts", "tsx", "js", "jsx", "mts", "cts", "mjs", "cjs"];
    let is_js = JS.contains(&ext);
    let exact: [String; 2] = match ext {
        "py" => [format!("test_{stem}.py"), format!("{stem}_test.py")],
        "rs" => [format!("{stem}.rs"), format!("{stem}_test.rs")],
        _ if is_js => [format!("{stem}.test."), format!("{stem}.spec.")],
        _ => return None,
    };
    let matches_name = |test_rel: &str| -> bool {
        let tname = test_rel
            .rsplit('/')
            .next()
            .unwrap_or(test_rel)
            .to_ascii_lowercase();
        if is_js {
            let text = tname.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
            JS.contains(&text) && exact.iter().any(|pre| tname.starts_with(pre.as_str()))
        } else {
            exact.contains(&tname)
        }
    };
    let vendored = |test_rel: &str| -> bool {
        test_rel
            .split('/')
            .any(|seg| matches!(seg, "vendor" | "third_party" | "node_modules"))
    };
    let src_root = package_root(rel_source);
    let src_dirs: Vec<&str> = rel_source.split('/').collect();
    let shared_dirs = |test_rel: &str| -> usize {
        src_dirs[..src_dirs.len() - 1]
            .iter()
            .zip(test_rel.split('/'))
            .take_while(|(a, b)| *a == b)
            .count()
    };
    let found: Vec<(&String, usize)> = test_files
        .iter()
        .filter(|t| matches_name(t) && !vendored(t) && package_root(t) == src_root)
        .map(|t| (t, shared_dirs(t)))
        .collect();
    if let [(only, shared)] = found.as_slice() {
        // The one match may belong to another source file of the same name
        // (`app1/models.py` when only `app2/tests/test_models.py` exists). With such a twin in
        // the package, the test has to share a directory with this source to be its test.
        let root_depth = src_root.split('/').filter(|seg| !seg.is_empty()).count();
        let has_twin = *shared <= root_depth
            && source_files.iter().any(|other| {
                other.as_str() != rel_source
                    && Path::new(other).file_name() == p.file_name()
                    && package_root(other) == src_root
            });
        return (!has_twin).then(|| (*only).clone());
    }
    // With several matches a single best one always shares at least one directory.
    let best = found.iter().map(|(_, n)| *n).max()?;
    let mut top = found.iter().filter(|(_, n)| *n == best);
    match (top.next(), top.next()) {
        (Some((t, _)), None) => Some((*t).clone()),
        _ => None,
    }
}

fn has_js_workspace_monorepo(repo_dir: &Path) -> bool {
    repo_dir.join("pnpm-workspace.yaml").exists()
        || std::fs::read_to_string(repo_dir.join("package.json"))
            .map(|s| s.contains("\"workspaces\""))
            .unwrap_or(false)
}

/// Whether a run that would use isolated copies runs in place instead: it has JS mutants and
/// the repo is a JS workspace monorepo.
fn js_monorepo_runs_in_place(isolated: bool, selected: &[Mutant], repo_dir: &Path) -> bool {
    let has_js_mutants = selected.iter().any(|m| m.language.family() == "js");
    isolated && has_js_mutants && has_js_workspace_monorepo(repo_dir)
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
        // A directory junction works without Administrator privileges or Developer Mode
        // (unlike `symlink_dir`). It is made directly rather than with `cmd /C mklink /J`:
        // cmd reads a forward slash (git prints the repo root as `D:/work/repo`) as a switch,
        // and treats `&`, `%` and `^` in a path as syntax.
        junction::create(from, to).with_context(|| {
            format!(
                "create directory junction {} -> {}",
                to.display(),
                from.display()
            )
        })?;
        // A junction can be made and still not be followable (a target on a network drive).
        // Without the folder every test in the copy would fail, so that counts as a failure.
        if let Err(err) = std::fs::read_dir(to) {
            let _ = std::fs::remove_dir(to);
            return Err(err).with_context(|| {
                format!(
                    "directory junction {} -> {} cannot be followed",
                    to.display(),
                    from.display()
                )
            });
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
    // A name that says whose it is: a copy left behind by a hard kill links to the real
    // dependency folders, so it should be recognisable in the temp folder.
    let tmp = tempfile::Builder::new()
        .prefix("brakecheck-")
        .tempdir()
        .context("create isolated temp workspace")?;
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
                    let is_junction = junction::exists(&from)
                        .with_context(|| format!("read the link {}", from.display()))?;
                    if is_junction {
                        // A worker's copy is made from the first copy, whose dependency folders
                        // are junctions. Make them junctions again: `symlink_dir` needs Developer
                        // Mode or admin, and without the folder every test in the copy fails.
                        link_shared_dep_dir(&resolved_target, &to)?;
                    } else if from.is_dir() {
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
    /// How many workers the run really used. Absent in entries written before 0.7.1.
    #[serde(default)]
    workers: Option<usize>,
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

/// Words of a `--cmd` that plausibly name code it runs, so editing that script invalidates cached
/// verdicts even when it lives outside the repo or is ignored by git: the first word of each
/// command, a word right after an interpreter (`bash run.sh`, `python3 check.py`), or a word with
/// a script extension. Output files are never included: no word after a redirect operator, and
/// no argument of `tee`. Wrappers are looked through: the command after `env [VAR=val...]`,
/// `timeout <n>` or `nice [-n N]` counts as a first word, and the command string of
/// `sh -c` / `bash -c` is read the same way.
fn cmd_script_words(cmd: &str) -> Vec<String> {
    const INTERPRETERS: &[&str] = &[
        "sh",
        "bash",
        "zsh",
        "python",
        "python3",
        "node",
        "deno",
        "bun",
        "ruby",
        "pwsh",
        "powershell",
    ];
    const SCRIPT_EXTS: &[&str] = &[
        "sh", "bash", "py", "js", "mjs", "cjs", "ts", "rb", "ps1", "cmd", "bat",
    ];
    let is_op = |c: char| matches!(c, ';' | '&' | '|' | '(' | ')' | '<' | '>' | '`');
    let mut out = Vec::new();
    let mut at_cmd_start = true;
    let mut after_interpreter = false;
    let mut after_redirect = false;
    let mut in_tee = false;
    // Inside the options of a wrapper that runs the command after them.
    let mut wrapper: Option<&str> = None;
    // The next word is the value of a wrapper option (`env -u NAME`, `timeout -s KILL`).
    let mut option_value_next = false;
    // After `sh` / `bash` at the start of a command, before its first non-option word.
    let mut in_shell_options = false;
    // The next word is the command string of `sh -c`.
    let mut shell_command_next = false;
    for word in runner::split_simple_shell_tokens(cmd) {
        if std::mem::take(&mut shell_command_next) {
            out.extend(cmd_script_words(&word));
            at_cmd_start = false;
            after_interpreter = false;
            continue;
        }
        let mut rest = word.as_str();
        while !rest.is_empty() {
            let op_len: usize = rest
                .chars()
                .take_while(|c| is_op(*c))
                .map(char::len_utf8)
                .sum();
            if op_len > 0 {
                let op = &rest[..op_len];
                if op.contains(['<', '>']) {
                    after_redirect = true;
                } else {
                    at_cmd_start = true;
                    in_tee = false;
                    after_redirect = false;
                    wrapper = None;
                    option_value_next = false;
                    in_shell_options = false;
                }
                after_interpreter = false;
                rest = &rest[op_len..];
                continue;
            }
            let word_len = rest.find(is_op).unwrap_or(rest.len());
            let tok = &rest[..word_len];
            rest = &rest[word_len..];
            if std::mem::take(&mut after_redirect) || in_tee {
                at_cmd_start = false;
                continue;
            }
            if std::mem::take(&mut option_value_next) {
                continue;
            }
            if let Some(w) = wrapper {
                let is_option = tok.starts_with('-') && tok.len() > 1;
                match w {
                    "env" if is_option || tok.contains('=') => {
                        option_value_next = matches!(tok, "-u" | "--unset" | "-C" | "--chdir");
                        continue;
                    }
                    "timeout" if is_option => {
                        option_value_next =
                            matches!(tok, "-s" | "--signal" | "-k" | "--kill-after");
                        continue;
                    }
                    // The duration; the command comes next.
                    "timeout" => {
                        wrapper = None;
                        at_cmd_start = true;
                        continue;
                    }
                    "nice" if is_option => {
                        option_value_next = matches!(tok, "-n" | "--adjustment");
                        continue;
                    }
                    _ => {}
                }
                wrapper = None;
                at_cmd_start = true;
            }
            if in_shell_options {
                if tok.starts_with('-') && !tok.starts_with("--") {
                    shell_command_next = tok[1..].contains('c');
                    continue;
                }
                in_shell_options = false;
            }
            let base = Path::new(tok)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(tok);
            let base = base.strip_suffix(".exe").unwrap_or(base);
            let has_script_ext = Path::new(tok)
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| SCRIPT_EXTS.contains(&e.to_ascii_lowercase().as_str()));
            if (at_cmd_start || after_interpreter || has_script_ext) && !tok.starts_with('-') {
                out.push(tok.to_string());
            }
            after_interpreter = INTERPRETERS.contains(&base);
            if at_cmd_start && base == "tee" {
                in_tee = true;
            }
            if at_cmd_start {
                wrapper = ["env", "timeout", "nice"].into_iter().find(|w| *w == base);
                in_shell_options = matches!(base, "sh" | "bash");
            }
            at_cmd_start = false;
        }
    }
    out
}

/// Hash the first MiB of each regular file `cmd_script_words` finds. Reads are capped by bytes
/// read, not by reported size (procfs files report size 0).
fn hash_cmd_files(hasher: &mut Sha256, repo_dir: &Path, cmd: &str) {
    use std::io::Read;
    const MAX_SCRIPT_BYTES: u64 = 1024 * 1024;
    for tok in cmd_script_words(cmd) {
        let full = repo_dir.join(&tok);
        if !std::fs::metadata(&full).is_ok_and(|m| m.is_file()) {
            continue;
        }
        let Ok(file) = std::fs::File::open(&full) else {
            continue;
        };
        let mut bytes = Vec::new();
        if file.take(MAX_SCRIPT_BYTES).read_to_end(&mut bytes).is_err() {
            continue;
        }
        hasher.update(b"cmd-file:");
        hasher.update(tok.as_bytes());
        hasher.update(b"\0");
        hasher.update(&bytes);
        hasher.update(b"\0");
    }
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
    isolated: bool,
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
    // An isolated run leaves some mutants not run (under a linked folder, or in the wrong tree)
    // that an in-place run tests, so the two never share a result.
    hasher.update(if isolated {
        b"isolated" as &[u8]
    } else {
        b"in-place"
    });
    hasher.update(b"\0");
    for c in &opts.cmds {
        hasher.update(c.as_bytes());
        hasher.update(b"\0");
        hash_cmd_files(&mut hasher, repo_dir, c);
    }
    if let Some(py) = &opts.python {
        hasher.update(b"python:");
        hasher.update(py.as_bytes());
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

/// The files whose real path is outside the isolated copy at `shadow_root`: the copy links
/// dependency folders (`node_modules`, `.venv`, `venv`) and symlinks that point out of the repo
/// back to the real ones, so writing to such a path would change the user's own file.
///
/// A path that cannot be resolved counts as outside: its mutants are then not run, which is
/// safe, while guessing "inside" could instrument the user's real file.
fn files_outside_shadow<'a>(
    shadow_root: &Path,
    files: impl Iterator<Item = &'a str>,
) -> BTreeSet<String> {
    let real_root = std::fs::canonicalize(shadow_root).ok();
    files
        .filter(|rel| {
            let real = std::fs::canonicalize(shadow_root.join(rel)).ok();
            match (&real_root, real) {
                (Some(root), Some(real)) => !real.starts_with(root),
                _ => true,
            }
        })
        .map(String::from)
        .collect()
}

/// Build one plan per parallel worker, each on its own copy of the instrumented tree. A copy that
/// cannot be made is never used; the run continues with the workers it has and says so.
fn isolated_worker_plans(
    plan: &runner::ExecPlan,
    work_dir: &Path,
    needed_top_dirs: &BTreeSet<String>,
    worker_slots: usize,
    worker_tmps: &mut Vec<ShadowWorkspace>,
    warnings: &mut Vec<String>,
) -> Vec<runner::ExecPlan> {
    let mut plans = Vec::with_capacity(worker_slots);
    plans.push(plan.clone());
    for _ in 1..worker_slots {
        match prepare_isolated_copy(work_dir, needed_top_dirs) {
            Ok((wtmp, wdir, _)) => {
                plans.push(plan.rebased(work_dir, &wdir));
                worker_tmps.push(wtmp);
            }
            Err(err) => {
                let msg = format!(
                    "asked for {worker_slots} parallel workers but only {} are running: a worker's copy of the tree could not be made ({err:#})",
                    plans.len()
                );
                eprintln!("brakecheck: warning: {msg}");
                warnings.push(msg);
                break;
            }
        }
    }
    plans
}

/// One step of the search for mutants that break the build: compile `subset` in (switched off)
/// in the tree at `dir` and run the tests once. `true` when they pass. The tree is restored
/// before returning.
fn tests_pass_with_compiled_in(
    orig_repo_dir: &Path,
    dir: &Path,
    family: &str,
    proj_root: &Path,
    subset: &[Mutant],
    opts: &RunOptions,
) -> Result<bool> {
    let mut g = schemata::apply_in_place(dir, subset)?;
    let ok = match runner::prepare_plan_for_group(
        orig_repo_dir,
        dir,
        family,
        proj_root,
        subset,
        &opts.cmds,
        opts.all_tests,
        opts.python.as_deref(),
        false,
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
    test_runs: &mut usize,
) -> Result<()> {
    if mutants.is_empty() {
        return Ok(());
    }

    *test_runs += 1;
    if tests_pass_with_compiled_in(orig_repo_dir, work_dir, family, proj_root, mutants, opts)? {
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
        test_runs,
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
        test_runs,
    )?;
    Ok(())
}

/// After the search blamed every mutant of a group: do the tests still pass with none compiled
/// in? Only a clean run that started and failed counts, and it has to fail twice in a row (like
/// `suite_still_passes_clean`); then the whole run is a baseline failure. A run that does not
/// start (no plan, a build or spawn error) keeps v0.6.0's result. One failure followed by a pass
/// is a warning.
fn clean_suite_after_search(
    plan: Option<&runner::ExecPlan>,
    baseline_timeout_secs: u64,
) -> Result<Option<String>> {
    let Some(plan) = plan else {
        return Ok(None);
    };
    let timeout = Duration::from_secs(baseline_timeout_secs.max(5));
    let mut failed_once = false;
    for _ in 0..2 {
        let (st, _, out) = runner::execute_plan(plan, None, timeout);
        match st {
            MutantStatus::Survived => {
                return Ok(failed_once.then(|| {
                    "after every mutant was found to break the build or the suite, the tests failed once without any mutant and passed when run again: a test is flaky here, so treat this run's results with care.".to_string()
                }));
            }
            MutantStatus::CompileError => {
                return Ok(failed_once.then(|| {
                    "after every mutant was found to break the build or the suite, the tests failed once without any mutant and could not be run again: a test may be flaky here, so treat this run's results with care.".to_string()
                }));
            }
            _ if failed_once => {
                return Err(runner::baseline_failure(
                    plan,
                    st,
                    &out,
                    baseline_timeout_secs,
                    "They passed once without mutants earlier in this run and now fail twice in a row, so the failures in the search for mutants that break the build may not have been caused by the mutants: a test may be flaky or depend on what ran before it.",
                ));
            }
            _ => failed_once = true,
        }
    }
    Ok(None)
}

/// Drops repeats of the same warning, keeping the first of each in order. The clean checks before
/// rechecks can give the same "failed once without a mutant" line once per kill.
fn dedup_warnings(warnings: &mut Vec<String>) {
    let mut seen = BTreeSet::new();
    warnings.retain(|w| seen.insert(w.clone()));
}

/// Trees free for one step of the parallel search, each with its project root.
struct SearchTrees {
    free: std::sync::Mutex<Vec<(PathBuf, PathBuf)>>,
    returned: std::sync::Condvar,
}

impl SearchTrees {
    fn take(&self) -> (PathBuf, PathBuf) {
        let mut free = self.free.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(t) = free.pop() {
                return t;
            }
            free = self.returned.wait(free).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn give(&self, tree: (PathBuf, PathBuf)) {
        self.free
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(tree);
        self.returned.notify_one();
    }
}

struct ParallelSearch<'a> {
    orig_repo_dir: &'a Path,
    family: &'a str,
    opts: &'a RunOptions,
    trees: SearchTrees,
    viable: std::sync::Mutex<Vec<Mutant>>,
    /// Single mutants whose step failed; only a rerun alone decides.
    suspects: std::sync::Mutex<Vec<Mutant>>,
    runs: std::sync::atomic::AtomicUsize,
}

impl ParallelSearch<'_> {
    /// The same steps as `bisect_viable_mutants`, with the two halves of a failed step searched
    /// at once, each step in whichever tree is free.
    fn search(&self, subset: &[Mutant]) -> Result<()> {
        if subset.is_empty() {
            return Ok(());
        }
        let (dir, proj_root) = self.trees.take();
        let passed = tests_pass_with_compiled_in(
            self.orig_repo_dir,
            &dir,
            self.family,
            &proj_root,
            subset,
            self.opts,
        );
        self.trees.give((dir, proj_root));
        self.runs.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if passed? {
            self.viable
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend_from_slice(subset);
            return Ok(());
        }
        if subset.len() == 1 {
            self.suspects
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(subset[0].clone());
            return Ok(());
        }
        let (left, right) = subset.split_at(subset.len() / 2);
        let (l, r) = rayon::join(|| self.search(left), || self.search(right));
        l.and(r)
    }
}

/// `bisect_viable_mutants` run in several trees at once: `work_dir` and the worker `copies`
/// made from it. A step that fails while other steps run can be a collision rather than a
/// broken build, so each mutant this search would mark unviable is run once more alone in
/// `work_dir`, with nothing else running, and stays in the run unless that fails too. Given
/// the same tests this marks the same mutants as the serial search.
#[allow(clippy::too_many_arguments)]
fn bisect_viable_mutants_parallel(
    orig_repo_dir: &Path,
    work_dir: &Path,
    copies: &[PathBuf],
    family: &str,
    proj_root: &Path,
    mutants: &[Mutant],
    opts: &RunOptions,
    unviable: &mut Vec<Mutant>,
    viable: &mut Vec<Mutant>,
    test_runs: &mut usize,
) -> Result<()> {
    let rel_root = proj_root.strip_prefix(work_dir).unwrap_or(Path::new(""));
    let trees: Vec<(PathBuf, PathBuf)> = std::iter::once(work_dir)
        .chain(copies.iter().map(PathBuf::as_path))
        .map(|d| (d.to_path_buf(), d.join(rel_root)))
        .collect();
    let threads = trees.len();
    let search = ParallelSearch {
        orig_repo_dir,
        family,
        opts,
        trees: SearchTrees {
            free: std::sync::Mutex::new(trees),
            returned: std::sync::Condvar::new(),
        },
        viable: std::sync::Mutex::new(Vec::new()),
        suspects: std::sync::Mutex::new(Vec::new()),
        runs: std::sync::atomic::AtomicUsize::new(0),
    };
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()
        .context("build the search's thread pool")?;
    pool.install(|| search.search(mutants))?;
    *test_runs += search.runs.into_inner();
    let mut found_viable = search
        .viable
        .into_inner()
        .unwrap_or_else(|e| e.into_inner());
    for m in search
        .suspects
        .into_inner()
        .unwrap_or_else(|e| e.into_inner())
    {
        *test_runs += 1;
        if tests_pass_with_compiled_in(
            orig_repo_dir,
            work_dir,
            family,
            proj_root,
            std::slice::from_ref(&m),
            opts,
        )? {
            found_viable.push(m);
        } else {
            unviable.push(m);
        }
    }
    // The serial search's order: the order of `mutants`.
    let order: HashMap<usize, usize> = mutants.iter().enumerate().map(|(i, m)| (m.id, i)).collect();
    let rank = |m: &Mutant| order.get(&m.id).copied().unwrap_or(usize::MAX);
    found_viable.sort_by_key(rank);
    unviable.sort_by_key(rank);
    viable.extend(found_viable);
    Ok(())
}

/// Worker plans on copies made before the search: each copy gets the instrumented content of
/// the files `plan` was built with from `work_dir`, as a copy made now would have it.
fn worker_plans_on_copies(
    plan: &runner::ExecPlan,
    work_dir: &Path,
    copies: &[PathBuf],
    mutated: &[Mutant],
) -> Result<Vec<runner::ExecPlan>> {
    let files: BTreeSet<&str> = mutated.iter().map(|m| m.file.as_str()).collect();
    let mut plans = Vec::with_capacity(copies.len() + 1);
    plans.push(plan.clone());
    for copy in copies {
        for f in &files {
            std::fs::copy(work_dir.join(f), copy.join(f))
                .with_context(|| format!("copy {f} into a worker copy"))?;
        }
        plans.push(plan.rebased(work_dir, copy));
    }
    Ok(plans)
}

static TESTS_STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether `run_pipeline` got as far as running tests in this process. When it then returns an
/// error, the run itself failed (a failing baseline, a suite that broke itself); an error before
/// that is a bad range, a bad `--only` key, a held lock or the like.
pub fn tests_were_started() -> bool {
    TESTS_STARTED.load(std::sync::atomic::Ordering::SeqCst)
}

pub fn run_pipeline(opts: &RunOptions) -> Result<RunReport> {
    let t0 = Instant::now();
    schemata::recover_before_run(&opts.repo_dir)?;
    let explicit_files_mode = !opts.files.is_empty();

    let scope = if explicit_files_mode {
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
    let mut benchmark_files_skipped = 0usize;
    let mut tests_audited = 0usize;
    let mut candidates = Vec::new();
    let mut hollow_findings = if opts.no_hollow {
        Vec::new()
    } else {
        scope.tampering_findings.clone()
    };

    let mut path_filtered = 0usize;
    let mut path_kept_sources = 0usize;
    let audit_ctx = lang::AuditContext::for_diff(&opts.repo_dir, &scope.snapshot);
    let baseline = scope
        .baseline
        .as_ref()
        .map(|s| lang::AuditContext::for_diff(&opts.repo_dir, s));
    let snapshot_config: Option<FileConfig> =
        if opts.no_hollow || matches!(scope.snapshot, git::DiffSnapshot::Worktree) {
            None
        } else {
            Some(
                scope
                    .snapshot
                    .read_toml(&opts.repo_dir, ".brakecheck.toml")?,
            )
        };
    let audit_ignore = snapshot_config
        .as_ref()
        .map_or(opts.ignore_globs.as_slice(), |c| c.ignore.as_slice());
    let audit_no_default_ignore = snapshot_config
        .as_ref()
        .map_or(opts.no_default_ignore, |c| {
            opts.no_default_ignore_cli || c.no_default_ignore.unwrap_or(false)
        });
    for (rel_path, lines) in &scope.changed_lines {
        let deletion_baseline = baseline
            .as_ref()
            .zip(scope.deletion_paths.get(rel_path).map(String::as_str));
        let audit_path = !opts.no_hollow && !is_ignored(rel_path, audit_ignore);
        let ignored_for_mutation = is_ignored(rel_path, &opts.ignore_globs);
        if (lines.is_empty() && (!audit_path || deletion_baseline.is_none()))
            || (ignored_for_mutation && !audit_path)
        {
            continue;
        }
        // The filters decide what is mutated. Changed tests are audited wherever they are:
        // scoping a run to `src/` must not switch off the hollow-test check for `tests/`.
        let in_scope = !ignored_for_mutation
            && passes_path_filter(rel_path, &opts.include_paths, &opts.exclude_paths);
        let is_test = is_test_file(rel_path);
        if !in_scope && !is_test && !ignored_for_mutation {
            path_filtered += 1;
        }
        let Some(lang_id) = LanguageId::from_path(rel_path) else {
            continue;
        };
        // An out-of-scope Rust source is still read, for the tests written inside it.
        if !in_scope && !is_test && lang_id != LanguageId::Rust {
            continue;
        }
        if in_scope {
            path_kept_sources += 1;
        }
        if is_test {
            let Some(src) = scope.snapshot.read(&opts.repo_dir, rel_path) else {
                continue;
            };
            test_files += 1;
            if audit_path
                && let Ok(mut audit_res) = audit_changed_file(
                    rel_path,
                    lang_id,
                    &src,
                    lines,
                    &audit_ctx,
                    deletion_baseline,
                )
            {
                tests_audited += audit_res.tests_scanned;
                hollow_findings.append(&mut audit_res.findings);
            }
        } else {
            if lang_id == LanguageId::Rust
                && audit_path
                && (explicit_files_mode
                    || audit_no_default_ignore
                    || !is_on_default_ignore_list(rel_path))
                && let Some(src) = scope.snapshot.read(&opts.repo_dir, rel_path)
                && let Ok(mut inline_res) = audit_changed_file(
                    rel_path,
                    lang_id,
                    &src,
                    lines,
                    &audit_ctx,
                    deletion_baseline,
                )
            {
                tests_audited += inline_res.tests_scanned;
                hollow_findings.append(&mut inline_res.findings);
            }
            // Default exclusions select mutations. Benchmark locations may still contain
            // inline Rust tests, which the audit above checks separately.
            if !explicit_files_mode && !opts.no_default_ignore && is_default_ignored(rel_path) {
                if is_benchmark_file(rel_path) && in_scope {
                    benchmark_files_skipped += 1;
                }
                continue;
            }
            if !in_scope || lines.is_empty() {
                continue;
            }
            // Mutation execution still runs against the working tree. Audit findings and their
            // accepts above use the selected snapshot, including for Rust inline tests.
            let Ok(src) = std::fs::read_to_string(opts.repo_dir.join(rel_path)) else {
                continue;
            };
            source_files += 1;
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
    let mut scope_warnings = Vec::new();
    if path_filtered > 0 && path_kept_sources == 0 {
        // Not an error: a job scoped to part of the repo must still pass on a change elsewhere.
        let mut patterns = Vec::new();
        for p in &opts.include_paths {
            patterns.push(format!("--include {p}"));
        }
        for p in &opts.exclude_paths {
            patterns.push(format!("--exclude {p}"));
        }
        let w = format!(
            "{} left no changed source files to check: they removed {path_filtered} of {} changed file(s)",
            patterns.join(" "),
            scope.changed_lines.len()
        );
        eprintln!("brakecheck: warning: {w}");
        scope_warnings.push(w);
    } else if path_filtered > 0 {
        eprintln!(
            "brakecheck: note: --include/--exclude skipped {path_filtered} of {} changed {}",
            scope.changed_lines.len(),
            if scope.changed_lines.len() == 1 {
                "file"
            } else {
                "files"
            }
        );
    }

    hollow_findings.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then(a.file.cmp(&b.file))
            .then(a.line.cmp(&b.line))
    });
    assign_diff_finding_keys(&mut hollow_findings, &audit_ctx);

    let accepted_file: AcceptedSurvivorsFile =
        if matches!(scope.snapshot, git::DiffSnapshot::Worktree) {
            AcceptedSurvivorsFile::load(&opts.repo_dir)?
        } else {
            scope
                .snapshot
                .read_toml(&opts.repo_dir, AcceptedSurvivorsFile::FILENAME)?
        };
    let split = apply_finding_accepts(hollow_findings, &accepted_file.accept_finding);
    let hollow_findings = split.kept;
    let accepted_findings = split.accepted;

    // Assign stable keys before filtering `.brakecheck-accept.toml` so occurrence indices stay invariant.
    mutant::assign_stable_keys(&mut candidates);

    // Filter out explicitly accepted equivalent/intentional survivors from `.brakecheck-accept.toml`
    // unless the user specifically targeted them with `--only`.
    let mut accepted_count = 0usize;
    if opts.only.is_empty() && !accepted_file.accept.is_empty() {
        let before = candidates.len();
        candidates.retain(|m| !accepted_file.is_accepted(&m.key, &m.file));
        accepted_count = before.saturating_sub(candidates.len());
    }

    let (selected, total_candidates, selection) =
        select_mutants_with_summary(candidates, opts.max_mutants, &opts.only);

    // Dry-run mode: touch ZERO files and execute ZERO tests!
    if opts.dry_run {
        let nearest = NearestTests::new(&opts.repo_dir);
        let preview_outcomes: Vec<MutantOutcome> = selected
            .into_iter()
            .map(|m| {
                let mut o = MutantOutcome::new(&m, MutantStatus::Survived, 0);
                o.nearest_test = nearest.find(&m.file);
                o
            })
            .collect();
        return Ok(RunReport::build(ReportInput {
            repo: repo_name,
            diff_range: scope.label,
            runner: "dry-run".to_string(),
            source_files,
            test_files,
            benchmark_files_skipped,
            tests_audited,
            total_candidates,
            accepted_count,
            selection,
            outcomes: preview_outcomes,
            hollow_findings,
            accepted_findings,
            warnings: scope_warnings,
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
            benchmark_files_skipped,
            tests_audited,
            total_candidates,
            accepted_count,
            selection,
            outcomes: Vec::new(),
            hollow_findings,
            accepted_findings,
            warnings: scope_warnings,
            baseline_ms: 0,
            total_ms: t0.elapsed().as_millis() as u64,
            workers: opts.workers,
            fail_under: opts.fail_under,
            fail_on_hollow: opts.fail_on_hollow,
            dry_run: false,
            cache_hit: false,
        }));
    }

    // Decide whether to use isolated shadow workspaces (default) or atomic in-place mode.
    // JS workspace monorepos use pnpm/npm workspace symlinks inside `node_modules` that point
    // back to the original repo, so automatically use atomic in-place mode for those.
    let js_monorepo_in_place = js_monorepo_runs_in_place(opts.isolated, &selected, &opts.repo_dir);
    let use_isolated = opts.isolated && !js_monorepo_in_place;
    // Set when the isolated copy could not be made and the run fell back to in place: its
    // result then does not belong under the isolated cache key computed below.
    let mut fell_back_to_in_place = false;

    // Sound fingerprint cache lookup (invalidated whenever any source or test file changes!)
    let fingerprint = if !opts.no_cache {
        compute_run_fingerprint(&opts.repo_dir, &selected, opts, use_isolated)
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
            benchmark_files_skipped,
            tests_audited,
            total_candidates,
            accepted_count,
            selection,
            outcomes: cached.outcomes,
            hollow_findings,
            accepted_findings,
            warnings: cached.warnings,
            baseline_ms: cached.baseline_ms,
            total_ms: t0.elapsed().as_millis() as u64,
            workers: cached.workers.unwrap_or(opts.workers),
            fail_under: opts.fail_under,
            fail_on_hollow: opts.fail_on_hollow,
            dry_run: false,
            cache_hit: true,
        }));
    }

    if js_monorepo_in_place {
        eprintln!(
            "brakecheck: note: detected JS workspace monorepo; using atomic in-place instrumentation so workspace package symlinks resolve cleanly"
        );
    }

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
                fell_back_to_in_place = true;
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

    if opts.baseline_timeout_secs < 5 {
        eprintln!(
            "brakecheck: note: baseline timeout {}s raised to the 5s minimum",
            opts.baseline_timeout_secs
        );
    }

    let mut all_warnings = scope_warnings;
    let mut selected = selected;
    // Mutants that are never instrumented or run. Like the ones the wrong-tree check rules out,
    // they stay in the report as survivors marked not run, so they count under `tested` and a
    // run whose every mutant is here cannot pass its gate with nothing tested.
    let mut not_run_outcomes = Vec::new();
    if use_isolated {
        let outside = files_outside_shadow(&work_dir, selected.iter().map(|m| m.file.as_str()));
        if !outside.is_empty() {
            let (skipped, kept): (Vec<Mutant>, Vec<Mutant>) = selected
                .into_iter()
                .partition(|m| outside.contains(&m.file));
            selected = kept;
            for m in &skipped {
                let mut o = MutantOutcome::new(m, MutantStatus::Survived, 0);
                o.covered = Some(false);
                o.ran = Some(false);
                not_run_outcomes.push(o);
            }
            let names: Vec<&str> = outside.iter().map(String::as_str).collect();
            let msg = format!(
                "{} mutant(s) in {} were not run: in the isolated copy these files are reached through a linked folder (node_modules, .venv or venv) or a symlink, so instrumenting them would write into the real files. Run with --in-place to test them.",
                skipped.len(),
                names.join(", ")
            );
            eprintln!("brakecheck: warning: {msg}");
            all_warnings.push(msg);
        }
    }

    // From here on tests run. An error before this point is about the options or the repo.
    TESTS_STARTED.store(true, std::sync::atomic::Ordering::SeqCst);
    let groups = runner::partition_mutant_groups(&work_dir, &selected, &opts.cmds);
    let mut all_outcomes = not_run_outcomes;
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
        let attempt = |vite_fs_allow: bool| {
            runner::prepare_plan_for_group(
                &opts.repo_dir,
                &work_dir,
                &family,
                &proj_root,
                &group_mutants,
                &opts.cmds,
                opts.all_tests,
                opts.python.as_deref(),
                vite_fs_allow,
            )
            .and_then(|plan| {
                // A retry that would run the very same command again proves nothing.
                if vite_fs_allow && !plan.uses_vitest_shadow_config() {
                    anyhow::bail!("this test command takes no vitest wrapper config");
                }
                let label = plan.label().to_string();
                let worker_slots = effective_workers.min(group_mutants.len()).max(1);
                let mut _worker_tmps: Vec<ShadowWorkspace> = Vec::new();
                let mut copy_warnings = Vec::new();
                let worker_plans =
                    if can_per_worker_isolate && worker_slots > 1 && !plan.has_browser_e2e() {
                        Some(isolated_worker_plans(
                            &plan,
                            &work_dir,
                            &needed_top_dirs,
                            worker_slots,
                            &mut _worker_tmps,
                            &mut copy_warnings,
                        ))
                    } else {
                        None
                    };
                let (base_ms, outcomes, mut warnings) = runner::run_mutants(
                    &plan,
                    worker_plans,
                    &group_mutants,
                    effective_workers,
                    opts.timeout_factor,
                    opts.min_timeout_ms,
                    opts.baseline_timeout_secs,
                    use_isolated.then_some(work_dir.as_path()),
                )?;
                copy_warnings.append(&mut warnings);
                Ok((label, (base_ms, outcomes, copy_warnings)))
            })
        };
        let mut fast_attempt = attempt(false);
        // Only when Vite refused a path under the linked node_modules: retry once with a wrapper
        // config that allows those paths. If that fails too, the first failure is what counts.
        if use_isolated
            && family == "js"
            && fast_attempt
                .as_ref()
                .is_err_and(runner::baseline_hit_vite_denied_id)
            && let Ok((label, (base_ms, outcomes, mut warnings))) = attempt(true)
        {
            warnings.push(format!(
                "{label}: Vite denied files under the linked node_modules in the isolated copy, so brakecheck ran it with a temporary wrapper config ({}) that adds them to server.fs.allow",
                runner::VITEST_SHADOW_CONFIG
            ));
            fast_attempt = Ok((label, (base_ms, outcomes, warnings)));
        }
        guard.restore_now()?;

        match fast_attempt {
            Ok((label, (base_ms, mut outcomes, mut warnings))) => {
                runner_labels.push(label);
                total_baseline_ms += base_ms;
                all_outcomes.append(&mut outcomes);
                all_warnings.append(&mut warnings);
            }
            // Not a failing baseline: the suite broke during the run. Nothing below applies.
            Err(broken) if broken.is::<runner::SuiteBrokenError>() => return Err(broken),
            Err(first_err) if first_err.is::<runner::CanaryRestoreError>() => {
                return Err(first_err);
            }
            Err(mut first_err) => {
                // Check if the UNINSTRUMENTED baseline actually passes.
                let mut clean_timed_out = false;
                let clean_plan = runner::prepare_plan_for_group(
                    &opts.repo_dir,
                    &work_dir,
                    &family,
                    &proj_root,
                    &group_mutants,
                    &opts.cmds,
                    opts.all_tests,
                    opts.python.as_deref(),
                    false,
                );
                let (uninstrumented_ok, clean_label) = match clean_plan {
                    Ok(ref p) => {
                        let (st, _, _) = runner::execute_plan(
                            p,
                            None,
                            Duration::from_secs(opts.baseline_timeout_secs.max(5)),
                        );
                        clean_timed_out = st == MutantStatus::Timeout;
                        (st == MutantStatus::Survived, Some(p.label().to_string()))
                    }
                    Err(_) => (false, None),
                };
                // Too slow even without mutants: rerunning it in the real repo would only wait out
                // the same limit again (and could suggest --in-place for no reason).
                if !uninstrumented_ok
                    && clean_timed_out
                    && first_err
                        .downcast_ref::<runner::BaselineTimeout>()
                        .is_some()
                {
                    return Err(first_err);
                }
                if !uninstrumented_ok {
                    if family == "python"
                        && opts.python.is_none()
                        && let Some(failed) = first_err.downcast_mut::<runner::BaselineFailed>()
                    {
                        failed.point_to_python_setting();
                    }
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
                            opts.python.as_deref(),
                            false,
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
                // Each step of the search is one full run of the test command. For Go in an
                // isolated copy the steps run in the worker copies at once; Rust copies share
                // the real `target/`, and in place there are no copies, so those stay serial.
                // On a slow suite the search is most of the wall time, so say so.
                let search_slots = if family == "go" && can_per_worker_isolate {
                    effective_workers.min(group_mutants.len())
                } else {
                    1
                };
                let mut search_copies: Vec<ShadowWorkspace> = Vec::new();
                let mut search_copy_dirs: Vec<PathBuf> = Vec::new();
                for _ in 1..search_slots {
                    match prepare_isolated_copy(&work_dir, &needed_top_dirs) {
                        Ok((ws, dir, _)) => {
                            search_copies.push(ws);
                            search_copy_dirs.push(dir);
                        }
                        Err(err) => {
                            let msg = format!(
                                "asked for {search_slots} parallel workers but only {} are running: a worker's copy of the tree could not be made ({err:#})",
                                search_copy_dirs.len() + 1
                            );
                            eprintln!("brakecheck: warning: {msg}");
                            all_warnings.push(msg);
                            break;
                        }
                    }
                }
                let search_at_once = search_copy_dirs.len() + 1;
                if search_at_once > 1 {
                    eprintln!(
                        "brakecheck: note: the tests fail with all {} mutants compiled in and pass without them; searching for the mutants that break the build or the suite, {search_at_once} test runs at a time",
                        group_mutants.len()
                    );
                } else {
                    eprintln!(
                        "brakecheck: note: the tests fail with all {} mutants compiled in and pass without them; searching for the mutants that break the build or the suite, one test run at a time",
                        group_mutants.len()
                    );
                }
                let search_started = Instant::now();
                let mut search_runs = 0usize;
                let mut unviable = Vec::new();
                let mut viable = Vec::new();
                if search_at_once > 1 {
                    bisect_viable_mutants_parallel(
                        &opts.repo_dir,
                        &work_dir,
                        &search_copy_dirs,
                        &family,
                        &proj_root,
                        &group_mutants,
                        opts,
                        &mut unviable,
                        &mut viable,
                        &mut search_runs,
                    )?;
                } else {
                    bisect_viable_mutants(
                        &opts.repo_dir,
                        &work_dir,
                        &family,
                        &proj_root,
                        &group_mutants,
                        opts,
                        &mut unviable,
                        &mut viable,
                        &mut search_runs,
                    )?;
                }
                // Every mutant was blamed. That is only true if the tests still pass with none
                // compiled in: a suite that passed the clean run above by luck (a flaky or
                // stateful baseline) fails every step of the search whatever the mutants are.
                // The search rebuilt or removed what `clean_plan` runs (Go's compiled test
                // binary, Rust's test binaries in `target/`), so build the plan again on the
                // restored tree.
                if viable.is_empty() {
                    let fresh = runner::prepare_plan_for_group(
                        &opts.repo_dir,
                        &work_dir,
                        &family,
                        &proj_root,
                        &group_mutants,
                        &opts.cmds,
                        opts.all_tests,
                        opts.python.as_deref(),
                        false,
                    );
                    let checked =
                        clean_suite_after_search(fresh.ok().as_ref(), opts.baseline_timeout_secs);
                    // Go's plan compiled its test binary under the state folder; the restores
                    // that normally remove it, and the folder once it is idle, are over. With
                    // `--in-place` that folder is in the user's repo.
                    let state_dir = work_dir.join(".brakecheck");
                    let _ = std::fs::remove_dir_all(state_dir.join("go-bins"));
                    schemata::cleanup_state_dir_if_idle(&state_dir);
                    all_warnings.extend(checked?);
                }
                all_warnings.push(if unviable.is_empty() {
                    format!(
                        "the tests failed once with all {} mutants compiled in and switched off, then passed when run again: the suite is flaky here, so treat this run's kills with care.",
                        group_mutants.len()
                    )
                } else if search_at_once > 1 {
                    format!(
                        "{} of {} mutant(s) break the build or the suite even while switched off; finding them took {search_runs} runs of the test command, up to {search_at_once} at a time ({:.0}s), before any mutant ran.",
                        unviable.len(),
                        group_mutants.len(),
                        search_started.elapsed().as_secs_f64()
                    )
                } else {
                    format!(
                        "{} of {} mutant(s) break the build or the suite even while switched off; finding them took {search_runs} serial runs of the test command ({:.0}s) before any mutant ran in parallel.",
                        unviable.len(),
                        group_mutants.len(),
                        search_started.elapsed().as_secs_f64()
                    )
                });

                for bad in unviable {
                    all_outcomes.push(MutantOutcome::new(&bad, MutantStatus::CompileError, 0));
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
                        opts.python.as_deref(),
                        false,
                    )?;
                    runner_labels.push(plan2.label().to_string());
                    let worker_slots = effective_workers.min(viable.len()).max(1);
                    let mut _worker_tmps: Vec<ShadowWorkspace> = Vec::new();
                    let worker_plans = if !search_copy_dirs.is_empty() && worker_slots > 1 {
                        // The search's copies are the worker copies.
                        let n = (worker_slots - 1).min(search_copy_dirs.len());
                        Some(worker_plans_on_copies(
                            &plan2,
                            &work_dir,
                            &search_copy_dirs[..n],
                            &viable,
                        )?)
                    } else if can_per_worker_isolate && worker_slots > 1 && !plan2.has_browser_e2e()
                    {
                        Some(isolated_worker_plans(
                            &plan2,
                            &work_dir,
                            &needed_top_dirs,
                            worker_slots,
                            &mut _worker_tmps,
                            &mut all_warnings,
                        ))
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
                        use_isolated.then_some(work_dir.as_path()),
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
    let nearest = NearestTests::new(&opts.repo_dir);
    for o in &mut all_outcomes {
        if o.status == MutantStatus::Survived && o.nearest_test.is_none() {
            o.nearest_test = nearest.find(&o.file);
        }
    }

    all_outcomes.sort_by_key(|o| (o.impact, o.id));
    dedup_warnings(&mut all_warnings);
    let runner_label = join_runner_labels(&runner_labels);

    let has_unviable = all_outcomes
        .iter()
        .any(|o| o.status == MutantStatus::CompileError);
    if let Some(ref fp) = fingerprint
        && !has_unviable
        && !fell_back_to_in_place
        && !all_outcomes.is_empty()
    {
        save_cached_run(
            fp,
            &CachedRun {
                runner: runner_label.clone(),
                baseline_ms: total_baseline_ms,
                outcomes: all_outcomes.clone(),
                warnings: all_warnings.clone(),
                workers: Some(effective_workers),
            },
        );
    }

    Ok(RunReport::build(ReportInput {
        repo: repo_name,
        diff_range: scope.label,
        runner: runner_label,
        source_files,
        test_files,
        benchmark_files_skipped,
        tests_audited,
        total_candidates,
        accepted_count,
        selection,
        outcomes: all_outcomes,
        hollow_findings,
        accepted_findings,
        warnings: all_warnings,
        baseline_ms: total_baseline_ms,
        total_ms: t0.elapsed().as_millis() as u64,
        workers: effective_workers,
        fail_under: opts.fail_under,
        fail_on_hollow: opts.fail_on_hollow,
        dry_run: false,
        cache_hit: false,
    }))
}

/// The runner labels of a run's groups, each named once: groups that ran the same command
/// (common with `--in-place`) used to repeat it (`vitest related (1 file) + vitest related (1 file)`).
fn join_runner_labels(labels: &[String]) -> String {
    let mut unique: Vec<&str> = Vec::new();
    for l in labels {
        if !unique.contains(&l.as_str()) {
            unique.push(l);
        }
    }
    if unique.is_empty() {
        "none".to_string()
    } else {
        unique.join(" + ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The repo root comes from git, which prints forward slashes on Windows. The junction to
    /// `node_modules` must work from such a path, with spaces and characters cmd treats as
    /// syntax, and so must the junction a worker's copy makes from the first copy. Files reached
    /// through it are never instrumented, and removing a copy leaves the real files alone.
    #[cfg(windows)]
    #[test]
    fn junctions_link_dependency_folders_from_forward_slash_paths() {
        let tmp = tempfile::tempdir().unwrap();
        for name in ["plain", "with space", "a&b (x) %PATH% ^c"] {
            let repo = tmp.path().join(name).join("repo");
            std::fs::create_dir_all(repo.join("node_modules/pkg")).unwrap();
            std::fs::write(repo.join("node_modules/pkg/index.js"), "real\n").unwrap();
            std::fs::write(repo.join("app.js"), "app\n").unwrap();
            let repo_fwd = PathBuf::from(repo.to_string_lossy().replace('\\', "/"));
            assert!(repo_fwd.to_string_lossy().contains('/'), "{repo_fwd:?}");

            let shadow = tmp.path().join(name).join("shadow");
            std::fs::create_dir_all(&shadow).unwrap();
            link_shared_dep_dir(&repo_fwd.join("node_modules"), &shadow.join("node_modules"))
                .unwrap();
            assert!(junction::exists(shadow.join("node_modules")).unwrap());
            assert_eq!(
                std::fs::read_to_string(shadow.join("node_modules/pkg/index.js")).unwrap(),
                "real\n"
            );

            // A worker's copy, made from the first copy, links the same real folder.
            let worker = tmp.path().join(name).join("worker");
            let mut count = 0;
            copy_dir_safe(
                &shadow,
                &shadow,
                &worker,
                true,
                &BTreeSet::new(),
                &mut count,
            )
            .unwrap();
            assert!(junction::exists(worker.join("node_modules")).unwrap());
            assert_eq!(
                std::fs::read_to_string(worker.join("node_modules/pkg/index.js")).unwrap(),
                "real\n"
            );

            std::fs::copy(repo.join("app.js"), shadow.join("app.js")).unwrap();
            let outside =
                files_outside_shadow(&shadow, ["node_modules/pkg/index.js", "app.js"].into_iter());
            assert_eq!(
                outside.into_iter().collect::<Vec<_>>(),
                ["node_modules/pkg/index.js"]
            );

            std::fs::remove_dir_all(&worker).unwrap();
            std::fs::remove_dir_all(&shadow).unwrap();
            assert_eq!(
                std::fs::read_to_string(repo.join("node_modules/pkg/index.js")).unwrap(),
                "real\n"
            );
        }
    }

    /// A cache entry written by 0.7.1 (same format) gives the 0.8.0 report shape: its not-run
    /// row moves to `not_run` and leaves the counts.
    #[test]
    fn a_cache_entry_from_0_7_1_gives_the_new_report_shape() {
        let raw = r##"{"runner":"sh check.sh","baseline_ms":12,"warnings":["1 mutant(s) in venv/pkg/calc.py were not run"],"workers":1,"outcomes":[
            {"id":1,"key":"aaaa0001","file":"app.py","line":2,"column":5,"kind":"guard-delete","impact":"critical","original":"if x < 0: return 0","replacement":"# guard deleted","hint":"Add a test.","status":"killed","duration_ms":3,"covered":true,"nearest_test":null},
            {"id":2,"key":"aaaa0002","file":"venv/pkg/calc.py","line":2,"column":5,"kind":"guard-delete","impact":"critical","original":"if x < 0: return 0","replacement":"# guard deleted","hint":"Add a test.","status":"survived","duration_ms":0,"covered":false,"nearest_test":null,"ran":false}
        ]}"##;
        let entry: CachedRun = serde_json::from_str(raw).unwrap();
        let report = RunReport::build(ReportInput {
            repo: "demo".into(),
            diff_range: "main...HEAD".into(),
            runner: entry.runner,
            source_files: 2,
            test_files: 0,
            benchmark_files_skipped: 0,
            tests_audited: 0,
            total_candidates: 2,
            accepted_count: 0,
            selection: None,
            outcomes: entry.outcomes,
            hollow_findings: Vec::new(),
            accepted_findings: Vec::new(),
            warnings: entry.warnings,
            baseline_ms: entry.baseline_ms,
            total_ms: 0,
            workers: entry.workers.unwrap_or(1),
            fail_under: None,
            fail_on_hollow: false,
            dry_run: false,
            cache_hit: true,
        });
        let v = serde_json::to_value(&report).unwrap();
        assert_eq!(
            (v["tested"].as_u64(), v["killed"].as_u64()),
            (Some(1), Some(1))
        );
        assert_eq!(v["score_pct"].as_f64(), Some(100.0), "{v}");
        assert_eq!(v["survivors"], serde_json::json!([]), "{v}");
        assert_eq!(v["not_run_count"], 1, "{v}");
        assert_eq!(v["not_run"][0]["key"], "aaaa0002", "{v}");
        assert_eq!(v["not_run"][0]["status"], "not_run", "{v}");
    }

    #[test]
    fn a_runner_label_shared_by_several_groups_is_named_once() {
        let labels = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(join_runner_labels(&[]), "none");
        assert_eq!(
            join_runner_labels(&labels(&[
                "vitest related (1 file)",
                "vitest related (1 file)"
            ])),
            "vitest related (1 file)"
        );
        assert_eq!(
            join_runner_labels(&labels(&["go test", "cargo test", "go test"])),
            "go test + cargo test"
        );
    }

    #[test]
    fn benchmark_files_are_default_ignored_at_any_depth() {
        for bench in [
            "src/index.bench.ts",
            "index.bench.tsx",
            "lib/a.bench.js",
            "a.bench.jsx",
            "pkg/x/y.bench.mjs",
            "bench_parse.py",
            "pkg/bench_parse.py",
            "parse_bench.py",
            "pkg/sub/parse_bench.py",
            "benches/speed.rs",
            "crates/core/benches/speed.rs",
            "crates/core/benches/inner/speed.rs",
        ] {
            assert!(is_benchmark_file(bench), "{bench}");
            assert!(is_default_ignored(bench), "{bench}");
        }
        for source in [
            "src/bench.ts",
            "src/benchmark.ts",
            "src/index.ts",
            "src/a.bench.cjs.map",
            "bench.py",
            "benchmark_utils.py",
            "pkg/workbench_ui.py",
            "src/benches.rs",
            "crates/core/src/bench.rs",
            // Below the top level a `benches` folder is only Cargo's when it holds Rust.
            "src/benches/seating.ts",
            "app/benches/park.py",
            "internal/benches/load.go",
        ] {
            assert!(!is_benchmark_file(source), "{source}");
            assert!(!is_default_ignored(source), "{source}");
        }
        // `--files <dir>`: a named benchmark folder is taken at the user's word, anything else
        // keeps skipping benchmark files inside it.
        assert!(super::is_benchmark_dir("crates/core/benches"));
        assert!(super::is_benchmark_dir("crates/core/benches/inner"));
        assert!(!super::is_benchmark_dir("crates/core/src"));
        assert!(!super::is_default_ignored_in_dir(
            "crates/core/benches/speed.rs",
            true
        ));
        assert!(super::is_default_ignored_in_dir(
            "crates/core/benches/speed.rs",
            false
        ));
        // The older default ignores still apply inside a named benchmark folder.
        assert!(super::is_default_ignored_in_dir("benches/speed.rs", true));
    }

    #[test]
    fn cmd_script_words_keep_code_and_skip_output_files() {
        let w = |c: &str| cmd_script_words(c);
        assert_eq!(w("./run.sh"), ["./run.sh"]);
        assert_eq!(w("bash ci/test -x"), ["bash", "ci/test"]);
        assert_eq!(w("/usr/bin/python3 check"), ["/usr/bin/python3", "check"]);
        assert_eq!(w("make test ARGS=lib/x.py"), ["make", "ARGS=lib/x.py"]);
        assert_eq!(
            w("cd sub && node t.mjs > out.js 2>&1"),
            ["cd", "node", "t.mjs"]
        );
        assert_eq!(w("python3 check.py >log.py"), ["python3", "check.py"]);
        assert_eq!(w("sh run.sh | tee -a out.sh x.py"), ["sh", "run.sh", "tee"]);
        assert_eq!(w("pytest --junitxml out.xml tests"), ["pytest"]);
        assert_eq!(w("go test ./... ; ./post.bat"), ["go", "./post.bat"]);
    }

    #[test]
    fn cmd_script_words_look_through_wrappers() {
        let w = |c: &str| cmd_script_words(c);
        assert_eq!(w("env FOO=1 ./run"), ["env", "./run"]);
        assert_eq!(w("env -u HOME A=1 B=2 ci/test x"), ["env", "ci/test"]);
        assert_eq!(w("timeout 60 ./run"), ["timeout", "./run"]);
        assert_eq!(w("timeout -s KILL -k 5 60s ./run"), ["timeout", "./run"]);
        assert_eq!(w("nice ./run"), ["nice", "./run"]);
        assert_eq!(w("nice -n 10 ./run"), ["nice", "./run"]);
        assert_eq!(w("bash -c \"./run --fast\""), ["bash", "./run"]);
        assert_eq!(w("sh -ec 'cd sub && ./run'"), ["sh", "cd", "./run"]);
        assert_eq!(
            w("env A=1 timeout 60 nice -n 5 bash -c ./run"),
            ["env", "timeout", "nice", "bash", "./run"]
        );
        // Still only the command after the wrapper, and no output files.
        assert_eq!(w("timeout 60 ./run > out.sh"), ["timeout", "./run"]);
        assert_eq!(w("bash run.sh"), ["bash", "run.sh"]);
    }

    /// Every step of the search takes a lock and sleeps, and fails when another step holds the
    /// lock: steps that run at once collide. Only `bad.py`'s mutants really break the suite.
    /// The parallel search must still mark exactly what the serial one marks, keeping each
    /// mutant whose step failed by collision but which passes alone.
    #[cfg(unix)]
    #[test]
    fn parallel_search_keeps_mutants_that_only_failed_by_collision() {
        use crate::mutant::LanguageId;
        let tmp = tempfile::tempdir().unwrap();
        let lock = tmp.path().join("lock");
        let trees: Vec<std::path::PathBuf> =
            (0..4).map(|i| tmp.path().join(format!("t{i}"))).collect();
        let good = "def f(x):\n    if x < 0:\n        return 0\n    if x > 9:\n        return 9\n    return x\n";
        let bad = "def g(x):\n    if x > 1:\n        return 2\n    return x\n";
        let check = format!(
            "import os, sys, time\ntry:\n    os.mkdir({lock:?})\nexcept FileExistsError:\n    sys.exit(1)\ntry:\n    time.sleep(0.3)\n    sys.exit(1 if '__BC' in open('bad.py').read() else 0)\nfinally:\n    os.rmdir({lock:?})\n"
        );
        for t in &trees {
            std::fs::create_dir_all(t).unwrap();
            std::fs::write(t.join("good.py"), good).unwrap();
            std::fs::write(t.join("bad.py"), bad).unwrap();
            std::fs::write(t.join("check.py"), &check).unwrap();
        }
        let mut mutants = Vec::new();
        for (file, src) in [("good.py", good), ("bad.py", bad)] {
            let lines = (1..=src.lines().count()).collect();
            mutants.extend(
                crate::lang::collect_mutants(file, LanguageId::Python, src, &lines).unwrap(),
            );
        }
        for (i, m) in mutants.iter_mut().enumerate() {
            m.id = i + 1;
        }
        let bad_ids: Vec<usize> = mutants
            .iter()
            .filter(|m| m.file == "bad.py")
            .map(|m| m.id)
            .collect();
        assert!(bad_ids.len() >= 2 && mutants.len() > bad_ids.len() + 2);
        let opts = RunOptions {
            repo_dir: trees[0].clone(),
            range: None,
            files: Vec::new(),
            staged: false,
            uncommitted: false,
            only: Vec::new(),
            max_mutants: 0,
            workers: 4,
            workers_explicit: true,
            fail_under: None,
            fail_on_hollow: false,
            cmds: vec!["python3 check.py".into()],
            all_tests: false,
            dry_run: false,
            timeout_factor: 5.0,
            min_timeout_ms: 4000,
            baseline_timeout_secs: 30,
            format: crate::config::OutputFormat::Json,
            output_path: None,
            github_annotations: false,
            use_color: false,
            show_all: false,
            isolated: true,
            no_default_ignore: false,
            no_default_ignore_cli: false,
            no_cache: true,
            no_hollow: true,
            ignore_globs: Vec::new(),
            include_paths: Vec::new(),
            exclude_paths: Vec::new(),
            python: None,
        };
        let ids = |v: &[Mutant]| v.iter().map(|m| m.id).collect::<Vec<_>>();
        let (mut s_unviable, mut s_viable, mut s_runs) = (Vec::new(), Vec::new(), 0);
        bisect_viable_mutants(
            &trees[0],
            &trees[0],
            "custom",
            &trees[0],
            &mutants,
            &opts,
            &mut s_unviable,
            &mut s_viable,
            &mut s_runs,
        )
        .unwrap();
        assert_eq!(ids(&s_unviable), bad_ids);
        let (mut p_unviable, mut p_viable, mut p_runs) = (Vec::new(), Vec::new(), 0);
        bisect_viable_mutants_parallel(
            &trees[0],
            &trees[0],
            &trees[1..],
            "custom",
            &trees[0],
            &mutants,
            &opts,
            &mut p_unviable,
            &mut p_viable,
            &mut p_runs,
        )
        .unwrap();
        assert_eq!(ids(&p_unviable), ids(&s_unviable));
        assert_eq!(ids(&p_viable), ids(&s_viable));
        for t in &trees {
            assert_eq!(std::fs::read_to_string(t.join("bad.py")).unwrap(), bad);
        }
    }

    #[test]
    fn a_worker_copy_that_cannot_be_made_is_reported_and_never_used() {
        let plan = crate::runner::ExecPlan::Shell {
            label: "t".into(),
            program: "true".into(),
            args: Vec::new(),
            cwd: std::path::PathBuf::from("."),
            extra_env: Vec::new(),
            is_custom_cmd: true,
            allow_zero_test_fast_path: false,
        };
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("no-such-tree");
        let mut tmps = Vec::new();
        let mut warnings = Vec::new();
        let plans = super::isolated_worker_plans(
            &plan,
            &missing,
            &std::collections::BTreeSet::new(),
            4,
            &mut tmps,
            &mut warnings,
        );
        assert_eq!(plans.len(), 1);
        assert!(tmps.is_empty());
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].starts_with("asked for 4 parallel workers but only 1 are running"),
            "{}",
            warnings[0]
        );

        // A tree that can be copied gives every worker its own plan and no warning.
        std::fs::write(tmp.path().join("a.txt"), "a").unwrap();
        let mut warnings = Vec::new();
        let plans = super::isolated_worker_plans(
            &plan,
            tmp.path(),
            &std::collections::BTreeSet::new(),
            3,
            &mut tmps,
            &mut warnings,
        );
        assert_eq!(plans.len(), 3);
        assert_eq!(tmps.len(), 2);
        assert!(warnings.is_empty());
    }

    fn mutant_in(file: &str, language: &str) -> Mutant {
        serde_json::from_value(serde_json::json!({
            "id": 1, "file": file, "language": language, "line": 1, "column": 1,
            "start_byte": 0, "end_byte": 0, "kind": "guard-delete", "impact": "critical",
            "wrap_mode": "StmtSkip", "original": "", "replacement": "",
            "display_replacement": "", "hint": "",
        }))
        .unwrap()
    }

    #[test]
    fn js_workspace_monorepo_with_js_mutants_runs_in_place() {
        let npm = tempfile::tempdir().unwrap();
        std::fs::write(
            npm.path().join("package.json"),
            r#"{"name":"root","workspaces":["packages/*"]}"#,
        )
        .unwrap();
        let pnpm = tempfile::tempdir().unwrap();
        std::fs::write(
            pnpm.path().join("pnpm-workspace.yaml"),
            "packages:\n  - pkgs/*\n",
        )
        .unwrap();
        let js = [mutant_in("packages/a/src/a.ts", "typescript")];
        let mixed = [
            mutant_in("tools/t.py", "python"),
            mutant_in("packages/a/src/a.js", "javascript"),
        ];
        for repo in [npm.path(), pnpm.path()] {
            assert!(js_monorepo_runs_in_place(true, &js, repo));
            assert!(js_monorepo_runs_in_place(true, &mixed, repo));
            // `--in-place` was given: the run is in place anyway, not through this rule.
            assert!(!js_monorepo_runs_in_place(false, &js, repo));
            // No JS mutant: isolated copies stay.
            let py = [mutant_in("tools/t.py", "python")];
            assert!(!js_monorepo_runs_in_place(true, &py, repo));
            assert!(!js_monorepo_runs_in_place(true, &[], repo));
        }
    }

    #[test]
    fn a_path_that_cannot_be_resolved_counts_as_outside_the_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let shadow = tmp.path().join("copy");
        std::fs::create_dir_all(&shadow).unwrap();
        std::fs::write(shadow.join("app.js"), "x\n").unwrap();
        let outside = files_outside_shadow(&shadow, ["app.js", "gone.js"].into_iter());
        assert_eq!(outside.into_iter().collect::<Vec<_>>(), ["gone.js"]);

        // With no root to compare against nothing can be shown to be inside.
        let missing_root = tmp.path().join("no-such-copy");
        let outside = files_outside_shadow(&missing_root, ["app.js"].into_iter());
        assert_eq!(outside.into_iter().collect::<Vec<_>>(), ["app.js"]);
    }

    #[test]
    fn isolated_copies_have_a_name_that_says_whose_they_are() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("app.js"), "x\n").unwrap();
        let (ws, root, _) = prepare_isolated_copy(&repo, &BTreeSet::new()).unwrap();
        let name = root.file_name().unwrap().to_string_lossy().to_string();
        assert!(name.starts_with("brakecheck-"), "{name}");
        drop(ws);
    }

    #[test]
    fn a_diff_finding_that_matches_two_rows_of_the_file_gets_no_key() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("t")).unwrap();
        let audit = |src: &str| {
            std::fs::write(root.join("t/a.test.js"), src).unwrap();
            let ctx = lang::AuditContext::on_disk(root);
            let mut found = lang::audit_file_full(
                "t/a.test.js",
                LanguageId::from_path("t/a.test.js").unwrap(),
                src,
                false,
                &ctx,
            )
            .unwrap()
            .findings;
            for f in &mut found {
                f.key = None;
            }
            assign_diff_finding_keys(&mut found, &ctx);
            found.into_iter().map(|f| f.key).collect::<Vec<_>>()
        };
        // Two same-named hollow tests on one line cannot be told apart by line, so neither
        // gets a key and neither can be accepted.
        let same_line = audit("it('same', () => smoke()); it('same', () => run());\n");
        assert_eq!(same_line, [None, None]);
        // On their own lines each gets its own key.
        let own_lines = audit("it('same', () => smoke());\nit('same', () => run());\n");
        assert!(own_lines.iter().all(Option::is_some), "{own_lines:?}");
        assert_ne!(own_lines[0], own_lines[1]);
    }

    #[test]
    fn a_public_key_collision_with_an_unchanged_test_cannot_be_accepted() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let rel = "tests/test_dupe.py";
        std::fs::create_dir(root.join("tests")).unwrap();
        let source = "if first:\n    def test_sample():\n        run(12427)\nelse:\n    def test_sample():\n        run(18811)\n";
        std::fs::write(root.join(rel), source).unwrap();
        let ctx = lang::AuditContext::on_disk(root);
        let mut findings = lang::audit_file_full(rel, LanguageId::Python, source, false, &ctx)
            .unwrap()
            .findings;
        assert_eq!(findings.len(), 2);
        assert_ne!(findings[0].key, findings[1].key);
        for f in &findings {
            let mut one = f.clone();
            scope_finding_keys(std::slice::from_mut(&mut one));
            assert_eq!(one.key.as_deref(), Some("36c76657"));
        }
        findings.truncate(1);
        assign_diff_finding_keys(&mut findings, &ctx);
        assert!(findings[0].key.is_none(), "{findings:?}");
    }

    #[test]
    fn js_repo_without_workspaces_stays_isolated() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("package.json"),
            r#"{"name":"app","type":"module"}"#,
        )
        .unwrap();
        let js = [mutant_in("src/a.js", "javascript")];
        assert!(!js_monorepo_runs_in_place(true, &js, tmp.path()));
    }

    #[test]
    fn identical_warnings_appear_once_in_order() {
        let mut w = vec![
            "flaky once".to_string(),
            "other".to_string(),
            "flaky once".to_string(),
            "other".to_string(),
            "last".to_string(),
        ];
        super::dedup_warnings(&mut w);
        assert_eq!(w, ["flaky once", "other", "last"]);
    }

    #[test]
    fn python_setting_changes_the_run_fingerprint() {
        let tmp = tempfile::tempdir().unwrap();
        let mut opts = crate::config::RunOptions::for_mcp(
            tmp.path().to_path_buf(),
            None,
            Vec::new(),
            Vec::new(),
            None,
            None,
            false,
        )
        .unwrap();
        let plain = super::compute_run_fingerprint(tmp.path(), &[], &opts, true).unwrap();
        opts.python = Some("/opt/venv-a/bin/python".into());
        let a = super::compute_run_fingerprint(tmp.path(), &[], &opts, true).unwrap();
        opts.python = Some("/opt/venv-b/bin/python".into());
        let b = super::compute_run_fingerprint(tmp.path(), &[], &opts, true).unwrap();
        assert_ne!(plain, a);
        assert_ne!(a, b);
    }

    #[test]
    fn pick_test_by_name_finds_nested_tests_and_refuses_to_guess() {
        let files: Vec<String> = [
            "pkg/tests/unit/test_calc.py",
            "other/tests/test_calc.py",
            "web/src/__tests__/widget.spec.tsx",
            "crates/demo/tests/parse.rs",
            "lib/tests/test_shared.py",
            "app/tests/test_shared.py",
            "tests/unit/test_engine.py",
            "crates/demo/tests/lexer_test.rs",
            "tests/common/mod.rs",
            "tests/data/money",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        // No package manifests here: everything shares the repo root package.
        let pick = |src: &str| super::pick_test_by_name(src, &files, &[], &|_| String::new());
        // Two `test_calc.py`: the one sharing `pkg/` wins.
        assert_eq!(
            pick("pkg/app/calc.py").as_deref(),
            Some("pkg/tests/unit/test_calc.py")
        );
        // Only one match in the repo: taken even with no shared directory.
        assert_eq!(
            pick("web/lib/widget.ts").as_deref(),
            Some("web/src/__tests__/widget.spec.tsx")
        );
        assert_eq!(
            pick("crates/demo/src/parse.rs").as_deref(),
            Some("crates/demo/tests/parse.rs")
        );
        assert_eq!(
            pick("crates/demo/src/lexer.rs").as_deref(),
            Some("crates/demo/tests/lexer_test.rs")
        );
        assert_eq!(
            pick("src/engine.py").as_deref(),
            Some("tests/unit/test_engine.py")
        );
        // Several matches and none shares a directory with the source: no guess.
        assert_eq!(pick("tools/shared.py"), None);
        assert_eq!(pick("tools/calc.py"), None);
        // No match by name, Go and generic stems: no guess.
        assert_eq!(pick("pkg/app/money.py"), None);
        assert_eq!(pick("web/lib/money.ts"), None);
        assert_eq!(pick("pkg/calc.go"), None);
        assert_eq!(pick("pkg/app/__init__.py"), None);
        // A test helper module is not the test of every `mod.rs`.
        assert_eq!(pick("src/net/mod.rs"), None);

        // The only `test_utils.py` in the repo, and two sources named `utils.py`. With no
        // directory in common there is no telling whose test it is, so neither gets it.
        let tests = vec!["tests/b/test_utils.py".to_string()];
        let sources: Vec<String> = ["src/a/utils.py", "src/b/utils.py"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let pick = |src: &str, root: &str| {
            let root = root.to_string();
            super::pick_test_by_name(src, &tests, &sources, &move |_| root.clone())
        };
        assert_eq!(pick("src/a/utils.py", ""), None);
        assert_eq!(pick("src/b/utils.py", ""), None);
        // Inside one package directory, the shared directory has to be below the package root.
        let nested_tests = vec!["pkg/b/tests/test_utils.py".to_string()];
        let nested_sources: Vec<String> = ["pkg/a/utils.py", "pkg/b/utils.py"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let nested = |src: &str| {
            super::pick_test_by_name(src, &nested_tests, &nested_sources, &|_| "pkg".to_string())
        };
        assert_eq!(nested("pkg/a/utils.py"), None);
        assert_eq!(
            nested("pkg/b/utils.py").as_deref(),
            Some("pkg/b/tests/test_utils.py")
        );
    }

    #[test]
    fn nearest_tests_prefers_the_fixed_conventions() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::create_dir_all(tmp.path().join("other/tests")).unwrap();
        std::fs::write(
            tmp.path().join("src/calc.rs"),
            "fn f() {}\n#[cfg(test)]\nmod tests {}\n",
        )
        .unwrap();
        std::fs::write(tmp.path().join("other/tests/calc.rs"), "").unwrap();
        std::fs::write(tmp.path().join("other/tests/parse.rs"), "").unwrap();
        let nearest = super::NearestTests::new(tmp.path());
        assert_eq!(
            nearest.find("src/calc.rs").as_deref(),
            Some("src/calc.rs (#[cfg(test)])")
        );
        assert_eq!(
            nearest.find("lib/parse.rs").as_deref(),
            Some("other/tests/parse.rs")
        );
        // `src/calc.rs` has the same name, so the one `calc.rs` test is not handed to another.
        assert_eq!(nearest.find("lib/calc.rs"), None);
    }

    fn write_files(root: &std::path::Path, files: &[&str]) {
        for f in files {
            let p = root.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "").unwrap();
        }
    }

    #[test]
    fn nearest_tests_stays_inside_the_source_package() {
        let tmp = tempfile::tempdir().unwrap();
        write_files(
            tmp.path(),
            &[
                "packages/a/pyproject.toml",
                "packages/a/src/config.py",
                "packages/a/src/widget.py",
                "packages/a/src/shared.py",
                "packages/a/tests/unit/test_widget.py",
                "packages/a/qa/test_shared.py",
                "packages/a/tests/test_shared.py",
                "packages/a/third_party/lib/tests/test_demo.py",
                "packages/a/src/demo.py",
                "packages/b/pyproject.toml",
                "packages/b/tests/test_config.py",
                "loose/calc.py",
                "packages/b/tests/test_calc.py",
            ],
        );
        let nearest = super::NearestTests::new(tmp.path());
        // The only `test_config.py` lives in another package: no guess.
        assert_eq!(nearest.find("packages/a/src/config.py"), None);
        // A source at the repo root package does not reach into a nested package either.
        assert_eq!(nearest.find("loose/calc.py"), None);
        // Same package, nested test layout: still found.
        assert_eq!(
            nearest.find("packages/a/src/widget.py").as_deref(),
            Some("packages/a/tests/unit/test_widget.py")
        );
        // Two matches in the package sharing the same directories with the source: a tie.
        assert_eq!(nearest.find("packages/a/src/shared.py"), None);
        // Vendored code is never a match.
        assert_eq!(nearest.find("packages/a/src/demo.py"), None);
        assert_eq!(
            nearest.package_root("packages/a/src/config.py"),
            "packages/a"
        );
        assert_eq!(nearest.package_root("loose/calc.py"), "");
    }

    #[test]
    fn nearest_tests_answers_each_source_once() {
        let tmp = tempfile::tempdir().unwrap();
        write_files(tmp.path(), &["src/calc.py", "src/test_calc.py"]);
        let nearest = super::NearestTests::new(tmp.path());
        assert_eq!(
            nearest.find("src/calc.py").as_deref(),
            Some("src/test_calc.py")
        );
        // The second survivor in the same file reuses the answer without touching the disk.
        std::fs::remove_file(tmp.path().join("src/test_calc.py")).unwrap();
        assert_eq!(
            nearest.find("src/calc.py").as_deref(),
            Some("src/test_calc.py")
        );
    }

    #[cfg(unix)]
    #[test]
    fn repo_file_walk_without_git_does_not_follow_directory_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        write_files(tmp.path(), &["a/calc.py", "b/widget.py"]);
        // A link back up the tree: following it lists every file again at each level.
        std::os::unix::fs::symlink(tmp.path(), tmp.path().join("a/up")).unwrap();
        std::os::unix::fs::symlink(
            tmp.path().join("a/calc.py"),
            tmp.path().join("b/calc_link.py"),
        )
        .unwrap();
        // Not a git repo, so this takes the directory walk.
        let files = super::collect_repo_files_for_audit(tmp.path());
        assert_eq!(files, ["a/calc.py", "b/calc_link.py", "b/widget.py"]);
    }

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
