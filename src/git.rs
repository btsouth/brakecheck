use crate::hollow::{FindingKind, FindingSeverity, HollowFinding};
use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone)]
pub struct DiffScope {
    pub label: String,
    /// Relative path -> 1-based changed/added line numbers in the current file.
    pub changed_lines: BTreeMap<String, BTreeSet<usize>>,
    /// Test-tampering findings detected directly from removed/added lines in test diffs.
    pub tampering_findings: Vec<HollowFinding>,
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
        .arg("-C")
        .arg(repo_dir)
        .args(args)
        .output()
        .with_context(|| format!("failed to run git {:?}", args))
}

fn git_ref_exists(repo_dir: &Path, git_ref: &str) -> bool {
    git_cmd(repo_dir, &["rev-parse", "--verify", "--quiet", git_ref])
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Auto-detect the most sensible diff target when the user passes no range:
/// 1. If working tree has uncommitted tracked changes -> diff HEAD
/// 2. Else if on a feature branch off origin/main, main, origin/master, master -> base...HEAD
/// 3. Else -> HEAD~1..HEAD
pub fn resolve_diff(
    repo_dir: &Path,
    explicit_range: Option<&str>,
    staged: bool,
    uncommitted: bool,
) -> Result<DiffScope> {
    let base_flags = [
        "diff",
        "--no-ext-diff",
        "--no-color",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--unified=0",
    ];

    let (label, raw_diff, include_untracked) = if let Some(range) = explicit_range {
        let mut args = base_flags.to_vec();
        args.push(range);
        let out = git_cmd(repo_dir, &args)?;
        if !out.status.success() {
            anyhow::bail!(
                "git diff {} failed: {}",
                range,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        (
            range.to_string(),
            String::from_utf8_lossy(&out.stdout).to_string(),
            false,
        )
    } else if staged {
        let mut args = base_flags.to_vec();
        args.push("--cached");
        let out = git_cmd(repo_dir, &args)?;
        (
            "staged".to_string(),
            String::from_utf8_lossy(&out.stdout).to_string(),
            false,
        )
    } else if uncommitted {
        let mut args = base_flags.to_vec();
        args.push("HEAD");
        let out = git_cmd(repo_dir, &args)?;
        (
            "uncommitted".to_string(),
            String::from_utf8_lossy(&out.stdout).to_string(),
            true,
        )
    } else {
        // Check uncommitted tracked diff against HEAD first
        let mut args = base_flags.to_vec();
        args.push("HEAD");
        let dirty = git_cmd(repo_dir, &args)?;
        let dirty_text = String::from_utf8_lossy(&dirty.stdout).to_string();
        if dirty.status.success() && !dirty_text.trim().is_empty() {
            ("working-tree".to_string(), dirty_text, true)
        } else {
            // Try common base branches
            let mut chosen: Option<(String, String)> = None;
            for candidate in ["origin/main", "main", "origin/master", "master"] {
                if git_ref_exists(repo_dir, candidate) {
                    let range = format!("{candidate}...HEAD");
                    let mut a = base_flags.to_vec();
                    a.push(&range);
                    let out = git_cmd(repo_dir, &a)?;
                    let txt = String::from_utf8_lossy(&out.stdout).to_string();
                    if out.status.success() && !txt.trim().is_empty() {
                        chosen = Some((range, txt));
                        break;
                    }
                }
            }
            if let Some((lbl, txt)) = chosen {
                (lbl, txt, false)
            } else if git_ref_exists(repo_dir, "HEAD~1") {
                let mut a = base_flags.to_vec();
                a.push("HEAD~1..HEAD");
                let out = git_cmd(repo_dir, &a)?;
                (
                    "HEAD~1..HEAD".to_string(),
                    String::from_utf8_lossy(&out.stdout).to_string(),
                    false,
                )
            } else {
                // Single-commit repo: diff against empty tree
                let mut a = base_flags.to_vec();
                a.push("4b825dc642cb6eb9a060e54bf8d69288fbee4904");
                a.push("HEAD");
                let out = git_cmd(repo_dir, &a)?;
                (
                    "HEAD (initial)".to_string(),
                    String::from_utf8_lossy(&out.stdout).to_string(),
                    false,
                )
            }
        }
    };

    let (mut changed_lines, tampering_findings) = parse_unified_diff(&raw_diff);

    // For working-tree / uncommitted mode, also include brand-new untracked source/test files
    if include_untracked {
        if let Ok(out) = git_cmd(repo_dir, &["ls-files", "--others", "--exclude-standard"]) {
            if out.status.success() {
                for rel in String::from_utf8_lossy(&out.stdout).lines() {
                    let rel = rel.trim();
                    if rel.is_empty() {
                        continue;
                    }
                    let full = repo_dir.join(rel);
                    if let Ok(content) = std::fs::read_to_string(&full) {
                        let line_count = content.lines().count();
                        if line_count > 0 {
                            let set = changed_lines.entry(rel.to_string()).or_default();
                            for ln in 1..=line_count {
                                set.insert(ln);
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(DiffScope {
        label,
        changed_lines,
        tampering_findings,
    })
}

fn parse_hunk_new_range(header: &str) -> Option<(usize, usize)> {
    // Format: @@ -a,b +c,d @@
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

fn looks_like_test_decl(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("it(")
        || t.starts_with("test(")
        || t.starts_with("def test_")
        || t.starts_with("async def test_")
        || t.starts_with("func Test")
        || t.starts_with("#[test]")
        || t.starts_with("#[tokio::test")
}

fn looks_like_skip_added(line: &str) -> bool {
    let t = line.trim();
    t.contains("it.skip(")
        || t.contains("test.skip(")
        || t.contains("describe.skip(")
        || t.contains("xit(")
        || t.contains("xtest(")
        || t.contains("@pytest.mark.skip")
        || t.contains("@unittest.skip")
        || t.contains("#[ignore")
        || t.contains("t.Skip(")
        || t.contains("t.SkipNow(")
}

fn looks_like_assertion_line(line: &str) -> bool {
    let t = line.trim();
    t.starts_with("expect(")
        || t.starts_with("assert ")
        || t.starts_with("assert_(")
        || t.starts_with("assert!")
        || t.starts_with("assert_eq!")
        || t.starts_with("assert_ne!")
        || t.starts_with("self.assert")
        || t.contains("t.Errorf(")
        || t.contains("t.Fatalf(")
        || t.contains("require.")
        || t.contains("assert.")
}

pub fn parse_unified_diff(raw: &str) -> (BTreeMap<String, BTreeSet<usize>>, Vec<HollowFinding>) {
    let mut files: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
    let mut tampering: Vec<HollowFinding> = Vec::new();
    let mut cur_file: Option<String> = None;
    let mut cur_new_line: usize = 0;

    // Track per-file removed vs added test declarations & assertions for tampering audit
    let mut removed_tests: BTreeMap<String, Vec<(usize, String)>> = BTreeMap::new();
    let mut added_tests_count: BTreeMap<String, usize> = BTreeMap::new();
    let mut removed_asserts: BTreeMap<String, usize> = BTreeMap::new();
    let mut added_asserts: BTreeMap<String, usize> = BTreeMap::new();

    for line in raw.lines() {
        if let Some(path) = line.strip_prefix("+++ b/") {
            let p = path.trim().to_string();
            files.entry(p.clone()).or_default();
            cur_file = Some(p);
        } else if line.starts_with("+++ /dev/null") {
            cur_file = None;
        } else if line.starts_with("@@ ") {
            if let (Some(f), Some((start, count))) = (&cur_file, parse_hunk_new_range(line)) {
                cur_new_line = start;
                if count > 0 {
                    let set = files.entry(f.clone()).or_default();
                    for ln in start..(start + count) {
                        set.insert(ln);
                    }
                }
            }
        } else if let Some(f) = &cur_file {
            if is_test_file(f) {
                if let Some(added) = line.strip_prefix('+') {
                    if !line.starts_with("+++") {
                        if looks_like_skip_added(added) {
                            tampering.push(HollowFinding {
                                file: f.clone(),
                                line: cur_new_line.max(1),
                                test_name: added.trim().chars().take(60).collect(),
                                severity: FindingSeverity::High,
                                kind: FindingKind::TestSkipped,
                                detail: "Test was newly marked as skipped/ignored in this diff."
                                    .to_string(),
                                hint: "Re-enable the skipped test and fix the underlying failure instead of skipping it."
                                    .to_string(),
                            });
                        }
                        if looks_like_test_decl(added) {
                            *added_tests_count.entry(f.clone()).or_default() += 1;
                        }
                        if looks_like_assertion_line(added) {
                            *added_asserts.entry(f.clone()).or_default() += 1;
                        }
                        cur_new_line += 1;
                    }
                } else if let Some(removed) = line.strip_prefix('-') {
                    if !line.starts_with("---") {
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
    }

    // Flag net deleted tests or net deleted assertions in existing test files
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
                detail: format!("{rem} assertion(s) removed with 0 new assertions added in this test file."),
                hint: "Ensure assertions were not silently stripped to satisfy a broken implementation."
                    .to_string(),
            });
        }
    }

    (files, tampering)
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
}
