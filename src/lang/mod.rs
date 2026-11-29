pub mod go;
pub mod python;
pub mod rust_lang;
pub mod typescript;

use crate::hollow::{FileAuditResult, FindingKind, FindingSeverity, HollowFinding};
use crate::mutant::{LanguageId, Mutant};
use anyhow::Result;
use std::collections::BTreeSet;
use tree_sitter::Node;

const FILE_IGNORE_MARKERS: &[&str] = &[
    "brakecheck:ignore-file",
    "brakecheck: ignore-file",
    "brakecheck-ignore-file",
    "brakecheck_ignore_file",
];

const INLINE_IGNORE_MARKERS: &[&str] = &[
    "brakecheck:ignore",
    "brakecheck: ignore",
    "brakecheck-ignore",
    "brakecheck_ignore",
    "pragma: no mutate",
    "mutants::skip",
];

/// Single source of truth for file-wide suppression lines (shared by AST filtering and git tampering detection).
pub fn is_file_suppression_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    FILE_IGNORE_MARKERS.iter().any(|m| lower.contains(m))
}

/// Single source of truth for inline suppression lines (shared by AST filtering and git tampering detection).
pub fn is_inline_suppression_line(line: &str) -> bool {
    if is_file_suppression_line(line) {
        return false;
    }
    let lower = line.to_ascii_lowercase();
    INLINE_IGNORE_MARKERS.iter().any(|m| lower.contains(m))
}

/// Returns true if the top of the file contains a file-level suppression directive.
pub fn is_file_suppressed(source: &str) -> bool {
    source.lines().take(12).any(is_file_suppression_line)
}

/// Number of leading lines scanned for a generated-code header.
pub const GENERATED_HEADER_LINES: usize = 6;

/// Single source of truth for generated-code header lines (shared by mutant collection and git
/// tampering detection, so adding such a header to hand-written code cannot pass unnoticed).
pub fn is_generated_marker_line(line: &str) -> bool {
    let low = line.to_ascii_lowercase();
    (low.contains("code generated") && low.contains("do not edit"))
        || low.contains("@generated")
        || low.contains("automatically generated")
        || low.contains("auto-generated")
}

/// Returns true if the file header indicates generated code that should not be mutated.
pub fn is_generated_source(source: &str) -> bool {
    source
        .lines()
        .take(GENERATED_HEADER_LINES)
        .any(is_generated_marker_line)
}

/// True for paths that conventionally hold generated code, where a generated header is expected
/// on a newly added file. Only clear codegen names count: `token_gen.ts` is an ordinary name.
pub fn is_generated_path(rel_path: &str) -> bool {
    let low = rel_path.to_ascii_lowercase();
    let name = low.rsplit('/').next().unwrap_or(&low);
    low.split('/').any(|seg| {
        matches!(
            seg,
            "generated" | "__generated__" | "gen" | "codegen" | "pb" | "proto" | "protos"
        )
    }) || name.contains(".generated.")
        || name.contains("_generated.")
        || name.contains(".gen.")
        || name.contains(".pb.")
        || name.contains("_pb2")
        || name.contains("_pb.")
}

/// Lines whose whole text sits inside a comment or string literal.
pub(crate) fn comment_or_string_lines(root: Node<'_>, source: &str) -> BTreeSet<usize> {
    let mut out = BTreeSet::new();
    let mut offset = 0usize;
    for (idx, line) in source.split('\n').enumerate() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            let start = offset + (line.len() - line.trim_start().len());
            let end = start + trimmed.len();
            let mut cur = root.descendant_for_byte_range(start, end);
            while let Some(n) = cur {
                let kind = n.kind();
                // Code inside `${...}` or an f-string `{...}` is live even though a string encloses it.
                if matches!(kind, "template_substitution" | "interpolation") {
                    break;
                }
                if kind.contains("comment") || kind.contains("string") {
                    out.insert(idx + 1);
                    break;
                }
                cur = n.parent();
            }
        }
        offset += line.len() + 1;
    }
    out
}

/// Lines the diff-mode skip check must not flag even when their text looks like a skip marker:
/// lines that are only comment or string text, and skips the AST shows to be conditional
/// (`if testing.Short() { t.Skip() }`, Playwright `test.skip(cond, reason)`, `if x: pytest.skip()`).
/// Returns `None` when the file does not parse cleanly, so callers keep the textual verdict.
pub fn skip_veto_lines(lang: LanguageId, source: &str) -> Option<BTreeSet<usize>> {
    match lang {
        LanguageId::TypeScript | LanguageId::Tsx | LanguageId::JavaScript | LanguageId::Jsx => {
            typescript::skip_veto_lines(lang, source)
        }
        LanguageId::Python => python::skip_veto_lines(source),
        LanguageId::Go => go::skip_veto_lines(source),
        LanguageId::Rust => rust_lang::skip_veto_lines(source),
    }
}

