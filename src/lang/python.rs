use crate::hollow::{FindingKind, FindingSeverity, HollowFinding};
use crate::lang::{
    has_ancestor_kind, node_col, node_line, node_text, starts_on_changed_line,
    touches_changed_lines,
};
use crate::mutant::{clean_snippet, Impact, LanguageId, Mutant, MutantKind, WrapMode};
use anyhow::{Context, Result};
use std::collections::BTreeSet;
use tree_sitter::{Node, Parser};

const LOG_CALLS: &[&str] = &["print", "logging", "logger", "log", "warnings"];

fn make_parser() -> Result<Parser> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_python::LANGUAGE.into())
        .context("load Python grammar")?;
    Ok(parser)
}

fn is_log_call(node: Node<'_>, source: &str) -> bool {
    if node.kind() != "call" {
        return false;
    }
    if let Some(func) = node.child_by_field_name("function") {
        let txt = node_text(func, source);
        let root = txt.split('.').next().unwrap_or("");
        return LOG_CALLS.contains(&root);
    }
    false
}

/// Only wrap a Python statement with `if _bc_os...:\n    stmt` when:
/// 1. It starts on its own line (only whitespace precedes `node.start_byte()` on that line —
///    NEVER inline after `:` or `;` like `if x: do()` or `a = 1; f()`!), AND
/// 2. Its span contains no triple-quoted strings (re-indenting would mutate string contents!).
fn is_safe_python_stmt_skip(node: Node<'_>, source: &str) -> bool {
    let start = node.start_byte();
    let line_start = source[..start].rfind('\n').map(|i| i + 1).unwrap_or(0);
    if !source[line_start..start]
        .chars()
        .all(|c| c == ' ' || c == '\t')
    {
        return false;
    }
    // Also reject if another statement follows on the same line via `;`
    let text = node_text(node, source);
    if text.contains("\"\"\"") || text.contains("'''") {
        return false;
    }
    let after = &source[node.end_byte()..];
    let rest_of_line = after.split('\n').next().unwrap_or("").trim();
    if rest_of_line.starts_with(';') {
        return false;
    }
    true
}

fn is_early_exit_block(block: Node<'_>) -> bool {
    if block.kind() != "block" {
        return false;
    }
    let mut count = 0usize;
    let mut last: Option<Node<'_>> = None;
    let mut cursor = block.walk();
    for ch in block.named_children(&mut cursor) {
        if ch.kind() != "comment" {
            count += 1;
            last = Some(ch);
        }
    }
    count > 0
        && count <= 2
        && last
            .map(|l| {
                matches!(
                    l.kind(),
                    "return_statement"
                        | "raise_statement"
                        | "continue_statement"
                        | "break_statement"
                )
            })
            .unwrap_or(false)
}

