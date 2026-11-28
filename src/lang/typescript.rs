use crate::hollow::{FindingKind, FindingSeverity, HollowFinding};
use crate::lang::{
    has_ancestor_kind, node_col, node_line, node_text, starts_on_changed_line,
    touches_changed_lines,
};
use crate::mutant::{Impact, LanguageId, Mutant, MutantKind, WrapMode, clean_snippet};
use anyhow::{Context, Result};
use std::collections::BTreeSet;
use tree_sitter::{Node, Parser};

const LOG_RECEIVERS: &[&str] = &["console", "logger", "log", "debug", "tracing", "telemetry"];
const IGNORED_ANCESTORS: &[&str] = &[
    "import_statement",
    "type_annotation",
    "type_alias_declaration",
    "interface_declaration",
    "enum_declaration",
    "comment",
];

fn make_parser(lang: LanguageId) -> Result<Parser> {
    let mut parser = Parser::new();
    match lang {
        LanguageId::TypeScript => parser
            .set_language(&tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into())
            .context("load TypeScript grammar")?,
        LanguageId::Tsx => parser
            .set_language(&tree_sitter_typescript::LANGUAGE_TSX.into())
            .context("load TSX grammar")?,
        LanguageId::JavaScript | LanguageId::Jsx => parser
            .set_language(&tree_sitter_javascript::LANGUAGE.into())
            .context("load JavaScript grammar")?,
        _ => anyhow::bail!("unexpected language for typescript parser"),
    }
    Ok(parser)
}

fn is_log_call(node: Node<'_>, source: &str) -> bool {
    if node.kind() != "call_expression" {
        return false;
    }
    if let Some(func) = node.child_by_field_name("function")
        && func.kind() == "member_expression"
        && let Some(obj) = func.child_by_field_name("object")
    {
        let name = node_text(obj, source);
        return LOG_RECEIVERS.contains(&name);
    }
    false
}

fn is_inside_log_call(node: Node<'_>, source: &str) -> bool {
    let mut cur = Some(node);
    while let Some(n) = cur {
        if is_log_call(n, source) {
            return true;
        }
        cur = n.parent();
    }
    false
}

fn contains_callback_arg(call_node: Node<'_>) -> bool {
    let Some(args) = call_node.child_by_field_name("arguments") else {
        return false;
    };
    let mut cursor = args.walk();
    for ch in args.named_children(&mut cursor) {
        if matches!(
            ch.kind(),
            "arrow_function" | "function_expression" | "function" | "generator_function"
        ) {
            return true;
        }
    }
    false
}

fn is_early_exit_stmt(node: Node<'_>) -> bool {
    match node.kind() {
        "return_statement" | "throw_statement" | "continue_statement" | "break_statement" => true,
        "statement_block" => {
            let mut named_count = 0usize;
            let mut last_named: Option<Node<'_>> = None;
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if child.kind() != "comment" {
                    named_count += 1;
                    last_named = Some(child);
                }
            }
            named_count > 0
                && named_count <= 3
                && last_named
                    .map(|l| {
                        matches!(
                            l.kind(),
                            "return_statement"
                                | "throw_statement"
                                | "continue_statement"
                                | "break_statement"
                        )
                    })
                    .unwrap_or(false)
        }
        _ => false,
    }
}

fn unwrap_parens(node: Node<'_>) -> Node<'_> {
    if node.kind() == "parenthesized_expression"
        && let Some(inner) = node.named_child(0)
    {
        return inner;
    }
    node
}

fn is_string_like(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "string" | "template_string" | "string_fragment"
    )
}

/// Detect null-narrowing guards like `x && x.y` or `user && user.name` where flipping `&&` to `||`
/// causes a TypeScript strictNullChecks compile error!
fn looks_like_narrowing_and(left: Node<'_>, right: Node<'_>, source: &str) -> bool {
    let l = node_text(left, source).trim();
    let r = node_text(right, source);
    if l.is_empty() {
        return false;
    }
    // `x && x.prop` or `x != null && x.prop` or `typeof x === ... && ...`
    if r.contains(&format!("{l}.")) || r.contains(&format!("{l}[")) || r.contains(&format!("{l}("))
    {
        return true;
    }
    if l.contains("typeof ")
        || l.contains("instanceof ")
        || l.contains("!= null")
        || l.contains("!== null")
        || l.contains("!== undefined")
    {
        return true;
    }
    false
}

