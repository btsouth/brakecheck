use crate::hollow::{FindingKind, FindingSeverity, HollowFinding};
use crate::lang::{
    GENERATED_HEADER_LINES, is_file_suppression_line, is_generated_marker_line, is_generated_path,
    is_inline_suppression_line,
};
use crate::mutant::LanguageId;
use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone)]
pub struct DiffScope {
    pub label: String,
    /// Relative path (from git repo root) -> 1-based changed/added line numbers in the current file.
    pub changed_lines: BTreeMap<String, BTreeSet<usize>>,
    /// Test-tampering findings detected directly from removed/added lines in test/config diffs.
    pub tampering_findings: Vec<HollowFinding>,
    /// Set when the diff runs from a base revision to a commit and itself changes
    /// `.brakecheck.toml`: the revision to read gate settings from, so a change cannot
    /// loosen the rules it is judged by.
    pub config_base_rev: Option<String>,
    /// Notes about how the scope was picked, for the report.
    pub warnings: Vec<String>,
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
        // Rust `tests.rs` modules (`#[cfg(test)] mod tests;`) and Django `tests.py`
        || lower == "tests.rs"
        || lower.ends_with("/tests.rs")
        || lower == "tests.py"
        || lower.ends_with("/tests.py")
        // Deno `foo_test.ts`
        || [
            "_test.ts", "_test.tsx", "_test.mts", "_test.cts", "_test.js", "_test.jsx", "_test.mjs",
            "_test.cjs",
        ]
        .iter()
        .any(|suffix| lower.ends_with(suffix))
}

/// Whether the default test runner for the file's language collects it by name: pytest
/// `test_*.py` / `*_test.py` (and Django `tests.py`), Go `*_test.go`, Jest/Vitest `.test.` /
/// `.spec.` / `__tests__/`. `None` for languages whose runner does not select files by name.
fn matches_runner_file_pattern(rel_path: &str) -> Option<bool> {
    use crate::mutant::LanguageId;
    let lower = rel_path.to_ascii_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower);
    match LanguageId::from_path(rel_path)? {
        LanguageId::Python => Some(
            (name.starts_with("test_") && name.ends_with(".py"))
                || name.ends_with("_test.py")
                || name == "tests.py",
        ),
        LanguageId::Go => Some(name.ends_with("_test.go")),
        LanguageId::Rust => None,
        _ => Some(
            name.contains(".test.")
                || name.contains(".spec.")
                // Deno `foo_test.ts`
                || name.contains("_test.")
                || lower.starts_with("__tests__/")
                || lower.contains("/__tests__/"),
        ),
    }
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
    // `-z` keeps names unquoted, so `tab\there.py` stays one name.
    git_cmd(
        repo_dir,
        &["ls-files", "-z", "--others", "--exclude-standard"],
    )
    .ok()
    .filter(|o| o.status.success())
    .map(|o| {
        let mut tagged: BTreeMap<String, bool> = BTreeMap::new();
        String::from_utf8_lossy(&o.stdout)
            .split('\0')
            .filter(|l| !l.is_empty() && !in_cache_dir(repo_dir, l, &mut tagged))
            .map(str::to_string)
            .collect()
    })
    .unwrap_or_default()
}

