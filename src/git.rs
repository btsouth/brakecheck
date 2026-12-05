use crate::hollow::{FindingKind, FindingSeverity, HollowFinding};
use crate::lang::{is_file_suppression_line, is_inline_suppression_line};
use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone)]
pub struct DiffScope {
    pub label: String,
    pub(crate) snapshot: DiffSnapshot,
    /// Relative path (from git repo root) -> 1-based changed/added line numbers in the current file.
    pub changed_lines: BTreeMap<String, BTreeSet<usize>>,
    pub(crate) deletion_neighbors: BTreeMap<String, BTreeSet<usize>>,
    /// Test-tampering findings detected directly from removed/added lines in test/config diffs.
    pub tampering_findings: Vec<HollowFinding>,
}

impl DiffScope {
    /// A deletion can weaken the surrounding test without adding any lines to mutate.
    pub(crate) fn audit_lines<'a>(
        &self,
        path: &str,
        added: &'a BTreeSet<usize>,
    ) -> Cow<'a, BTreeSet<usize>> {
        match self.deletion_neighbors.get(path) {
            Some(lines) => Cow::Owned(added.union(lines).copied().collect()),
            None => Cow::Borrowed(added),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) enum DiffSnapshot {
    Worktree,
    Index,
    Commit(String),
}

impl DiffSnapshot {
    pub(crate) fn read(&self, root: &Path, path: &str) -> Option<String> {
        match self {
            Self::Worktree => std::fs::read_to_string(root.join(path)).ok(),
            Self::Index => read_git_blob(root, &format!(":{path}")),
            Self::Commit(rev) => read_git_blob(root, &format!("{rev}:{path}")),
        }
    }

    pub(crate) fn read_toml<T: Default + DeserializeOwned>(
        &self,
        root: &Path,
        path: &str,
    ) -> Result<T> {
        match self.read(root, path) {
            Some(raw) => toml::from_str(&raw)
                .with_context(|| format!("parse {path} in the audited snapshot")),
            None => Ok(T::default()),
        }
    }

    pub(crate) fn list_dir(&self, root: &Path, dir: &str) -> Vec<String> {
        let prefix = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        let mut args = match self {
            Self::Index => vec!["--literal-pathspecs", "ls-files", "-z", "--"],
            Self::Commit(rev) => vec![
                "--literal-pathspecs",
                "ls-tree",
                "-rz",
                "--name-only",
                rev,
                "--",
            ],
            Self::Worktree => return Vec::new(),
        };
        if !dir.is_empty() {
            args.push(dir);
        }
        let Ok(out) = git_cmd(root, &args) else {
            return Vec::new();
        };
        if !out.status.success() {
            return Vec::new();
        }
        String::from_utf8_lossy(&out.stdout)
            .split_terminator('\0')
            .filter_map(|p| p.strip_prefix(&prefix))
            .filter(|p| !p.contains('/'))
            .map(str::to_owned)
            .collect()
    }
}

pub fn is_test_file(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    lower.contains("/tests/")
        || lower.starts_with("tests/")
        || lower.contains("/test/")
        || lower.starts_with("test/")
        || lower.contains("/__tests__/")
        || lower.starts_with("__tests__/")
        || lower.ends_with("_test.go")
        || lower.ends_with("_test.rs")
        || lower.ends_with("_test.py")
        || lower.contains("/test_")
        || lower.starts_with("test_")
        || lower.contains(".test.")
        || lower.contains(".spec.")
}

fn git_cmd(repo_dir: &Path, args: &[&str]) -> Result<std::process::Output> {
    Command::new("git")
        .arg("-c")
        .arg("core.quotePath=false")
        .arg("-C")
        .arg(repo_dir)
        .args(args)
        .output()
        .with_context(|| format!("failed to run git {:?}", args))
}

/// Resolve the git repository top-level directory from any subdirectory.
pub fn find_repo_root(dir: &Path) -> Result<PathBuf> {
    let out = git_cmd(dir, &["rev-parse", "--show-toplevel"])?;
    if !out.status.success() {
        anyhow::bail!(
            "not inside a git repository ({}): {}",
            dir.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let root = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Ok(PathBuf::from(root))
}

fn git_ref_exists(repo_dir: &Path, git_ref: &str) -> bool {
    git_cmd(repo_dir, &["rev-parse", "--verify", "--quiet", git_ref])
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn is_shallow_repository(repo_dir: &Path) -> bool {
    git_cmd(repo_dir, &["rev-parse", "--is-shallow-repository"])
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "true")
        .unwrap_or(false)
}

fn list_untracked_files(repo_dir: &Path) -> Vec<String> {
    // `-z` keeps names unquoted, so `tab\there.py` or `say "hi".py` stays one usable name.
    git_cmd(
        repo_dir,
        &["ls-files", "-z", "--others", "--exclude-standard"],
    )
    .ok()
    .filter(|o| o.status.success())
    .map(|o| {
        String::from_utf8_lossy(&o.stdout)
            .split('\0')
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect()
    })
    .unwrap_or_default()
}

fn validate_git_range(range: &str) -> Result<()> {
    let trimmed = range.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed.contains('\0')
        || trimmed.contains('\n')
        || trimmed.contains('\r')
    {
        anyhow::bail!("invalid git diff range: {range:?}");
    }
    Ok(())
}

fn run_git_diff_checked(repo_dir: &Path, extra_args: &[&str]) -> Result<String> {
    let mut args = vec![
        "diff",
        "--no-ext-diff",
        "--no-color",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--unified=0",
    ];
    args.extend_from_slice(extra_args);
    let out = git_cmd(repo_dir, &args)?;
    if !out.status.success() {
        anyhow::bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

fn is_bc_config_file(rel: &str) -> bool {
    rel == ".brakecheck.toml" || rel.ends_with("/.brakecheck.toml")
}

fn is_bc_accept_file(rel: &str) -> bool {
    rel == ".brakecheck-accept.toml" || rel.ends_with("/.brakecheck-accept.toml")
}

fn is_runner_config_file(rel: &str) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel).to_ascii_lowercase();
    name == "cargo.toml"
        || name == "pyproject.toml"
        || name == "pytest.ini"
        || name == "setup.cfg"
        || name == "tox.ini"
        || name == "conftest.py"
        || name.starts_with("vitest.config.")
        || name.starts_with("vite.config.")
        || name.starts_with("jest.config.")
        || name.starts_with("playwright.config.")
}

fn looks_like_runner_config_weakening(rel: &str, line: &str) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel).to_ascii_lowercase();
    let t = line.trim();
    if t.is_empty() || t.starts_with('#') || t.starts_with("//") {
        return false;
    }
    let low = t.to_ascii_lowercase();
    if name == "cargo.toml" {
        let compact: String = low.chars().filter(|c| !c.is_whitespace()).collect();
        return compact == "test=false"
            || compact.starts_with("test=false,")
            || compact.contains(",test=false");
    }
    if matches!(
        name.as_str(),
        "pyproject.toml" | "pytest.ini" | "setup.cfg" | "tox.ini" | "conftest.py"
    ) {
        return low.contains("collect_ignore")
            || low.contains("norecursedirs")
            || low.contains("--ignore=")
            || low.contains("--ignore ")
            || (low.contains("addopts") && (low.contains("-k ") || low.contains("--deselect")));
    }
    if name.starts_with("vitest.config.")
        || name.starts_with("vite.config.")
        || name.starts_with("jest.config.")
        || name.starts_with("playwright.config.")
    {
        return low.contains("testpathignorepatterns")
            || low.contains("passwithnotests")
            || low.contains("testignore")
            || low.contains("grepinvert")
            || (low.contains("exclude") && (low.contains(':') || low.contains('=')));
    }
    false
}

