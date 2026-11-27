use crate::hollow::{FindingKind, FindingSeverity, HollowFinding};
use crate::lang::{has_ancestor_kind, node_col, node_line, node_text, starts_on_changed_line, touches_changed_lines};
use crate::mutant::{clean_snippet, Impact, LanguageId, Mutant, MutantKind, WrapMode};
use anyhow::{Context, Result};
use std::collections::BTreeSet;
use tree_sitter::{Node, Parser};

const LOG_MACROS: &[&str] = &[
    "println",
    "eprintln",
    "print",
    "eprint",
    "dbg",
    "trace",
    "debug",
    "info",
    "warn",
    "error",
];

fn make_parser() -> Result<Parser> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .context("load Rust grammar")?;
    Ok(parser)
}

fn is_log_macro(node: Node<'_>, source: &str) -> bool {
    if node.kind() != "macro_invocation" {
        return false;
    }
    if let Some(m) = node.child_by_field_name("macro") {
        let name = node_text(m, source);
        let tail = name.rsplit("::").next().unwrap_or(name);
        return LOG_MACROS.contains(&tail);
    }
    false
}

fn is_inside_cfg_test_mod(node: Node<'_>, source: &str) -> bool {
    let mut cur = node.parent();
    while let Some(p) = cur {
        if p.kind() == "mod_item" {
            // Check preceding sibling attribute_item for #[cfg(test)]
            let mut prev = p.prev_sibling();
            while let Some(sib) = prev {
                if sib.kind() == "attribute_item" {
                    if node_text(sib, source).contains("cfg(test)") {
                        return true;
                    }
                    prev = sib.prev_sibling();
                } else if sib.kind() == "line_comment" || sib.kind() == "block_comment" {
                    prev = sib.prev_sibling();
                } else {
                    break;
                }
            }
        }
        cur = p.parent();
    }
    false
}

fn is_early_exit_block(block: Node<'_>) -> bool {
    if block.kind() != "block" {
        return false;
    }
    let mut count = 0usize;
    let mut last: Option<Node<'_>> = None;
    let mut cursor = block.walk();
    for ch in block.named_children(&mut cursor) {
        if !matches!(ch.kind(), "line_comment" | "block_comment") {
            count += 1;
            last = Some(ch);
        }
    }
    count > 0
        && count <= 3
        && last
            .map(|l| {
                let inner = if l.kind() == "expression_statement" {
                    l.named_child(0).unwrap_or(l)
                } else {
                    l
                };
                matches!(
                    inner.kind(),
                    "return_expression" | "break_expression" | "continue_expression"
                )
            })
            .unwrap_or(false)
}

fn is_statement_level_if(node: Node<'_>) -> bool {
    matches!(
        node.parent().map(|p| p.kind()),
        Some("block") | Some("expression_statement")
    )
}