pub fn collect_mutants(
    rel_path: &str,
    lang: LanguageId,
    source: &str,
    changed_lines: &BTreeSet<usize>,
) -> Result<Vec<Mutant>> {
    let mut parser = make_parser(lang)?;
    let tree = parser
        .parse(source, None)
        .context("failed to parse TS/JS file")?;
    let mut out = Vec::new();
    let is_ts = matches!(lang, LanguageId::TypeScript | LanguageId::Tsx);

    fn walk(
        node: Node<'_>,
        rel_path: &str,
        lang: LanguageId,
        is_ts: bool,
        source: &str,
        changed_lines: &BTreeSet<usize>,
        out: &mut Vec<Mutant>,
    ) {
        if IGNORED_ANCESTORS.contains(&node.kind()) {
            return;
        }
        if is_log_call(node, source) {
            return;
        }

        if starts_on_changed_line(node, changed_lines)
            && !is_inside_log_call(node, source)
            && !has_ancestor_kind(node, IGNORED_ANCESTORS)
        {
            let line = node_line(node);
            let col = node_col(node);
            match node.kind() {
                "if_statement" => {
                    let has_else = node.child_by_field_name("alternative").is_some();
                    if !has_else
                        && let Some(cons) = node.child_by_field_name("consequence")
                        && is_early_exit_stmt(cons)
                    {
                        let orig = node_text(node, source);
                        out.push(Mutant {
                            id: 0,
                            file: rel_path.to_string(),
                            language: lang,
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
                                "Add a test that exercises the guard `{}` at {}:{} and fails when it is removed.",
                                clean_snippet(orig, 64),
                                rel_path,
                                line
                            ),
                        });
                    }

                    if let Some(cond_raw) = node.child_by_field_name("condition") {
                        let cond = unwrap_parens(cond_raw);
                        let cond_txt = node_text(cond, source).trim();
                        if !cond_txt.is_empty() && cond_txt != "true" && cond_txt != "false" {
                            // Only emit branch-false if this isn't already a guard-delete (guard-delete already tests skipping the then branch!)
                            let already_guard = !has_else
                                && node
                                    .child_by_field_name("consequence")
                                    .map(is_early_exit_stmt)
                                    .unwrap_or(false);
                            if !already_guard {
                                out.push(Mutant {
                                    id: 0,
                                    file: rel_path.to_string(),
                                    language: lang,
                                    line: node_line(cond),
                                    column: node_col(cond),
                                    start_byte: cond.start_byte(),
                                    end_byte: cond.end_byte(),
                                    kind: MutantKind::BranchForceFalse,
                                    impact: Impact::High,
                                    wrap_mode: WrapMode::Expr,
                                    original: clean_snippet(cond_txt, 100),
                                    replacement: "false".to_string(),
                                    display_replacement: "false".to_string(),
                                    hint: format!(
                                        "Add a test where `{}` is true so forcing the branch to false breaks a test.",
                                        clean_snippet(cond_txt, 60)
                                    ),
                                });
                            }
                            if has_else {
                                out.push(Mutant {
                                    id: 0,
                                    file: rel_path.to_string(),
                                    language: lang,
                                    line: node_line(cond),
                                    column: node_col(cond),
                                    start_byte: cond.start_byte(),
                                    end_byte: cond.end_byte(),
                                    kind: MutantKind::BranchForceTrue,
                                    impact: Impact::High,
                                    wrap_mode: WrapMode::Expr,
                                    original: clean_snippet(cond_txt, 100),
                                    replacement: "true".to_string(),
                                    display_replacement: "true".to_string(),
                                    hint: format!(
                                        "Add a test where `{}` is false so the else branch is verified.",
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
                            "" | "null" | "undefined" | "false" | "\"\"" | "''" | "[]" | "{}"
                        ) && expr.kind() != "object"
                        {
                            let repl = if is_string_like(expr) {
                                "\"\"".to_string()
                            } else if expr.kind() == "array" {
                                "[]".to_string()
                            } else if expr.kind() == "true" {
                                "false".to_string()
                            } else if expr.kind() == "number" {
                                if expr_txt == "0" {
                                    "1".to_string()
                                } else {
                                    "0".to_string()
                                }
                            } else if is_ts {
                                "(undefined as any)".to_string()
                            } else {
                                "undefined".to_string()
                            };
                            let display_repl = if is_ts && repl == "(undefined as any)" {
                                "undefined".to_string()
                            } else {
                                repl.clone()
                            };
                            out.push(Mutant {
                                id: 0,
                                file: rel_path.to_string(),
                                language: lang,
                                line,
                                column: col,
                                start_byte: expr.start_byte(),
                                end_byte: expr.end_byte(),
                                kind: MutantKind::ReturnCorrupt,
                                impact: Impact::Critical,
                                wrap_mode: WrapMode::Expr,
                                original: clean_snippet(expr_txt, 100),
                                replacement: repl,
                                display_replacement: display_repl,
                                hint: format!(
                                    "Assert the return value at {}:{} — replacing `{}` with an empty/undefined value kept tests green.",
                                    rel_path,
                                    line,
                                    clean_snippet(expr_txt, 56)
                                ),
                            });
                        }
                    }
                }
                "expression_statement" => {
                    if let Some(mut expr) = node.named_child(0) {
                        if expr.kind() == "await_expression"
                            && let Some(inner) = expr.named_child(0)
                        {
                            expr = inner;
                        }
                        if expr.kind() == "call_expression"
                            && !is_log_call(expr, source)
                            && !contains_callback_arg(expr)
                        {
                            let orig = node_text(node, source);
                            out.push(Mutant {
                                id: 0,
                                file: rel_path.to_string(),
                                language: lang,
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
                                    "Verify the side effect of `{}` at {}:{} — deleting this call left all tests passing.",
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
                            "===" => Some(("!==", MutantKind::EqualityFlip, Impact::High)),
                            "!==" => Some(("===", MutantKind::EqualityFlip, Impact::High)),
                            "==" => Some(("!=", MutantKind::EqualityFlip, Impact::High)),
                            "!=" => Some(("==", MutantKind::EqualityFlip, Impact::High)),
                            "&&" if !looks_like_narrowing_and(left, right, source) => {
                                Some(("||", MutantKind::LogicFlip, Impact::High))
                            }
                            "||" if !is_ts => Some(("&&", MutantKind::LogicFlip, Impact::High)),
                            // Avoid `+` -> `-` in TypeScript where typed string variables fail type-check!
                            "+" if !is_ts && !is_string_like(left) && !is_string_like(right) => {
                                Some(("-", MutantKind::ArithmeticFlip, Impact::Medium))
                            }
                            "-" if !is_ts => {
                                Some(("+", MutantKind::ArithmeticFlip, Impact::Medium))
                            }
                            _ => None,
                        };
                        if let Some((new_op, kind, impact)) = mapped {
                            let l = node_text(left, source);
                            let r = node_text(right, source);
                            let repl = format!("({l} {new_op} {r})");
                            out.push(Mutant {
                                id: 0,
                                file: rel_path.to_string(),
                                language: lang,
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
                "jsx_attribute" => {
                    if let (Some(name_node), Some(val_node)) =
                        (node.named_child(0), node.named_child(1))
                    {
                        let prop_name = node_text(name_node, source);
                        if matches!(
                            prop_name,
                            "checked"
                                | "disabled"
                                | "hidden"
                                | "open"
                                | "visible"
                                | "required"
                                | "readOnly"
                                | "selected"
                        ) && val_node.kind() == "jsx_expression"
                            && let Some(inner) = val_node.named_child(0)
                        {
                            let inner_txt = node_text(inner, source).trim();
                            if !inner_txt.is_empty() {
                                let repl = format!("!({inner_txt})");
                                out.push(Mutant {
                                    id: 0,
                                    file: rel_path.to_string(),
                                    language: lang,
                                    line,
                                    column: col,
                                    start_byte: inner.start_byte(),
                                    end_byte: inner.end_byte(),
                                    kind: MutantKind::JsxPropFlip,
                                    impact: Impact::High,
                                    wrap_mode: WrapMode::Expr,
                                    original: format!(
                                        "{prop_name}={{{}}}",
                                        clean_snippet(inner_txt, 60)
                                    ),
                                    replacement: repl,
                                    display_replacement: format!(
                                        "{prop_name}={{!({})}}",
                                        clean_snippet(inner_txt, 56)
                                    ),
                                    hint: format!(
                                        "Assert the `{prop_name}` prop state in your UI test at {}:{}.",
                                        rel_path, line
                                    ),
                                });
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            walk(child, rel_path, lang, is_ts, source, changed_lines, out);
        }
    }

    walk(
        tree.root_node(),
        rel_path,
        lang,
        is_ts,
        source,
        changed_lines,
        &mut out,
    );
    Ok(out)
}

const WEAK_MATCHERS: &[&str] = &[
    "toBeDefined",
    "toBeTruthy",
    "toBeFalsy",
    "toThrow",
    "not.toThrow",
];

fn find_test_body_arg(args: Node<'_>) -> Option<Node<'_>> {
    // Support `it(name, fn)` AND `it(name, options, fn)`!
    let mut cursor = args.walk();
    for ch in args.named_children(&mut cursor).skip(1) {
        if matches!(
            ch.kind(),
            "arrow_function" | "function_expression" | "function"
        ) {
            return Some(ch);
        }
    }
    None
}

pub fn audit_hollow_tests(
    rel_path: &str,
    lang: LanguageId,
    source: &str,
    changed_lines: &BTreeSet<usize>,
) -> Result<Vec<HollowFinding>> {
    let mut parser = make_parser(lang)?;
    let tree = parser
        .parse(source, None)
        .context("failed to parse TS/JS test file")?;
    let mut findings = Vec::new();

    fn inspect_body(
        node: Node<'_>,
        source: &str,
        expect_count: &mut usize,
        strong_count: &mut usize,
        mock_only_count: &mut usize,
        empty_catches: &mut usize,
    ) {
        if node.kind() == "catch_clause"
            && let Some(body) = node.child_by_field_name("body")
        {
            let mut has_stmt = false;
            let mut c = body.walk();
            for ch in body.named_children(&mut c) {
                if ch.kind() != "comment" {
                    has_stmt = true;
                    break;
                }
            }
            if !has_stmt {
                *empty_catches += 1;
            }
        }
        if node.kind() == "call_expression"
            && let Some(func) = node.child_by_field_name("function")
        {
            let fn_txt = node_text(func, source);
            if matches!(
                fn_txt,
                "expect" | "expect.soft" | "expect.poll" | "expect.element"
            ) {
                *expect_count += 1;
                let mut matcher = String::new();
                let mut cur = node.parent();
                while let Some(p) = cur {
                    if p.kind() == "member_expression" {
                        if let Some(prop) = p.child_by_field_name("property") {
                            let name = node_text(prop, source);
                            if !matcher.is_empty() {
                                matcher.push('.');
                            }
                            matcher.push_str(name);
                        }
                        cur = p.parent();
                    } else {
                        break;
                    }
                }
                if matcher.contains("toHaveBeenCalled") {
                    *mock_only_count += 1;
                } else if !WEAK_MATCHERS.contains(&matcher.as_str()) {
                    *strong_count += 1;
                }
            } else if fn_txt == "assert"
                || fn_txt.starts_with("assert.")
                || fn_txt.ends_with(".expect")
                || fn_txt.contains(".should")
            {
                *expect_count += 1;
                *strong_count += 1;
            }
        }
        let mut cursor = node.walk();
        for ch in node.children(&mut cursor) {
            inspect_body(
                ch,
                source,
                expect_count,
                strong_count,
                mock_only_count,
                empty_catches,
            );
        }
    }

    fn walk_tests(
        node: Node<'_>,
        rel_path: &str,
        source: &str,
        changed_lines: &BTreeSet<usize>,
        findings: &mut Vec<HollowFinding>,
    ) {
        if node.kind() == "call_expression"
            && touches_changed_lines(node, changed_lines)
            && let Some(func) = node.child_by_field_name("function")
        {
            let fname = node_text(func, source);
            let is_test_call = matches!(
                fname,
                "it" | "test"
                    | "it.only"
                    | "test.only"
                    | "it.concurrent"
                    | "test.concurrent"
                    | "it.sequential"
                    | "test.sequential"
                    | "it.effect"
                    | "it.live"
                    | "it.scoped"
                    | "it.scopedLive"
                    | "it.prop"
                    | "test.effect"
            ) || fname.starts_with("it.each(")
                || fname.starts_with("test.each(")
                || fname.starts_with("it.effect.each(");
            if is_test_call
                && let Some(args) = node.child_by_field_name("arguments")
                && let Some(name_arg) = args.named_child(0)
                && let Some(body_arg) = find_test_body_arg(args)
            {
                let test_name = node_text(name_arg, source)
                    .trim_matches(|c| c == '\'' || c == '"' || c == '`')
                    .to_string();
                let line = node_line(node);
                let mut expect_count = 0;
                let mut strong_count = 0;
                let mut mock_only_count = 0;
                let mut empty_catches = 0;
                inspect_body(
                    body_arg,
                    source,
                    &mut expect_count,
                    &mut strong_count,
                    &mut mock_only_count,
                    &mut empty_catches,
                );

                if expect_count == 0 {
                    findings.push(HollowFinding {
                        file: rel_path.to_string(),
                        line,
                        test_name: test_name.clone(),
                        severity: FindingSeverity::High,
                        kind: FindingKind::ZeroAssertions,
                        detail: "Test executes code with 0 assertions (coverage theater)."
                            .to_string(),
                        hint:
                            "Add concrete assertions verifying return values or observable state."
                                .to_string(),
                    });
                } else if strong_count == 0 && mock_only_count == expect_count {
                    findings.push(HollowFinding {
                        file: rel_path.to_string(),
                        line,
                        test_name: test_name.clone(),
                        severity: FindingSeverity::Medium,
                        kind: FindingKind::MockCallOnly,
                        detail: format!(
                            "All {expect_count} assertion(s) only check mock calls (toHaveBeenCalled*), never outputs or state."
                        ),
                        hint: "Assert the returned value or real state transition in addition to spy calls."
                            .to_string(),
                    });
                } else if strong_count == 0 {
                    findings.push(HollowFinding {
                        file: rel_path.to_string(),
                        line,
                        test_name: test_name.clone(),
                        severity: FindingSeverity::Medium,
                        kind: FindingKind::WeakAssertionsOnly,
                        detail: format!(
                            "All {expect_count} assertion(s) use weak matchers (toBeDefined/toBeTruthy/toThrow)."
                        ),
                        hint: "Replace weak existence checks with exact value or error-message assertions."
                            .to_string(),
                    });
                }
                if empty_catches > 0 {
                    findings.push(HollowFinding {
                        file: rel_path.to_string(),
                        line,
                        test_name,
                        severity: FindingSeverity::High,
                        kind: FindingKind::SwallowedError,
                        detail: format!(
                            "Test contains {empty_catches} empty catch {{}} block(s) that swallow failures."
                        ),
                        hint: "Remove empty catch blocks or explicitly assert the expected error."
                            .to_string(),
                    });
                }
            }
        }
        let mut cursor = node.walk();
        for ch in node.children(&mut cursor) {
            walk_tests(ch, rel_path, source, changed_lines, findings);
        }
    }

    walk_tests(
        tree.root_node(),
        rel_path,
        source,
        changed_lines,
        &mut findings,
    );
    Ok(findings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expect_element_and_poll_count_while_expect_type_of_is_not_runtime_assertion() {
        let src = r#"
test('browser mode', async () => {
  await expect.element(page.getByRole('heading')).toBeVisible();
});
test('poll mode', async () => {
  await expect.poll(() => ready).toBe(true);
});
test('type only', () => {
  expectTypeOf(1).toBeNumber();
});
"#;
        let lines: BTreeSet<usize> = (1..=12).collect();
        let findings =
            audit_hollow_tests("ui.test.ts", LanguageId::TypeScript, src, &lines).unwrap();
        assert_eq!(findings.len(), 1, "findings: {findings:?}");
        assert_eq!(findings[0].test_name, "type only");
        assert_eq!(findings[0].kind, FindingKind::ZeroAssertions);
    }
}
