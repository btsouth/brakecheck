pub mod go;
pub mod python;
pub mod rust_lang;
pub mod typescript;

use crate::hollow::HollowFinding;
use crate::mutant::{LanguageId, Mutant};
use anyhow::Result;
use std::collections::BTreeSet;
use tree_sitter::Node;

pub fn collect_mutants(
    rel_path: &str,
    lang: LanguageId,
    source: &str,
    changed_lines: &BTreeSet<usize>,
) -> Result<Vec<Mutant>> {
    match lang {
        LanguageId::TypeScript | LanguageId::Tsx | LanguageId::JavaScript | LanguageId::Jsx => {
            typescript::collect_mutants(rel_path, lang, source, changed_lines)
        }
        LanguageId::Python => python::collect_mutants(rel_path, source, changed_lines),
        LanguageId::Go => go::collect_mutants(rel_path, source, changed_lines),
        LanguageId::Rust => rust_lang::collect_mutants(rel_path, source, changed_lines),
    }
}

pub fn audit_hollow_tests(
    rel_path: &str,
    lang: LanguageId,
    source: &str,
    changed_lines: &BTreeSet<usize>,
) -> Result<Vec<HollowFinding>> {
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