/// Returns true if a Go file is gated to a different OS/architecture than the current host
/// (either via filename suffix like `path_windows.go` or `//go:build <os>` / `// +build <os>` header).
pub fn is_other_os_go_file(rel_path: &str, source: &str) -> bool {
    let host_goos = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    const KNOWN_GOOS: &[&str] = &[
        "windows",
        "darwin",
        "linux",
        "freebsd",
        "openbsd",
        "netbsd",
        "dragonfly",
        "solaris",
        "illumos",
        "plan9",
        "aix",
        "android",
        "ios",
        "js",
        "wasip1",
        "wasm",
    ];

    let stem = rel_path
        .rsplit('/')
        .next()
        .unwrap_or(rel_path)
        .strip_suffix(".go")
        .unwrap_or(rel_path);
    let stem = stem.strip_suffix("_test").unwrap_or(stem);
    // Check last one or two `_<tag>` segments (e.g. `foo_windows.go` or `foo_windows_amd64.go`)
    let parts: Vec<&str> = stem.split('_').collect();
    if parts.len() >= 2 {
        for &part in parts.iter().rev().take(2) {
            if KNOWN_GOOS.contains(&part) && part != host_goos {
                return true;
            }
        }
    }

    // Check simple top-of-file `//go:build <os>` or `// +build <os>` directives
    for line in source.lines().take(12) {
        let t = line.trim();
        if t.starts_with("package ") {
            break;
        }
        let expr = if let Some(rest) = t.strip_prefix("//go:build ") {
            Some(rest.trim())
        } else {
            t.strip_prefix("// +build ").map(str::trim)
        };
        if let Some(expr) = expr {
            // Simple single-OS or `!host_goos` check (skip complex boolean expressions with `||` or `,`)
            if !expr.contains("||") && !expr.contains(' ') {
                if let Some(neg) = expr.strip_prefix('!') {
                    if neg == host_goos || (neg == "unix" && cfg!(unix)) {
                        return true;
                    }
                } else if (KNOWN_GOOS.contains(&expr) && expr != host_goos)
                    || (expr == "unix" && !cfg!(unix))
                {
                    return true;
                }
            }
        }
    }

    false
}

/// Filter out any mutants on lines suppressed by an inline comment on the same line
/// or immediately preceding line.
pub fn filter_suppressed_mutants(source: &str, mutants: Vec<Mutant>) -> Vec<Mutant> {
    if is_file_suppressed(source) {
        return Vec::new();
    }
    let lines: Vec<&str> = source.lines().collect();
    mutants
        .into_iter()
        .filter(|m| {
            let idx = m.line.saturating_sub(1);
            let same_line = lines.get(idx).copied().unwrap_or("");
            let prev_line = if idx > 0 {
                lines.get(idx - 1).copied().unwrap_or("")
            } else {
                ""
            };
            !is_inline_suppression_line(same_line) && !is_inline_suppression_line(prev_line)
        })
        .collect()
}

pub fn collect_mutants(
    rel_path: &str,
    lang: LanguageId,
    source: &str,
    changed_lines: &BTreeSet<usize>,
) -> Result<Vec<Mutant>> {
    if is_file_suppressed(source) || is_generated_source(source) {
        return Ok(Vec::new());
    }
    if lang == LanguageId::Go && is_other_os_go_file(rel_path, source) {
        return Ok(Vec::new());
    }
    let raw = match lang {
        LanguageId::TypeScript | LanguageId::Tsx | LanguageId::JavaScript | LanguageId::Jsx => {
            typescript::collect_mutants(rel_path, lang, source, changed_lines)?
        }
        LanguageId::Python => python::collect_mutants(rel_path, source, changed_lines)?,
        LanguageId::Go => go::collect_mutants(rel_path, source, changed_lines)?,
        LanguageId::Rust => rust_lang::collect_mutants(rel_path, source, changed_lines)?,
    };
    Ok(filter_suppressed_mutants(source, raw))
}

pub fn audit_hollow_tests(
    rel_path: &str,
    lang: LanguageId,
    source: &str,
    changed_lines: &BTreeSet<usize>,
) -> Result<Vec<HollowFinding>> {
    Ok(audit_hollow_tests_detailed(rel_path, lang, source, changed_lines, false)?.findings)
}

