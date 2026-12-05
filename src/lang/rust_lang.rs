use crate::hollow::{FileAuditResult, FindingKind, FindingSeverity, HollowFinding};
use crate::lang::{
    AuditContext, call_node_delete_impact, context, has_ancestor_kind, node_col, node_line,
    node_text, starts_on_changed_line, touches_changed_lines,
};
use crate::mutant::{Impact, LanguageId, Mutant, MutantKind, WrapMode, clean_snippet};
use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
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
                                "Assert the return value at {}:{}; replacing `{}` with `{repl}` kept tests green.",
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
                                impact: call_node_delete_impact(expr, source, false),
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
                        "Assert the tail return value at {}:{}; replacing `{}` with `{repl}` kept tests green.",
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

/// Asserting helpers a test reaches through a `mod name;` file beside it: calls written
/// `name::helper(...)` (or `crate::name::helper(...)` in a crate root, `super::name::helper(...)`
/// from a `mod` declared at the file root), and `helper(...)` brought in by a top-level
/// `use name::helper;` or `use name::{helper, ...};`.
#[derive(Default)]
struct RustModuleHelpers {
    /// `name::helper`
    qualified: BTreeSet<String>,
    /// `helper` (imported by name)
    imported: BTreeSet<String>,
    /// The audited file is a crate root, so `crate::name` is the `name` declared in it.
    crate_root: bool,
}

/// The module helpers one test can reach. Names imported by a file-level `use` count only for a
/// test at the file root (a test in a nested `mod` does not see that `use`), and not when the test
/// body rebinds the name (a nested `fn`, a `let` binding or a closure parameter).
struct RustTestModuleView<'a> {
    helpers: &'a RustModuleHelpers,
    imported_in_scope: bool,
    rebound: BTreeSet<String>,
    /// The test sits in a `mod` declared at the file root, so `super::name` is the file's `name`.
    super_is_file_root: bool,
}

impl<'a> RustTestModuleView<'a> {
    fn for_test(
        helpers: &'a RustModuleHelpers,
        test_fn: Node<'_>,
        body: Node<'_>,
        source: &str,
    ) -> Self {
        let imported_in_scope = test_fn.parent().is_some_and(|p| p.kind() == "source_file");
        let mut rebound = BTreeSet::new();
        if imported_in_scope && !helpers.imported.is_empty() {
            rust_rebound_names(body, source, &mut rebound);
        }
        let mut mod_depth = 0;
        let mut cur = test_fn.parent();
        while let Some(p) = cur {
            if p.kind() == "mod_item" {
                mod_depth += 1;
            }
            cur = p.parent();
        }
        Self {
            helpers,
            imported_in_scope,
            rebound,
            super_is_file_root: mod_depth == 1,
        }
    }

    fn is_helper_call(&self, func_node: Node<'_>, source: &str) -> bool {
        match func_node.kind() {
            "identifier" => {
                let name = node_text(func_node, source);
                self.imported_in_scope
                    && self.helpers.imported.contains(name)
                    && !self.rebound.contains(name)
            }
            "scoped_identifier" => {
                let compact: String = node_text(func_node, source)
                    .chars()
                    .filter(|c| !c.is_whitespace())
                    .collect();
                let local = if let Some(rest) = compact.strip_prefix("crate::") {
                    self.helpers.crate_root.then_some(rest)
                } else if let Some(rest) = compact.strip_prefix("super::") {
                    self.super_is_file_root.then_some(rest)
                } else {
                    Some(compact.as_str())
                };
                local.is_some_and(|path| self.helpers.qualified.contains(path))
            }
            _ => false,
        }
    }
}

/// Names a function body binds itself: nested `fn` items, identifiers in `let` patterns and in
/// closure parameters.
fn rust_rebound_names(node: Node<'_>, source: &str, out: &mut BTreeSet<String>) {
    fn pattern_idents(node: Node<'_>, source: &str, out: &mut BTreeSet<String>) {
        if node.kind() == "identifier" {
            out.insert(node_text(node, source).to_string());
        }
        let mut c = node.walk();
        for ch in node.named_children(&mut c) {
            pattern_idents(ch, source, out);
        }
    }
    match node.kind() {
        "function_item" => {
            if let Some(name) = node.child_by_field_name("name") {
                out.insert(node_text(name, source).to_string());
            }
        }
        "let_declaration" => {
            if let Some(pat) = node.child_by_field_name("pattern") {
                pattern_idents(pat, source, out);
            }
        }
        "closure_expression" => {
            if let Some(params) = node.child_by_field_name("parameters") {
                let mut c = params.walk();
                for p in params.named_children(&mut c) {
                    // `|x: i32|` is a `parameter` whose pattern is `x`; skip the type.
                    let pat = if p.kind() == "parameter" {
                        p.child_by_field_name("pattern")
                    } else {
                        Some(p)
                    };
                    if let Some(pat) = pat {
                        pattern_idents(pat, source, out);
                    }
                }
            }
        }
        _ => {}
    }
    let mut c = node.walk();
    for ch in node.named_children(&mut c) {
        rust_rebound_names(ch, source, out);
    }
}