pub fn collect_mutants(
    rel_path: &str,
    source: &str,
    changed_lines: &BTreeSet<usize>,
) -> Result<Vec<Mutant>> {
    let mut parser = make_parser()?;
    let tree = parser
        .parse(source, None)
        .context("failed to parse Rust file")?;
    let mut out = Vec::new();

    fn walk(
        node: Node<'_>,
        rel_path: &str,
        source: &str,
        changed_lines: &BTreeSet<usize>,
        out: &mut Vec<Mutant>,
    ) {
        if matches!(
            node.kind(),
            "use_declaration"
                | "attribute_item"
                | "inner_attribute_item"
                | "struct_item"
                | "enum_item"
                | "type_item"
                | "line_comment"
                | "block_comment"
        ) {
            return;
        }
        if is_log_macro(node, source) {
            return;
        }

        if starts_on_changed_line(node, changed_lines)
            && !is_inside_cfg_test_mod(node, source)
            && !has_ancestor_kind(node, &["const_item", "static_item", "attribute_item", "macro_invocation"])
        {
            let line = node_line(node);
            let col = node_col(node);
            match node.kind() {
                "if_expression" => {
                    let has_else = node.child_by_field_name("alternative").is_some();
                    let cond = node.child_by_field_name("condition");
                    let is_if_let = cond.map(|c| c.kind() == "let_condition").unwrap_or(false);

                    if !has_else && is_statement_level_if(node) {
                        if let Some(cons) = node.child_by_field_name("consequence") {
                            if is_early_exit_block(cons) {
                                let orig = node_text(node, source);
                                out.push(Mutant {
                                    id: 0,
                                    file: rel_path.to_string(),
                                    language: LanguageId::Rust,
                                    line,
                                    column: col,
                                    start_byte: node.start_byte(),
                                    end_byte: node.end_byte(),
                                    kind: MutantKind::GuardDelete,
                                    impact: Impact::Critical,
                                    wrap_mode: WrapMode::StmtSkip,
                                    original: clean_snippet(orig, 110),
                                    replacement: String::new(),
                                    display_replacement: "/* guard deleted */".to_string(),
                                    hint: format!(
                                        "Add a Rust test triggering the guard at {}:{} so removing it fails.",
                                        rel_path, line
                                    ),
                                });
                            }
                        }
                    }

                    if !is_if_let {
                        if let Some(cond_node) = cond {
                            let cond_txt = node_text(cond_node, source).trim();
                            if !cond_txt.is_empty() && cond_txt != "true" && cond_txt != "false" {
                                out.push(Mutant {
                                    id: 0,
                                    file: rel_path.to_string(),
                                    language: LanguageId::Rust,
                                    line: node_line(cond_node),
                                    column: node_col(cond_node),
                                    start_byte: cond_node.start_byte(),
                                    end_byte: cond_node.end_byte(),
                                    kind: MutantKind::BranchForceFalse,
                                    impact: Impact::High,
                                    wrap_mode: WrapMode::Expr,
                                    original: clean_snippet(cond_txt, 100),
                                    replacement: "false".to_string(),
                                    display_replacement: "false".to_string(),
                                    hint: format!(
                                        "Add a test where `{}` is true so forcing it false fails.",
                                        clean_snippet(cond_txt, 60)
                                    ),
                                });
                                if has_else {
                                    out.push(Mutant {
                                        id: 0,
                                        file: rel_path.to_string(),
                                        language: LanguageId::Rust,
                                        line: node_line(cond_node),
                                        column: node_col(cond_node),
                                        start_byte: cond_node.start_byte(),
                                        end_byte: cond_node.end_byte(),
                                        kind: MutantKind::BranchForceTrue,
                                        impact: Impact::High,
                                        wrap_mode: WrapMode::Expr,
                                        original: clean_snippet(cond_txt, 100),
                                        replacement: "true".to_string(),
                                        display_replacement: "true".to_string(),
                                        hint: format!(
                                            "Add a test where `{}` is false so the else branch is tested.",
                                            clean_snippet(cond_txt, 60)
                                        ),
                                    });
                                }
                            }
                        }
                    }
                }
                "return_expression" => {
                    if let Some(expr) = node.named_child(0) {
                        let expr_txt = node_text(expr, source).trim();
                        // Strictly type-safe replacements so Rust schemata always compiles cleanly
                        let safe_repl = if expr_txt == "true" {
                            Some("false".to_string())
                        } else if expr_txt == "false" {
                            Some("true".to_string())
                        } else if expr_txt.starts_with("Some(") && expr_txt.ends_with(')') {
                            Some("None".to_string())
                        } else if expr.kind() == "integer_literal" && expr_txt != "0" {
                            Some("0".to_string())
                        } else {
                            None
                        };
                        if let Some(repl) = safe_repl {
                            out.push(Mutant {
                                id: 0,
                                file: rel_path.to_string(),
                                language: LanguageId::Rust,
                                line,
                                column: col,
                                start_byte: expr.start_byte(),
                                end_byte: expr.end_byte(),
                                kind: MutantKind::ReturnCorrupt,
                                impact: Impact::Critical,
                                wrap_mode: WrapMode::Expr,
                                original: format!("return {}", clean_snippet(expr_txt, 80)),
                                replacement: repl.clone(),
                                display_replacement: format!("return {repl}"),
                                hint: format!(
                                    "Assert the return value at {}:{} — replacing `{}` with `{repl}` kept tests green.",
                                    rel_path,
                                    line,
                                    clean_snippet(expr_txt, 48)
                                ),
                            });
                        }
                    }
                }
                "expression_statement" => {
                    if let Some(expr) = node.named_child(0) {
                        if expr.kind() == "call_expression" {
                            let orig = node_text(node, source);
                            out.push(Mutant {
                                id: 0,
                                file: rel_path.to_string(),
                                language: LanguageId::Rust,
                                line,
                                column: col,
                                start_byte: node.start_byte(),
                                end_byte: node.end_byte(),
                                kind: MutantKind::CallDelete,
                                impact: Impact::Critical,
                                wrap_mode: WrapMode::StmtSkip,
                                original: clean_snippet(orig, 110),
                                replacement: String::new(),
                                display_replacement: "/* call deleted */".to_string(),
                                hint: format!(
                                    "Verify the side effect of `{}` at {}:{}.",
                                    clean_snippet(orig, 60),
                                    rel_path,
                                    line
                                ),
                            });
                        }
                    }
                }
                "binary_expression" => {
                    if let (Some(left), Some(op_node), Some(right)) = (
                        node.child_by_field_name("left"),
                        node.child_by_field_name("operator"),
                        node.child_by_field_name("right"),
                    ) {
                        let op = node_text(op_node, source);
                        let mapped = match op {
                            ">=" => Some((">", MutantKind::BoundaryFlip, Impact::High)),
                            ">" => Some((">=", MutantKind::BoundaryFlip, Impact::High)),
                            "<=" => Some(("<", MutantKind::BoundaryFlip, Impact::High)),
                            "<" => Some(("<=", MutantKind::BoundaryFlip, Impact::High)),
                            "==" => Some(("!=", MutantKind::EqualityFlip, Impact::High)),
                            "!=" => Some(("==", MutantKind::EqualityFlip, Impact::High)),
                            "&&" => Some(("||", MutantKind::LogicFlip, Impact::High)),
                            "||" => Some(("&&", MutantKind::LogicFlip, Impact::High)),
                            _ => None,
                        };
                        if let Some((new_op, kind, impact)) = mapped {
                            let l = node_text(left, source);
                            let r = node_text(right, source);
                            let repl = format!("({l} {new_op} {r})");
                            out.push(Mutant {
                                id: 0,
                                file: rel_path.to_string(),
                                language: LanguageId::Rust,
                                line,
                                column: col,
                                start_byte: node.start_byte(),
                                end_byte: node.end_byte(),
                                kind,
                                impact,
                                wrap_mode: WrapMode::Expr,
                                original: clean_snippet(node_text(node, source), 100),
                                replacement: repl.clone(),
                                display_replacement: clean_snippet(&repl, 100),
                                hint: format!(
                                    "Add a boundary/logic test at {}:{} so changing `{op}` to `{new_op}` fails.",
                                    rel_path, line
                                ),
                            });
                        }
                    }
                }
                _ => {}
            }
        }

        let mut cursor = node.walk();
        for ch in node.children(&mut cursor) {
            walk(ch, rel_path, source, changed_lines, out);
        }
    }

    walk(tree.root_node(), rel_path, source, changed_lines, &mut out);
    Ok(out)
}