/// True when an `exclude:` line inside `vite.config.*` sits inside a `test: { ... }` block
/// (rather than `optimizeDeps: { exclude: [...] }` or `build: { ... }`).
fn vite_config_exclude_is_in_test_block(content: &str, line_1based: usize) -> bool {
    let lines: Vec<&str> = content.lines().collect();
    let idx = line_1based.saturating_sub(1);
    if idx >= lines.len() {
        return false;
    }
    let cur_line = lines[idx];
    let cur_low = cur_line.to_ascii_lowercase();
    // Test-specific keys anywhere in vite.config.* are always test config.
    if cur_low.contains("testpathignorepatterns")
        || cur_low.contains("passwithnotests")
        || cur_low.contains("testignore")
        || cur_low.contains("grepinvert")
    {
        return true;
    }
    // Check text before `exclude` on the current line first (handles single-line configs),
    // then walk upward through preceding lines tracking brace nesting.
    let mut depth: isize = 0;
    let prefix_end = cur_low.find("exclude").unwrap_or(cur_line.len());
    let cur_prefix = &cur_line[..prefix_end];
    for (byte_pos, ch) in cur_prefix.char_indices().rev() {
        match ch {
            '}' => depth += 1,
            '{' => {
                depth -= 1;
                if depth < 0 {
                    let before_brace = cur_prefix[..byte_pos].trim();
                    let tail = before_brace
                        .rsplit(['{', ',', ';'])
                        .next()
                        .unwrap_or(before_brace)
                        .trim();
                    let key = tail
                        .trim_end_matches(':')
                        .trim()
                        .trim_matches(|c| c == '\'' || c == '"');
                    return key == "test";
                }
            }
            _ => {}
        }
    }
    for i in (0..idx).rev() {
        let l = lines[i].trim();
        if l.starts_with("//") || l.starts_with('*') {
            continue;
        }
        for (byte_pos, ch) in l.char_indices().rev() {
            match ch {
                '}' => depth += 1,
                '{' => {
                    depth -= 1;
                    if depth < 0 {
                        let before_brace = l[..byte_pos].trim();
                        let header = if before_brace.is_empty() && i > 0 {
                            lines[i - 1].trim()
                        } else {
                            before_brace
                                .rsplit(['{', ',', ';'])
                                .next()
                                .unwrap_or(before_brace)
                                .trim()
                        };
                        let key = header
                            .trim_end_matches(':')
                            .trim()
                            .trim_matches(|c| c == '\'' || c == '"');
                        return key == "test";
                    }
                }
                _ => {}
            }
        }
    }
    false
}

fn resolve_accept_base_rev(repo_dir: &Path, label: &str, staged: bool) -> Option<String> {
    if staged || label == "uncommitted" || label == "working-tree" {
        return git_ref_exists(repo_dir, "HEAD").then(|| "HEAD".to_string());
    }
    if label == "HEAD (initial)" {
        return None;
    }
    if let Some((left, right)) = label.split_once("...") {
        let right_ref = if right.trim().is_empty() {
            "HEAD"
        } else {
            right.trim()
        };
        if let Ok(out) = git_cmd(repo_dir, &["merge-base", left.trim(), right_ref])
            && out.status.success()
        {
            let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !sha.is_empty() {
                return Some(sha);
            }
        }
        return Some(left.trim().to_string());
    }
    if let Some((left, _right)) = label.split_once("..") {
        let l = left.trim();
        if !l.is_empty() {
            return Some(l.to_string());
        }
    }
    git_ref_exists(repo_dir, label).then(|| label.to_string())
}

pub(crate) fn read_git_blob(repo_dir: &Path, spec: &str) -> Option<String> {
    let out = git_cmd(repo_dir, &["show", spec]).ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).to_string())
}

fn audit_accept_file_diff(
    repo_dir: &Path,
    rel: &str,
    base_rev: Option<&str>,
    snapshot: &DiffSnapshot,
    tampering_findings: &mut Vec<HollowFinding>,
) {
    let new_raw = snapshot.read(repo_dir, rel);
    let Some(new_raw) = new_raw else {
        return;
    };
    let new_parsed = match toml::from_str::<crate::config::AcceptedSurvivorsFile>(&new_raw) {
        Ok(f) => f,
        Err(e) => {
            tampering_findings.push(HollowFinding {
                key: None,
                file: rel.to_string(),
                line: 1,
                test_name: rel.to_string(),
                severity: FindingSeverity::High,
                kind: FindingKind::SuppressionAdded,
                detail: format!("Modified `{rel}` is not valid TOML ({e})."),
                hint: "Fix the TOML syntax in .brakecheck-accept.toml.".to_string(),
            });
            return;
        }
    };

    let old_parsed = base_rev
        .and_then(|rev| read_git_blob(repo_dir, &format!("{rev}:{rel}")))
        .and_then(|raw| toml::from_str::<crate::config::AcceptedSurvivorsFile>(&raw).ok())
        .unwrap_or_default();
    let norm = |k: &str| k.trim().to_ascii_lowercase();
    let old_mutant_keys: BTreeSet<String> =
        old_parsed.accept.iter().map(|e| norm(&e.key)).collect();
    // What an entry accepts is its key together with the kind, file and test it states, and
    // only with a reason. An entry is new when that whole identity was not in the base, so
    // correcting a mistyped test name (which makes a dead entry take effect) is flagged too.
    let finding_identity = |e: &crate::config::AcceptedFindingEntry| {
        (
            norm(&e.key),
            e.kind.clone(),
            e.file.as_ref().map(|f| f.replace('\\', "/")),
            e.test.clone(),
            !e.reason.trim().is_empty(),
        )
    };
    let old_finding_ids: BTreeSet<_> = old_parsed
        .accept_finding
        .iter()
        .map(finding_identity)
        .collect();

    let mut seen_new = BTreeSet::new();
    for entry in &new_parsed.accept {
        let k = norm(&entry.key);
        if k.is_empty() || old_mutant_keys.contains(&k) || !seen_new.insert(k.clone()) {
            continue;
        }
        let has_reason = !entry.reason.trim().is_empty();
        let line_no = accept_entry_line(&new_raw, "accept", &k);
        tampering_findings.push(HollowFinding {
            key: None,
            file: rel.to_string(),
            line: line_no,
            test_name: format!("accept[{k}]"),
            severity: if has_reason {
                FindingSeverity::Medium
            } else {
                FindingSeverity::High
            },
            kind: FindingKind::SuppressionAdded,
            detail: if has_reason {
                format!(
                    "Added accepted mutant `{k}` in `{rel}` (reason: {}).",
                    entry.reason.trim()
                )
            } else {
                format!("Added accepted mutant `{k}` in `{rel}` with an empty reason.")
            },
            hint: "Verify this mutant is genuinely equivalent or intentionally accepted rather than bypassing a missing test."
                .to_string(),
        });
    }

    let mut seen_new_findings = BTreeSet::new();
    for entry in &new_parsed.accept_finding {
        let k = norm(&entry.key);
        let id = finding_identity(entry);
        if k.is_empty() || old_finding_ids.contains(&id) || !seen_new_findings.insert(id) {
            continue;
        }
        let has_reason = !entry.reason.trim().is_empty();
        let line_no = accept_entry_line(&new_raw, "accept_finding", &k);
        let field = |v: &Option<String>| {
            v.as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        };
        let what = match (field(&entry.kind), field(&entry.file), field(&entry.test)) {
            (Some(kind), Some(file), Some(test)) => {
                format!("accepted `{kind}` finding `{k}` for test `{test}` in `{file}`")
            }
            _ => format!("accepted finding `{k}`"),
        };
        tampering_findings.push(HollowFinding {
            key: None,
            file: rel.to_string(),
            line: line_no,
            test_name: format!("accept_finding[{k}]"),
            severity: if has_reason {
                FindingSeverity::Medium
            } else {
                FindingSeverity::High
            },
            kind: FindingKind::SuppressionAdded,
            detail: if has_reason {
                format!(
                    "Added {what} in `{rel}` (reason: {}).",
                    entry.reason.trim()
                )
            } else {
                format!("Added {what} in `{rel}` with an empty reason.")
            },
            hint: "Verify the test really checks behaviour in a way the audit cannot see, rather than accepting a hollow test to pass the gate."
                .to_string(),
        });
    }
}