/// `dir` is a package's `tests/` folder (beside its `Cargo.toml`), whose files are crate roots.
fn rust_is_crate_test_root(dir: &str, ctx: &AuditContext) -> bool {
    dir.rsplit('/').next() == Some("tests")
        && ctx.exists(&context::join(context::parent_dir(dir), "Cargo.toml"))
}

/// `rel_path` is a crate root: `src/lib.rs` or `src/main.rs` of a package, or a file directly in
/// its `tests/`.
fn rust_is_crate_root(rel_path: &str, ctx: &AuditContext) -> bool {
    let dir = context::parent_dir(rel_path);
    let file = rel_path.rsplit('/').next().unwrap_or(rel_path);
    rust_is_crate_test_root(dir, ctx)
        || (matches!(file, "lib.rs" | "main.rs")
            && dir.rsplit('/').next() == Some("src")
            && ctx.exists(&context::join(context::parent_dir(dir), "Cargo.toml")))
}

/// The file a `mod name;` declared in `rel_path` loads, following Rust's lookup: from a crate
/// root (`lib.rs`, `main.rs`, a file directly in a package's `tests/`) or a `mod.rs`, it is
/// `name.rs` or `name/mod.rs` beside it; from any other `a.rs`, `a/name.rs` or `a/name/mod.rs`.
fn rust_module_file(rel_path: &str, name: &str, ctx: &AuditContext) -> Option<String> {
    let dir = context::parent_dir(rel_path);
    let file = rel_path.rsplit('/').next().unwrap_or(rel_path);
    let stem = file.strip_suffix(".rs")?;
    let is_crate_test_root = rust_is_crate_test_root(dir, ctx);
    let base = if matches!(file, "lib.rs" | "main.rs" | "mod.rs") || is_crate_test_root {
        dir.to_string()
    } else {
        context::join(dir, stem)
    };
    [
        context::join(&base, &format!("{name}.rs")),
        context::join(&base, &format!("{name}/mod.rs")),
    ]
    .into_iter()
    .find(|p| ctx.exists(p))
}

/// Names of the top-level functions of a module file that assert in their own body, by the rule
/// used for same-file helpers (an assertion macro, in test code). `module_is_test` says the
/// module is test code as a whole (a test path, or declared from test code). An inner
/// `#![cfg(...)]` at the top of the file does not make it test code: `any(test, feature = "x")`
/// is production code, and telling the forms apart is left alone.
fn rust_module_file_helpers(text: &str, module_is_test: bool) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let Ok(mut parser) = make_parser() else {
        return out;
    };
    let Some(tree) = parser.parse(text, None) else {
        return out;
    };
    let root = tree.root_node();
    let mut c = root.walk();
    for item in root.named_children(&mut c) {
        if item.kind() == "function_item"
            && (module_is_test || is_in_any_cfg_test_scope(item, text))
            && let Some(name) = item.child_by_field_name("name")
            && let Some(body) = item.child_by_field_name("body")
            && rust_has_test_assertion_macro(body, text)
        {
            out.insert(node_text(name, text).to_string());
        }
    }
    out
}

fn rust_item_has_path_attr(item: Node<'_>, source: &str) -> bool {
    let mut prev = item.prev_sibling();
    while let Some(sib) = prev {
        match sib.kind() {
            "attribute_item" => {
                let mut c = sib.walk();
                let is_path = sib.named_children(&mut c).any(|a| {
                    a.kind() == "attribute"
                        && a.named_child(0)
                            .is_some_and(|id| node_text(id, source).trim() == "path")
                });
                if is_path {
                    return true;
                }
            }
            "line_comment" | "block_comment" => {}
            _ => return false,
        }
        prev = sib.prev_sibling();
    }
    false
}

