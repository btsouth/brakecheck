use crate::hollow::{FileAuditResult, FindingKind, FindingSeverity, HollowFinding};
use crate::lang::{
    has_ancestor_kind, node_col, node_line, node_text, starts_on_changed_line,
    touches_changed_lines,
};
use crate::mutant::{Impact, LanguageId, Mutant, MutantKind, WrapMode, clean_snippet};
use anyhow::{Context, Result};
use std::collections::BTreeSet;
use tree_sitter::{Node, Parser};

const LOG_MACROS: &[&str] = &[
    "println", "eprintln", "print", "eprint", "dbg", "trace", "debug", "info", "warn", "error",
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

fn is_diverging_or_closure_call(call: Node<'_>, source: &str) -> bool {
    if let Some(f) = call.child_by_field_name("function") {
        let txt = node_text(f, source);
        let tail = txt.rsplit("::").next().unwrap_or(txt);
        if matches!(
            tail,
            "exit" | "abort" | "panic" | "unreachable" | "todo" | "unimplemented"
        ) {
            return true;
        }
    }
    if let Some(args) = call.child_by_field_name("arguments") {
        let mut cursor = args.walk();
        for ch in args.named_children(&mut cursor) {
            if ch.kind() == "closure_expression" {
                return true;
            }
        }
    }
    false
}

fn is_inside_const_fn(node: Node<'_>, source: &str) -> bool {
    let mut cur = node.parent();
    while let Some(p) = cur {
        if p.kind() == "const_block" || p.kind() == "const_item" || p.kind() == "static_item" {
            return true;
        }
        if p.kind() == "function_item" {
            let mut c = p.walk();
            for ch in p.children(&mut c) {
                if ch.kind() == "function_modifiers" && node_text(ch, source).contains("const") {
                    return true;
                }
            }
        }
        cur = p.parent();
    }
    false
}

fn fn_is_const(func: Node<'_>, source: &str) -> bool {
    let mut c = func.walk();
    func.children(&mut c)
        .any(|ch| ch.kind() == "function_modifiers" && node_text(ch, source).contains("const"))
}

/// True for a function carrying a test attribute (`#[test]`, `#[tokio::test]`, `#[rstest]`, ...).
fn fn_has_test_attr(func: Node<'_>, source: &str) -> bool {
    let mut prev = func.prev_sibling();
    while let Some(sib) = prev {
        if sib.kind() == "attribute_item" {
            if is_rust_test_attr(node_text(sib, source)) {
                return true;
            }
            prev = sib.prev_sibling();
        } else if matches!(sib.kind(), "line_comment" | "block_comment") {
            prev = sib.prev_sibling();
        } else {
            break;
        }
    }
    false
}

/// True if an attribute like `#[cfg(windows)]` or `#[cfg(target_os = "macos")]` is inactive on this host.
fn is_inactive_platform_cfg(attr: &str) -> bool {
    let compact: String = attr.chars().filter(|c| !c.is_whitespace()).collect();
    if !compact.starts_with("#[cfg(") || !compact.ends_with(")]") {
        return false;
    }
    let inner = &compact["#[cfg(".len()..compact.len() - 2];
    match inner {
        "windows" | "target_os=\"windows\"" => !cfg!(target_os = "windows"),
        "unix" => !cfg!(unix),
        "target_os=\"linux\"" => !cfg!(target_os = "linux"),
        "target_os=\"macos\"" => !cfg!(target_os = "macos"),
        "target_os=\"freebsd\"" => !cfg!(target_os = "freebsd"),
        "target_os=\"android\"" => !cfg!(target_os = "android"),
        "target_os=\"ios\"" => !cfg!(target_os = "ios"),
        "target_arch=\"wasm32\"" | "target_family=\"wasm\"" => !cfg!(target_family = "wasm"),
        "not(windows)" => cfg!(target_os = "windows"),
        "not(unix)" => cfg!(unix),
        _ => false,
    }
}

fn has_inactive_platform_cfg_attr(node: Node<'_>, source: &str) -> bool {
    let mut prev = node.prev_sibling();
    while let Some(sib) = prev {
        if sib.kind() == "attribute_item" {
            if is_inactive_platform_cfg(node_text(sib, source)) {
                return true;
            }
            prev = sib.prev_sibling();
        } else if matches!(sib.kind(), "line_comment" | "block_comment") {
            prev = sib.prev_sibling();
        } else {
            break;
        }
    }
    false
}

fn is_inside_cfg_test_mod(node: Node<'_>, source: &str) -> bool {
    let mut cur = node.parent();
    while let Some(p) = cur {
        if p.kind() == "mod_item" {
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

/// Safe type-preserving return corruption for Rust expressions (`return ...` and tail expressions).
fn safe_rust_return_replacement(expr: Node<'_>, source: &str) -> Option<String> {
    let expr_txt = node_text(expr, source).trim();
    if expr_txt == "true" {
        Some("false".to_string())
    } else if expr_txt == "false" {
        Some("true".to_string())
    } else if expr_txt.starts_with("Some(") && expr_txt.ends_with(')') {
        Some("None".to_string())
    } else if expr.kind() == "integer_literal" {
        if expr_txt == "0" {
            Some("1".to_string())
        } else {
            Some("0".to_string())
        }
    } else if expr.kind() == "string_literal" && expr_txt != "\"\"" {
        Some("\"\"".to_string())
    } else if let Some(inner_ok) = expr_txt
        .strip_prefix("Ok(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let inner_t = inner_ok.trim();
        if inner_t == "true" {
            Some("Ok(false)".to_string())
        } else if inner_t == "false" {
            Some("Ok(true)".to_string())
        } else if inner_t.starts_with("Some(") && inner_t.ends_with(')') {
            Some("Ok(None)".to_string())
        } else if inner_t == "0" {
            Some("Ok(1)".to_string())
        } else if !inner_t.is_empty() && inner_t.chars().all(|c| c.is_ascii_digit()) {
            Some("Ok(0)".to_string())
        } else {
            None
        }
    } else {
        None
    }
}

/// Unwrap `try_expression` (`foo()?;`) and `await_expression` (`foo().await;`) to find the underlying call.
fn unwrap_try_await(mut expr: Node<'_>) -> Node<'_> {
    loop {
        if matches!(expr.kind(), "try_expression" | "await_expression")
            && let Some(inner) = expr.named_child(0)
        {
            expr = inner;
        } else {
            return expr;
        }
    }
}

pub fn collect_mutants(
    rel_path: &str,
    source: &str,
    changed_lines: &BTreeSet<usize>,
) -> Result<Vec<Mutant>> {
    // `#![no_std]` files cannot call `std::env::var_os`
    if source.contains("#![no_std]") {
        return Ok(Vec::new());
    }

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
        if is_log_macro(node, source) || has_inactive_platform_cfg_attr(node, source) {
            return;
        }
        // Test code is not a mutation target wherever it lives: any item under `#[cfg(test)]`
        // and any `#[test]` function, not only code inside a `#[cfg(test)] mod`.
        if node_has_cfg_test_attr(node, source)
            || (node.kind() == "function_item" && fn_has_test_attr(node, source))
        {
            return;
        }

        if starts_on_changed_line(node, changed_lines)
            && !is_inside_cfg_test_mod(node, source)
            && !is_inside_const_fn(node, source)
            && !has_ancestor_kind(node, &["attribute_item", "macro_invocation"])
        {
            let line = node_line(node);
            let col = node_col(node);
            match node.kind() {
                "if_expression" => {
                    let has_else = node.child_by_field_name("alternative").is_some();
                    let cond = node.child_by_field_name("condition");
                    // Rust 2024: skip both `let_condition` (`if let Some(x) = y`) AND `let_chain`!
                    let is_let_cond = cond
                        .map(|c| matches!(c.kind(), "let_condition" | "let_chain"))
                        .unwrap_or(false);

                    let cond_has_cfg = cond
                        .map(|c| node_text(c, source).contains("cfg!("))
                        .unwrap_or(false);

                    let is_guard = !has_else
                        && !cond_has_cfg
                        && is_statement_level_if(node)
                        && node
                            .child_by_field_name("consequence")
                            .map(is_early_exit_block)
                            .unwrap_or(false);

                    if is_guard {
                        let orig = node_text(node, source);
                        out.push(Mutant {
                            id: 0,
                            key: String::new(),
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

                    if !is_let_cond
                        && !cond_has_cfg
                        && let Some(cond_node) = cond
                    {
                        let cond_txt = node_text(cond_node, source).trim();
                        if !cond_txt.is_empty() && cond_txt != "true" && cond_txt != "false" {
                            if !is_guard {
                                out.push(Mutant {
                                    id: 0,
                                    key: String::new(),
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
                            }
                            if has_else {
                                out.push(Mutant {
                                    id: 0,
                                    key: String::new(),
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
                "return_expression" => {
                    if let Some(expr) = node.named_child(0)
                        && let Some(repl) = safe_rust_return_replacement(expr, source)
                    {
                        let expr_txt = node_text(expr, source).trim();
                        out.push(Mutant {
                            id: 0,
                            key: String::new(),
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
                "expression_statement" => {
                    if let Some(raw_expr) = node.named_child(0) {
                        let expr = unwrap_try_await(raw_expr);
                        if expr.kind() == "call_expression"
                            && !is_diverging_or_closure_call(expr, source)
                        {
                            let orig = node_text(node, source);
                            out.push(Mutant {
                                id: 0,
                                key: String::new(),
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
                    ) && !node_text(node, source).contains("cfg!(")
                    {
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
                                key: String::new(),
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

        // Idiomatic Rust tail-expression returns inside function bodies (no `return` keyword!)
        if node.kind() == "function_item"
            && !is_inside_cfg_test_mod(node, source)
            && !fn_is_const(node, source)
            && !is_inside_const_fn(node, source)
            && let Some(body) = node.child_by_field_name("body")
        {
            let mut last_named: Option<Node<'_>> = None;
            let mut bc = body.walk();
            for ch in body.named_children(&mut bc) {
                if !matches!(ch.kind(), "line_comment" | "block_comment") {
                    last_named = Some(ch);
                }
            }
            if let Some(tail) = last_named
                && tail.kind() != "expression_statement"
                && tail.kind() != "return_expression"
                && starts_on_changed_line(tail, changed_lines)
                && let Some(repl) = safe_rust_return_replacement(tail, source)
            {
                let expr_txt = node_text(tail, source).trim();
                out.push(Mutant {
                    id: 0,
                    key: String::new(),
                    file: rel_path.to_string(),
                    language: LanguageId::Rust,
                    line: node_line(tail),
                    column: node_col(tail),
                    start_byte: tail.start_byte(),
                    end_byte: tail.end_byte(),
                    kind: MutantKind::ReturnCorrupt,
                    impact: Impact::Critical,
                    wrap_mode: WrapMode::Expr,
                    original: clean_snippet(expr_txt, 80),
                    replacement: repl.clone(),
                    display_replacement: repl.clone(),
                    hint: format!(
                        "Assert the tail return value at {}:{} — replacing `{}` with `{repl}` kept tests green.",
                        rel_path,
                        node_line(tail),
                        clean_snippet(expr_txt, 48)
                    ),
                });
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

fn is_rust_test_attr(attr_text: &str) -> bool {
    let trimmed = attr_text
        .trim()
        .trim_start_matches("#[")
        .trim_end_matches(']')
        .trim();
    trimmed == "test"
        || trimmed == "rstest"
        || trimmed.starts_with("tokio::test")
        || trimmed.starts_with("async_std::test")
        || trimmed.starts_with("actix_rt::test")
        || trimmed.starts_with("test_case::test_case")
}

/// True if a node contains an explicit test assertion macro (excluding `debug_assert!`, `panic!`,
/// and `unreachable!` which are normal production invariants and shouldn't make helpers count as assertions).
fn rust_has_test_assertion_macro(node: Node<'_>, source: &str) -> bool {
    if node.kind() == "macro_invocation"
        && let Some(m) = node.child_by_field_name("macro")
    {
        let name = node_text(m, source);
        let tail = name.rsplit("::").next().unwrap_or(name);
        if tail.starts_with("assert")
            || matches!(tail, "check" | "expect" | "proptest" | "quickcheck")
        {
            return true;
        }
    }
    let mut cursor = node.walk();
    for ch in node.children(&mut cursor) {
        if rust_has_test_assertion_macro(ch, source) {
            return true;
        }
    }
    false
}

fn rust_has_explicit_assertion_macro(node: Node<'_>, source: &str) -> bool {
    if node.kind() == "macro_invocation"
        && let Some(m) = node.child_by_field_name("macro")
    {
        let name = node_text(m, source);
        let tail = name.rsplit("::").next().unwrap_or(name);
        if tail.starts_with("assert")
            || tail.starts_with("debug_assert")
            || matches!(
                tail,
                "panic" | "unreachable" | "check" | "expect" | "proptest" | "quickcheck"
            )
        {
            return true;
        }
    }
    let mut cursor = node.walk();
    for ch in node.children(&mut cursor) {
        if rust_has_explicit_assertion_macro(ch, source) {
            return true;
        }
    }
    false
}

fn rust_has_direct_assertion(node: Node<'_>, source: &str) -> bool {
    if rust_has_explicit_assertion_macro(node, source) {
        return true;
    }
    if node.kind() == "call_expression" {
        let txt = node_text(node, source);
        if txt.contains(".unwrap()")
            || txt.contains(".expect(")
            || txt.contains(".unwrap_err()")
            || txt.contains(".expect_err(")
            || txt.contains(".assert_eq(")
            || txt.contains(".pass(")
            || txt.contains(".compile_fail(")
        {
            return true;
        }
    }
    let mut cursor = node.walk();
    for ch in node.children(&mut cursor) {
        if rust_has_direct_assertion(ch, source) {
            return true;
        }
    }
    false
}

fn attr_is_cfg_with_test(attr_text: &str) -> bool {
    let trimmed = attr_text
        .trim()
        .trim_start_matches("#[")
        .trim_end_matches(']')
        .trim();
    let Some(rest) = trimmed
        .strip_prefix("cfg(")
        .and_then(|s| s.strip_suffix(')'))
    else {
        return false;
    };
    // Match `test` as a standalone word token inside `cfg(...)`, e.g. `cfg(test)`, `cfg(all(test, unix))`
    // (avoiding `not(test)` where `not(test)` is negated).
    let compact: String = rest.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.contains("not(test)") {
        return false;
    }
    let bytes = compact.as_bytes();
    let mut start = 0;
    while let Some(pos) = compact[start..].find("test") {
        let abs = start + pos;
        let end = abs + 4;
        let before_ok =
            abs == 0 || !(bytes[abs - 1].is_ascii_alphanumeric() || bytes[abs - 1] == b'_');
        let after_ok =
            end >= bytes.len() || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_');
        if before_ok && after_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn node_has_cfg_test_attr(node: Node<'_>, source: &str) -> bool {
    let mut prev = node.prev_sibling();
    while let Some(sib) = prev {
        if sib.kind() == "attribute_item" {
            if attr_is_cfg_with_test(node_text(sib, source)) {
                return true;
            }
            prev = sib.prev_sibling();
        } else if matches!(sib.kind(), "line_comment" | "block_comment") {
            prev = sib.prev_sibling();
        } else {
            break;
        }
    }
    false
}

fn is_in_any_cfg_test_scope(node: Node<'_>, source: &str) -> bool {
    if node_has_cfg_test_attr(node, source) {
        return true;
    }
    let mut cur = node.parent();
    while let Some(p) = cur {
        if matches!(p.kind(), "mod_item" | "impl_item") && node_has_cfg_test_attr(p, source) {
            return true;
        }
        cur = p.parent();
    }
    false
}

fn is_rust_test_file_path(rel_path: &str) -> bool {
    if crate::git::is_test_file(rel_path) {
        return true;
    }
    let low = rel_path.to_ascii_lowercase();
    low == "tests.rs" || low.ends_with("/tests.rs") || low == "test.rs" || low.ends_with("/test.rs")
}

fn enclosing_impl_type_name(node: Node<'_>, source: &str) -> Option<String> {
    let mut cur = node.parent();
    while let Some(p) = cur {
        if p.kind() == "impl_item" {
            let ty = p.child_by_field_name("type")?;
            let raw = node_text(ty, source).trim();
            let base = raw.split('<').next().unwrap_or(raw).trim();
            let tail = base.rsplit("::").next().unwrap_or(base).trim();
            if !tail.is_empty() {
                return Some(tail.to_string());
            }
            return None;
        }
        if matches!(p.kind(), "mod_item" | "source_file") {
            return None;
        }
        cur = p.parent();
    }
    None
}

struct RustTestHelpers {
    free: BTreeSet<String>,
    qualified: BTreeSet<String>,
}

fn rust_is_helper_call(func_node: Node<'_>, source: &str, helpers: &RustTestHelpers) -> bool {
    match func_node.kind() {
        "identifier" => helpers.free.contains(node_text(func_node, source)),
        "scoped_identifier" => {
            let txt = node_text(func_node, source).trim();
            // Exact `Type::method` match for test-scoped `impl Type` helpers (e.g. `H::assert_state`)
            if helpers.qualified.contains(txt) {
                return true;
            }
            let parts: Vec<&str> = txt.split("::").collect();
            if parts.len() >= 2 {
                let tail = *parts.last().unwrap_or(&"");
                let parent_seg = parts[parts.len() - 2];
                // Match `Type::method` even when qualified with module prefix like `helpers::H::assert_state`
                if helpers.qualified.contains(&format!("{parent_seg}::{tail}")) {
                    return true;
                }
                // Module-qualified free helper calls (`helpers::check`, `super::testutil::check`,
                // `crate::assert_two`, `self::check`): module segments start lowercase, whereas
                // type-associated calls like `Vec::new()` start with an uppercase type name!
                let parent_is_module = parent_seg
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_lowercase() || c == '_');
                if parent_is_module && helpers.free.contains(tail) {
                    return true;
                }
            }
            false
        }
        _ => false,
    }
}

fn rust_body_calls_any_helper(node: Node<'_>, source: &str, helpers: &RustTestHelpers) -> bool {
    if node.kind() == "call_expression"
        && let Some(f) = node.child_by_field_name("function")
        && rust_is_helper_call(f, source, helpers)
    {
        return true;
    }
    let mut c = node.walk();
    for ch in node.children(&mut c) {
        if rust_body_calls_any_helper(ch, source, helpers) {
            return true;
        }
    }
    false
}

fn collect_rust_assertion_helpers(root: Node<'_>, rel_path: &str, source: &str) -> RustTestHelpers {
    let file_is_test = is_rust_test_file_path(rel_path);
    // `(name, is_qualified, body)`
    let mut funcs: Vec<(String, bool, Node<'_>)> = Vec::new();
    fn collect_fns<'a>(
        node: Node<'a>,
        source: &str,
        file_is_test: bool,
        out: &mut Vec<(String, bool, Node<'a>)>,
    ) {
        if node.kind() == "function_item"
            && (file_is_test || is_in_any_cfg_test_scope(node, source))
            && let Some(name_n) = node.child_by_field_name("name")
            && let Some(body) = node.child_by_field_name("body")
        {
            let fn_name = node_text(name_n, source);
            if let Some(ty_name) = enclosing_impl_type_name(node, source) {
                out.push((format!("{ty_name}::{fn_name}"), true, body));
            } else {
                out.push((fn_name.to_string(), false, body));
            }
        }
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            collect_fns(ch, source, file_is_test, out);
        }
    }
    collect_fns(root, source, file_is_test, &mut funcs);

    let mut helpers = RustTestHelpers {
        free: BTreeSet::new(),
        qualified: BTreeSet::new(),
    };
    for (name, is_qual, body) in &funcs {
        if rust_has_test_assertion_macro(*body, source) {
            if *is_qual {
                helpers.qualified.insert(name.clone());
            } else {
                helpers.free.insert(name.clone());
            }
        }
    }
    // True fixed-point propagation for multi-hop test assertion helpers inside test scope.
    loop {
        let mut added = false;
        for (name, is_qual, body) in &funcs {
            let already = if *is_qual {
                helpers.qualified.contains(name)
            } else {
                helpers.free.contains(name)
            };
            if !already && rust_body_calls_any_helper(*body, source, &helpers) {
                if *is_qual {
                    helpers.qualified.insert(name.clone());
                } else {
                    helpers.free.insert(name.clone());
                }
                added = true;
            }
        }
        if !added {
            break;
        }
    }
    helpers
}

/// Classify a Rust `attribute_item` AST node for `#[ignore]`, `#[ignore = "reason"]`, or `#[cfg(any())]`,
/// ignoring comments like `#[ignore /* x */]` inside the attribute.
fn classify_rust_ignore_attr(attr_item: Node<'_>, source: &str) -> Option<FindingSeverity> {
    let mut c = attr_item.walk();
    for ch in attr_item.named_children(&mut c) {
        if ch.kind() == "attribute" {
            let mut ac = ch.walk();
            let mut ident: Option<&str> = None;
            let mut has_value = false;
            let mut args_txt: Option<&str> = None;
            for part in ch.named_children(&mut ac) {
                match part.kind() {
                    "identifier" if ident.is_none() => ident = Some(node_text(part, source)),
                    "token_tree" => args_txt = Some(node_text(part, source)),
                    "comment" | "line_comment" | "block_comment" => {}
                    _ => {
                        if ident.is_some() {
                            has_value = true;
                        }
                    }
                }
            }
            if ident == Some("ignore") {
                return Some(if has_value {
                    FindingSeverity::Low
                } else {
                    FindingSeverity::High
                });
            }
            if ident == Some("cfg")
                && let Some(a) = args_txt
            {
                let compact: String = a.chars().filter(|ch| !ch.is_whitespace()).collect();
                if compact == "(any())" {
                    return Some(FindingSeverity::High);
                }
            }
        }
    }
    None
}

/// Lines the diff-mode skip check must not flag: `#[ignore]` text that only appears inside a
/// comment or string literal (test fixtures, docs). `None` when the file does not parse cleanly.
pub fn skip_veto_lines(source: &str) -> Option<BTreeSet<usize>> {
    let mut parser = make_parser().ok()?;
    let tree = parser.parse(source, None)?;
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }
    Some(crate::lang::comment_or_string_lines(root, source))
}

pub fn audit_hollow_tests(
    rel_path: &str,
    source: &str,
    changed_lines: &BTreeSet<usize>,
) -> Result<Vec<HollowFinding>> {
    Ok(audit_hollow_tests_detailed(rel_path, source, changed_lines, false)?.findings)
}

pub fn audit_hollow_tests_detailed(
    rel_path: &str,
    source: &str,
    changed_lines: &BTreeSet<usize>,
    audit_skips: bool,
) -> Result<FileAuditResult> {
    let mut parser = make_parser()?;
    let tree = parser
        .parse(source, None)
        .context("failed to parse Rust file for test audit")?;
    let assertion_helpers = collect_rust_assertion_helpers(tree.root_node(), rel_path, source);
    let mut findings = Vec::new();
    let mut tests_scanned = 0usize;
    let mut inline_test_lines = 0usize;

    fn has_rust_assertion(node: Node<'_>, source: &str, helpers: &RustTestHelpers) -> bool {
        if rust_has_direct_assertion(node, source) {
            return true;
        }
        if node.kind() == "call_expression"
            && let Some(f) = node.child_by_field_name("function")
            && rust_is_helper_call(f, source, helpers)
        {
            return true;
        }
        let mut cursor = node.walk();
        for ch in node.children(&mut cursor) {
            if has_rust_assertion(ch, source, helpers) {
                return true;
            }
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    fn walk(
        node: Node<'_>,
        rel_path: &str,
        source: &str,
        changed_lines: &BTreeSet<usize>,
        helpers: &RustTestHelpers,
        audit_skips: bool,
        tests_scanned: &mut usize,
        inline_test_lines: &mut usize,
        findings: &mut Vec<HollowFinding>,
    ) {
        if node.kind() == "function_item" && touches_changed_lines(node, changed_lines) {
            let mut is_test = false;
            let mut is_should_panic = false;
            let mut ignore_sev: Option<FindingSeverity> = None;
            let mut prev = node.prev_sibling();
            while let Some(sib) = prev {
                if sib.kind() == "attribute_item" {
                    let attr = node_text(sib, source);
                    if is_rust_test_attr(attr) {
                        is_test = true;
                    }
                    if attr.contains("should_panic") {
                        is_should_panic = true;
                    }
                    if let Some(sev) = classify_rust_ignore_attr(sib, source) {
                        ignore_sev = Some(match ignore_sev {
                            Some(prev) => prev.min(sev),
                            None => sev,
                        });
                    }
                    prev = sib.prev_sibling();
                } else if matches!(sib.kind(), "line_comment" | "block_comment") {
                    prev = sib.prev_sibling();
                } else {
                    break;
                }
            }

            if is_test {
                *tests_scanned += 1;
                *inline_test_lines += node
                    .end_position()
                    .row
                    .saturating_sub(node.start_position().row)
                    + 1;
                let name = node
                    .child_by_field_name("name")
                    .map(|n| node_text(n, source))
                    .unwrap_or("<test>");
                if audit_skips && let Some(sev) = ignore_sev {
                    findings.push(HollowFinding {
                        file: rel_path.to_string(),
                        line: node_line(node),
                        test_name: name.to_string(),
                        severity: sev,
                        kind: FindingKind::TestSkipped,
                        detail: if sev == FindingSeverity::High {
                            "Rust test is disabled via bare `#[ignore]` or `#[cfg(any())]`."
                                .to_string()
                        } else {
                            "Rust test is marked opt-in via `#[ignore = \"...\"]`.".to_string()
                        },
                        hint: if sev == FindingSeverity::High {
                            "Re-enable the ignored test or document why it is opt-in with `#[ignore = \"reason\"]`."
                                .to_string()
                        } else {
                            "Confirm this opt-in test still runs on demand (`cargo test -- --ignored`)."
                                .to_string()
                        },
                    });
                }
                if !is_should_panic {
                    let has_result_ret = node
                        .child_by_field_name("return_type")
                        .map(|r| node_text(r, source).contains("Result"))
                        .unwrap_or(false);
                    if !has_result_ret
                        && let Some(body) = node.child_by_field_name("body")
                        && !has_rust_assertion(body, source, helpers)
                    {
                        findings.push(HollowFinding {
                            file: rel_path.to_string(),
                            line: node_line(node),
                            test_name: name.to_string(),
                            severity: FindingSeverity::High,
                            kind: FindingKind::ZeroAssertions,
                            detail:
                                "Rust #[test] function has 0 assert!() or unwrap()/expect() checks."
                                    .to_string(),
                            hint:
                                "Add `assert_eq!` / `assert!` checks verifying the tested behavior."
                                    .to_string(),
                        });
                    }
                }
            }
        }
        let mut cursor = node.walk();
        for ch in node.children(&mut cursor) {
            walk(
                ch,
                rel_path,
                source,
                changed_lines,
                helpers,
                audit_skips,
                tests_scanned,
                inline_test_lines,
                findings,
            );
        }
    }

    walk(
        tree.root_node(),
        rel_path,
        source,
        changed_lines,
        &assertion_helpers,
        audit_skips,
        &mut tests_scanned,
        &mut inline_test_lines,
        &mut findings,
    );
    Ok(FileAuditResult {
        findings,
        tests_scanned,
        inline_test_lines,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collects_tail_returns_try_calls_and_skips_inactive_cfg_os() {
        let src = r#"
#[cfg(target_os = "freebsd")]
pub fn freebsd_only(x: i32) -> bool {
    x > 0
}

pub fn save_and_ok(x: i32) -> Result<bool, &'static str> {
    persist(x)?;
    Ok(true)
}

pub fn maybe_val(x: i32) -> Option<i32> {
    Some(x)
}
"#;
        let lines: BTreeSet<usize> = (1..=20).collect();
        let mutants = collect_mutants("src/lib.rs", src, &lines).unwrap();
        assert!(!mutants.iter().any(|m| m.line <= 5));
        assert!(
            mutants
                .iter()
                .any(|m| m.kind == MutantKind::CallDelete && m.original.contains("persist(x)?;"))
        );
        assert!(
            mutants
                .iter()
                .any(|m| m.kind == MutantKind::ReturnCorrupt && m.replacement == "Ok(false)")
        );
        assert!(
            mutants
                .iter()
                .any(|m| m.kind == MutantKind::ReturnCorrupt && m.replacement == "None")
        );
    }

    #[test]
    fn expect_check_trybuild_and_helpers_pass_hollow_audit() {
        let src = r#"
fn assert_valid(x: i32) {
    assert_eq!(x, 1);
}
#[test]
fn uses_expect_test() {
    expect![["ok"]].assert_eq("ok");
}
#[test]
fn uses_assert2() {
    check!(1 == 1);
}
#[test]
fn uses_helper() {
    assert_valid(1);
}
#[test]
fn truly_hollow() {
    let _ = 1 + 1;
}
"#;
        let lines: BTreeSet<usize> = (1..=25).collect();
        let findings = audit_hollow_tests("tests/a.rs", src, &lines).unwrap();
        assert_eq!(findings.len(), 1, "findings: {findings:?}");
        assert_eq!(findings[0].test_name, "truly_hollow");
    }

    #[test]
    fn const_fn_literal_tail_is_not_mutated() {
        // A mutated `const fn` body calls the non-const harness and does not compile.
        let src = r#"
pub const fn enabled() -> bool {
    true
}

pub fn plain() -> bool {
    true
}
"#;
        let lines: BTreeSet<usize> = (1..=10).collect();
        let mutants = collect_mutants("src/flags.rs", src, &lines).unwrap();
        assert!(
            !mutants.iter().any(|m| m.line == 3),
            "const fn tail must not be mutated: {mutants:?}"
        );
        assert!(
            mutants
                .iter()
                .any(|m| m.line == 7 && m.kind == MutantKind::ReturnCorrupt),
            "ordinary fn tail must still be mutated: {mutants:?}"
        );
    }

    #[test]
    fn test_functions_and_cfg_test_items_outside_a_test_module_are_not_mutated() {
        let src = r#"
pub fn real(x: i32) -> bool {
    setup();
    x > 0
}

#[test]
fn loose_test() {
    setup();
    assert!(real(1));
}

#[cfg(test)]
fn test_only_helper(x: i32) -> bool {
    setup();
    x > 0
}

#[tokio::test]
async fn loose_async_test() {
    setup();
}
"#;
        let lines: BTreeSet<usize> = (1..=25).collect();
        let mutants = collect_mutants("src/lib.rs", src, &lines).unwrap();
        assert!(
            mutants
                .iter()
                .any(|m| m.line == 3 && m.kind == MutantKind::CallDelete),
            "production code must still be mutated: {mutants:?}"
        );
        assert!(
            !mutants.iter().any(|m| m.line > 5),
            "test code outside `mod tests` must not be mutated: {mutants:?}"
        );
    }

    #[test]
    fn skip_veto_covers_ignore_text_in_strings_and_comments_only() {
        let src = "const FIXTURE: &str = r#\"\n#[ignore]\n#[test]\nfn a() {}\n\"#;\n\n#[test]\n#[ignore]\nfn real() {}\n";
        let veto = skip_veto_lines(src).unwrap();
        assert!(veto.contains(&2), "string text: {veto:?}");
        assert!(!veto.contains(&8), "real attribute: {veto:?}");
        assert!(
            skip_veto_lines("#[ignore]\nfn broken( {").is_none(),
            "a file that does not parse must fall back to the textual check"
        );
    }
}