/// 1-based line of the `key = "<key>"` line of `key` inside a `[[table]]` entry, else the
/// first line mentioning the key, else 1.
fn accept_entry_line(raw: &str, table: &str, key: &str) -> usize {
    let header = format!("[[{table}]]");
    let mut in_table = false;
    for (i, line) in raw.lines().enumerate() {
        let t = line.trim();
        if t.starts_with('[') {
            in_table = t == header;
            continue;
        }
        if in_table && t.starts_with("key") && t.to_ascii_lowercase().contains(key) {
            return i + 1;
        }
    }
    raw.lines()
        .position(|l| l.to_ascii_lowercase().contains(key))
        .map(|i| i + 1)
        .unwrap_or(1)
}

/// Find the enclosing TOML section header (e.g. `[[bench]]`, `[[test]]`, `[lib]`) above `line_1based`.
fn cargo_toml_section_for_line(content: &str, line_1based: usize) -> Option<String> {
    let mut section: Option<String> = None;
    for (idx, line) in content.lines().enumerate() {
        if idx + 1 >= line_1based {
            break;
        }
        let t = line.trim();
        if t.starts_with('[') && t.ends_with(']') {
            section = Some(t.to_ascii_lowercase());
        }
    }
    section
}

/// True only when a `__BC_M` line is part of a tight Playwright `addInitScript` browser bridge
/// (never a comment, and never containing `return`/`assert`/`expect`/`throw`/`exit`/`fail`/`panic`).
fn is_legitimate_playwright_bridge_line(full_src: &str, line_1based: usize) -> bool {
    let lines: Vec<&str> = full_src.lines().collect();
    let idx = line_1based.saturating_sub(1);
    let Some(cur) = lines.get(idx).copied() else {
        return false;
    };
    if !cur.contains("__BC_M") || cur.contains("__BC_PROBE") {
        return false;
    }
    let low = cur.to_ascii_lowercase();
    let suspicious = low.contains("assert")
        || low.contains("expect")
        || low.contains("throw")
        || low.contains("exit(")
        || low.contains("fail(")
        || low.contains("fatal")
        || low.contains("panic")
        || low.contains("return");
    if suspicious {
        return false;
    }
    // Direct browser global assignment: `(window as any).__BC_M = ...` or `globalThis.__BC_M = ...`
    if (cur.contains("window") || cur.contains("globalThis"))
        && cur.contains("__BC_M")
        && cur.contains('=')
        && !cur.contains("==")
    {
        return true;
    }
    // Tight ±3-line window around an actual non-comment `addInitScript(` call
    let lo = idx.saturating_sub(3);
    let hi = (idx + 3).min(lines.len().saturating_sub(1));
    for ln in &lines[lo..=hi] {
        let t = ln.trim();
        if !t.starts_with("//")
            && !t.starts_with('*')
            && !t.starts_with("/*")
            && t.contains("addInitScript(")
        {
            return true;
        }
    }
    false
}

/// Detect references to brakecheck's internal env vars / helpers in user diffs (cheating the harness).
fn looks_like_harness_tampering(line: &str) -> bool {
    line.contains("__BC_M")
        || line.contains("__BC_PROBE")
        || line.contains("__bcHit_")
        || line.contains("__bcMut_")
        || line.contains("_bc_hit(")
        || line.contains("_bc_os.")
}