pub fn collect_mutants(
    rel_path: &str,
    source: &str,
    changed_lines: &BTreeSet<usize>,
) -> Result<Vec<Mutant>> {
    let mut parser = make_parser()?;
    let tree = parser
        .parse(source, None)
        .context("failed to parse Python file")?;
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
            "import_statement" | "import_from_statement" | "type" | "comment"
        ) {
            return;
        }
        if is_log_call(node, source) {
            return;
        }

        if starts_on_changed_line(node, changed_lines)
            && !has_ancestor_kind(
                node,
                &["type", "decorator", "default_parameter", "interpolation"],
            )
        {
            let line = node_line(node);
            let col = node_col(node);
            match node.kind() {
                "if_statement" => {
                    let has_alt = node.child_by_field_name("alternative").is_some();
                    let is_guard = !has_alt
                        && node
                            .child_by_field_name("consequence")
                            .map(is_early_exit_block)
                            .unwrap_or(false);
                    if is_guard && is_safe_python_stmt_skip(node, source) {
                        let orig = node_text(node, source);
                        out.push(Mutant {
                            id: 0,
                            file: rel_path.to_string(),
                            language: LanguageId::Python,
                            line,
                            column: col,
                            start_byte: node.start_byte(),
                            end_byte: node.end_byte(),
                            kind: MutantKind::GuardDelete,
                            impact: Impact::Critical,
                            wrap_mode: WrapMode::StmtSkip,
                            original: clean_snippet(orig, 110),
                            replacement: String::new(),
                            display_replacement: "# guard deleted".to_string(),
                            hint: format!(
                                "Add a test exercising the guard at {}:{} so removing it fails.",
                                rel_path, line
                            ),
                        });
                    }
                    if let Some(cond) = node.child_by_field_name("condition") {
                        let cond_txt = node_text(cond, source).trim();
                        if !cond_txt.is_empty() && cond_txt != "True" && cond_txt != "False" {
                            if !is_guard {
                                out.push(Mutant {
                                    id: 0,
                                    file: rel_path.to_string(),
                                    language: LanguageId::Python,
                                    line: node_line(cond),
                                    column: node_col(cond),
                                    start_byte: cond.start_byte(),
                                    end_byte: cond.end_byte(),
                                    kind: MutantKind::BranchForceFalse,
                                    impact: Impact::High,
                                    wrap_mode: WrapMode::Expr,
                                    original: clean_snippet(cond_txt, 100),
                                    replacement: "False".to_string(),
                                    display_replacement: "False".to_string(),
                                    hint: format!(
                                        "Add a test where `{}` is True so forcing it False breaks a test.",
                                        clean_snippet(cond_txt, 60)
                                    ),
                                });
                            }
                            if has_alt {
                                out.push(Mutant {
                                    id: 0,
                                    file: rel_path.to_string(),
                                    language: LanguageId::Python,
                                    line: node_line(cond),
                                    column: node_col(cond),
                                    start_byte: cond.start_byte(),
                                    end_byte: cond.end_byte(),
                                    kind: MutantKind::BranchForceTrue,
                                    impact: Impact::High,
                                    wrap_mode: WrapMode::Expr,
                                    original: clean_snippet(cond_txt, 100),
                                    replacement: "True".to_string(),
                                    display_replacement: "True".to_string(),
                                    hint: format!(
                                        "Add a test where `{}` is False so the else branch is exercised.",
                                        clean_snippet(cond_txt, 60)
                                    ),
                                });
                            }
                        }
                    }
                }
                "return_statement" => {
                    if let Some(expr) = node.named_child(0) {
                        let expr_txt = node_text(expr, source).trim();
                        if !matches!(
                            expr_txt,
                            "" | "None" | "False" | "\"\"" | "''" | "[]" | "{}"
                        ) && expr.kind() != "expression_list"
                        {
                            let repl = match expr.kind() {
                                "string" => "\"\"".to_string(),
                                "list" => "[]".to_string(),
                                "true" => "False".to_string(),
                                "integer" => {
                                    if expr_txt == "0" {
                                        "1".to_string()
                                    } else {
                                        "0".to_string()
                                    }
                                }
                                _ => "None".to_string(),
                            };
                            out.push(Mutant {
                                id: 0,
                                file: rel_path.to_string(),
                                language: LanguageId::Python,
                                line,
                                column: col,
                                start_byte: expr.start_byte(),
                                end_byte: expr.end_byte(),
                                kind: MutantKind::ReturnCorrupt,
                                impact: Impact::Critical,
                                wrap_mode: WrapMode::Expr,
                                original: format!("return {}", clean_snippet(expr_txt, 90)),
                                replacement: repl.clone(),
                                display_replacement: format!("return {repl}"),
                                hint: format!(
                                    "Assert the return value at {}:{} — returning `{repl}` left all tests passing.",
                                    rel_path, line
                                ),
                            });
                        }
                    }
                }
                "expression_statement" => {
                    if let Some(expr) = node.named_child(0)
                        && expr.kind() == "call"
                        && !is_log_call(expr, source)
                        && is_safe_python_stmt_skip(node, source)
                    {
                        let orig = node_text(node, source);
                        out.push(Mutant {
                            id: 0,
                            file: rel_path.to_string(),
                            language: LanguageId::Python,
                            line,
                            column: col,
                            start_byte: node.start_byte(),
                            end_byte: node.end_byte(),
                            kind: MutantKind::CallDelete,
                            impact: Impact::Critical,
                            wrap_mode: WrapMode::StmtSkip,
                            original: clean_snippet(orig, 110),
                            replacement: String::new(),
                            display_replacement: "# call deleted".to_string(),
                            hint: format!(
                                "Verify the side effect of `{}` at {}:{}.",
                                clean_snippet(orig, 60),
                                rel_path,
                                line
                            ),
                        });
                    }
                }
                "comparison_operator" => {
                    if node.child_count() == 3
                        && let (Some(left), Some(op_node), Some(right)) =
                            (node.child(0), node.child(1), node.child(2))
                    {
                        let op = node_text(op_node, source).trim();
                        let mapped = match op {
                            ">=" => Some((">", MutantKind::BoundaryFlip, Impact::High)),
                            ">" => Some((">=", MutantKind::BoundaryFlip, Impact::High)),
                            "<=" => Some(("<", MutantKind::BoundaryFlip, Impact::High)),
                            "<" => Some(("<=", MutantKind::BoundaryFlip, Impact::High)),
                            "==" => Some(("!=", MutantKind::EqualityFlip, Impact::High)),
                            "!=" => Some(("==", MutantKind::EqualityFlip, Impact::High)),
                            _ => None,
                        };
                        if let Some((new_op, kind, impact)) = mapped {
                            let l = node_text(left, source);
                            let r = node_text(right, source);
                            let repl = format!("({l} {new_op} {r})");
                            out.push(Mutant {
                                id: 0,
                                file: rel_path.to_string(),
                                language: LanguageId::Python,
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
                                    "Add a boundary test at {}:{} so changing `{op}` to `{new_op}` fails.",
                                    rel_path, line
                                ),
                            });
                        }
                    }
                }
                "boolean_operator" => {
                    if let (Some(left), Some(op_node), Some(right)) = (
                        node.child_by_field_name("left"),
                        node.child_by_field_name("operator"),
                        node.child_by_field_name("right"),
                    ) {
                        let op = node_text(op_node, source).trim();
                        let new_op = match op {
                            "and" => Some("or"),
                            "or" => Some("and"),
                            _ => None,
                        };
                        if let Some(new_op) = new_op {
                            let l = node_text(left, source);
                            let r = node_text(right, source);
                            let repl = format!("({l} {new_op} {r})");
                            out.push(Mutant {
                                id: 0,
                                file: rel_path.to_string(),
                                language: LanguageId::Python,
                                line,
                                column: col,
                                start_byte: node.start_byte(),
                                end_byte: node.end_byte(),
                                kind: MutantKind::LogicFlip,
                                impact: Impact::High,
                                wrap_mode: WrapMode::Expr,
                                original: clean_snippet(node_text(node, source), 100),
                                replacement: repl.clone(),
                                display_replacement: clean_snippet(&repl, 100),
                                hint: format!(
                                    "Test both boolean sub-conditions at {}:{} so `{op}` -> `{new_op}` fails.",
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
        .context("failed to parse Python test file")?;
    let mut findings = Vec::new();

    fn scan_fn(
        node: Node<'_>,
        source: &str,
        asserts: &mut usize,
        strong: &mut usize,
        swallowed: &mut usize,
    ) {
        match node.kind() {
            "assert_statement" => {
                *asserts += 1;
                let txt = node_text(node, source);
                if !txt.ends_with("is not None") && txt.trim() != "assert True" {
                    *strong += 1;
                }
            }
            "call" => {
                if let Some(f) = node.child_by_field_name("function") {
                    let ft = node_text(f, source);
                    let method = ft.rsplit('.').next().unwrap_or(ft);
                    let is_assert_call = ft.starts_with("self.assert")
                        || ft.contains("pytest.raises")
                        || ft.contains("pytest.warns")
                        || ft.contains("testing.assert_")
                        || method.starts_with("assert_called")
                        || method.starts_with("assert_awaited")
                        || method == "assert_has_calls"
                        || method == "assert_not_called";
                    if is_assert_call {
                        *asserts += 1;
                        if method != "assert_called" {
                            *strong += 1;
                        }
                    }
                }
            }
            "except_clause" => {
                let txt = node_text(node, source);
                if txt.lines().filter(|l| !l.trim().is_empty()).count() <= 2 && txt.contains("pass")
                {
                    *swallowed += 1;
                }
            }
            _ => {}
        }
        let mut cursor = node.walk();
        for ch in node.children(&mut cursor) {
            scan_fn(ch, source, asserts, strong, swallowed);
        }
    }

    fn walk(
        node: Node<'_>,
        rel_path: &str,
        source: &str,
        changed_lines: &BTreeSet<usize>,
        findings: &mut Vec<HollowFinding>,
    ) {
        if node.kind() == "function_definition"
            && touches_changed_lines(node, changed_lines)
            && let Some(name_node) = node.child_by_field_name("name")
        {
            let name = node_text(name_node, source);
            if name.starts_with("test_") {
                let mut asserts = 0;
                let mut strong = 0;
                let mut swallowed = 0;
                if let Some(body) = node.child_by_field_name("body") {
                    scan_fn(body, source, &mut asserts, &mut strong, &mut swallowed);
                }
                let line = node_line(node);
                if asserts == 0 {
                    findings.push(HollowFinding {
                        file: rel_path.to_string(),
                        line,
                        test_name: name.to_string(),
                        severity: FindingSeverity::High,
                        kind: FindingKind::ZeroAssertions,
                        detail: "Test executes code with 0 assertions.".to_string(),
                        hint: "Add concrete `assert` statements verifying expected behavior."
                            .to_string(),
                    });
                } else if strong == 0 {
                    findings.push(HollowFinding {
                        file: rel_path.to_string(),
                        line,
                        test_name: name.to_string(),
                        severity: FindingSeverity::Medium,
                        kind: FindingKind::WeakAssertionsOnly,
                        detail: format!(
                            "All {asserts} assertion(s) only perform weak existence/call checks."
                        ),
                        hint: "Assert exact output values or state changes.".to_string(),
                    });
                }
                if swallowed > 0 {
                    findings.push(HollowFinding {
                        file: rel_path.to_string(),
                        line,
                        test_name: name.to_string(),
                        severity: FindingSeverity::High,
                        kind: FindingKind::SwallowedError,
                        detail: format!("Test contains {swallowed} `except: pass` block(s)."),
                        hint: "Use `pytest.raises(...)` instead of swallowing exceptions."
                            .to_string(),
                    });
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