pub fn audit_hollow_tests_detailed(
    rel_path: &str,
    lang: LanguageId,
    source: &str,
    changed_lines: &BTreeSet<usize>,
    audit_skips: bool,
) -> Result<FileAuditResult> {
    if is_file_suppressed(source) {
        return Ok(FileAuditResult::default());
    }
    match lang {
        LanguageId::TypeScript | LanguageId::Tsx | LanguageId::JavaScript | LanguageId::Jsx => {
            typescript::audit_hollow_tests_detailed(
                rel_path,
                lang,
                source,
                changed_lines,
                audit_skips,
            )
        }
        LanguageId::Python => {
            python::audit_hollow_tests_detailed(rel_path, source, changed_lines, audit_skips)
        }
        LanguageId::Go => {
            go::audit_hollow_tests_detailed(rel_path, source, changed_lines, audit_skips)
        }
        LanguageId::Rust => {
            rust_lang::audit_hollow_tests_detailed(rel_path, source, changed_lines, audit_skips)
        }
    }
}

/// Whole-file test-integrity audit (used by `brakecheck audit`).
/// Audits every test in the file including existing `.skip`/`#[ignore]`/`t.Skip`, self-mocking,
/// and optionally reports existing suppression comments at Low severity.
pub fn audit_file_full(
    rel_path: &str,
    lang: LanguageId,
    source: &str,
    include_suppressions: bool,
) -> Result<FileAuditResult> {
    let line_count = source.lines().count();
    let all_lines: BTreeSet<usize> = (1..=line_count).collect();
    let mut res = if is_file_suppressed(source) {
        FileAuditResult::default()
    } else {
        audit_hollow_tests_detailed(rel_path, lang, source, &all_lines, true)?
    };
    if include_suppressions {
        for (idx, line) in source.lines().enumerate() {
            if is_file_suppression_line(line) || is_inline_suppression_line(line) {
                res.findings.push(HollowFinding {
                    file: rel_path.to_string(),
                    line: idx + 1,
                    test_name: line.trim().chars().take(60).collect(),
                    severity: FindingSeverity::Low,
                    kind: FindingKind::SuppressionPresent,
                    detail: "File contains a brakecheck/mutation suppression directive."
                        .to_string(),
                    hint: "Confirm this suppression is still justified.".to_string(),
                });
            }
        }
    }
    Ok(res)
}

pub fn node_text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    source.get(node.start_byte()..node.end_byte()).unwrap_or("")
}

pub fn node_line(node: Node<'_>) -> usize {
    node.start_position().row + 1
}

pub fn node_col(node: Node<'_>) -> usize {
    node.start_position().column + 1
}

pub fn touches_changed_lines(node: Node<'_>, changed: &BTreeSet<usize>) -> bool {
    let start = node.start_position().row + 1;
    let end = node.end_position().row + 1;
    changed.range(start..=end).next().is_some()
}

pub fn starts_on_changed_line(node: Node<'_>, changed: &BTreeSet<usize>) -> bool {
    changed.contains(&(node.start_position().row + 1))
}

pub fn has_ancestor_kind(node: Node<'_>, kinds: &[&str]) -> bool {
    let mut cur = node.parent();
    while let Some(p) = cur {
        if kinds.contains(&p.kind()) {
            return true;
        }
        cur = p.parent();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_path_matches_codegen_names_only() {
        for p in [
            "src/generated/types.ts",
            "api/schema.pb.go",
            "py/model_pb2.py",
            "web/client.gen.ts",
            "gen/x.go",
        ] {
            assert!(is_generated_path(p), "{p}");
        }
        for p in [
            "src/token_gen.ts",
            "src/keygen.py",
            "src/a.g.ts",
            "src/region.go",
        ] {
            assert!(!is_generated_path(p), "{p}");
        }
    }

    #[test]
    fn generated_marker_needs_both_halves_of_the_go_convention() {
        assert!(is_generated_marker_line(
            "// Code generated by protoc-gen-go. DO NOT EDIT."
        ));
        assert!(is_generated_marker_line("# @generated by tool"));
        assert!(is_generated_marker_line("// auto-generated helpers"));
        assert!(!is_generated_marker_line(
            "// this code generated the lookup table below"
        ));
        assert!(!is_generated_marker_line("// do not edit by hand"));
        assert!(is_generated_source("\n\n// @generated\ncode();\n"));
        assert!(!is_generated_source(
            "a\nb\nc\nd\ne\nf\n// @generated too late\n"
        ));
    }
}