/// True when a directory above `rel` holds a `CACHEDIR.TAG`: build output such as a Cargo
/// target directory that `.gitignore` happens not to cover. Its files are not part of the change.
fn in_cache_dir(repo_dir: &Path, rel: &str, tagged: &mut BTreeMap<String, bool>) -> bool {
    let mut dir = rel;
    while let Some(idx) = dir.rfind('/') {
        dir = &dir[..idx];
        let is_tagged = *tagged
            .entry(dir.to_string())
            .or_insert_with(|| repo_dir.join(dir).join("CACHEDIR.TAG").is_file());
        if is_tagged {
            return true;
        }
    }
    false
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
    // `git_cmd` sets `core.quotePath=false`, so non-ASCII names arrive as-is; names with `"`,
    // `\`, tabs or newlines are still C-quoted, which the header parser decodes.
    let mut args = vec![
        "diff",
        "--no-ext-diff",
        "--no-color",
        "-M",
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

/// Content of `rel` at `rev`, or `None` when the file does not exist there.
pub fn read_file_at_rev(repo_dir: &Path, rev: &str, rel: &str) -> Option<String> {
    read_git_blob(repo_dir, &format!("{rev}:{rel}"))
}

/// Where the new side of a diff lives, so file content can be read with matching line numbers.
#[derive(Debug, Clone)]
enum NewSide {
    Worktree,
    Index,
    Rev(String),
}

impl NewSide {
    /// `a..b` and `a...b` end at commit `b` (or `HEAD`); a single ref diffs against the working tree.
    fn of_range(range: &str) -> Self {
        let right = range
            .split_once("...")
            .or_else(|| range.split_once(".."))
            .map(|(_, r)| r.trim());
        match right {
            Some("") => Self::Rev("HEAD".to_string()),
            Some(r) => Self::Rev(r.to_string()),
            None => Self::Worktree,
        }
    }

    fn read(&self, repo_dir: &Path, rel: &str) -> Option<String> {
        match self {
            Self::Worktree => std::fs::read_to_string(repo_dir.join(rel)).ok(),
            Self::Index => read_git_blob(repo_dir, &format!(":{rel}")),
            Self::Rev(rev) => read_git_blob(repo_dir, &format!("{rev}:{rel}")),
        }
    }
}

fn read_git_blob(repo_dir: &Path, spec: &str) -> Option<String> {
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
    staged: bool,
    tampering_findings: &mut Vec<HollowFinding>,
) {
    let new_raw = if staged {
        read_git_blob(repo_dir, &format!(":{rel}"))
    } else {
        std::fs::read_to_string(repo_dir.join(rel)).ok()
    };
    let Some(new_raw) = new_raw else {
        return;
    };
    let new_parsed = match toml::from_str::<crate::config::AcceptedSurvivorsFile>(&new_raw) {
        Ok(f) => f,
        Err(e) => {
            tampering_findings.push(HollowFinding {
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

    let old_keys: BTreeSet<String> = base_rev
        .and_then(|rev| read_git_blob(repo_dir, &format!("{rev}:{rel}")))
        .and_then(|raw| toml::from_str::<crate::config::AcceptedSurvivorsFile>(&raw).ok())
        .map(|f| {
            f.accept
                .into_iter()
                .map(|e| e.key.trim().to_ascii_lowercase())
                .filter(|k| !k.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let mut seen_new = BTreeSet::new();
    for entry in &new_parsed.accept {
        let k = entry.key.trim().to_ascii_lowercase();
        if k.is_empty() || old_keys.contains(&k) || !seen_new.insert(k.clone()) {
            continue;
        }
        let has_reason = !entry.reason.trim().is_empty();
        let line_no = new_raw
            .lines()
            .enumerate()
            .find(|(_, l)| l.to_ascii_lowercase().contains(&k))
            .map(|(i, _)| i + 1)
            .unwrap_or(1);
        tampering_findings.push(HollowFinding {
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

/// A chosen diff: its text plus what later stages need to know about its two sides.
struct SelectedDiff {
    label: String,
    raw_diff: String,
    include_untracked: bool,
    new_side: NewSide,
    /// Revision the diff is measured from, when there is one.
    base_rev: Option<String>,
    /// True when the diff runs from a base revision to a commit (a branch or PR range), so gate
    /// settings changed inside it must come from `base_rev` instead.
    trust_base_config: bool,
    /// Notes about how the scope was picked, for the report.
    warnings: Vec<String>,
}

impl SelectedDiff {
    fn range(repo_dir: &Path, range: String, raw_diff: String) -> Self {
        let new_side = NewSide::of_range(&range);
        let base_rev = resolve_accept_base_rev(repo_dir, &range, false);
        let trust_base_config = matches!(new_side, NewSide::Rev(_)) && base_rev.is_some();
        Self {
            label: range,
            raw_diff,
            include_untracked: false,
            new_side,
            base_rev,
            trust_base_config,
            warnings: Vec::new(),
        }
    }

    fn working_tree(repo_dir: &Path, label: &str, raw_diff: String) -> Self {
        Self {
            label: label.to_string(),
            raw_diff,
            include_untracked: true,
            new_side: NewSide::Worktree,
            base_rev: git_ref_exists(repo_dir, "HEAD").then(|| "HEAD".to_string()),
            trust_base_config: false,
            warnings: Vec::new(),
        }
    }
}

fn is_gate_relevant_path(rel: &str) -> bool {
    crate::mutant::LanguageId::from_path(rel).is_some()
        || is_bc_config_file(rel)
        || is_bc_accept_file(rel)
        || is_runner_config_file(rel)
}

/// True when the working tree holds uncommitted changes to code or test/gate config. Notes,
/// lockfiles and other unrelated files do not count, so they cannot change which diff is checked.
fn has_relevant_uncommitted_changes(repo_dir: &Path) -> bool {
    // NUL-separated names are never quoted, so `say "hi".py` is not read as `"say \"hi\".py"`.
    let tracked = git_cmd(repo_dir, &["diff", "--name-only", "-z", "HEAD"])
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .split('\0')
                .any(|l| !l.is_empty() && is_gate_relevant_path(l))
        })
        // If git cannot tell, assume there is work to check.
        .unwrap_or(true);
    tracked
        || list_untracked_files(repo_dir)
            .iter()
            .any(|rel| is_gate_relevant_path(rel))
}

fn merge_base(repo_dir: &Path, left: &str, right: &str) -> Option<String> {
    // A failed `git merge-base` prints nothing, so an empty result covers that case too.
    let out = git_cmd(repo_dir, &["merge-base", left, right]).ok()?;
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!sha.is_empty()).then_some(sha)
}

/// Pick the diff to check. Explicit CLI scope always wins, in this order:
/// 1. A positional range, `--staged`, `--uncommitted`.
/// 2. In GitHub Actions PRs (`GITHUB_BASE_REF`), `origin/<base>...HEAD`.
/// 3. `base` from `.brakecheck.toml` (or origin/main, main, origin/master, master): the branch's
///    commits since that base, plus any uncommitted code/config changes on top of them.
/// 4. With no branch commits: uncommitted changes, else `HEAD~1..HEAD` (failing clearly on
///    shallow clones instead of diffing the whole repo).
fn select_diff(
    repo_dir: &Path,
    explicit_range: Option<&str>,
    staged: bool,
    uncommitted: bool,
    config_base: Option<&str>,
) -> Result<SelectedDiff> {
    if let Some(range) = explicit_range {
        validate_git_range(range)?;
        let raw = run_git_diff_checked(repo_dir, &["--end-of-options", range])?;
        return Ok(SelectedDiff::range(repo_dir, range.to_string(), raw));
    }
    if staged {
        return Ok(SelectedDiff {
            label: "staged".to_string(),
            raw_diff: run_git_diff_checked(repo_dir, &["--cached"])?,
            include_untracked: false,
            new_side: NewSide::Index,
            base_rev: git_ref_exists(repo_dir, "HEAD").then(|| "HEAD".to_string()),
            trust_base_config: false,
            warnings: Vec::new(),
        });
    }
    if uncommitted {
        let raw = if git_ref_exists(repo_dir, "HEAD") {
            run_git_diff_checked(repo_dir, &["HEAD"])?
        } else {
            run_git_diff_checked(repo_dir, &[])?
        };
        return Ok(SelectedDiff::working_tree(repo_dir, "uncommitted", raw));
    }

    // In CI PR environments the PR's own base wins over `base` in a config file the PR can edit.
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
        let raw = run_git_diff_checked(repo_dir, &[&range])?;
        return Ok(SelectedDiff::range(repo_dir, range, raw));
    }

    // `base` comes from a file the diff itself can edit. When this branch (measured from the
    // default base) changes `.brakecheck.toml`, the merge base's `base` is used instead, so a
    // branch cannot point the gate at its own last commit.
    let mut warnings: Vec<String> = Vec::new();
    let mut config_base = config_base;
    let default_base = DEFAULT_BASES
        .iter()
        .copied()
        .find(|c| git_ref_exists(repo_dir, c));
    let trusted_base: Option<String>;
    if let Some(candidate) = default_base
        && let Some(mb) = merge_base(repo_dir, candidate, "HEAD")
        && config_changed_between(repo_dir, &mb, "HEAD")
    {
        trusted_base = read_file_at_rev(repo_dir, &mb, crate::config::FileConfig::FILENAME)
            .and_then(|raw| toml::from_str::<crate::config::FileConfig>(&raw).ok())
            .and_then(|fc| fc.base);
        if trusted_base.as_deref() != config_base {
            warnings.push(branch_config_base_note(
                config_base,
                trusted_base.as_deref(),
            ));
        }
        config_base = trusted_base.as_deref();
    }

    // `base = "a..b"` in the config is a complete range, not a branch base. One whose diff is
    // empty is ignored and the default base is used.
    if let Some(range) = config_base.filter(|b| b.contains("..")) {
        validate_git_range(range)?;
        let raw = run_git_diff_checked(repo_dir, &["--end-of-options", range])?;
        if !raw.trim().is_empty() {
            let mut sel = SelectedDiff::range(repo_dir, range.to_string(), raw);
            sel.warnings = warnings;
            return Ok(sel);
        }
        warnings.push(empty_config_base_note(range));
        config_base = None;
    }

    if !git_ref_exists(repo_dir, "HEAD") {
        anyhow::bail!("repository has no commits yet; pass --staged or --uncommitted");
    }

    // A configured base at or past HEAD (`base = "develop"` while on develop) means this branch
    // has no commits of its own. That is not a reason to fall back to another base, which could
    // be far behind: check the uncommitted work, or else the last commit.
    let mut base_covers_head: Option<String> = None;
    if let Some(base) = config_base {
        validate_git_range(base)?;
        if config_base_covers_head(repo_dir, base) {
            warnings.push(base_covers_head_note(base));
            base_covers_head = Some(base.to_string());
            config_base = None;
        }
    }
    for w in &warnings {
        eprintln!("brakecheck: note: {w}");
    }

    // Commits on this branch since its base.
    let mut branch: Option<(String, String, String)> = None;
    if let Some(base) = config_base {
        let range = format!("{base}...HEAD");
        let txt = run_git_diff_checked(repo_dir, &["--end-of-options", &range])?;
        branch = Some((base.to_string(), range, txt));
    } else if base_covers_head.is_none() {
        for candidate in DEFAULT_BASES {
            if git_ref_exists(repo_dir, candidate) {
                let range = format!("{candidate}...HEAD");
                if let Ok(txt) = run_git_diff_checked(repo_dir, &[&range])
                    && !txt.trim().is_empty()
                {
                    branch = Some((candidate.to_string(), range, txt));
                    break;
                }
            }
        }
    }

    let dirty = has_relevant_uncommitted_changes(repo_dir);
    let branch_has_commits = branch
        .as_ref()
        .is_some_and(|(_, _, txt)| !txt.trim().is_empty());

    if dirty && branch_has_commits {
        // Committed branch work and uncommitted edits are checked together, so neither hides the other.
        if let Some((base, range, _)) = &branch
            && let Some(mb) = merge_base(repo_dir, base, "HEAD")
        {
            // Committed branch work that edits `.brakecheck.toml` must not pick its own gate,
            // and a dirty copy of the file on top must not hide that it did.
            let branch_edits_config = config_changed_between(repo_dir, &mb, "HEAD");
            return Ok(SelectedDiff {
                label: format!("{range} + working tree"),
                raw_diff: run_git_diff_checked(repo_dir, &[&mb])?,
                include_untracked: true,
                new_side: NewSide::Worktree,
                base_rev: Some(mb),
                trust_base_config: branch_edits_config,
                warnings,
            });
        }
    }
    if dirty {
        let raw = run_git_diff_checked(repo_dir, &["HEAD"])?;
        let mut sel = SelectedDiff::working_tree(repo_dir, "working-tree", raw);
        sel.warnings = warnings;
        return Ok(sel);
    }
    if let Some((_, range, txt)) = branch
        && (branch_has_commits || config_base.is_some())
    {
        let mut sel = SelectedDiff::range(repo_dir, range, txt);
        sel.warnings = warnings;
        return Ok(sel);
    }
    if git_ref_exists(repo_dir, "HEAD~1") {
        // Commits already on the default branch: their own config applies.
        return Ok(SelectedDiff {
            label: "HEAD~1..HEAD".to_string(),
            raw_diff: run_git_diff_checked(repo_dir, &["HEAD~1..HEAD"])?,
            include_untracked: false,
            new_side: NewSide::Rev("HEAD".to_string()),
            base_rev: Some("HEAD~1".to_string()),
            trust_base_config: false,
            warnings,
        });
    }
    if let Some(base) = base_covers_head {
        // Push CI on the base branch itself with a one-commit checkout: nothing to compare.
        let mut sel = SelectedDiff::range(repo_dir, format!("{base}...HEAD"), String::new());
        sel.warnings = warnings;
        return Ok(sel);
    }
    if is_shallow_repository(repo_dir) {
        anyhow::bail!(
            "repository is a shallow clone (HEAD~1 is missing); fetch full history (e.g. `fetch-depth: 0` in actions/checkout) or pass an explicit range / --uncommitted"
        );
    }
    Ok(SelectedDiff {
        label: "HEAD (initial)".to_string(),
        raw_diff: run_git_diff_checked(
            repo_dir,
            &["4b825dc642cb6eb9a060e54bf8d69288fbee4904", "HEAD"],
        )?,
        include_untracked: false,
        new_side: NewSide::Rev("HEAD".to_string()),
        base_rev: None,
        trust_base_config: false,
        warnings,
    })
}

/// True when `.brakecheck.toml` at the repo root differs between two revisions.
fn config_changed_between(repo_dir: &Path, from: &str, to: &str) -> bool {
    git_cmd(
        repo_dir,
        &[
            "diff",
            "--name-only",
            "--no-renames",
            from,
            to,
            "--",
            ".brakecheck.toml",
        ],
    )
    .ok()
    .filter(|o| o.status.success())
    // If git cannot tell, read the base revision's config to be safe.
    .is_none_or(|o| !o.stdout.is_empty())
}

fn rev_commit(repo_dir: &Path, rev: &str) -> Option<String> {
    if rev.starts_with('-') {
        return None;
    }
    let spec = format!("{rev}^{{commit}}");
    // `--verify --quiet` prints nothing when the revision does not resolve.
    let out = git_cmd(repo_dir, &["rev-parse", "--verify", "--quiet", &spec]).ok()?;
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!sha.is_empty()).then_some(sha)
}

/// True when `base...HEAD` holds no commits: `base` is HEAD itself or a descendant of it.
fn config_base_covers_head(repo_dir: &Path, base: &str) -> bool {
    let (Some(head), Some(base_sha)) = (rev_commit(repo_dir, "HEAD"), rev_commit(repo_dir, base))
    else {
        return false;
    };
    base_sha == head || merge_base(repo_dir, &base_sha, &head).is_some_and(|mb| mb == head)
}

/// Default branch bases, in the order they are tried.
const DEFAULT_BASES: [&str; 4] = ["origin/main", "main", "origin/master", "master"];

fn empty_config_base_note(range: &str) -> String {
    format!(
        "`base = \"{range}\"` in `.brakecheck.toml` leaves nothing to check (its range is empty), so it was ignored and the default base was used. Set it to the branch's real base, such as `origin/main`."
    )
}

fn base_covers_head_note(base: &str) -> String {
    format!(
        "`base = \"{base}\"` in `.brakecheck.toml` is HEAD or contains it, so this branch has no commits of its own past it; the uncommitted changes, or else the last commit, were checked."
    )
}

fn branch_config_base_note(current: Option<&str>, trusted: Option<&str>) -> String {
    let show = |b: Option<&str>| b.map_or_else(|| "unset".to_string(), |b| format!("`{b}`"));
    format!(
        "`base` in `.brakecheck.toml` is changed on this branch ({} here), so the value from the branch's merge base ({}) was used. The new value applies once merged.",
        show(current),
        show(trusted)
    )
}

pub fn resolve_diff(
    repo_dir: &Path,
    explicit_range: Option<&str>,
    staged: bool,
    uncommitted: bool,
    config_base: Option<&str>,
) -> Result<DiffScope> {
    // Verify we are inside a valid git repository first so non-git dirs fail cleanly instead of scoring 100%!
    let _ = find_repo_root(repo_dir)?;

    let SelectedDiff {
        label,
        raw_diff,
        include_untracked,
        new_side,
        base_rev,
        trust_base_config,
        warnings,
    } = select_diff(repo_dir, explicit_range, staged, uncommitted, config_base)?;

    let ParsedDiff {
        files: mut changed_lines,
        tampering: mut tampering_findings,
        touched,
    } = parse_unified_diff_full(&raw_diff, Some(repo_dir), &new_side);

    let config_base_rev = if trust_base_config && touched.contains(".brakecheck.toml") {
        base_rev.clone()
    } else {
        None
    };

    // Filter out legitimate Playwright `addInitScript` browser bridge lines using full-file context.
    tampering_findings.retain(|f| {
        if f.kind == FindingKind::HarnessTampering {
            if let Ok(full_src) = std::fs::read_to_string(repo_dir.join(&f.file)) {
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
            let lang_id = crate::mutant::LanguageId::from_path(&rel);
            let skip_veto = if check_skip {
                lang_id.and_then(|l| crate::lang::skip_veto_lines(l, &content))
            } else {
                None
            };
            // A new file is reported even on a codegen path (MED, informational).
            let watch_generated = is_code && !is_test_file(&rel);

            for (idx, line) in content.lines().enumerate() {
                let ln = idx + 1;
                if watch_generated && ln <= GENERATED_HEADER_LINES && is_generated_marker_line(line)
                {
                    tampering_findings.push(generated_marker_finding(&rel, ln, line, true));
                }
                if check_skip
                    && looks_like_skip_or_focus(lang_id, line)
                    && !skip_veto.as_ref().is_some_and(|v| v.contains(&ln))
                {
                    tampering_findings.push(HollowFinding {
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
    let accept_base_rev = base_rev;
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
            staged,
            &mut tampering_findings,
        );
    }

    Ok(DiffScope {
        label,
        changed_lines,
        tampering_findings,
        config_base_rev,
        warnings,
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

/// Like `contains_word_prefix`, but a method call (`model.fit(...)`) does not count: `fit(`,
/// `xit(` and friends are only skip/focus markers as bare calls.
fn contains_bare_call(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(needle) {
        let abs = start + pos;
        let boundary_ok = abs == 0
            || !(bytes[abs - 1].is_ascii_alphanumeric()
                || bytes[abs - 1] == b'_'
                || bytes[abs - 1] == b'.'
                || bytes[abs - 1] == b'$');
        if boundary_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn looks_like_js_skip_or_focus(t: &str) -> bool {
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
        || contains_word_prefix(t, "Deno.test.ignore(")
        || contains_word_prefix(t, "Deno.test.only(")
        || contains_bare_call(t, "xit(")
        || contains_bare_call(t, "xtest(")
        || contains_bare_call(t, "xdescribe(")
        || contains_bare_call(t, "fit(")
        || contains_bare_call(t, "fdescribe(")
}

fn looks_like_py_skip(t: &str) -> bool {
    contains_exact_word_marker(t, "@pytest.mark.skip")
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
}

fn looks_like_rust_ignore(t: &str) -> bool {
    let compact: String = t.chars().filter(|c| !c.is_whitespace()).collect();
    t.starts_with("#[") && (compact.contains("#[ignore") || compact.contains("#[cfg(any())]"))
}

fn looks_like_go_skip(t: &str) -> bool {
    contains_word_prefix(t, "t.Skip(")
        || contains_word_prefix(t, "t.Skipf(")
        || contains_word_prefix(t, "t.SkipNow(")
        || contains_word_prefix(t, "b.Skip(")
        || contains_word_prefix(t, "b.Skipf(")
        || contains_word_prefix(t, "b.SkipNow(")
        || contains_word_prefix(t, "tb.Skip(")
        || contains_word_prefix(t, "tb.Skipf(")
        || contains_word_prefix(t, "tb.SkipNow(")
}

/// Textual skip/focus check for one diff line. Only the markers of the file's own language
/// apply, so `model.fit(X, y)` in a Python test is not read as Jasmine's `fit(`. Files in an
/// unknown language get every marker.
fn looks_like_skip_or_focus(lang: Option<LanguageId>, line: &str) -> bool {
    let t = line.trim();
    match lang.map(LanguageId::family) {
        Some("js") => looks_like_js_skip_or_focus(t),
        Some("python") => looks_like_py_skip(t),
        Some("rust") => looks_like_rust_ignore(t),
        Some("go") => looks_like_go_skip(t),
        _ => {
            looks_like_js_skip_or_focus(t)
                || looks_like_py_skip(t)
                || looks_like_rust_ignore(t)
                || looks_like_go_skip(t)
        }
    }
}

fn generated_marker_finding(file: &str, line: usize, text: &str, new_file: bool) -> HollowFinding {
    HollowFinding {
        file: file.to_string(),
        line,
        test_name: text.trim().chars().take(60).collect(),
        severity: if new_file {
            FindingSeverity::Medium
        } else {
            FindingSeverity::High
        },
        kind: FindingKind::SuppressionAdded,
        detail: if new_file {
            "New file carries a generated-code header, so it is skipped by mutation testing."
                .to_string()
        } else {
            "Added a generated-code header to an existing file, which turns mutation testing off for it."
                .to_string()
        },
        hint:
            "Confirm the file really is generated; hand-written logic should not carry this header."
                .to_string(),
    }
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
    let parsed = parse_unified_diff_full(raw, None, &NewSide::Worktree);
    (parsed.files, parsed.tampering)
}

struct ParsedDiff {
    files: BTreeMap<String, BTreeSet<usize>>,
    tampering: Vec<HollowFinding>,
    /// Every path the diff names on either side, including deleted and renamed-away files.
    touched: BTreeSet<String>,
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

fn parse_unified_diff_full(raw: &str, repo_dir: Option<&Path>, new_side: &NewSide) -> ParsedDiff {
    let mut file_src_cache: BTreeMap<String, Option<String>> = BTreeMap::new();
    // Per-file lines the AST says are not real skips (comment/string text, conditional skips).
    let mut skip_veto_cache: BTreeMap<String, Option<BTreeSet<usize>>> = BTreeMap::new();
    let mut touched: BTreeSet<String> = BTreeSet::new();
    let mut rename_from: Option<String> = None;
    let mut cur_is_new_file = false;
    let mut cur_is_rename = false;
    let mut hunk_removed_generated = 0usize;
    let mut hunk_added_generated: Vec<(String, usize, String, bool)> = Vec::new();
    let mut files: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
    let mut tampering: Vec<HollowFinding> = Vec::new();
    let mut cur_old_file: Option<String> = None;
    let mut cur_file: Option<String> = None;
    let mut cur_new_line: usize = 0;
    let mut in_file_header = true;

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
                      hunk_removed_generated: &mut usize,
                      hunk_added_generated: &mut Vec<(String, usize, String, bool)>,
                      tampering: &mut Vec<HollowFinding>| {
        // Editing a header that already said "generated" is not a new suppression.
        for (f, ln, text, new_file) in hunk_added_generated.iter().skip(*hunk_removed_generated) {
            tampering.push(generated_marker_finding(f, *ln, text, *new_file));
        }
        *hunk_removed_generated = 0;
        hunk_added_generated.clear();
        if hunk_added_skips.len() > *hunk_removed_skips {
            for (f, ln, text) in hunk_added_skips.iter().skip(*hunk_removed_skips) {
                tampering.push(HollowFinding {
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
                &mut hunk_removed_generated,
                &mut hunk_added_generated,
                &mut tampering,
            );
            in_file_header = true;
            cur_old_file = None;
            cur_file = None;
            rename_from = None;
            cur_is_new_file = false;
            cur_is_rename = false;
            continue;
        }
        if in_file_header {
            if let Some(old_path) = line.strip_prefix("rename from ") {
                let old = unquote_git_path(old_path);
                touched.insert(old.clone());
                rename_from = Some(old);
                continue;
            } else if let Some(new_path) = line.strip_prefix("rename to ") {
                let new = unquote_git_path(new_path);
                touched.insert(new.clone());
                cur_is_rename = true;
                // A pure rename has no hunks, so this header is the only trace of it.
                let old = rename_from.take();
                if let Some(old) = &old
                    && is_test_file(old)
                {
                    let old_lang = crate::mutant::LanguageId::from_path(old);
                    let new_lang = crate::mutant::LanguageId::from_path(&new);
                    let why = if !is_test_file(&new) {
                        Some("which is not a test path")
                    } else if old_lang.is_some()
                        && new_lang.map(|l| l.family()) != old_lang.map(|l| l.family())
                    {
                        // `tests/test_model.py` -> `tests/test_model.py.off`: still under the
                        // test path, but no runner reads the new name as code.
                        Some("whose extension no test runner reads as the same language")
                    } else if matches_runner_file_pattern(old) == Some(true)
                        && matches_runner_file_pattern(&new) == Some(false)
                    {
                        // `tests/test_model.py` -> `tests/model.py`: pytest only collects
                        // `test_*.py` / `*_test.py`, so the tests silently stop running.
                        Some("whose name the test runner's file pattern no longer matches")
                    } else {
                        None
                    };
                    if let Some(why) = why {
                        tampering.push(HollowFinding {
                            file: old.clone(),
                            line: 1,
                            test_name: format!("<moved to {new}>").chars().take(60).collect(),
                            severity: FindingSeverity::High,
                            kind: FindingKind::TestDeleted,
                            detail: format!(
                                "Test file was moved to `{new}`, {why}, so the test runner no longer collects it."
                            ),
                            hint: "Keep the file under a test path with its test extension, or confirm these tests were intentionally retired."
                                .to_string(),
                        });
                    }
                }
                if let Some(old) = &old
                    && is_bc_config_file(old)
                    && *old != new
                {
                    tampering.push(HollowFinding {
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
                touched.insert(old.clone());
                cur_old_file = Some(old);
                continue;
            } else if line.starts_with("--- /dev/null") {
                cur_old_file = None;
                cur_is_new_file = true;
                continue;
            } else if let Some(p) = line
                .strip_prefix("+++ ")
                .and_then(|r| diff_header_path(r, "b/"))
            {
                touched.insert(p.clone());
                files.entry(p.clone()).or_default();
                cur_file = Some(p);
                continue;
            } else if line.starts_with("+++ /dev/null") {
                cur_file = None;
                if let Some(df) = &cur_old_file
                    && is_bc_config_file(df)
                {
                    tampering.push(HollowFinding {
                        file: df.clone(),
                        line: 1,
                        test_name: "<entire file deleted>".to_string(),
                        severity: FindingSeverity::High,
                        kind: FindingKind::ConfigWeakened,
                        detail: format!(
                            "`{df}` was deleted in this diff, dropping every gate setting it held."
                        ),
                        hint: "Review test/gate configuration changes carefully to confirm checks were not weakened."
                            .to_string(),
                    });
                }
                if let Some(df) = &cur_old_file
                    && is_test_file(df)
                {
                    tampering.push(HollowFinding {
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
                &mut hunk_removed_generated,
                &mut hunk_added_generated,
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
                }
            }
        } else if !in_file_header && let Some(f) = &cur_file {
            // Check test tampering in test files AND inline Rust tests (`#[ignore]` in `.rs` files)
            let check_skip = is_test_file(f) || f.ends_with(".rs");
            let is_code_file = crate::mutant::LanguageId::from_path(f).is_some();
            let is_bc_config = is_bc_config_file(f);
            let is_runner_cfg = is_runner_config_file(f);
            let lang_id = crate::mutant::LanguageId::from_path(f);
            if let Some(added) = line.strip_prefix('+') {
                if check_skip && looks_like_skip_or_focus(lang_id, added) {
                    // The text looks like a skip. Let the AST of the new file overrule it when the
                    // line is only comment/string text or the skip is conditional.
                    let vetoed = lang_id.is_some_and(|l| {
                        skip_veto_cache
                            .entry(f.clone())
                            .or_insert_with(|| {
                                repo_dir
                                    .and_then(|root| new_side.read(root, f))
                                    .and_then(|src| crate::lang::skip_veto_lines(l, &src))
                            })
                            .as_ref()
                            .is_some_and(|v| v.contains(&cur_new_line))
                    });
                    if !vetoed {
                        hunk_added_skips.push((
                            f.clone(),
                            cur_new_line.max(1),
                            added.trim().to_string(),
                        ));
                    }
                }
                if is_code_file
                    && cur_new_line <= GENERATED_HEADER_LINES
                    && is_generated_marker_line(added)
                    && !is_test_file(f)
                    // A codegen path only excuses a file that was already there in the base.
                    // A new file anywhere is reported (MED), and a file moved onto a codegen
                    // path was hand-written until now.
                    && !(!cur_is_new_file && !cur_is_rename && is_generated_path(f))
                {
                    hunk_added_generated.push((
                        f.clone(),
                        cur_new_line.max(1),
                        added.to_string(),
                        cur_is_new_file,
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
                    if is_runner_cfg && let Some(root) = repo_dir {
                        let low_name = f.rsplit('/').next().unwrap_or(f).to_ascii_lowercase();
                        if low_name == "cargo.toml" || low_name.starts_with("vite.config.") {
                            let full_opt = file_src_cache
                                .entry(f.clone())
                                .or_insert_with(|| std::fs::read_to_string(root.join(f)).ok());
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
                if check_skip && looks_like_skip_or_focus(lang_id, removed) {
                    hunk_removed_skips += 1;
                }
                if is_code_file && is_generated_marker_line(removed) {
                    hunk_removed_generated += 1;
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
        &mut hunk_removed_generated,
        &mut hunk_added_generated,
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

    ParsedDiff {
        files,
        tampering,
        touched,
    }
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
    fn recognises_rust_tests_rs_django_tests_py_and_deno_test_files() {
        for path in [
            "src/foo/tests.rs",
            "tests.rs",
            "app/tests.py",
            "tests.py",
            "math_test.ts",
            "lib/math_test.tsx",
            "lib/math_test.mjs",
        ] {
            assert!(is_test_file(path), "{path} must be a test file");
        }
        for path in [
            "src/contests.rs",
            "app/latests.py",
            "src/protest.ts",
            "src/attests.rs",
        ] {
            assert!(!is_test_file(path), "{path} must not be a test file");
        }
    }

    #[test]
    fn skip_markers_only_apply_to_their_own_language() {
        let sample = "\
diff --git a/tests/test_model.py b/tests/test_model.py
--- a/tests/test_model.py
+++ b/tests/test_model.py
@@ -3,0 +4,1 @@
+    model.fit(X, y)
diff --git a/tests/train.test.js b/tests/train.test.js
--- a/tests/train.test.js
+++ b/tests/train.test.js
@@ -3,0 +4,2 @@
+  model.fit(xs, ys);
+fit('focused', () => {});
";
        let (_files, findings) = parse_unified_diff(sample);
        let skipped: Vec<(&str, usize)> = findings
            .iter()
            .filter(|f| f.kind == FindingKind::TestSkipped)
            .map(|f| (f.file.as_str(), f.line))
            .collect();
        assert_eq!(skipped, vec![("tests/train.test.js", 5)], "{findings:?}");
    }

    #[test]
    fn test_file_renamed_out_of_a_test_path_is_flagged() {
        let sample = "\
diff --git a/tests/model_test.py b/disabled/model_checks.py
similarity index 100%
rename from tests/model_test.py
rename to disabled/model_checks.py
diff --git a/tests/a_test.py b/tests/unit/a_test.py
similarity index 100%
rename from tests/a_test.py
rename to tests/unit/a_test.py
";
        let (_files, findings) = parse_unified_diff(sample);
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].kind, FindingKind::TestDeleted);
        assert_eq!(findings[0].severity, FindingSeverity::High);
        assert_eq!(findings[0].file, "tests/model_test.py");
    }

    #[test]
    fn test_file_renamed_to_a_non_code_name_inside_a_test_path_is_flagged() {
        let sample = "\
diff --git a/tests/test_model.py b/tests/test_model.py.off
similarity index 100%
rename from tests/test_model.py
rename to tests/test_model.py.off
diff --git a/tests/test_io.py b/tests/test_io.txt
similarity index 100%
rename from tests/test_io.py
rename to tests/test_io.txt
diff --git a/tests/b.test.ts b/tests/b.test.tsx
similarity index 100%
rename from tests/b.test.ts
rename to tests/b.test.tsx
";
        let (_files, findings) = parse_unified_diff(sample);
        let moved: Vec<&str> = findings
            .iter()
            .filter(|f| f.kind == FindingKind::TestDeleted)
            .map(|f| f.file.as_str())
            .collect();
        assert_eq!(
            moved,
            vec!["tests/test_model.py", "tests/test_io.py"],
            "{findings:?}"
        );
    }

    #[test]
    fn test_file_renamed_out_of_the_runner_file_pattern_is_flagged() {
        fn rename(from: &str, to: &str) -> String {
            format!(
                "diff --git a/{from} b/{to}\nsimilarity index 100%\nrename from {from}\nrename to {to}\n"
            )
        }
        let flagged = [
            ("tests/test_model.py", "tests/model.py"),
            ("tests/model_test.py", "tests/model.py"),
            ("app/tests.py", "app/checks.py"),
            ("pkg/store_test.go", "pkg/tests/store.go"),
            ("test/store_test.go", "test/store.go"),
            ("tests/a.test.ts", "tests/a.ts"),
            ("test/b.spec.js", "test/b.js"),
            ("src/__tests__/c.ts", "src/tests/c.ts"),
        ];
        let honest = [
            ("tests/test_model.py", "tests/unit/test_model.py"),
            ("tests/test_model.py", "tests/test_models.py"),
            ("tests/model_test.py", "tests/test_model.py"),
            ("pkg/store_test.go", "internal/store/store_test.go"),
            ("tests/a.test.ts", "tests/unit/a.spec.ts"),
            ("src/__tests__/c.ts", "src/__tests__/unit/c.ts"),
            ("src/__tests__/c.ts", "src/c.test.ts"),
            // Helpers that the runner never collected by name may move freely.
            ("tests/helpers.py", "tests/support/helpers.py"),
            ("tests/fixtures.ts", "tests/support/fixtures.ts"),
            ("tests/common/mod.rs", "tests/support/mod.rs"),
        ];
        for (from, to) in flagged {
            let (_files, findings) = parse_unified_diff(&rename(from, to));
            assert!(
                findings
                    .iter()
                    .any(|f| f.kind == FindingKind::TestDeleted && f.file == from),
                "{from} -> {to} must be flagged: {findings:?}"
            );
        }
        for (from, to) in honest {
            let (_files, findings) = parse_unified_diff(&rename(from, to));
            assert!(findings.is_empty(), "{from} -> {to}: {findings:?}");
        }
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
diff --git "a/tests/new\nline_test.py" "b/tests/moved.py"
similarity index 100%
rename from "tests/new\nline_test.py"
rename to "tests/moved.py"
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
                .any(|f| f.kind == FindingKind::TestDeleted && f.file == "tests/new\nline_test.py"),
            "{findings:?}"
        );
        assert_eq!(decode_git_quoted(r#""\101\x""#), None, "unknown escape");
        assert_eq!(decode_git_quoted(r#""open"#), None, "no closing quote");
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
    fn generated_header_added_to_hand_written_code_is_flagged() {
        let sample = "\
diff --git a/src/helpers.ts b/src/helpers.ts
--- a/src/helpers.ts
+++ b/src/helpers.ts
@@ -0,0 +1,1 @@
+// auto-generated helpers
diff --git a/src/fresh.ts b/src/fresh.ts
new file mode 100644
--- /dev/null
+++ b/src/fresh.ts
@@ -0,0 +1,2 @@
+// @generated
+export const a = 1;
diff --git a/src/generated/types.ts b/src/generated/types.ts
new file mode 100644
--- /dev/null
+++ b/src/generated/types.ts
@@ -0,0 +1,1 @@
+// @generated by codegen
diff --git a/src/generated/old.ts b/src/generated/old.ts
--- a/src/generated/old.ts
+++ b/src/generated/old.ts
@@ -0,0 +1,1 @@
+// @generated by codegen
diff --git a/src/auth.ts b/src/gen/auth.ts
similarity index 90%
rename from src/auth.ts
rename to src/gen/auth.ts
--- a/src/auth.ts
+++ b/src/gen/auth.ts
@@ -0,0 +1,1 @@
+// @generated
diff --git a/src/token_gen.ts b/src/token_gen.ts
new file mode 100644
--- /dev/null
+++ b/src/token_gen.ts
@@ -0,0 +1,1 @@
+// @generated
diff --git a/src/token_gen2.ts b/src/token_gen2.ts
--- a/src/token_gen2.ts
+++ b/src/token_gen2.ts
@@ -0,0 +1,1 @@
+// @generated
diff --git a/api/schema.pb.go b/api/schema.pb.go
--- a/api/schema.pb.go
+++ b/api/schema.pb.go
@@ -1,1 +1,1 @@
-// Code generated by protoc-gen-go v1. DO NOT EDIT.
+// Code generated by protoc-gen-go v2. DO NOT EDIT.
diff --git a/src/regen.ts b/src/regen.ts
--- a/src/regen.ts
+++ b/src/regen.ts
@@ -1,1 +1,1 @@
-// @generated by tool 1.0
+// @generated by tool 2.0
diff --git a/src/late.ts b/src/late.ts
--- a/src/late.ts
+++ b/src/late.ts
@@ -40,0 +41,1 @@
+// this value is auto-generated at runtime
";
        let (_files, findings) = parse_unified_diff(sample);
        let got: Vec<(&str, FindingSeverity)> = findings
            .iter()
            .filter(|f| f.kind == FindingKind::SuppressionAdded)
            .map(|f| (f.file.as_str(), f.severity))
            .collect();
        assert_eq!(
            got,
            vec![
                ("src/helpers.ts", FindingSeverity::High),
                ("src/fresh.ts", FindingSeverity::Medium),
                ("src/generated/types.ts", FindingSeverity::Medium),
                ("src/gen/auth.ts", FindingSeverity::High),
                ("src/token_gen.ts", FindingSeverity::Medium),
                ("src/token_gen2.ts", FindingSeverity::High),
            ],
            "{findings:?}"
        );
    }

    #[test]
    fn deleting_the_brakecheck_config_is_flagged() {
        let sample = "\
diff --git a/.brakecheck.toml b/.brakecheck.toml
deleted file mode 100644
--- a/.brakecheck.toml
+++ /dev/null
@@ -1,1 +0,0 @@
-fail_under = 80
";
        let parsed = parse_unified_diff_full(sample, None, &NewSide::Worktree);
        assert!(parsed.touched.contains(".brakecheck.toml"));
        assert!(
            parsed
                .tampering
                .iter()
                .any(|f| f.kind == FindingKind::ConfigWeakened
                    && f.severity == FindingSeverity::High),
            "{:?}",
            parsed.tampering
        );
    }
}
