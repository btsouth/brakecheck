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

/// Returns true if the file header indicates generated code that should not be mutated.
pub fn is_generated_source(source: &str) -> bool {
    source.lines().take(6).any(|line| {
        let low = line.to_ascii_lowercase();
        (low.contains("code generated") && low.contains("do not edit"))
            || low.contains("@generated")
            || low.contains("automatically generated")
            || low.contains("auto-generated")
    })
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