fn collect_rust_module_helpers(
    root: Node<'_>,
    rel_path: &str,
    source: &str,
    ctx: &AuditContext,
) -> RustModuleHelpers {
    let mut out = RustModuleHelpers {
        crate_root: rust_is_crate_root(rel_path, ctx),
        ..RustModuleHelpers::default()
    };
    let file_is_test = is_rust_test_file_path(rel_path);
    // `name` -> asserting helpers of its file, for each top-level `mod name;` that resolves.
    let mut modules: BTreeMap<String, Arc<BTreeSet<String>>> = BTreeMap::new();
    let mut c = root.walk();
    let items: Vec<Node<'_>> = root.named_children(&mut c).collect();
    for item in &items {
        if item.kind() != "mod_item" || item.child_by_field_name("body").is_some() {
            continue;
        }
        let Some(name) = item.child_by_field_name("name") else {
            continue;
        };
        let name = node_text(name, source).trim();
        if rust_item_has_path_attr(*item, source) {
            continue;
        }
        let Some(path) = rust_module_file(rel_path, name, ctx) else {
            continue;
        };
        let module_is_test = file_is_test
            || is_rust_test_file_path(&path)
            || is_in_any_cfg_test_scope(*item, source);
        let key = format!("{path}\0{module_is_test}");
        let helpers = ctx.cached("rust-module-helpers", &key, || {
            ctx.read(&path)
                .map(|text| rust_module_file_helpers(&text, module_is_test))
                .unwrap_or_default()
        });
        modules.insert(name.to_string(), helpers);
    }
    for (name, helpers) in &modules {
        for h in helpers.iter() {
            out.qualified.insert(format!("{name}::{h}"));
        }
    }
    for item in &items {
        if item.kind() != "use_declaration" {
            continue;
        }
        let Some(arg) = item.child_by_field_name("argument") else {
            continue;
        };
        let (path, names): (Node<'_>, Vec<Node<'_>>) = match arg.kind() {
            "scoped_identifier" => match (
                arg.child_by_field_name("path"),
                arg.child_by_field_name("name"),
            ) {
                (Some(p), Some(n)) => (p, vec![n]),
                _ => continue,
            },
            "scoped_use_list" => {
                let (Some(p), Some(list)) = (
                    arg.child_by_field_name("path"),
                    arg.child_by_field_name("list"),
                ) else {
                    continue;
                };
                let mut lc = list.walk();
                (p, list.named_children(&mut lc).collect())
            }
            _ => continue,
        };
        if path.kind() != "identifier" {
            continue;
        }
        let Some(helpers) = modules.get(node_text(path, source).trim()) else {
            continue;
        };
        for n in names {
            let n_txt = node_text(n, source).trim();
            if n.kind() == "identifier" && helpers.contains(n_txt) {
                out.imported.insert(n_txt.to_string());
            }
        }
    }
    out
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
    audit_hollow_tests_with_ctx(
        rel_path,
        source,
        changed_lines,
        audit_skips,
        &AuditContext::none(),
    )
}

