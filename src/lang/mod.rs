pub mod go;
pub mod python;
pub mod rust_lang;
pub mod typescript;

use crate::hollow::HollowFinding;
use crate::mutant::{LanguageId, Mutant};
use anyhow::Result;
use std::collections::BTreeSet;
use tree_sitter::Node;

const IGNORE_MARKERS: &[&str] = &[
    "brakecheck:ignore",
    "brakecheck-ignore",
    "pragma: no mutate",
    "mutants::skip",
];

/// Returns true if the top of the file contains a file-level suppression directive.
pub fn is_file_suppressed(source: &str) -> bool {
    source.lines().take(12).any(|line| {
        let lower = line.to_ascii_lowercase();
        lower.contains("brakecheck:ignore-file") || lower.contains("brakecheck-ignore-file")
    })
}

/// Filter out any mutants on lines suppressed by an inline comment on the same line
/// or immediately preceding line (`// brakecheck:ignore`, `# brakecheck:ignore`,
/// `# pragma: no mutate`, or `#[mutants::skip]`).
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
            let is_suppressed = |txt: &str| {
                let lower = txt.to_ascii_lowercase();
                IGNORE_MARKERS.iter().any(|marker| lower.contains(marker))
            };
            !is_suppressed(same_line) && !is_suppressed(prev_line)
        })
        .collect()
}

pub fn collect_mutants(
    rel_path: &str,
    lang: LanguageId,
    source: &str,
    changed_lines: &BTreeSet<usize>,
) -> Result<Vec<Mutant>> {
    if is_file_suppressed(source) {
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
    if is_file_suppressed(source) {
        return Ok(Vec::new());
    }
    match lang {
        LanguageId::TypeScript | LanguageId::Tsx | LanguageId::JavaScript | LanguageId::Jsx => {
            typescript::audit_hollow_tests(rel_path, lang, source, changed_lines)
        }
        LanguageId::Python => python::audit_hollow_tests(rel_path, source, changed_lines),
        LanguageId::Go => go::audit_hollow_tests(rel_path, source, changed_lines),
        LanguageId::Rust => rust_lang::audit_hollow_tests(rel_path, source, changed_lines),
    }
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