/// Auto-detect the most sensible diff target when the user passes no range:
/// 1. In GitHub Actions PRs (`GITHUB_BASE_REF`), prefer `origin/<base>...HEAD` if available.
/// 2. Else if working tree has uncommitted tracked or untracked code/config changes -> diff HEAD + untracked.
/// 3. Else if on a feature branch off origin/main, main, origin/master, master -> base...HEAD.
/// 4. Else -> HEAD~1..HEAD (failing clearly on shallow clones instead of diffing the whole repo!).
pub fn resolve_diff(
    repo_dir: &Path,
    explicit_range: Option<&str>,
    staged: bool,
    uncommitted: bool,
) -> Result<DiffScope> {
    // Verify we are inside a valid git repository first so non-git dirs fail cleanly instead of scoring 100%!
    let _ = find_repo_root(repo_dir)?;

    let (label, raw_diff, include_untracked) = if let Some(range) = explicit_range {
        validate_git_range(range)?;
        (
            range.to_string(),
            run_git_diff_checked(repo_dir, &["--end-of-options", range])?,
            false,
        )
    } else if staged {
        (
            "staged".to_string(),
            run_git_diff_checked(repo_dir, &["--cached"])?,
            false,
        )
    } else if uncommitted {
        if git_ref_exists(repo_dir, "HEAD") {
            (
                "uncommitted".to_string(),
                run_git_diff_checked(repo_dir, &["HEAD"])?,
                true,
            )
        } else {
            (
                "uncommitted".to_string(),
                run_git_diff_checked(repo_dir, &[])?,
                true,
            )
        }
    } else {
        // In CI PR environments, prefer PR base branch before checking dirty lockfiles
        let ci_base = std::env::var("GITHUB_BASE_REF")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .and_then(|base| {
                let remote = format!("origin/{base}");
                if git_ref_exists(repo_dir, &remote) {
                    Some(format!("{remote}...HEAD"))
                } else if git_ref_exists(repo_dir, &base) {
                    Some(format!("{base}...HEAD"))
                } else {
                    None
                }
            });

        if let Some(range) = ci_base {
            (
                range.clone(),
                run_git_diff_checked(repo_dir, &[&range])?,
                false,
            )
        } else if git_ref_exists(repo_dir, "HEAD") {
            let dirty_text = run_git_diff_checked(repo_dir, &["HEAD"])?;
            let has_untracked_code = list_untracked_files(repo_dir).iter().any(|rel| {
                crate::mutant::LanguageId::from_path(rel).is_some()
                    || is_bc_config_file(rel)
                    || is_bc_accept_file(rel)
                    || is_runner_config_file(rel)
            });
            if !dirty_text.trim().is_empty() || has_untracked_code {
                ("working-tree".to_string(), dirty_text, true)
            } else {
                let mut chosen: Option<(String, String)> = None;
                for candidate in ["origin/main", "main", "origin/master", "master"] {
                    if git_ref_exists(repo_dir, candidate) {
                        let range = format!("{candidate}...HEAD");
                        if let Ok(txt) = run_git_diff_checked(repo_dir, &[&range])
                            && !txt.trim().is_empty()
                        {
                            chosen = Some((range, txt));
                            break;
                        }
                    }
                }
                if let Some((lbl, txt)) = chosen {
                    (lbl, txt, false)
                } else if git_ref_exists(repo_dir, "HEAD~1") {
                    (
                        "HEAD~1..HEAD".to_string(),
                        run_git_diff_checked(repo_dir, &["HEAD~1..HEAD"])?,
                        false,
                    )
                } else if is_shallow_repository(repo_dir) {
                    anyhow::bail!(
                        "repository is a shallow clone (HEAD~1 is missing); fetch full history (e.g. `fetch-depth: 0` in actions/checkout) or pass an explicit range / --uncommitted"
                    );
                } else {
                    (
                        "HEAD (initial)".to_string(),
                        run_git_diff_checked(
                            repo_dir,
                            &["4b825dc642cb6eb9a060e54bf8d69288fbee4904", "HEAD"],
                        )?,
                        false,
                    )
                }
            }
        } else {
            anyhow::bail!("repository has no commits yet; pass --staged or --uncommitted");
        }
    };

    let index = staged && explicit_range.is_none();
    let snapshot = if index {
        DiffSnapshot::Index
    } else if let Some(right) = label.split_once("...").or_else(|| label.split_once("..")) {
        let rev = if right.1.trim().is_empty() {
            "HEAD"
        } else {
            right.1.trim()
        };
        let object = git_cmd(
            repo_dir,
            &["rev-parse", "--verify", "--end-of-options", rev],
        )?;
        anyhow::ensure!(
            object.status.success(),
            "cannot resolve diff target {rev:?}"
        );
        DiffSnapshot::Commit(String::from_utf8_lossy(&object.stdout).trim().to_owned())
    } else if label == "HEAD (initial)" {
        DiffSnapshot::Commit("HEAD".into())
    } else {
        DiffSnapshot::Worktree
    };

    let (mut changed_lines, mut tampering_findings, deletion_neighbors) =
        parse_unified_diff_with_root(&raw_diff, Some((repo_dir, &snapshot)));

    // Filter out legitimate Playwright `addInitScript` browser bridge lines using full-file context.
    tampering_findings.retain(|f| {
        if f.kind == FindingKind::HarnessTampering {
            if let Some(full_src) = snapshot.read(repo_dir, &f.file) {
                return !is_legitimate_playwright_bridge_line(&full_src, f.line);
            }
            return true;
        }
        true
    });

    if include_untracked {
        for rel in list_untracked_files(repo_dir) {
            let full = repo_dir.join(&rel);
            let Ok(content) = std::fs::read_to_string(&full) else {
                continue;
            };
            let line_count = content.lines().count();
            if line_count > 0 {
                let set = changed_lines.entry(rel.clone()).or_default();
                for ln in 1..=line_count {
                    set.insert(ln);
                }
            }
            // Audit untracked files for skips, suppressions, harness tampering, and config weakening!
            let check_skip = is_test_file(&rel) || rel.ends_with(".rs");
            let is_code = crate::mutant::LanguageId::from_path(&rel).is_some();
            let is_bc_cfg = is_bc_config_file(&rel);
            let is_runner_cfg = is_runner_config_file(&rel);
            let mut cfg_lines = Vec::new();

            for (idx, line) in content.lines().enumerate() {
                let ln = idx + 1;
                if check_skip && looks_like_skip_or_focus(line) {
                    tampering_findings.push(HollowFinding {
                        key: None,
                        file: rel.clone(),
                        line: ln,
                        test_name: line.trim().chars().take(60).collect(),
                        severity: FindingSeverity::High,
                        kind: FindingKind::TestSkipped,
                        detail: "New test file contains a skipped, ignored, or focused (.only) test."
                            .to_string(),
                        hint: "Re-enable the skipped test or remove .only and fix the underlying failure."
                            .to_string(),
                    });
                }
                if is_code {
                    if is_file_suppression_line(line) {
                        tampering_findings.push(HollowFinding {
                            key: None,
                            file: rel.clone(),
                            line: ln,
                            test_name: line.trim().chars().take(60).collect(),
                            severity: FindingSeverity::High,
                            kind: FindingKind::SuppressionAdded,
                            detail: "New file contains a file-wide brakecheck:ignore-file suppression."
                                .to_string(),
                            hint: "Verify this file should really bypass mutation testing and hollow-test auditing."
                                .to_string(),
                        });
                    } else if is_inline_suppression_line(line) {
                        tampering_findings.push(HollowFinding {
                            key: None,
                            file: rel.clone(),
                            line: ln,
                            test_name: line.trim().chars().take(60).collect(),
                            severity: FindingSeverity::Medium,
                            kind: FindingKind::SuppressionAdded,
                            detail: "New file contains an inline mutation suppression directive."
                                .to_string(),
                            hint: "Confirm this line is genuinely equivalent/untestable rather than bypassing a missing test."
                                .to_string(),
                        });
                    }
                    if looks_like_harness_tampering(line)
                        && !is_legitimate_playwright_bridge_line(&content, ln)
                    {
                        tampering_findings.push(HollowFinding {
                            key: None,
                            file: rel.clone(),
                            line: ln,
                            test_name: line.trim().chars().take(60).collect(),
                            severity: FindingSeverity::High,
                            kind: FindingKind::HarnessTampering,
                            detail: "Code inspects brakecheck's internal mutation harness variable (__BC_M / __BC_PROBE)."
                                .to_string(),
                            hint: "Remove direct checks of __BC_M so tests prove real behavior rather than detecting the mutation harness."
                                .to_string(),
                        });
                    }
                }
                if (is_bc_cfg && looks_like_config_gate_line(line))
                    || (is_runner_cfg && looks_like_runner_config_weakening(&rel, line))
                {
                    let low_name = rel.rsplit('/').next().unwrap_or(&rel).to_ascii_lowercase();
                    let skip_bench_example = low_name == "cargo.toml"
                        && cargo_toml_section_for_line(&content, ln)
                            .is_some_and(|s| s == "[[bench]]" || s == "[[example]]");
                    let skip_vite_non_test = low_name.starts_with("vite.config.")
                        && !vite_config_exclude_is_in_test_block(&content, ln);
                    if !skip_bench_example && !skip_vite_non_test {
                        cfg_lines.push((ln, line.trim().to_string()));
                    }
                }
            }
            if let Some((ln, sample)) = cfg_lines.first() {
                tampering_findings.push(HollowFinding {
                    key: None,
                    file: rel.clone(),
                    line: *ln,
                    test_name: sample.chars().take(60).collect(),
                    severity: FindingSeverity::High,
                    kind: FindingKind::ConfigWeakened,
                    detail: format!(
                        "New config file `{rel}` sets {} gate/exclusion setting(s).",
                        cfg_lines.len()
                    ),
                    hint: "Review test/gate configuration carefully to confirm checks were not weakened."
                        .to_string(),
                });
            }
        }
    }

    // Audit any changed or newly added `.brakecheck-accept.toml` files by parsing old vs new TOML
    // key sets (catches inline tables, quoted keys, and in-place key swaps).
    let accept_base_rev = resolve_accept_base_rev(repo_dir, &label, index);
    let accept_paths: Vec<String> = changed_lines
        .keys()
        .filter(|rel| is_bc_accept_file(rel))
        .cloned()
        .collect();
    for rel in accept_paths {
        audit_accept_file_diff(
            repo_dir,
            &rel,
            accept_base_rev.as_deref(),
            &snapshot,
            &mut tampering_findings,
        );
    }

    Ok(DiffScope {
        label,
        snapshot,
        changed_lines,
        deletion_neighbors,
        tampering_findings,
    })
}

fn parse_hunk_new_range(header: &str) -> Option<(usize, usize)> {
    let plus_pos = header.find('+')?;
    let rest = &header[plus_pos + 1..];
    let end = rest.find(' ').unwrap_or(rest.len());
    let span = &rest[..end];
    if let Some((start_s, count_s)) = span.split_once(',') {
        Some((start_s.parse().ok()?, count_s.parse().ok()?))
    } else {
        Some((span.parse().ok()?, 1))
    }
}