/// Like `audit_hollow_tests_detailed`, with read access to the files around `rel_path`.
pub fn audit_hollow_tests_with_ctx(
    rel_path: &str,
    source: &str,
    changed_lines: &BTreeSet<usize>,
    audit_skips: bool,
    ctx: &AuditContext,
) -> Result<FileAuditResult> {
    let mut parser = make_parser()?;
    let tree = parser
        .parse(source, None)
        .context("failed to parse Rust file for test audit")?;
    let assertion_helpers = collect_rust_assertion_helpers(tree.root_node(), rel_path, source);
    let module_helpers = collect_rust_module_helpers(tree.root_node(), rel_path, source, ctx);
    let mut findings = Vec::new();
    let mut tests_scanned = 0usize;
    let mut inline_test_lines = 0usize;

    fn has_rust_assertion(
        node: Node<'_>,
        source: &str,
        helpers: &RustTestHelpers,
        module_helpers: &RustTestModuleView<'_>,
    ) -> bool {
        if rust_has_direct_assertion(node, source) {
            return true;
        }
        if node.kind() == "call_expression"
            && let Some(f) = node.child_by_field_name("function")
            && (rust_is_helper_call(f, source, helpers) || module_helpers.is_helper_call(f, source))
        {
            return true;
        }
        let mut cursor = node.walk();
        for ch in node.children(&mut cursor) {
            if has_rust_assertion(ch, source, helpers, module_helpers) {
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
        module_helpers: &RustModuleHelpers,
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
                let first_finding = findings.len();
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
                        key: None,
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
                        && !has_rust_assertion(
                            body,
                            source,
                            helpers,
                            &RustTestModuleView::for_test(module_helpers, node, body, source),
                        )
                    {
                        findings.push(HollowFinding {
                            key: None,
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
                super::key_test_findings(&mut findings[first_finding..], node, source);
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
                module_helpers,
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
        &module_helpers,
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
    fn rust_housekeeping_calls_rank_low_business_calls_critical() {
        let src = "pub async fn work(db: &Db, conn: &mut Conn, v: &mut Vec<i32>) -> Result<(), E> {\n    std::thread::sleep(DELAY);\n    tokio::time::sleep(DELAY).await;\n    conn.close()?;\n    sleep_until_ready_and_commit(db);\n    db.save(v)?;\n    Ok(())\n}\n";
        let lines: BTreeSet<usize> = (1..=20).collect();
        let m = collect_mutants("src/lib.rs", src, &lines).unwrap();
        let imp = |needle: &str| {
            m.iter()
                .find(|x| x.kind == MutantKind::CallDelete && x.original.contains(needle))
                .unwrap_or_else(|| panic!("no call-delete for {needle}: {m:#?}"))
                .impact
        };
        assert_eq!(imp("std::thread::sleep"), Impact::Low);
        assert_eq!(imp("tokio::time::sleep"), Impact::Low);
        assert_eq!(
            imp("conn.close()"),
            Impact::Critical,
            "Rust has no finally or defer"
        );
        assert_eq!(imp("sleep_until_ready_and_commit(db)"), Impact::Critical);
        assert_eq!(imp("db.save(v)"), Impact::Critical);
    }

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

    fn rust_zero_assertion_tests(files: &[(&str, &str)], audited: &str) -> Vec<String> {
        let ctx = AuditContext::in_memory(files.iter().copied());
        let src = files
            .iter()
            .find(|(p, _)| *p == audited)
            .map(|(_, s)| *s)
            .unwrap();
        let lines: BTreeSet<usize> = (1..=src.lines().count() + 1).collect();
        let mut names: Vec<String> = audit_hollow_tests_with_ctx(audited, src, &lines, false, &ctx)
            .unwrap()
            .findings
            .into_iter()
            .filter(|f| f.kind == FindingKind::ZeroAssertions)
            .map(|f| f.test_name)
            .collect();
        names.sort();
        names
    }

    const COMMON: &str = r#"
pub fn check(x: i32) {
    assert_eq!(x, 1);
}
pub fn setup() -> i32 {
    1
}
pub fn check_twice(x: i32) {
    check(x);
}
pub mod inner {
    pub fn quiet(x: i32) {
        assert_eq!(x, 1);
    }
}
pub fn quiet(_x: i32) {}
"#;

    #[test]
    fn rust_helpers_in_a_mod_file_count_as_asserts() {
        let test_file = r#"
mod common;
use common::check;
use common::{setup, check_twice};
use common::check as verify;

#[test]
fn qualified_helper() {
    common::check(setup());
}
#[test]
fn imported_helper() {
    check(1);
}
#[test]
fn helper_without_assert() {
    common::setup();
}
#[test]
fn two_hops_away() {
    check_twice(1);
}
#[test]
fn aliased_import() {
    verify(1);
}
#[test]
fn nested_module_path() {
    common::inner::quiet(1);
}
#[test]
fn same_name_in_a_nested_module() {
    common::quiet(1);
}
"#;
        let expected = vec![
            "aliased_import",
            "helper_without_assert",
            "nested_module_path",
            "same_name_in_a_nested_module",
            "two_hops_away",
        ];
        for module_path in ["tests/common/mod.rs", "tests/common.rs"] {
            let files = [
                ("Cargo.toml", "[package]"),
                ("tests/it.rs", test_file),
                (module_path, COMMON),
            ];
            assert_eq!(
                rust_zero_assertion_tests(&files, "tests/it.rs"),
                expected,
                "{module_path}"
            );
        }
        // Without the module file every test is flagged.
        let files = [("Cargo.toml", "[package]"), ("tests/it.rs", test_file)];
        assert_eq!(rust_zero_assertion_tests(&files, "tests/it.rs").len(), 7);
    }

    #[test]
    fn rust_imported_helper_counts_only_at_the_file_root_and_unshadowed() {
        let test_file = r#"
mod common;
use common::check;

#[test]
fn imported_helper() {
    check(1);
}
#[test]
fn shadowed_by_a_nested_fn() {
    fn check(_x: i32) {}
    check(2);
}
#[test]
fn shadowed_by_a_closure() {
    let check = |_x: i32| {};
    check(2);
}
#[test]
fn shadowed_by_a_closure_parameter() {
    let run = |check: fn(i32)| check(2);
    run(common::setup_fn());
}
#[test]
fn shadowed_by_a_tuple_let() {
    let (check, _y) = (|_x: i32| {}, 1);
    check(2);
}
#[test]
fn qualified_call_is_not_shadowed() {
    fn check(_x: i32) {}
    common::check(1);
}
mod inner {
    fn check(_x: i32) {}
    #[test]
    fn nested_module_test() {
        check(2);
    }
    #[test]
    fn nested_module_qualified() {
        super::common::check(1);
    }
    mod deeper {
        #[test]
        fn super_is_not_the_file_root() {
            super::common::check(1);
        }
    }
}
"#;
        let files = [
            ("Cargo.toml", "[package]"),
            ("tests/it.rs", test_file),
            ("tests/common.rs", COMMON),
        ];
        assert_eq!(
            rust_zero_assertion_tests(&files, "tests/it.rs"),
            vec![
                "nested_module_test",
                "shadowed_by_a_closure",
                "shadowed_by_a_closure_parameter",
                "shadowed_by_a_nested_fn",
                "shadowed_by_a_tuple_let",
                "super_is_not_the_file_root",
            ]
        );
    }

    const QUIET: &str = "pub fn check(_x: i32) {}\npub fn setup() -> i32 {\n    1\n}\n";

    #[test]
    fn rust_unit_tests_reach_mod_file_helpers_through_crate_and_super() {
        let lib = r#"
#[cfg(test)]
mod helpers;
#[cfg(test)]
mod quiet;

#[cfg(test)]
mod tests {
    #[test]
    fn super_path() {
        super::helpers::check(1);
    }
    #[test]
    fn crate_path() {
        crate::helpers::check(1);
    }
    #[test]
    fn helper_without_assert() {
        crate::helpers::setup();
        super::helpers::setup();
    }
    #[test]
    fn never_calls_the_helper() {
        let _ = 1 + 1;
    }
    #[test]
    fn same_name_in_another_module() {
        super::quiet::check(1);
        crate::quiet::check(1);
    }
    #[test]
    fn same_name_in_a_nested_module() {
        crate::helpers::inner::quiet(1);
    }
    mod helpers {
        pub fn check(_x: i32) {}
    }
    mod deeper {
        #[test]
        fn super_is_not_the_file_root() {
            super::helpers::check(1);
        }
        #[test]
        fn crate_from_deeper() {
            crate::helpers::check(1);
        }
    }
}
"#;
        for module_path in ["src/helpers.rs", "src/helpers/mod.rs"] {
            let files = [
                ("Cargo.toml", "[package]"),
                ("src/lib.rs", lib),
                (module_path, COMMON),
                ("src/quiet.rs", QUIET),
            ];
            assert_eq!(
                rust_zero_assertion_tests(&files, "src/lib.rs"),
                vec![
                    "helper_without_assert",
                    "never_calls_the_helper",
                    "same_name_in_a_nested_module",
                    "same_name_in_another_module",
                    "super_is_not_the_file_root",
                ],
                "{module_path}"
            );
        }

        // In a file that is not a crate root, `crate::helpers` is another module than the
        // `helpers` it declares, while `super::helpers` from its `mod tests` is that one.
        let net = r#"
#[cfg(test)]
mod helpers;

#[cfg(test)]
mod tests {
    #[test]
    fn super_path() {
        super::helpers::check(1);
    }
    #[test]
    fn crate_path_is_another_module() {
        crate::helpers::check(1);
    }
}
"#;
        let files = [
            ("Cargo.toml", "[package]"),
            ("src/net.rs", net),
            ("src/net/helpers.rs", COMMON),
            ("src/helpers.rs", QUIET),
        ];
        assert_eq!(
            rust_zero_assertion_tests(&files, "src/net.rs"),
            vec!["crate_path_is_another_module"]
        );
        // `src/lib.rs` is a crate root only in a package.
        let files = [("src/lib.rs", lib), ("src/helpers.rs", COMMON)];
        assert!(
            rust_zero_assertion_tests(&files, "src/lib.rs").contains(&"crate_path".to_string())
        );
    }

    #[test]
    fn rust_mod_file_with_an_inner_cfg_is_not_test_code() {
        let lib = "mod helpers;\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn uses_helper() {\n        helpers::check(1);\n    }\n}\n";
        let helpers =
            |attr: &str| format!("{attr}\npub fn check(x: i32) {{\n    assert_eq!(x, 1);\n}}\n");
        let flagged = vec!["uses_helper".to_string()];
        for attr in [
            "#![cfg(test)]",
            "#![cfg(all(test, unix))]",
            "#![cfg(any(test, feature = \"std\"))]",
            "#![cfg(not(test))]",
            "#![allow(dead_code)]",
            "",
        ] {
            let module = helpers(attr);
            let files = [
                ("Cargo.toml", "[package]"),
                ("src/lib.rs", lib),
                ("src/helpers.rs", module.as_str()),
            ];
            assert_eq!(
                rust_zero_assertion_tests(&files, "src/lib.rs"),
                flagged,
                "{attr}"
            );
        }
    }

    #[test]
    fn rust_mod_file_lookup_follows_rust_rules_and_not_path_attrs() {
        let call = |decl: &str| {
            format!("{decl}\n#[test]\nfn uses_helper() {{\n    helpers::check(1);\n}}\n")
        };
        let plain = call("mod helpers;");
        let cfg_test = call("#[cfg(test)]\nmod helpers;");
        let with_path = call("#[path = \"helpers.rs\"]\nmod helpers;");
        let flagged = vec!["uses_helper".to_string()];
        let none: Vec<String> = Vec::new();
        type Case<'a> = (Vec<(&'a str, &'a str)>, &'a str, &'a Vec<String>);
        let cases: Vec<Case<'_>> = vec![
            // A non-root file `a.rs` loads `a/name.rs`.
            (
                vec![("src/net.rs", &cfg_test), ("src/net/helpers.rs", COMMON)],
                "src/net.rs",
                &none,
            ),
            (
                vec![("src/net.rs", &cfg_test), ("src/helpers.rs", COMMON)],
                "src/net.rs",
                &flagged,
            ),
            // A `mod.rs` loads beside itself.
            (
                vec![
                    ("src/net/mod.rs", &cfg_test),
                    ("src/net/helpers.rs", COMMON),
                ],
                "src/net/mod.rs",
                &none,
            ),
            // `tests/sub/x.rs` is not a crate root.
            (
                vec![
                    ("Cargo.toml", "[package]"),
                    ("tests/sub/x.rs", &plain),
                    ("tests/sub/helpers.rs", COMMON),
                ],
                "tests/sub/x.rs",
                &flagged,
            ),
            // `tests/` is a crate-test folder only beside a Cargo.toml.
            (
                vec![("src/tests/x.rs", &plain), ("src/tests/helpers.rs", COMMON)],
                "src/tests/x.rs",
                &flagged,
            ),
            (
                vec![
                    ("crates/a/Cargo.toml", "[package]"),
                    ("crates/a/tests/x.rs", &plain),
                    ("crates/a/tests/helpers/mod.rs", COMMON),
                ],
                "crates/a/tests/x.rs",
                &none,
            ),
            // `#[path]` is not followed.
            (
                vec![
                    ("Cargo.toml", "[package]"),
                    ("tests/x.rs", &with_path),
                    ("tests/helpers.rs", COMMON),
                ],
                "tests/x.rs",
                &flagged,
            ),
            // Production code with an assert is not a test helper.
            (
                vec![("src/lib.rs", &plain), ("src/helpers.rs", COMMON)],
                "src/lib.rs",
                &flagged,
            ),
            (
                vec![("src/lib.rs", &cfg_test), ("src/helpers.rs", COMMON)],
                "src/lib.rs",
                &none,
            ),
        ];
        for (files, audited, expected) in cases {
            assert_eq!(
                &rust_zero_assertion_tests(&files, audited),
                expected,
                "{audited}: {:?}",
                files.iter().map(|(p, _)| *p).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn rust_mod_files_are_read_once_per_audit() {
        let ctx = AuditContext::in_memory([
            ("Cargo.toml", "[package]".to_string()),
            ("tests/common/mod.rs", COMMON.to_string()),
            (
                "tests/a.rs",
                "mod common;\n#[test]\nfn t() { common::check(1); }\n".to_string(),
            ),
        ]);
        let src = "mod common;\n#[test]\nfn t() { common::check(1); }\n";
        let lines: BTreeSet<usize> = (1..=4).collect();
        for _ in 0..50 {
            let res = audit_hollow_tests_with_ctx("tests/a.rs", src, &lines, false, &ctx).unwrap();
            assert!(res.findings.is_empty());
        }
        assert_eq!(ctx.files_read(), 1);
    }
}