pub fn audit_hollow_tests(
    rel_path: &str,
    source: &str,
    changed_lines: &BTreeSet<usize>,
) -> Result<Vec<HollowFinding>> {
    let mut parser = make_parser()?;
    let tree = parser
        .parse(source, None)
        .context("failed to parse Rust file for test audit")?;
    let mut findings = Vec::new();

    fn has_rust_assertion(node: Node<'_>, source: &str) -> bool {
        if node.kind() == "macro_invocation" {
            if let Some(m) = node.child_by_field_name("macro") {
                let name = node_text(m, source);
                if name.starts_with("assert") || name == "panic" || name == "unreachable" {
                    return true;
                }
            }
        }
        if node.kind() == "call_expression" {
            let txt = node_text(node, source);
            if txt.contains(".unwrap()") || txt.contains(".expect(") {
                return true;
            }
        }
        let mut cursor = node.walk();
        for ch in node.children(&mut cursor) {
            if has_rust_assertion(ch, source) {
                return true;
            }
        }
        false
    }

    fn walk(
        node: Node<'_>,
        rel_path: &str,
        source: &str,
        changed_lines: &BTreeSet<usize>,
        findings: &mut Vec<HollowFinding>,
    ) {
        if node.kind() == "function_item" && touches_changed_lines(node, changed_lines) {
            let mut is_test = false;
            let mut is_should_panic = false;
            let mut prev = node.prev_sibling();
            while let Some(sib) = prev {
                if sib.kind() == "attribute_item" {
                    let attr = node_text(sib, source);
                    if attr.contains("test") {
                        is_test = true;
                    }
                    if attr.contains("should_panic") {
                        is_should_panic = true;
                    }
                    prev = sib.prev_sibling();
                } else if matches!(sib.kind(), "line_comment" | "block_comment") {
                    prev = sib.prev_sibling();
                } else {
                    break;
                }
            }

            if is_test && !is_should_panic {
                let name = node
                    .child_by_field_name("name")
                    .map(|n| node_text(n, source))
                    .unwrap_or("<test>");
                // Skip Result-returning tests that use `?`
                let has_result_ret = node
                    .child_by_field_name("return_type")
                    .map(|r| node_text(r, source).contains("Result"))
                    .unwrap_or(false);
                if !has_result_ret {
                    if let Some(body) = node.child_by_field_name("body") {
                        if !has_rust_assertion(body, source) {
                            findings.push(HollowFinding {
                                file: rel_path.to_string(),
                                line: node_line(node),
                                test_name: name.to_string(),
                                severity: FindingSeverity::High,
                                kind: FindingKind::ZeroAssertions,
                                detail: "Rust #[test] function has 0 assert!() or unwrap()/expect() checks."
                                    .to_string(),
                                hint: "Add `assert_eq!` / `assert!` checks verifying the tested behavior."
                                    .to_string(),
                            });
                        }
                    }
                }
            }
        }
        let mut cursor = node.walk();
        for ch in node.children(&mut cursor) {
            walk(ch, rel_path, source, changed_lines, findings);
        }
    }

    walk(
        tree.root_node(),
        rel_path,
        source,
        changed_lines,
        &mut findings,
    );
    Ok(findings)
}