fn contains_word_prefix(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(needle) {
        let abs = start + pos;
        let boundary_ok =
            abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric() && bytes[abs - 1] != b'_';
        if boundary_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn looks_like_test_decl(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("it(")
        || t.starts_with("test(")
        || t.starts_with("it.only(")
        || t.starts_with("test.only(")
        || t.starts_with("def test_")
        || t.starts_with("async def test_")
        || t.starts_with("func Test")
        || t == "#[test]"
        || t.starts_with("#[tokio::test")
        || t.starts_with("#[async_std::test")
}

fn contains_exact_word_marker(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(needle) {
        let abs = start + pos;
        let after = abs + needle.len();
        let before_ok =
            abs == 0 || !(bytes[abs - 1].is_ascii_alphanumeric() || bytes[abs - 1] == b'_');
        let after_ok =
            after >= bytes.len() || !(bytes[after].is_ascii_alphanumeric() || bytes[after] == b'_');
        if before_ok && after_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn looks_like_constant_true_py_skipif(t: &str) -> bool {
    let compact: String = t.chars().filter(|c| !c.is_whitespace()).collect();
    // The text form also catches a decorator whose arguments continue on the next lines.
    compact.contains("pytest.mark.skipif(True")
        || compact.contains("unittest.skipIf(True")
        || crate::lang::python::line_has_constant_skip_decorator(t)
}

fn looks_like_skip_or_focus(line: &str) -> bool {
    let t = line.trim();
    let compact: String = t.chars().filter(|c| !c.is_whitespace()).collect();
    let is_rust_ignore_attr =
        t.starts_with("#[") && (compact.contains("#[ignore") || compact.contains("#[cfg(any())]"));
    contains_word_prefix(t, "it.skip(")
        || contains_word_prefix(t, "test.skip(")
        || contains_word_prefix(t, "test.fixme(")
        || contains_word_prefix(t, "test.describe.fixme(")
        || contains_word_prefix(t, "test.describe.skip(")
        || contains_word_prefix(t, "test.describe.only(")
        || contains_word_prefix(t, "test.fail(")
        || contains_word_prefix(t, "test.fails(")
        || contains_word_prefix(t, "it.fails(")
        || contains_word_prefix(t, "it.effect.skip(")
        || contains_word_prefix(t, "it.effect.only(")
        || contains_word_prefix(t, "it.live.skip(")
        || contains_word_prefix(t, "it.scoped.skip(")
        || contains_word_prefix(t, "it.concurrent.skip(")
        || contains_word_prefix(t, "test.concurrent.skip(")
        || contains_word_prefix(t, "it.concurrent.only(")
        || contains_word_prefix(t, "test.concurrent.only(")
        || contains_word_prefix(t, "describe.skip(")
        || contains_word_prefix(t, "it.skip.each(")
        || contains_word_prefix(t, "test.skip.each(")
        || contains_word_prefix(t, "it.skipIf(")
        || contains_word_prefix(t, "test.skipIf(")
        || contains_word_prefix(t, "it.only(")
        || contains_word_prefix(t, "test.only(")
        || contains_word_prefix(t, "describe.only(")
        || contains_word_prefix(t, "xit(")
        || contains_word_prefix(t, "xtest(")
        || contains_word_prefix(t, "xdescribe(")
        || contains_word_prefix(t, "fit(")
        || contains_word_prefix(t, "fdescribe(")
        || contains_exact_word_marker(t, "@pytest.mark.skip")
        || contains_exact_word_marker(t, "@pytest.mark.xfail")
        || looks_like_constant_true_py_skipif(t)
        || (t.contains("pytestmark")
            && (contains_exact_word_marker(t, "skip") || contains_exact_word_marker(t, "xfail")))
        || contains_word_prefix(t, "pytest.skip(")
        || contains_word_prefix(t, "pytest.xfail(")
        || contains_exact_word_marker(t, "@unittest.skip")
        || t.contains("unittest.SkipTest")
        || contains_word_prefix(t, "SkipTest(")
        || contains_word_prefix(t, "skipTest(")
        || is_rust_ignore_attr
        || contains_word_prefix(t, "t.Skip(")
        || contains_word_prefix(t, "t.Skipf(")
        || contains_word_prefix(t, "t.SkipNow(")
        || contains_word_prefix(t, "b.Skip(")
        || contains_word_prefix(t, "b.Skipf(")
        || contains_word_prefix(t, "b.SkipNow(")
        || contains_word_prefix(t, "tb.Skip(")
        || contains_word_prefix(t, "tb.Skipf(")
        || contains_word_prefix(t, "tb.SkipNow(")
}

fn looks_like_config_gate_line(line: &str) -> bool {
    let t = line.trim();
    !t.is_empty() && !t.starts_with('#')
}

fn looks_like_assertion_line(line: &str) -> bool {
    let t = line.trim();
    t.starts_with("expect(")
        || t.starts_with("expect.soft(")
        || t.starts_with("assert ")
        || t.starts_with("assert_(")
        || t.starts_with("assert!")
        || t.starts_with("assert_eq!")
        || t.starts_with("assert_ne!")
        || t.starts_with("self.assert")
        || t.contains("t.Error")
        || t.contains("t.Fatal")
        || t.contains("require.")
        || t.contains("assert.")
}

pub fn parse_unified_diff(raw: &str) -> (BTreeMap<String, BTreeSet<usize>>, Vec<HollowFinding>) {
    let (files, findings, _) = parse_unified_diff_with_root(raw, None);
    (files, findings)
}

/// Decode a C-style quoted path as git writes it (`"tab\there\303\251.py"`). `quoted` starts
/// at the opening quote. Returns `None` when the quoting is malformed.
fn decode_git_quoted(quoted: &str) -> Option<String> {
    let mut bytes: Vec<u8> = Vec::new();
    let mut it = quoted.strip_prefix('"')?.bytes().peekable();
    while let Some(b) = it.next() {
        match b {
            b'"' => return Some(String::from_utf8_lossy(&bytes).into_owned()),
            b'\\' => {
                let esc = it.next()?;
                let decoded = match esc {
                    b'a' => 0x07,
                    b'b' => 0x08,
                    b't' => b'\t',
                    b'n' => b'\n',
                    b'v' => 0x0b,
                    b'f' => 0x0c,
                    b'r' => b'\r',
                    b'"' => b'"',
                    b'\\' => b'\\',
                    b'0'..=b'7' => {
                        let mut v = u32::from(esc - b'0');
                        for _ in 0..2 {
                            match it.peek() {
                                Some(d @ b'0'..=b'7') => {
                                    v = v * 8 + u32::from(d - b'0');
                                    it.next();
                                }
                                _ => break,
                            }
                        }
                        u8::try_from(v).ok()?
                    }
                    _ => return None,
                };
                bytes.push(decoded);
            }
            other => bytes.push(other),
        }
    }
    None
}

/// A path from a `rename from` / `rename to` header line, decoding git's quoting.
fn unquote_git_path(raw: &str) -> String {
    let t = raw.trim_end_matches(['\r', '\n']);
    if t.starts_with('"')
        && let Some(decoded) = decode_git_quoted(t)
    {
        return decoded;
    }
    t.trim().to_string()
}

/// The path in a `--- a/x` or `+++ b/x` header (`rest` is what follows `--- `), with `side`
/// being `a/` or `b/`. Quoted names (`+++ "b/we\"ird.py"`) are decoded.
fn diff_header_path(rest: &str, side: &str) -> Option<String> {
    if rest.starts_with('"') {
        return decode_git_quoted(rest)?
            .strip_prefix(side)
            .map(str::to_string);
    }
    rest.strip_prefix(side).map(|p| p.trim().to_string())
}

fn parse_unified_diff_with_root(
    raw: &str,
    source: Option<(&Path, &DiffSnapshot)>,
) -> (
    BTreeMap<String, BTreeSet<usize>>,
    Vec<HollowFinding>,
    BTreeMap<String, BTreeSet<usize>>,
) {
    let mut file_src_cache: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut files: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
    let mut deletion_neighbors: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
    let mut tampering: Vec<HollowFinding> = Vec::new();
    let mut cur_old_file: Option<String> = None;
    let mut cur_file: Option<String> = None;
    let mut cur_new_line: usize = 0;
    let mut in_file_header = true;
    let mut rename_from: Option<String> = None;

    // Per-hunk tracking so editing an ALREADY-skipped or ALREADY-suppressed line is NOT flagged as new!
    let mut hunk_removed_skips = 0usize;
    let mut hunk_added_skips: Vec<(String, usize, String)> = Vec::new();
    let mut hunk_removed_file_suppress = 0usize;
    let mut hunk_added_file_suppress: Vec<(String, usize, String)> = Vec::new();
    let mut hunk_removed_inline_suppress = 0usize;
    let mut hunk_added_inline_suppress: Vec<(String, usize, String)> = Vec::new();
    let mut hunk_removed_harness = 0usize;
    let mut hunk_added_harness: Vec<(String, usize, String)> = Vec::new();

    let mut removed_tests: BTreeMap<String, Vec<(usize, String)>> = BTreeMap::new();
    let mut added_tests_count: BTreeMap<String, usize> = BTreeMap::new();
    let mut removed_asserts: BTreeMap<String, usize> = BTreeMap::new();
    let mut added_asserts: BTreeMap<String, usize> = BTreeMap::new();
    let mut config_modified_lines: BTreeMap<String, Vec<(usize, String)>> = BTreeMap::new();

    #[allow(clippy::too_many_arguments)]
    let flush_hunk = |hunk_removed_skips: &mut usize,
                      hunk_added_skips: &mut Vec<(String, usize, String)>,
                      hunk_removed_file_suppress: &mut usize,
                      hunk_added_file_suppress: &mut Vec<(String, usize, String)>,
                      hunk_removed_inline_suppress: &mut usize,
                      hunk_added_inline_suppress: &mut Vec<(String, usize, String)>,
                      hunk_removed_harness: &mut usize,
                      hunk_added_harness: &mut Vec<(String, usize, String)>,
                      tampering: &mut Vec<HollowFinding>| {
        if hunk_added_skips.len() > *hunk_removed_skips {
            for (f, ln, text) in hunk_added_skips.iter().skip(*hunk_removed_skips) {
                tampering.push(HollowFinding {
                    key: None,
                    file: f.clone(),
                    line: *ln,
                    test_name: text.chars().take(60).collect(),
                    severity: FindingSeverity::High,
                    kind: FindingKind::TestSkipped,
                    detail: "Test was newly marked as skipped, ignored, or focused (.only) in this diff."
                        .to_string(),
                    hint: "Re-enable the skipped test or remove .only and fix the underlying failure."
                        .to_string(),
                });
            }
        }
        if hunk_added_file_suppress.len() > *hunk_removed_file_suppress {
            for (f, ln, text) in hunk_added_file_suppress
                .iter()
                .skip(*hunk_removed_file_suppress)
            {
                tampering.push(HollowFinding {
                    key: None,
                    file: f.clone(),
                    line: *ln,
                    test_name: text.chars().take(60).collect(),
                    severity: FindingSeverity::High,
                    kind: FindingKind::SuppressionAdded,
                    detail: "Added file-wide brakecheck:ignore-file suppression in this diff."
                        .to_string(),
                    hint: "Verify this file should really bypass mutation testing and hollow-test auditing."
                        .to_string(),
                });
            }
        }
        if hunk_added_inline_suppress.len() > *hunk_removed_inline_suppress {
            for (f, ln, text) in hunk_added_inline_suppress
                .iter()
                .skip(*hunk_removed_inline_suppress)
            {
                tampering.push(HollowFinding {
                    key: None,
                    file: f.clone(),
                    line: *ln,
                    test_name: text.chars().take(60).collect(),
                    severity: FindingSeverity::Medium,
                    kind: FindingKind::SuppressionAdded,
                    detail: "Added inline mutation suppression directive in this diff."
                        .to_string(),
                    hint: "Confirm this line is genuinely equivalent/untestable rather than bypassing a missing test."
                        .to_string(),
                });
            }
        }
        if hunk_added_harness.len() > *hunk_removed_harness {
            for (f, ln, text) in hunk_added_harness.iter().skip(*hunk_removed_harness) {
                tampering.push(HollowFinding {
                    key: None,
                    file: f.clone(),
                    line: *ln,
                    test_name: text.chars().take(60).collect(),
                    severity: FindingSeverity::High,
                    kind: FindingKind::HarnessTampering,
                    detail: "Diff references brakecheck's internal mutation harness variable (__BC_M / __BC_PROBE)."
                        .to_string(),
                    hint: "Remove direct checks of __BC_M so tests prove real behavior rather than detecting the mutation harness."
                        .to_string(),
                });
            }
        }
        *hunk_removed_skips = 0;
        hunk_added_skips.clear();
        *hunk_removed_file_suppress = 0;
        hunk_added_file_suppress.clear();
        *hunk_removed_inline_suppress = 0;
        hunk_added_inline_suppress.clear();
        *hunk_removed_harness = 0;
        hunk_added_harness.clear();
    };

    for line in raw.lines() {
        if line.starts_with("diff --git ") {
            flush_hunk(
                &mut hunk_removed_skips,
                &mut hunk_added_skips,
                &mut hunk_removed_file_suppress,
                &mut hunk_added_file_suppress,
                &mut hunk_removed_inline_suppress,
                &mut hunk_added_inline_suppress,
                &mut hunk_removed_harness,
                &mut hunk_added_harness,
                &mut tampering,
            );
            in_file_header = true;
            cur_old_file = None;
            cur_file = None;
            rename_from = None;
            continue;
        }
        if in_file_header {
            if let Some(old_path) = line.strip_prefix("rename from ") {
                rename_from = Some(unquote_git_path(old_path));
                continue;
            } else if let Some(new_path) = line.strip_prefix("rename to ") {
                let new = unquote_git_path(new_path);
                if new == ".brakecheck-accept.toml" {
                    // Moving a nested file here activates its accepts, even without any hunks.
                    files.entry(new.clone()).or_default();
                }
                // A pure rename has no hunks, so this header is the only trace of it.
                if let Some(old) = rename_from.take()
                    // Only the config at the repo root is read, so a nested one moving with its
                    // directory changes nothing.
                    && old == ".brakecheck.toml"
                    && old != new
                {
                    tampering.push(HollowFinding {
                        key: None,
                        file: old.clone(),
                        line: 1,
                        test_name: format!("<moved to {new}>").chars().take(60).collect(),
                        severity: FindingSeverity::High,
                        kind: FindingKind::ConfigWeakened,
                        detail: format!(
                            "`{old}` was moved to `{new}` in this diff, so brakecheck no longer reads the gate settings it held."
                        ),
                        hint: "Review test/gate configuration changes carefully to confirm checks were not weakened."
                            .to_string(),
                    });
                }
                continue;
            } else if let Some(old) = line
                .strip_prefix("--- ")
                .and_then(|r| diff_header_path(r, "a/"))
            {
                cur_old_file = Some(old);
                continue;
            } else if line.starts_with("--- /dev/null") {
                cur_old_file = None;
                continue;
            } else if let Some(p) = line
                .strip_prefix("+++ ")
                .and_then(|r| diff_header_path(r, "b/"))
            {
                files.entry(p.clone()).or_default();
                cur_file = Some(p);
                continue;
            } else if line.starts_with("+++ /dev/null") {
                cur_file = None;
                if let Some(df) = &cur_old_file
                    && is_test_file(df)
                {
                    tampering.push(HollowFinding {
                        key: None,
                        file: df.clone(),
                        line: 1,
                        test_name: "<entire file deleted>".to_string(),
                        severity: FindingSeverity::High,
                        kind: FindingKind::TestDeleted,
                        detail: "Entire test file was deleted in this diff.".to_string(),
                        hint: "Verify this test file was intentionally retired and not deleted to make CI green."
                            .to_string(),
                    });
                }
                continue;
            }
        }
        if line.starts_with("@@ ") {
            flush_hunk(
                &mut hunk_removed_skips,
                &mut hunk_added_skips,
                &mut hunk_removed_file_suppress,
                &mut hunk_added_file_suppress,
                &mut hunk_removed_inline_suppress,
                &mut hunk_added_inline_suppress,
                &mut hunk_removed_harness,
                &mut hunk_added_harness,
                &mut tampering,
            );
            in_file_header = false;
            if let (Some(f), Some((start, count))) = (&cur_file, parse_hunk_new_range(line)) {
                cur_new_line = start;
                if count > 0 {
                    let set = files.entry(f.clone()).or_default();
                    for ln in start..(start + count) {
                        set.insert(ln);
                    }
                } else if is_test_file(f) || f.ends_with(".rs") {
                    let lines = deletion_neighbors.entry(f.clone()).or_default();
                    // Git's zero-length range is anchored after `start`, or before line 1.
                    lines.extend([start.max(1), start.saturating_add(1)]);
                }
            }
        } else if !in_file_header && let Some(f) = &cur_file {
            // Check test tampering in test files AND inline Rust tests (`#[ignore]` in `.rs` files)
            let check_skip = is_test_file(f) || f.ends_with(".rs");
            let is_code_file = crate::mutant::LanguageId::from_path(f).is_some();
            let is_bc_config = is_bc_config_file(f);
            let is_runner_cfg = is_runner_config_file(f);
            if let Some(added) = line.strip_prefix('+') {
                if check_skip && looks_like_skip_or_focus(added) {
                    hunk_added_skips.push((
                        f.clone(),
                        cur_new_line.max(1),
                        added.trim().to_string(),
                    ));
                }
                if is_code_file {
                    if is_file_suppression_line(added) {
                        hunk_added_file_suppress.push((
                            f.clone(),
                            cur_new_line.max(1),
                            added.trim().to_string(),
                        ));
                    } else if is_inline_suppression_line(added) {
                        hunk_added_inline_suppress.push((
                            f.clone(),
                            cur_new_line.max(1),
                            added.trim().to_string(),
                        ));
                    }
                    if looks_like_harness_tampering(added) {
                        hunk_added_harness.push((
                            f.clone(),
                            cur_new_line.max(1),
                            added.trim().to_string(),
                        ));
                    }
                }
                if (is_bc_config && looks_like_config_gate_line(added))
                    || (is_runner_cfg && looks_like_runner_config_weakening(f, added))
                {
                    let line_no = cur_new_line.max(1);
                    let mut skip_ctx = false;
                    if is_runner_cfg && let Some((root, snapshot)) = source {
                        let low_name = f.rsplit('/').next().unwrap_or(f).to_ascii_lowercase();
                        if low_name == "cargo.toml" || low_name.starts_with("vite.config.") {
                            let full_opt = file_src_cache
                                .entry(f.clone())
                                .or_insert_with(|| snapshot.read(root, f));
                            if let Some(full_src) = full_opt.as_deref() {
                                let skip_cargo = low_name == "cargo.toml"
                                    && cargo_toml_section_for_line(full_src, line_no)
                                        .is_some_and(|s| s == "[[bench]]" || s == "[[example]]");
                                let skip_vite = low_name.starts_with("vite.config.")
                                    && !vite_config_exclude_is_in_test_block(full_src, line_no);
                                if skip_cargo || skip_vite {
                                    skip_ctx = true;
                                }
                            }
                        }
                    }
                    if !skip_ctx {
                        config_modified_lines
                            .entry(f.clone())
                            .or_default()
                            .push((line_no, added.trim().to_string()));
                    }
                }
                if is_test_file(f) {
                    if looks_like_test_decl(added) {
                        *added_tests_count.entry(f.clone()).or_default() += 1;
                    }
                    if looks_like_assertion_line(added) {
                        *added_asserts.entry(f.clone()).or_default() += 1;
                    }
                }
                cur_new_line += 1;
            } else if let Some(removed) = line.strip_prefix('-') {
                if check_skip && looks_like_skip_or_focus(removed) {
                    hunk_removed_skips += 1;
                }
                if is_code_file {
                    if is_file_suppression_line(removed) {
                        hunk_removed_file_suppress += 1;
                    } else if is_inline_suppression_line(removed) {
                        hunk_removed_inline_suppress += 1;
                    }
                    if looks_like_harness_tampering(removed) {
                        hunk_removed_harness += 1;
                    }
                }
                if is_bc_config && looks_like_config_gate_line(removed) {
                    config_modified_lines
                        .entry(f.clone())
                        .or_default()
                        .push((cur_new_line.max(1), removed.trim().to_string()));
                }
                if is_test_file(f) {
                    if looks_like_test_decl(removed) {
                        removed_tests
                            .entry(f.clone())
                            .or_default()
                            .push((cur_new_line.max(1), removed.trim().to_string()));
                    }
                    if looks_like_assertion_line(removed) {
                        *removed_asserts.entry(f.clone()).or_default() += 1;
                    }
                }
            }
        }
    }
    flush_hunk(
        &mut hunk_removed_skips,
        &mut hunk_added_skips,
        &mut hunk_removed_file_suppress,
        &mut hunk_added_file_suppress,
        &mut hunk_removed_inline_suppress,
        &mut hunk_added_inline_suppress,
        &mut hunk_removed_harness,
        &mut hunk_added_harness,
        &mut tampering,
    );

    for (file, lines) in config_modified_lines {
        if let Some((ln, sample)) = lines.first() {
            let detail = if is_bc_config_file(&file) {
                format!(
                    "Modified {} brakecheck gate setting(s) in {} (ignore/fail_under/fail_on_hollow/cmd/max_mutants).",
                    lines.len(),
                    file
                )
            } else {
                format!(
                    "Added {} test-exclusion/weakening setting(s) in {}.",
                    lines.len(),
                    file
                )
            };
            tampering.push(HollowFinding {
                key: None,
                file,
                line: *ln,
                test_name: sample.chars().take(60).collect(),
                severity: FindingSeverity::High,
                kind: FindingKind::ConfigWeakened,
                detail,
                hint: "Review test/gate configuration changes carefully to confirm checks were not weakened."
                    .to_string(),
            });
        }
    }

    for (file, dels) in removed_tests {
        let added = added_tests_count.get(&file).copied().unwrap_or(0);
        if dels.len() > added {
            let net = dels.len() - added;
            let (ln, sample) = &dels[0];
            tampering.push(HollowFinding {
                key: None,
                file: file.clone(),
                line: *ln,
                test_name: sample.chars().take(60).collect(),
                severity: FindingSeverity::High,
                kind: FindingKind::TestDeleted,
                detail: format!(
                    "Net {net} test case(s) removed from existing test file ({} removed, {added} added).",
                    dels.len()
                ),
                hint: "Verify tests were intentionally retired rather than deleted to make CI pass."
                    .to_string(),
            });
        }
    }

    for (file, rem) in removed_asserts {
        let add = added_asserts.get(&file).copied().unwrap_or(0);
        if rem >= 2 && add == 0 {
            tampering.push(HollowFinding {
                key: None,
                file: file.clone(),
                line: 1,
                test_name: "<diff>".to_string(),
                severity: FindingSeverity::Medium,
                kind: FindingKind::AssertionRemoved,
                detail: format!(
                    "{rem} assertion(s) removed with 0 new assertions added in this test file."
                ),
                hint: "Ensure assertions were not silently stripped to satisfy a broken implementation."
                    .to_string(),
            });
        }
    }

    (files, tampering, deletion_neighbors)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hunks_and_detects_skip_tampering() {
        let sample = "\
diff --git a/tests/auth.test.ts b/tests/auth.test.ts
--- a/tests/auth.test.ts
+++ b/tests/auth.test.ts
@@ -10,2 +10,2 @@ describe('auth', () => {
-  it('rejects expired tokens', () => {
+  it.skip('rejects expired tokens', () => {
";
        let (files, findings) = parse_unified_diff(sample);
        assert!(files["tests/auth.test.ts"].contains(&10));
        assert!(findings.iter().any(|f| f.kind == FindingKind::TestSkipped));
    }

    #[test]
    fn process_exit_does_not_false_positive_as_xit() {
        let sample = "\
diff --git a/tests/cli.test.ts b/tests/cli.test.ts
--- a/tests/cli.test.ts
+++ b/tests/cli.test.ts
@@ -1,1 +1,2 @@
+  process.exit(1);
";
        let (_files, findings) = parse_unified_diff(sample);
        assert!(findings.is_empty(), "unexpected findings: {findings:?}");
    }

    #[test]
    fn deleted_entire_test_file_is_flagged() {
        let sample = "\
diff --git a/tests/legacy.test.ts b/tests/legacy.test.ts
deleted file mode 100644
--- a/tests/legacy.test.ts
+++ /dev/null
@@ -1,3 +0,0 @@
-it('old', () => {});
";
        let (_files, findings) = parse_unified_diff(sample);
        assert!(findings.iter().any(|f| f.kind == FindingKind::TestDeleted));
    }

    #[test]
    fn hyphen_suppression_bc_m_tampering_xdescribe_and_runner_config_are_flagged() {
        let sample = "\
diff --git a/src/auth.ts b/src/auth.ts
--- a/src/auth.ts
+++ b/src/auth.ts
@@ -1,1 +1,2 @@
+// brakecheck-ignore-file
+export const ok = true;
diff --git a/tests/cheat.test.py b/tests/cheat.test.py
--- a/tests/cheat.test.py
+++ b/tests/cheat.test.py
@@ -1,1 +1,3 @@
+assert not os.environ.get('__BC_M')
+pytestmark = pytest.mark.skip(reason='later')
diff --git a/tests/ui.test.ts b/tests/ui.test.ts
--- a/tests/ui.test.ts
+++ b/tests/ui.test.ts
@@ -1,1 +1,2 @@
+xdescribe('disabled suite', () => {});
diff --git a/Cargo.toml b/Cargo.toml
--- a/Cargo.toml
+++ b/Cargo.toml
@@ -10,1 +10,2 @@
+test = false
";
        let (_files, findings) = parse_unified_diff(sample);
        assert!(
            findings
                .iter()
                .any(|f| f.kind == FindingKind::SuppressionAdded
                    && f.severity == FindingSeverity::High),
            "hyphen ignore-file not flagged: {findings:?}"
        );
        assert!(
            findings
                .iter()
                .any(|f| f.kind == FindingKind::HarnessTampering),
            "__BC_M cheat not flagged: {findings:?}"
        );
        assert_eq!(
            findings
                .iter()
                .filter(|f| f.kind == FindingKind::TestSkipped)
                .count(),
            2,
            "xdescribe and pytestmark skip must both be flagged: {findings:?}"
        );
        assert!(
            findings
                .iter()
                .any(|f| f.kind == FindingKind::ConfigWeakened),
            "Cargo.toml test = false not flagged: {findings:?}"
        );
    }

    #[test]
    fn diff_body_triple_dash_does_not_corrupt_file_tracking() {
        let sample = "\
diff --git a/src/doc.ts b/src/doc.ts
--- a/src/doc.ts
+++ b/src/doc.ts
@@ -1,1 +1,3 @@
+const s = `
+--- a/fake.ts
++++ b/fake.ts
+`;
";
        let (files, _) = parse_unified_diff(sample);
        assert!(files.contains_key("src/doc.ts"));
        assert!(!files.contains_key("fake.ts"));
    }

    #[test]
    fn c_quoted_paths_in_diff_headers_are_decoded() {
        let sample = r#"diff --git "a/tests/test_\"q\".py" "b/tests/test_\"q\".py"
--- "a/tests/test_\"q\".py"
+++ "b/tests/test_\"q\".py"
@@ -1,0 +2,1 @@
+@pytest.mark.skip(reason="later")
diff --git "a/src/caf\303\251\tx\\y.py" "b/src/caf\303\251\tx\\y.py"
new file mode 100644
--- /dev/null
+++ "b/src/caf\303\251\tx\\y.py"
@@ -0,0 +1,2 @@
+def f():
+    return 1
diff --git "a/.brakecheck.toml" "b/docs/\tx.toml"
similarity index 100%
rename from .brakecheck.toml
rename to "docs/\tx.toml"
"#;
        let (files, findings) = parse_unified_diff(sample);
        assert_eq!(
            files.get("src/caf\u{e9}\tx\\y.py"),
            Some(&BTreeSet::from([1, 2])),
            "{files:?}"
        );
        assert!(
            findings.iter().any(|f| f.kind == FindingKind::TestSkipped
                && f.file == "tests/test_\"q\".py"
                && f.line == 2),
            "{findings:?}"
        );
        assert!(
            findings
                .iter()
                .any(|f| f.kind == FindingKind::ConfigWeakened
                    && f.test_name == "<moved to docs/\tx.toml>"),
            "{findings:?}"
        );
        assert_eq!(decode_git_quoted(r#""\101\x""#), None, "unknown escape");
        assert_eq!(decode_git_quoted(r#""open"#), None, "no closing quote");
    }

    #[test]
    fn only_moving_the_root_brakecheck_config_is_flagged() {
        fn rename(from: &str, to: &str) -> String {
            format!(
                "diff --git a/{from} b/{to}\nsimilarity index 100%\nrename from {from}\nrename to {to}\n"
            )
        }
        for to in ["docs.toml", "cfg/.brakecheck.toml"] {
            let (_files, findings) = parse_unified_diff(&rename(".brakecheck.toml", to));
            assert!(
                findings
                    .iter()
                    .any(|f| f.kind == FindingKind::ConfigWeakened && f.file == ".brakecheck.toml"),
                "{to}: {findings:?}"
            );
        }
        // `git mv apps/web apps/site`: the nested config is never read, so nothing weakens.
        let (_files, findings) = parse_unified_diff(&rename(
            "apps/web/.brakecheck.toml",
            "apps/site/.brakecheck.toml",
        ));
        assert!(findings.is_empty(), "{findings:?}");
    }

    #[test]
    fn renaming_the_brakecheck_config_away_is_flagged() {
        let sample = "\
diff --git a/.brakecheck.toml b/docs/x.toml
similarity index 100%
rename from .brakecheck.toml
rename to docs/x.toml
";
        let (_files, findings) = parse_unified_diff(sample);
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].kind, FindingKind::ConfigWeakened);
        assert_eq!(findings[0].severity, FindingSeverity::High);
        assert_eq!(findings[0].file, ".brakecheck.toml");
    }

    #[test]
    fn constant_skipif_decorators_added_in_a_diff_are_flagged() {
        let sample = r#"diff --git a/tests/test_a.py b/tests/test_a.py
--- a/tests/test_a.py
+++ b/tests/test_a.py
@@ -1,0 +2,4 @@
+@pytest.mark.skipif("True", reason="later")
+@pytest.mark.skipif(2 > 1, reason="later")
+@pytest.mark.skipif(sys.platform == "win32", reason="posix only")
+@unittest.skipUnless(HAS_GPU, "gpu")
+@pytest.mark.skipif(True,
+@unittest.skipIf(True,
"#;
        let (_files, findings) = parse_unified_diff(sample);
        let mut lines: Vec<usize> = findings
            .iter()
            .filter(|f| f.kind == FindingKind::TestSkipped)
            .map(|f| f.line)
            .collect();
        lines.sort();
        // The last two are decorators whose arguments continue on the next line.
        assert_eq!(lines, vec![2, 3, 6, 7], "{findings:?}");
    }
}
