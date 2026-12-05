use crate::hollow::{FileAuditResult, FindingKind, FindingSeverity, HollowFinding};
use crate::lang::{
    call_node_delete_impact, has_ancestor_kind, in_cleanup_block, node_col, node_line, node_text,
    starts_on_changed_line, touches_changed_lines,
};
use crate::mutant::{Impact, LanguageId, Mutant, MutantKind, WrapMode, clean_snippet};
use anyhow::{Context, Result};
use std::collections::{BTreeSet, HashMap};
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

fn return_corrupt_replacement(
    expr: Node<'_>,
    is_ts: bool,
    source: &str,
) -> Option<(String, String)> {
    let expr_txt = node_text(expr, source).trim();
    if matches!(
        expr_txt,
        "" | "null" | "undefined" | "false" | "\"\"" | "''" | "[]" | "{}"
    ) || expr.kind() == "object"
    {
        return None;
    }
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
        // Keep `(undefined as any)` in TS/TSX so callers importing inferred-return functions
        // under ts-jest / tsc do not see widened `T | undefined` return types!
        "(undefined as any)".to_string()
    } else {
        "undefined".to_string()
    };
    let display = if is_ts && repl == "(undefined as any)" {
        "undefined".to_string()
    } else {
        repl.clone()
    };
    Some((repl, display))
}

/// Detect null-narrowing guards like `x && x.y` or `user && user.name` where flipping `&&` to `||`
/// would throw at runtime on null/undefined or fail strict type-checks.
fn looks_like_narrowing_and(left: Node<'_>, right: Node<'_>, source: &str) -> bool {
    let l = node_text(left, source).trim();
    let r = node_text(right, source);
    if l.is_empty() {
        return false;
    }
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

/// The `||` mirror of `looks_like_narrowing_and`: `!user || !user.active` guards `user`, and
/// flipping it to `&&` reads `user.active` where `user` is known to be missing, which a
/// type-checked runner rejects at compile time instead of a test catching it.
fn looks_like_narrowing_or(left: Node<'_>, right: Node<'_>, source: &str) -> bool {
    let l = node_text(left, source).trim();
    let guarded = if let Some(rest) = l.strip_prefix('!') {
        rest.trim()
    } else {
        [" == null", " === null", " === undefined", " == undefined"]
            .iter()
            .find_map(|suffix| l.strip_suffix(suffix))
            .map(str::trim)
            .unwrap_or("")
    };
    if guarded.is_empty() || guarded.starts_with('!') {
        return false;
    }
    let r = node_text(right, source);
    r.contains(&format!("{guarded}."))
        || r.contains(&format!("{guarded}["))
        || r.contains(&format!("{guarded}("))
}

/// True when `node` is (part of) the condition of an `if`, `while`, `do` or ternary, looking
/// through parentheses, `!` and enclosing `&&` / `||`.
fn is_in_condition_position(node: Node<'_>, source: &str) -> bool {
    node.parent().is_some_and(|p| {
        let operator = p
            .child_by_field_name("operator")
            .map(|o| node_text(o, source));
        match p.kind() {
            "parenthesized_expression" => is_in_condition_position(p, source),
            "unary_expression" => operator == Some("!") && is_in_condition_position(p, source),
            "binary_expression" => {
                matches!(operator, Some("&&") | Some("||")) && is_in_condition_position(p, source)
            }
            "if_statement" | "while_statement" | "do_statement" | "ternary_expression" => p
                .child_by_field_name("condition")
                .is_some_and(|c| c.id() == node.id()),
            _ => false,
        }
    })
}

/// `return a() || b > 0` / `() => a() || b > 0`: a returned `||` whose operands are both
/// comparisons, calls or negations is a boolean result, so flipping it is a real logic check.
fn is_boolean_return_or(node: Node<'_>, source: &str) -> bool {
    fn boolish(n: Node<'_>, source: &str) -> bool {
        match n.kind() {
            "parenthesized_expression" => n.named_child(0).is_some_and(|i| boolish(i, source)),
            "call_expression" | "true" | "false" => true,
            "unary_expression" => n
                .child_by_field_name("operator")
                .is_some_and(|o| node_text(o, source) == "!"),
            "binary_expression" => {
                let op = n
                    .child_by_field_name("operator")
                    .map(|o| node_text(o, source))
                    .unwrap_or("");
                match op {
                    "===" | "!==" | "==" | "!=" | "<" | ">" | "<=" | ">=" | "instanceof" | "in" => {
                        true
                    }
                    "&&" | "||" => {
                        n.child_by_field_name("left")
                            .is_some_and(|l| boolish(l, source))
                            && n.child_by_field_name("right")
                                .is_some_and(|r| boolish(r, source))
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }
    let operands_boolish = node
        .child_by_field_name("left")
        .is_some_and(|l| boolish(l, source))
        && node
            .child_by_field_name("right")
            .is_some_and(|r| boolish(r, source));
    if !operands_boolish {
        return false;
    }
    let mut cur = node;
    while let Some(p) = cur.parent() {
        match p.kind() {
            "parenthesized_expression" => cur = p,
            "return_statement" => return true,
            "arrow_function" => {
                return p
                    .child_by_field_name("body")
                    .is_some_and(|b| b.id() == cur.id());
            }
            _ => return false,
        }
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
                            key: String::new(),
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
                            let already_guard = !has_else
                                && node
                                    .child_by_field_name("consequence")
                                    .map(is_early_exit_stmt)
                                    .unwrap_or(false);
                            if !already_guard {
                                out.push(Mutant {
                                    id: 0,
                                    key: String::new(),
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
                                    key: String::new(),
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
                    if let Some(expr) = node.named_child(0)
                        && let Some((repl, display_repl)) =
                            return_corrupt_replacement(expr, is_ts, source)
                    {
                        let expr_txt = node_text(expr, source).trim();
                        out.push(Mutant {
                            id: 0,
                            key: String::new(),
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
                                "Assert the return value at {}:{}; replacing `{}` with an empty/undefined value kept tests green.",
                                rel_path,
                                line,
                                clean_snippet(expr_txt, 56)
                            ),
                        });
                    }
                }
                "arrow_function" => {
                    // Mutate concise expression-body arrow functions assigned to variables/exports/fields
                    // (e.g. `export const isAdmin = (u) => u.role === 'admin'` or `const fee = () => 10`)
                    let is_named_fn = matches!(
                        node.parent().map(|p| p.kind()),
                        Some(
                            "variable_declarator"
                                | "assignment_expression"
                                | "pair"
                                | "public_field_definition"
                                | "export_statement"
                        )
                    );
                    if is_named_fn
                        && let Some(body) = node.child_by_field_name("body")
                        && body.kind() != "statement_block"
                        && !matches!(
                            body.kind(),
                            "parenthesized_expression" | "binary_expression" | "object"
                        )
                        && let Some((repl, display_repl)) =
                            return_corrupt_replacement(body, is_ts, source)
                    {
                        let body_txt = node_text(body, source).trim();
                        out.push(Mutant {
                            id: 0,
                            key: String::new(),
                            file: rel_path.to_string(),
                            language: lang,
                            line: node_line(body),
                            column: node_col(body),
                            start_byte: body.start_byte(),
                            end_byte: body.end_byte(),
                            kind: MutantKind::ReturnCorrupt,
                            impact: Impact::Critical,
                            wrap_mode: WrapMode::Expr,
                            original: format!("=> {}", clean_snippet(body_txt, 90)),
                            replacement: repl,
                            display_replacement: format!("=> {display_repl}"),
                            hint: format!(
                                "Assert the arrow function's return value at {}:{}; replacing `{}` kept tests green.",
                                rel_path,
                                node_line(body),
                                clean_snippet(body_txt, 56)
                            ),
                        });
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
                                key: String::new(),
                                file: rel_path.to_string(),
                                language: lang,
                                line,
                                column: col,
                                start_byte: node.start_byte(),
                                end_byte: node.end_byte(),
                                kind: MutantKind::CallDelete,
                                impact: call_node_delete_impact(
                                    expr,
                                    source,
                                    in_cleanup_block(
                                        node,
                                        &["finally_clause"],
                                        &[
                                            "function_declaration",
                                            "function_expression",
                                            "function",
                                            "generator_function",
                                            "generator_function_declaration",
                                            "arrow_function",
                                            "method_definition",
                                            "class_declaration",
                                            "class",
                                        ],
                                    ),
                                ),
                                wrap_mode: WrapMode::StmtSkip,
                                original: clean_snippet(orig, 110),
                                replacement: String::new(),
                                display_replacement: "/* call deleted */".to_string(),
                                hint: format!(
                                    "Verify the side effect of `{}` at {}:{}; deleting this call left all tests passing.",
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
                            // TS only flips `||` where it is a condition: as a value default
                            // (`a || fallback`) the flip mostly yields type noise, not a logic bug.
                            "||" if !is_ts
                                || ((is_in_condition_position(node, source)
                                    || is_boolean_return_or(node, source))
                                    && !looks_like_narrowing_or(left, right, source)) =>
                            {
                                Some(("&&", MutantKind::LogicFlip, Impact::High))
                            }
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
                                key: String::new(),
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
                                    key: String::new(),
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

const DENO_ASSERT_FNS: &[&str] = &[
    "assert",
    "assertEquals",
    "assertNotEquals",
    "assertStrictEquals",
    "assertNotStrictEquals",
    "assertAlmostEquals",
    "assertArrayIncludes",
    "assertMatch",
    "assertNotMatch",
    "assertThrows",
    "assertRejects",
    "assertExists",
    "assertObjectMatch",
    "assertInstanceOf",
    "assertStringIncludes",
];

const NODE_ASSERT_FNS: &[&str] = &[
    "strictEqual",
    "notStrictEqual",
    "deepStrictEqual",
    "notDeepStrictEqual",
    "partialDeepStrictEqual",
    "deepEqual",
    "notDeepEqual",
    "equal",
    "notEqual",
    "ok",
    "match",
    "doesNotMatch",
    "ifError",
    "throws",
    "doesNotThrow",
    "rejects",
    "doesNotReject",
    "fail",
];

#[derive(Clone, Copy)]
struct ImportBinding<'tree, 'src> {
    module: &'src str,
    export: &'src str,
    require: Option<Node<'tree>>,
}

#[derive(Clone, Copy)]
enum Binding<'tree, 'src> {
    Local(usize),
    Import(ImportBinding<'tree, 'src>),
}

type Bindings<'tree, 'src> = HashMap<(usize, &'src str), Binding<'tree, 'src>>;

fn is_function_scope(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "arrow_function"
            | "function"
            | "function_expression"
            | "function_declaration"
            | "generator_function"
            | "generator_function_declaration"
            | "method_definition"
    )
}

fn js_scope(node: Node<'_>, function_scoped: bool) -> Node<'_> {
    std::iter::successors(Some(node), |n| n.parent())
        .find(|n| {
            n.parent().is_none()
                || is_function_scope(*n)
                || n.kind() == "class_static_block"
                || (!function_scoped
                    && matches!(
                        n.kind(),
                        "statement_block" | "for_statement" | "for_in_statement" | "switch_body"
                    ))
        })
        .expect("declaration belongs to the parsed program")
}

fn module_specifier<'src>(node: Node<'_>, source: &'src str) -> Option<&'src str> {
    (node.kind() == "string").then(|| node_text(node, source).trim_matches(['\'', '"']))
}

fn collect_bindings<'tree, 'src>(root: Node<'tree>, source: &'src str) -> Bindings<'tree, 'src> {
    fn visit<'tree, 'src>(
        node: Node<'tree>,
        source: &'src str,
        bindings: &mut Bindings<'tree, 'src>,
    ) {
        let mut bind = |scope: Node<'tree>, name: Node<'tree>, binding| {
            bindings.insert((scope.id(), node_text(name, source)), binding);
        };
        let local = Binding::Local(node.id());
        match node.kind() {
            "import_statement" => {
                let mut cursor = node.walk();
                if node
                    .children(&mut cursor)
                    .filter(|n| !n.is_extra())
                    .nth(1)
                    .is_some_and(|n| n.kind() == "type")
                {
                    return;
                }
                let scope = js_scope(node, false);
                if let Some(clause) = node
                    .named_children(&mut cursor)
                    .find(|n| n.kind() == "import_require_clause")
                {
                    let mut clause_cursor = clause.walk();
                    if let Some(name) = clause
                        .named_children(&mut clause_cursor)
                        .find(|n| n.kind() == "identifier")
                        && let Some(module) = clause
                            .child_by_field_name("source")
                            .and_then(|n| module_specifier(n, source))
                    {
                        bind(
                            scope,
                            name,
                            Binding::Import(ImportBinding {
                                module,
                                export: "*",
                                require: Some(clause),
                            }),
                        );
                    }
                    return;
                }
                let Some(module) = node
                    .child_by_field_name("source")
                    .and_then(|n| module_specifier(n, source))
                else {
                    return;
                };

                fn imports<'tree, 'src>(
                    node: Node<'tree>,
                    module: &'src str,
                    source: &'src str,
                    bind: &mut impl FnMut(Node<'tree>, Binding<'tree, 'src>),
                ) {
                    let entry = match node.kind() {
                        "identifier" => Some((node, "default")),
                        "namespace_import" => node.named_child(0).map(|name| (name, "*")),
                        "import_specifier" if node.child(0).is_none_or(|n| n.kind() != "type") => {
                            node.child_by_field_name("name").map(|name| {
                                (
                                    node.child_by_field_name("alias").unwrap_or(name),
                                    node_text(name, source).trim_matches(['\'', '"']),
                                )
                            })
                        }
                        "import_statement" | "import_clause" | "named_imports" => {
                            let mut cursor = node.walk();
                            for child in node.named_children(&mut cursor) {
                                imports(child, module, source, bind);
                            }
                            None
                        }
                        _ => None,
                    };
                    if let Some((name, export)) = entry {
                        bind(
                            name,
                            Binding::Import(ImportBinding {
                                module,
                                export,
                                require: None,
                            }),
                        );
                    }
                }

                imports(node, module, source, &mut |name, binding| {
                    bind(scope, name, binding)
                });
                return;
            }
            "variable_declarator" if let Some(pattern) = node.child_by_field_name("name") => {
                let is_var = node
                    .parent()
                    .is_some_and(|p| p.kind() == "variable_declaration");
                let scope = js_scope(node, is_var);
                let require = node.child_by_field_name("value").filter(|n| {
                    n.kind() == "call_expression"
                        && n.child_by_field_name("function").is_some_and(|f| {
                            f.kind() == "identifier" && node_text(f, source) == "require"
                        })
                });
                let module = require
                    .and_then(|call| call.child_by_field_name("arguments"))
                    .and_then(|args| args.named_child(0))
                    .and_then(|arg| module_specifier(arg, source))
                    .unwrap_or("");
                bind_pattern(pattern, &mut |name| {
                    let binding = if require.is_some() {
                        let export = if name == pattern {
                            "*"
                        } else {
                            require_property(pattern, name, source).unwrap_or("")
                        };
                        Binding::Import(ImportBinding {
                            module,
                            export,
                            require,
                        })
                    } else {
                        local
                    };
                    bind(scope, name, binding);
                });
            }
            "function_declaration"
            | "generator_function_declaration"
            | "class_declaration"
            | "abstract_class_declaration"
            | "enum_declaration" => {
                if let Some(parent) = node.parent()
                    && let Some(name) = node.child_by_field_name("name")
                {
                    bind(js_scope(parent, false), name, local);
                }
            }
            "function_expression" | "function" | "generator_function" | "class" => {
                if let Some(name) = node.child_by_field_name("name") {
                    bind(node, name, local);
                }
            }
            "catch_clause" if let Some(param) = node.child_by_field_name("parameter") => {
                bind_pattern(param, &mut |name| bind(node, name, local));
            }
            "for_in_statement"
                if let Some(kind) = node.child_by_field_name("kind")
                    && let Some(left) = node.child_by_field_name("left") =>
            {
                bind_pattern(left, &mut |name| {
                    bind(js_scope(node, kind.kind() == "var"), name, local)
                });
            }
            _ => {}
        }
        if is_function_scope(node)
            && let Some(params) = node
                .child_by_field_name("parameters")
                .or_else(|| node.child_by_field_name("parameter"))
        {
            bind_pattern(params, &mut |name| bind(node, name, local));
        }
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            visit(child, source, bindings);
        }
    }

    let mut bindings = HashMap::new();
    visit(root, source, &mut bindings);
    bindings
}

fn bind_pattern<'tree>(node: Node<'tree>, bind: &mut impl FnMut(Node<'tree>)) {
    let field = match node.kind() {
        "identifier" | "type_identifier" | "shorthand_property_identifier_pattern" => {
            bind(node);
            return;
        }
        "required_parameter" | "optional_parameter" => {
            if let Some(pattern) = node
                .child_by_field_name("pattern")
                .or_else(|| node.child_by_field_name("name"))
            {
                bind_pattern(pattern, bind);
            }
            return;
        }
        "assignment_pattern" | "object_assignment_pattern" => "left",
        "pair_pattern" => "value",
        "array_pattern" | "object_pattern" | "rest_pattern" | "formal_parameters" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                bind_pattern(child, bind);
            }
            return;
        }
        _ => return,
    };
    if let Some(pattern) = node.child_by_field_name(field) {
        bind_pattern(pattern, bind);
    }
}

// Track the original export for simple CommonJS destructuring, including renamed properties.
fn require_property<'src>(
    pattern: Node<'_>,
    name: Node<'_>,
    source: &'src str,
) -> Option<&'src str> {
    if pattern.kind() != "object_pattern" {
        return None;
    }
    let parent = name.parent()?;
    if parent == pattern && name.kind() == "shorthand_property_identifier_pattern" {
        return Some(node_text(name, source));
    }
    if parent.kind() == "pair_pattern" && parent.parent() == Some(pattern) {
        let key = parent.child_by_field_name("key")?;
        return match key.kind() {
            "property_identifier" => Some(node_text(key, source)),
            "string" => module_specifier(key, source),
            _ => None,
        };
    }
    None
}

fn resolve_binding<'tree, 'src>(
    bindings: &Bindings<'tree, 'src>,
    node: Node<'tree>,
    name: &'src str,
) -> Option<Binding<'tree, 'src>> {
    // Bindings live on their declaring scope. A closer local declaration hides the import.
    std::iter::successors(node.parent(), |n| n.parent())
        .find_map(|scope| bindings.get(&(scope.id(), name)).copied())
}

fn is_deno_assert_module(module: &str) -> bool {
    let is_assert_path = |path: &str| path == "assert" || path.starts_with("assert/");
    module == "@std/assert"
        || module.starts_with("@std/assert/")
        || module.strip_prefix("jsr:@std/").is_some_and(|path| {
            is_assert_path(path)
                || path
                    .strip_prefix("assert@")
                    .is_some_and(|version| !version.is_empty())
        })
        || module
            .strip_prefix("https://deno.land/")
            .is_some_and(|path| {
                path.strip_prefix("std/").is_some_and(is_assert_path)
                    || path
                        .strip_prefix("std@")
                        .and_then(|versioned| versioned.split_once('/'))
                        .is_some_and(|(_, path)| is_assert_path(path))
            })
}

fn is_assert_import_call(import: ImportBinding<'_, '_>, members: &[&str]) -> bool {
    let ImportBinding { module, export, .. } = import;
    if matches!(
        module,
        "node:assert" | "node:assert/strict" | "assert" | "assert/strict"
    ) {
        match (export, members) {
            ("default" | "strict", []) => true,
            ("*", []) => import.require.is_some(),
            ("*", ["default"]) => true,
            (name, []) => NODE_ASSERT_FNS.contains(&name),
            ("*" | "default" | "strict", [name] | ["strict" | "default", name]) => {
                *name == "strict" || NODE_ASSERT_FNS.contains(name)
            }
            _ => false,
        }
    } else if is_deno_assert_module(module) {
        match (export, members) {
            (name, []) => DENO_ASSERT_FNS.contains(&name),
            ("*", [name]) => DENO_ASSERT_FNS.contains(name),
            _ => false,
        }
    } else {
        matches!(module, "chai" | "vitest")
            && matches!(
                (export, members),
                ("assert", [] | [_]) | ("*", ["assert"] | ["assert", _])
            )
    }
}

fn is_imported_assertion_helper_name(fn_txt: &str) -> bool {
    // Only bare identifiers explicitly bound by `import` or `require(...)`
    // (e.g. `import { expectNoAccessibilityViolations } from './a11y'`).
    // Same-file definitions (functions, generators, arrows, aliases, mocks, params) NEVER qualify by name.
    if matches!(fn_txt, "expectTypeOf" | "expectType" | "assertType")
        || DENO_ASSERT_FNS.contains(&fn_txt)
    {
        return false;
    }
    let starts_expect_helper = fn_txt
        .strip_prefix("expect")
        .and_then(|r| r.chars().next())
        .is_some_and(|c| c.is_ascii_uppercase());
    let starts_assert_helper = fn_txt
        .strip_prefix("assert")
        .and_then(|r| r.chars().next())
        .is_some_and(|c| c.is_ascii_uppercase());
    starts_expect_helper || starts_assert_helper
}

fn is_direct_assert_call<'tree, 'src>(
    func: Node<'tree>,
    source: &'src str,
    bindings: &Bindings<'tree, 'src>,
    helpers: &BTreeSet<usize>,
) -> bool {
    let fn_txt = node_text(func, source);
    if fn_txt.starts_with("sinon.assert.")
        || fn_txt == "fc.assert"
        || fn_txt == "chai.expect"
        || fn_txt.ends_with(".expect")
        || fn_txt.contains(".should")
    {
        return true;
    }

    let mut base = func;
    let mut members = Vec::new();
    while base.kind() == "member_expression" {
        let (Some(object), Some(property)) = (
            base.child_by_field_name("object"),
            base.child_by_field_name("property"),
        ) else {
            return false;
        };
        members.push(node_text(property, source));
        base = object;
    }
    if base.kind() != "identifier" {
        return false;
    }
    let name = node_text(base, source);
    match resolve_binding(bindings, base, name) {
        Some(Binding::Import(import))
            if import.require.is_none_or(|require| {
                // A TypeScript import-equals clause refers to a module directly.
                require.kind() == "import_require_clause"
                    || resolve_binding(bindings, require, "require").is_none()
            }) =>
        {
            members.reverse();
            is_assert_import_call(import, &members)
                || (members.is_empty() && is_imported_assertion_helper_name(name))
        }
        Some(Binding::Local(id)) => members.is_empty() && helpers.contains(&id),
        _ => false,
    }
}

/// A Jest/Vitest matcher or modifier name: `not`, `resolves`, `rejects`, or `to` followed by an
/// uppercase letter (`toBe`, `toEqual`). Left uncalled at the end of a chain, it checks nothing.
fn is_jest_chain_word(part: &str) -> bool {
    matches!(part, "not" | "resolves" | "rejects")
        || part
            .strip_prefix("to")
            .and_then(|rest| rest.chars().next())
            .is_some_and(|c| c.is_ascii_uppercase())
}

fn is_weak_matcher(base_matcher: &str, matcher_has_args: bool) -> bool {
    match base_matcher {
        "toBeDefined" | "toBeTruthy" | "toBeFalsy" => true,
        // `toThrow(RangeError)` or `toThrow(/msg/)` is strong; bare `toThrow()` is weak!
        "toThrow" | "toThrowError" => !matcher_has_args,
        _ => false,
    }
}

fn is_simple_tautology_arg(txt: &str) -> bool {
    let t = txt.trim();
    !t.is_empty()
        && !t.contains('(')
        && !t.contains(' ')
        && (matches!(t, "true" | "false" | "null" | "undefined")
            || t.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
            || (t.starts_with('\'') && t.ends_with('\''))
            || (t.starts_with('"') && t.ends_with('"')))
}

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

fn node_contains_any_assertion_or_helper(
    node: Node<'_>,
    source: &str,
    helpers: &BTreeSet<usize>,
    bindings: &Bindings<'_, '_>,
) -> bool {
    if node.kind() == "call_expression"
        && let Some(func) = node.child_by_field_name("function")
    {
        let fn_txt = node_text(func, source);
        if matches!(
            fn_txt,
            "expect" | "expect.soft" | "expect.poll" | "expect.element"
        ) || is_direct_assert_call(func, source, bindings, helpers)
        {
            return true;
        }
    }
    let mut cursor = node.walk();
    for ch in node.children(&mut cursor) {
        if node_contains_any_assertion_or_helper(ch, source, helpers, bindings) {
            return true;
        }
    }
    false
}

/// Collect assertion helper declarations to a fixed point, including helpers that call helpers.
fn collect_assertion_helpers<'tree>(
    root: Node<'tree>,
    source: &str,
    bindings: &Bindings<'tree, '_>,
) -> BTreeSet<usize> {
    fn visit<'tree>(node: Node<'tree>, defs: &mut Vec<(usize, Node<'tree>)>) {
        let body = match node.kind() {
            "function_declaration" | "generator_function_declaration" => {
                node.child_by_field_name("body")
            }
            "variable_declarator"
                if node
                    .child_by_field_name("name")
                    .is_some_and(|n| n.kind() == "identifier") =>
            {
                node.child_by_field_name("value")
                    .filter(|n| is_function_scope(*n))
            }
            _ => None,
        };
        if let Some(body) = body {
            defs.push((node.id(), body));
        }
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            visit(child, defs);
        }
    }

    let mut defs = Vec::new();
    visit(root, &mut defs);
    let mut helpers = BTreeSet::new();
    loop {
        let mut added = false;
        for (id, body) in &defs {
            if !helpers.contains(id)
                && node_contains_any_assertion_or_helper(*body, source, &helpers, bindings)
            {
                helpers.insert(*id);
                added = true;
            }
        }
        if !added {
            return helpers;
        }
    }
}

fn test_subject_stem(rel_path: &str) -> Option<String> {
    let fname = rel_path.rsplit('/').next()?.to_ascii_lowercase();
    let stem = fname
        .split(".test.")
        .next()
        .and_then(|s| s.split(".spec.").next())
        .unwrap_or(&fname);
    let stem = stem
        .strip_suffix(".ts")
        .or_else(|| stem.strip_suffix(".tsx"))
        .or_else(|| stem.strip_suffix(".js"))
        .or_else(|| stem.strip_suffix(".jsx"))
        .or_else(|| stem.strip_suffix(".mjs"))
        .or_else(|| stem.strip_suffix(".cjs"))
        .unwrap_or(stem);
    if stem.len() < 3
        || matches!(
            stem,
            "index"
                | "utils"
                | "util"
                | "helpers"
                | "helper"
                | "types"
                | "setup"
                | "mock"
                | "mocks"
                | "common"
        )
    {
        return None;
    }
    Some(stem.to_string())
}

fn normalize_rel_parts(parts: &[&str]) -> Vec<String> {
    let mut stack: Vec<String> = Vec::new();
    for &seg in parts {
        match seg {
            "" | "." => {}
            ".." => {
                if !stack.is_empty() && stack.last().map(String::as_str) != Some("..") {
                    stack.pop();
                } else {
                    stack.push("..".to_string());
                }
            }
            other => stack.push(other.to_ascii_lowercase()),
        }
    }
    stack
}

fn strip_js_ext(s: &str) -> &str {
    s.strip_suffix(".ts")
        .or_else(|| s.strip_suffix(".tsx"))
        .or_else(|| s.strip_suffix(".js"))
        .or_else(|| s.strip_suffix(".jsx"))
        .or_else(|| s.strip_suffix(".mjs"))
        .or_else(|| s.strip_suffix(".cjs"))
        .unwrap_or(s)
}

/// True when `vi.mock(spec)` / `jest.mock(spec)` resolves to the module under test for `rel_path`
/// (sibling `foo.ts` for `foo.test.ts`, parent-of-`__tests__` `../foo` for `__tests__/foo.test.ts`,
/// or mirrored `src/.../foo` for `tests/.../foo.test.ts`) rather than an unrelated module like `../models/user`.
fn is_ts_self_mock_specifier(rel_path: &str, subject_stem: &str, specifier: &str) -> bool {
    let s = specifier
        .trim()
        .trim_matches(|c| c == '\'' || c == '"' || c == '`');
    if !s.starts_with("./") && !s.starts_with("../") {
        return false;
    }
    let test_dir = rel_path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    let mut combined: Vec<&str> = test_dir.split('/').filter(|p| !p.is_empty()).collect();
    combined.extend(s.split('/').filter(|p| !p.is_empty()));
    let mut resolved = normalize_rel_parts(&combined);
    let Some(last) = resolved.pop() else {
        return false;
    };
    let mock_stem = strip_js_ext(&last).to_string();
    if mock_stem != subject_stem {
        return false;
    }

    let test_dir_norm = normalize_rel_parts(&test_dir.split('/').collect::<Vec<_>>());
    // 1. Sibling module: `src/routes/user.test.ts` mocking `./user` -> `src/routes`
    if resolved == test_dir_norm {
        return true;
    }
    // 2. `__tests__` subdir: `src/routes/__tests__/user.test.ts` mocking `../user` -> `src/routes`
    if test_dir_norm.last().map(String::as_str) == Some("__tests__") {
        let mut parent = test_dir_norm.clone();
        parent.pop();
        if resolved == parent {
            return true;
        }
    }
    // 3. `tests/` or `test/` directory (at root OR inside a monorepo package like `packages/a/tests/`)
    //    mirroring `src/` or `lib/` (including optional bucket subdirs like `tests/unit/`):
    //    - `tests/routes/user.test.ts` mocking `../../src/routes/user`
    //    - `tests/unit/inv.test.ts` mocking `../../src/inv`
    //    - `packages/a/tests/cart.test.ts` mocking `../src/cart`
    if let Some(pos) = test_dir_norm
        .iter()
        .rposition(|seg| matches!(seg.as_str(), "tests" | "test"))
    {
        let pkg_prefix = &test_dir_norm[..pos];
        let tail = &test_dir_norm[pos + 1..];
        let trimmed_tail = if tail
            .first()
            .is_some_and(|s| matches!(s.as_str(), "unit" | "integration" | "spec" | "specs"))
        {
            &tail[1..]
        } else {
            tail
        };
        for cand_tail in [tail, trimmed_tail] {
            let mut direct = pkg_prefix.to_vec();
            direct.extend_from_slice(cand_tail);
            let mut mirror_src = pkg_prefix.to_vec();
            mirror_src.push("src".to_string());
            mirror_src.extend_from_slice(cand_tail);
            let mut mirror_lib = pkg_prefix.to_vec();
            mirror_lib.push("lib".to_string());
            mirror_lib.extend_from_slice(cand_tail);
            if resolved == direct || resolved == mirror_src || resolved == mirror_lib {
                return true;
            }
        }
    }
    false
}

fn ts_number_value(text: &str) -> Option<f64> {
    let t = text.replace('_', "").to_ascii_lowercase();
    let t = t.trim_end_matches('n');
    if let Some(h) = t.strip_prefix("0x") {
        u128::from_str_radix(h, 16).ok().map(|v| v as f64)
    } else if let Some(o) = t.strip_prefix("0o") {
        u128::from_str_radix(o, 8).ok().map(|v| v as f64)
    } else if let Some(b) = t.strip_prefix("0b") {
        u128::from_str_radix(b, 2).ok().map(|v| v as f64)
    } else {
        t.parse::<f64>().ok()
    }
}

/// A literal operand whose value is known without running anything.
#[derive(Debug, Clone, PartialEq)]
enum JsLit {
    Num(f64),
    Str(String),
    Bool(bool),
    Null,
    Undefined,
}

fn ts_literal(node: Node<'_>, source: &str) -> Option<JsLit> {
    match node.kind() {
        "number" => ts_number_value(node_text(node, source)).map(JsLit::Num),
        "true" => Some(JsLit::Bool(true)),
        "false" => Some(JsLit::Bool(false)),
        "null" => Some(JsLit::Null),
        "undefined" => Some(JsLit::Undefined),
        // Plain quoted text only; escapes could spell one value two ways.
        "string" => {
            let t = node_text(node, source);
            (t.len() >= 2 && !t.contains('\\')).then(|| JsLit::Str(t[1..t.len() - 1].to_string()))
        }
        "parenthesized_expression" => ts_literal(node.named_child(0)?, source),
        "unary_expression" => {
            let op = node_text(node.child_by_field_name("operator")?, source);
            match (
                op,
                ts_literal(node.child_by_field_name("argument")?, source)?,
            ) {
                ("-", JsLit::Num(v)) => Some(JsLit::Num(-v)),
                ("+", JsLit::Num(v)) => Some(JsLit::Num(v)),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Truth value of a constant JS expression (`true`, `1`, `!0`, `'x'`, `1 === 1`), or `None`
/// when it depends on anything at run time.
fn ts_const_truth(node: Node<'_>, source: &str) -> Option<bool> {
    match node.kind() {
        "true" | "object" | "array" | "regex" => Some(true),
        "false" | "null" | "undefined" => Some(false),
        "number" => ts_number_value(node_text(node, source)).map(|v| v != 0.0 && !v.is_nan()),
        "string" => Some(node_text(node, source).len() > 2),
        "template_string" => {
            let mut c = node.walk();
            if node
                .named_children(&mut c)
                .any(|n| n.kind() == "template_substitution")
            {
                return None;
            }
            Some(node_text(node, source).len() > 2)
        }
        "parenthesized_expression" => node
            .named_child(0)
            .and_then(|inner| ts_const_truth(inner, source)),
        "unary_expression" => {
            let op = node_text(node.child_by_field_name("operator")?, source);
            let arg = node.child_by_field_name("argument")?;
            match op {
                "!" => ts_const_truth(arg, source).map(|v| !v),
                "void" => Some(false),
                // `-1` is as truthy as `1`.
                "-" | "+" => match ts_literal(node, source)? {
                    JsLit::Num(v) => Some(v != 0.0 && !v.is_nan()),
                    _ => None,
                },
                _ => None,
            }
        }
        "binary_expression" => {
            let left = node.child_by_field_name("left")?;
            let right = node.child_by_field_name("right")?;
            let op = node_text(node.child_by_field_name("operator")?, source);
            match op {
                "&&" | "||" => {
                    let l = ts_const_truth(left, source);
                    match (op, l) {
                        ("&&", Some(false)) | ("||", Some(true)) => l,
                        (_, Some(_)) => ts_const_truth(right, source),
                        _ => None,
                    }
                }
                "===" | "==" | "!==" | "!=" | "<" | "<=" | ">" | ">=" => {
                    use std::cmp::Ordering;
                    let (l, r) = (ts_literal(left, source)?, ts_literal(right, source)?);
                    let ord = match (&l, &r) {
                        (JsLit::Num(a), JsLit::Num(b)) => a.partial_cmp(b),
                        (JsLit::Str(a), JsLit::Str(b)) => Some(a.cmp(b)),
                        (JsLit::Bool(a), JsLit::Bool(b)) => Some(a.cmp(b)),
                        _ if l == r => Some(Ordering::Equal),
                        _ => None,
                    };
                    match op {
                        "===" | "==" | "!==" | "!=" => {
                            // Only literals of one kind are decided (`1 == "1"` is not).
                            if std::mem::discriminant(&l) != std::mem::discriminant(&r) {
                                return None;
                            }
                            // `NaN` compares unequal to everything.
                            let equal = ord == Some(Ordering::Equal);
                            Some(if op.starts_with('!') { !equal } else { equal })
                        }
                        _ => {
                            if !matches!(
                                (&l, &r),
                                (JsLit::Num(_), JsLit::Num(_)) | (JsLit::Str(_), JsLit::Str(_))
                            ) {
                                return None;
                            }
                            let o = ord?;
                            Some(match op {
                                "<" => o == Ordering::Less,
                                "<=" => o != Ordering::Greater,
                                ">" => o == Ordering::Greater,
                                _ => o != Ordering::Less,
                            })
                        }
                    }
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// Modules whose `expect` is the Jest-style one (`expect(x).toBe(y)`).
const JEST_STYLE_EXPECT_MODULES: &[&str] = &[
    "@jest/globals",
    "expect",
    "vitest",
    "@vitest/expect",
    "bun:test",
    "@playwright/test",
    "playwright/test",
];

/// Whether the file's `expect` is the Jest/Vitest global (or imported from a Jest-style module).
/// False when the file declares its own `expect` (function, class or variable) or binds it
/// from another library (`import expect from "unexpected"`,
/// `const { expect } = require("chai")`).
fn file_uses_jest_style_expect(root: Node<'_>, source: &str) -> bool {
    fn module_name(node: Node<'_>, source: &str) -> Option<String> {
        let t = node_text(node, source);
        t.get(1..t.len().saturating_sub(1)).map(str::to_string)
    }
    fn binds_expect(n: Node<'_>, source: &str) -> bool {
        match n.kind() {
            "identifier" | "shorthand_property_identifier_pattern" => {
                node_text(n, source) == "expect"
            }
            "pair_pattern" => n
                .child_by_field_name("value")
                .is_some_and(|v| binds_expect(v, source)),
            "import_specifier" => n
                .child_by_field_name("alias")
                .or_else(|| n.child_by_field_name("name"))
                .is_some_and(|b| node_text(b, source) == "expect"),
            _ => {
                let mut c = n.walk();
                n.named_children(&mut c).any(|ch| binds_expect(ch, source))
            }
        }
    }
    fn foreign(node: Node<'_>, source: &str) -> bool {
        match node.kind() {
            "import_statement" => {
                let from = node
                    .child_by_field_name("source")
                    .and_then(|m| module_name(m, source));
                let mut c = node.walk();
                let binds = node
                    .named_children(&mut c)
                    .any(|ch| ch.kind() == "import_clause" && binds_expect(ch, source));
                return binds
                    && !from.is_some_and(|m| JEST_STYLE_EXPECT_MODULES.contains(&m.as_str()));
            }
            "function_declaration" | "generator_function_declaration" | "class_declaration" => {
                if node
                    .child_by_field_name("name")
                    .is_some_and(|n| node_text(n, source) == "expect")
                {
                    return true;
                }
            }
            "variable_declarator" => {
                if let Some(name) = node.child_by_field_name("name")
                    && binds_expect(name, source)
                {
                    let jest_require = node.child_by_field_name("value").is_some_and(|v| {
                        v.kind() == "call_expression"
                            && v.child_by_field_name("function")
                                .is_some_and(|f| node_text(f, source) == "require")
                            && v.child_by_field_name("arguments")
                                .and_then(|a| a.named_child(0))
                                .filter(|a| a.kind() == "string")
                                .and_then(|a| module_name(a, source))
                                .is_some_and(|m| JEST_STYLE_EXPECT_MODULES.contains(&m.as_str()))
                    });
                    if !jest_require {
                        return true;
                    }
                }
            }
            _ => {}
        }
        let mut c = node.walk();
        node.children(&mut c).any(|ch| foreign(ch, source))
    }
    !foreign(root, source)
}

/// True when `node` only runs on some executions of its function: under an `if` / ternary /
/// `switch` whose condition is not a constant truth. `if (true) test.skip()` is unconditional.
fn has_enclosing_conditional(node: Node<'_>, source: &str) -> bool {
    let mut child = node;
    let mut case: Option<Node<'_>> = None;
    let mut cur = node.parent();
    while let Some(p) = cur {
        match p.kind() {
            "if_statement" | "ternary_expression" => {
                let cond = p.child_by_field_name("condition");
                let in_cond = cond.is_some_and(|c| c.id() == child.id());
                let in_consequence = p
                    .child_by_field_name("consequence")
                    .is_some_and(|c| c.id() == child.id());
                let always =
                    in_consequence && cond.and_then(|c| ts_const_truth(c, source)) == Some(true);
                if !in_cond && !always {
                    return true;
                }
            }
            "switch_case" | "switch_default" => case = Some(p),
            "switch_statement" => {
                let always = case.is_some_and(|c| ts_switch_case_always_runs(p, c, source));
                if !always {
                    return true;
                }
            }
            // Stop walking up once we hit a function boundary (test callback).
            "arrow_function" | "function_expression" | "function_declaration" => break,
            _ => {}
        }
        child = p;
        cur = p.parent();
    }
    false
}

/// `switch (x) { default: ... }` with no other case, or the first case of `switch (true)` when
/// it is `case true:`: the case body always runs.
fn ts_switch_case_always_runs(switch: Node<'_>, case: Node<'_>, source: &str) -> bool {
    let Some(body) = switch.child_by_field_name("body") else {
        return false;
    };
    let mut c = body.walk();
    let cases: Vec<Node<'_>> = body
        .named_children(&mut c)
        .filter(|n| matches!(n.kind(), "switch_case" | "switch_default"))
        .collect();
    if case.kind() == "switch_default" {
        return cases.iter().all(|n| n.kind() == "switch_default");
    }
    let first = cases.first().is_some_and(|f| f.id() == case.id());
    let value = switch
        .child_by_field_name("value")
        .map(|v| {
            if v.kind() == "parenthesized_expression" {
                v.named_child(0).unwrap_or(v)
            } else {
                v
            }
        })
        .map(|v| node_text(v, source).trim().to_string());
    let case_value = case
        .child_by_field_name("value")
        .map(|v| node_text(v, source).trim().to_string());
    first && value.is_some() && value == case_value && value.as_deref() == Some("true")
}

fn is_string_like_arg(node: Node<'_>) -> bool {
    matches!(node.kind(), "string" | "template_string")
}

/// Per-file facts the test-body rules read.
struct TsFileFacts {
    testing_library: TestingLibrary,
}

/// Which Testing Library query roots the file can use: `screen` / `within` imported by those
/// names from a module whose name starts with `@testing-library/`, and never declared, assigned
/// or used in the file other than as `screen.<query>` / `within(...)`. Neither counts in a file
/// that mocks a `@testing-library/` module (`vi.mock`, `vi.doMock`, `jest.mock`, `jest.doMock`).
#[derive(Clone, Copy, Default)]
struct TestingLibrary {
    screen: bool,
    within: bool,
}

fn collect_testing_library(root: Node<'_>, source: &str) -> TestingLibrary {
    fn in_import(node: Node<'_>) -> bool {
        let mut cur = node.parent();
        while let Some(p) = cur {
            if p.kind() == "import_statement" {
                return true;
            }
            cur = p.parent();
        }
        false
    }
    fn visit(node: Node<'_>, source: &str, tl: &mut TestingLibrary, misused: &mut TestingLibrary) {
        match node.kind() {
            "import_statement" => {
                let from_tl = node
                    .child_by_field_name("source")
                    .map(|s| node_text(s, source).trim_matches(|c| c == '\'' || c == '"'))
                    .is_some_and(|m| m.starts_with("@testing-library/"));
                fn specifiers(n: Node<'_>, source: &str, from_tl: bool, tl: &mut TestingLibrary) {
                    if n.kind() == "import_specifier"
                        && n.child_by_field_name("alias").is_none()
                        && let Some(name) = n.child_by_field_name("name")
                        && from_tl
                    {
                        match node_text(name, source) {
                            "screen" => tl.screen = true,
                            "within" => tl.within = true,
                            _ => {}
                        }
                    }
                    let mut c = n.walk();
                    for ch in n.named_children(&mut c) {
                        specifiers(ch, source, from_tl, tl);
                    }
                }
                specifiers(node, source, from_tl, tl);
                return;
            }
            "call_expression" if is_testing_library_mock(node, source) => {
                misused.screen = true;
                misused.within = true;
            }
            "identifier"
            | "shorthand_property_identifier"
            | "shorthand_property_identifier_pattern" => {
                let txt = node_text(node, source);
                let parent = node.parent();
                let is_field = |field: &str| {
                    parent
                        .and_then(|p| p.child_by_field_name(field))
                        .is_some_and(|f| f.id() == node.id())
                };
                if txt == "screen"
                    && !(node.kind() == "identifier"
                        && parent.is_some_and(|p| p.kind() == "member_expression")
                        && is_field("object"))
                    && !in_import(node)
                {
                    misused.screen = true;
                }
                if txt == "within"
                    && !(node.kind() == "identifier"
                        && parent.is_some_and(|p| p.kind() == "call_expression")
                        && is_field("function"))
                    && !in_import(node)
                {
                    misused.within = true;
                }
            }
            _ => {}
        }
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            visit(ch, source, tl, misused);
        }
    }
    let mut tl = TestingLibrary::default();
    let mut misused = TestingLibrary::default();
    visit(root, source, &mut tl, &mut misused);
    TestingLibrary {
        screen: tl.screen && !misused.screen,
        within: tl.within && !misused.within,
    }
}

/// `vi.mock`, `vi.doMock`, `jest.mock` or `jest.doMock` whose first argument is a module specifier
/// (a string, or `import("...")`) that starts with `@testing-library/`.
fn is_testing_library_mock(call: Node<'_>, source: &str) -> bool {
    let is_mock_fn = call.child_by_field_name("function").is_some_and(|f| {
        let name: String = node_text(f, source)
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        matches!(
            name.as_str(),
            "vi.mock" | "vi.doMock" | "jest.mock" | "jest.doMock"
        )
    });
    if !is_mock_fn {
        return false;
    }
    let mut first = call
        .child_by_field_name("arguments")
        .and_then(|a| a.named_child(0));
    if let Some(inner) = first
        .filter(|f| f.kind() == "call_expression")
        .filter(|f| {
            f.child_by_field_name("function")
                .is_some_and(|g| g.kind() == "import")
        })
        .and_then(|f| f.child_by_field_name("arguments"))
        .and_then(|a| a.named_child(0))
    {
        first = Some(inner);
    }
    first
        .filter(|a| matches!(a.kind(), "string" | "template_string"))
        .is_some_and(|a| {
            node_text(a, source)
                .trim_matches(|c| c == '\'' || c == '"' || c == '`')
                .starts_with("@testing-library/")
        })
}

/// `screen.getBy*(...)`, `screen.getAllBy*(...)`, `within(...).getBy*(...)`,
/// `within(...).getAllBy*(...)`, or `await screen.findBy*(...)` / `await within(...).findBy*(...)`
/// with the `await` in the expression itself. These queries throw when nothing matches, so
/// `expect(<query>).toBeTruthy()` checks that the element exists.
fn is_testing_library_lookup(expr: Node<'_>, source: &str, tl: TestingLibrary) -> bool {
    fn query_with(name: &str, prefix: &str) -> bool {
        name.strip_prefix(prefix)
            .and_then(|rest| rest.chars().next())
            .is_some_and(|c| c.is_ascii_uppercase())
    }
    let (call, awaited) = if expr.kind() == "await_expression" {
        match expr.named_child(0) {
            Some(inner) => (inner, true),
            None => return false,
        }
    } else {
        (expr, false)
    };
    if call.kind() != "call_expression" {
        return false;
    }
    let Some(func) = call
        .child_by_field_name("function")
        .filter(|f| f.kind() == "member_expression")
    else {
        return false;
    };
    let (Some(obj), Some(prop)) = (
        func.child_by_field_name("object"),
        func.child_by_field_name("property"),
    ) else {
        return false;
    };
    let receiver_ok =
        (tl.screen && obj.kind() == "identifier" && node_text(obj, source) == "screen")
            || (tl.within
                && obj.kind() == "call_expression"
                && obj
                    .child_by_field_name("function")
                    .is_some_and(|f| f.kind() == "identifier" && node_text(f, source) == "within"));
    let name = node_text(prop, source);
    let query_ok = if awaited {
        query_with(name, "findBy")
    } else {
        query_with(name, "getBy") || query_with(name, "getAllBy")
    };
    receiver_ok && query_ok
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
    let mut parser = make_parser(lang)?;
    let tree = parser
        .parse(source, None)
        .context("failed to parse TS/JS test file")?;
    let bindings = collect_bindings(tree.root_node(), source);
    let assertion_helpers = collect_assertion_helpers(tree.root_node(), source, &bindings);
    let subject_stem = test_subject_stem(rel_path);
    let facts = TsFileFacts {
        testing_library: collect_testing_library(tree.root_node(), source),
    };
    let mut findings = Vec::new();
    let mut tests_scanned = 0usize;

    #[allow(clippy::too_many_arguments)]
    fn inspect_body(
        node: Node<'_>,
        source: &str,
        assertion_helpers: &BTreeSet<usize>,
        bindings: &Bindings<'_, '_>,
        jest_expect: bool,
        facts: &TsFileFacts,
        expect_count: &mut usize,
        strong_count: &mut usize,
        mock_only_count: &mut usize,
        tautology_count: &mut usize,
        empty_catches: &mut usize,
        commented_empty_catches: &mut usize,
    ) {
        if node.kind() == "catch_clause"
            && let Some(body) = node.child_by_field_name("body")
        {
            let mut has_stmt = false;
            let mut has_comment = false;
            let mut c = body.walk();
            for ch in body.named_children(&mut c) {
                if ch.kind() == "comment" {
                    has_comment = true;
                } else {
                    has_stmt = true;
                    break;
                }
            }
            if !has_stmt {
                // Only treat a commented empty catch as a harmless probe when the paired `try` block
                // contains NO assertions or assertion-helper calls (so `try { expect(...) } catch { // ignore }`
                // is ALWAYS flagged as HIGH `swallowed-error`!).
                let try_swallows_assertion = node
                    .parent()
                    .filter(|p| p.kind() == "try_statement")
                    .and_then(|p| p.child_by_field_name("body"))
                    .is_some_and(|try_body| {
                        node_contains_any_assertion_or_helper(
                            try_body,
                            source,
                            assertion_helpers,
                            bindings,
                        )
                    });
                if has_comment && !try_swallows_assertion {
                    *commented_empty_catches += 1;
                } else {
                    *empty_catches += 1;
                }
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
                let expect_args = node.child_by_field_name("arguments");
                let expect_arg_txt = expect_args
                    .and_then(|a| a.named_child(0))
                    .map(|a| node_text(a, source).trim())
                    .unwrap_or("");

                let mut matcher_parts: Vec<&str> = Vec::new();
                let mut outer_call: Option<Node<'_>> = None;
                // Outermost node of the `expect(...).a.b` chain (the call, or its last member).
                let mut chain_top = node;
                let mut cur = node.parent();
                while let Some(p) = cur {
                    if p.kind() == "member_expression"
                        && p.child_by_field_name("object")
                            .is_some_and(|o| o.id() == chain_top.id())
                    {
                        if let Some(prop) = p.child_by_field_name("property") {
                            matcher_parts.push(node_text(prop, source));
                        }
                        chain_top = p;
                        if let Some(gp) = p.parent()
                            && gp.kind() == "call_expression"
                            && gp
                                .child_by_field_name("function")
                                .is_some_and(|f| f.id() == p.id())
                        {
                            outer_call = Some(gp);
                            chain_top = gp;
                        }
                        cur = p.parent();
                    } else {
                        break;
                    }
                }
                // A Jest/Vitest matcher chain that is never called (`expect(x).not;`,
                // `expect(x).toBe;`, `expect(p).resolves;`) checks nothing. Any other property
                // ending is a Chai-style terminal that asserts on access (`.to.be.true`,
                // sinon-chai `.calledOnce`, chai-as-promised `.rejected`, `.frozen`).
                let uncalled_non_terminal = outer_call.is_none()
                    && matcher_parts
                        .last()
                        .is_some_and(|last| is_jest_chain_word(last));
                let base_matcher = matcher_parts
                    .iter()
                    .copied()
                    .find(|p| !matches!(*p, "not" | "resolves" | "rejects"))
                    .unwrap_or("");
                let has_not = matcher_parts.contains(&"not");
                let matcher_args = outer_call.and_then(|c| c.child_by_field_name("arguments"));
                let matcher_arg_count = matcher_args.map(|a| a.named_child_count()).unwrap_or(0);
                let first_matcher_arg = matcher_args
                    .and_then(|a| a.named_child(0))
                    .map(|a| node_text(a, source).trim())
                    .unwrap_or("");

                let is_tautology = !has_not
                    && matches!(base_matcher, "toBe" | "toEqual" | "toStrictEqual")
                    && !expect_arg_txt.is_empty()
                    && expect_arg_txt == first_matcher_arg
                    && is_simple_tautology_arg(expect_arg_txt);

                // `expect(x)` with no matcher or property chain checks nothing, and neither does
                // an uncalled Jest chain. Only for the Jest-style `expect`: another library's
                // `expect` (a local one, `unexpected`'s `expect(x, "to equal", 3)`) may assert
                // on its own, and two or more arguments mean such a library.
                let jest_style_call = jest_expect
                    && expect_args.is_none_or(|a| {
                        let mut c = a.walk();
                        a.named_children(&mut c)
                            .filter(|n| n.kind() != "comment")
                            .count()
                            < 2
                    });
                let is_bare_expect =
                    jest_style_call && (matcher_parts.is_empty() || uncalled_non_terminal);
                let mut holder = chain_top.parent();
                while let Some(h) = holder {
                    if matches!(h.kind(), "await_expression" | "parenthesized_expression") {
                        holder = h.parent();
                    } else {
                        break;
                    }
                }
                // Only a statement on its own is dropped. A kept result (`const r =
                // expect(p).resolves; await r.toBe(3)`, `list.forEach(expect(x).toContain)`)
                // may be called later, so it is rated like any other assertion.
                let is_bare_statement =
                    is_bare_expect && holder.is_some_and(|h| h.kind() == "expression_statement");

                if is_bare_statement {
                    *expect_count -= 1;
                } else if is_tautology {
                    *tautology_count += 1;
                } else if base_matcher.contains("toHaveBeenCalled") {
                    *mock_only_count += 1;
                } else if !is_weak_matcher(base_matcher, matcher_arg_count > 0)
                    || (outer_call.is_some()
                        && matcher_arg_count == 0
                        && matches!(
                            matcher_parts.as_slice(),
                            ["toBeTruthy"] | ["toBeDefined"] | ["not", "toBeNull"]
                        )
                        && expect_args.is_some_and(|a| a.named_child_count() == 1)
                        && expect_args.and_then(|a| a.named_child(0)).is_some_and(|x| {
                            is_testing_library_lookup(x, source, facts.testing_library)
                        }))
                {
                    *strong_count += 1;
                }
            } else if is_direct_assert_call(func, source, bindings, assertion_helpers) {
                *expect_count += 1;
                *strong_count += 1;
            }
        }
        let mut cursor = node.walk();
        for ch in node.children(&mut cursor) {
            inspect_body(
                ch,
                source,
                assertion_helpers,
                bindings,
                jest_expect,
                facts,
                expect_count,
                strong_count,
                mock_only_count,
                tautology_count,
                empty_catches,
                commented_empty_catches,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_tests(
        node: Node<'_>,
        rel_path: &str,
        source: &str,
        changed_lines: &BTreeSet<usize>,
        assertion_helpers: &BTreeSet<usize>,
        bindings: &Bindings<'_, '_>,
        jest_expect: bool,
        facts: &TsFileFacts,
        subject_stem: Option<&str>,
        audit_skips: bool,
        tests_scanned: &mut usize,
        findings: &mut Vec<HollowFinding>,
    ) {
        if node.kind() == "call_expression"
            && let Some(func) = node.child_by_field_name("function")
        {
            let fname = node_text(func, source);
            let touched = touches_changed_lines(node, changed_lines);

            let first_finding = findings.len();
            // Detect self-mocking: `vi.mock('../auth')` / `jest.mock('./auth')` inside `auth.test.ts`
            // (exempting partial mocks that call `importOriginal` or `requireActual`).
            if touched
                && matches!(
                    fname,
                    "vi.mock" | "jest.mock" | "mock.module" | "vi.doMock" | "jest.doMock"
                )
                && let Some(subj) = subject_stem
                && let Some(args) = node.child_by_field_name("arguments")
                && let Some(mod_arg) = args.named_child(0)
            {
                let mod_txt = node_text(mod_arg, source);
                let full_call = node_text(node, source);
                let is_partial =
                    full_call.contains("importOriginal") || full_call.contains("requireActual");
                if !is_partial && is_ts_self_mock_specifier(rel_path, subj, mod_txt) {
                    findings.push(HollowFinding {
                        key: None,
                        file: rel_path.to_string(),
                        line: node_line(node),
                        test_name: format!("{fname}({mod_txt})"),
                        severity: FindingSeverity::High,
                        kind: FindingKind::SelfMock,
                        detail: format!(
                            "Test file mocks `{mod_txt}`, which resolves to the module under test (`{subj}`)."
                        ),
                        hint: "Mock external boundaries (DB/HTTP/clock), not the module under test, or use importOriginal for partial spies."
                            .to_string(),
                    });
                }
            }

            // Detect existing skipped/disabled/focused tests during whole-repo `brakecheck audit`.
            if audit_skips && touched {
                let is_low_placeholder = matches!(
                    fname,
                    "it.todo"
                        | "test.todo"
                        | "describe.todo"
                        | "it.fails"
                        | "test.fails"
                        | "test.fail"
                );
                let is_unconditional_skip_or_focus = matches!(
                    fname,
                    "it.skip"
                        | "test.skip"
                        | "test.fixme"
                        | "test.describe.fixme"
                        | "test.describe.skip"
                        | "test.describe.only"
                        | "it.effect.skip"
                        | "it.effect.only"
                        | "it.live.skip"
                        | "it.scoped.skip"
                        | "it.concurrent.skip"
                        | "test.concurrent.skip"
                        | "it.concurrent.only"
                        | "test.concurrent.only"
                        | "describe.skip"
                        | "it.only"
                        | "test.only"
                        | "describe.only"
                        | "xit"
                        | "xtest"
                        | "xdescribe"
                        | "fit"
                        | "fdescribe"
                );
                if is_low_placeholder || is_unconditional_skip_or_focus {
                    let args_node = node.child_by_field_name("arguments");
                    let first_arg = args_node.and_then(|a| a.named_child(0));
                    // Playwright supports conditional runtime skips inside test bodies like
                    // `test.skip(browserName !== 'firefox', 'reason')` or `if (cond) test.skip()`.
                    // Only flag `test.skip` / `test.fixme` / `test.fail` when unconditional and
                    // declaring a skipped test (first arg is a string test name) or unconditional 0-arg call.
                    let is_playwright_conditional =
                        matches!(fname, "test.skip" | "test.fixme" | "test.fail")
                            && (has_enclosing_conditional(node, source)
                                || first_arg.is_some_and(|a| {
                                    !is_string_like_arg(a)
                                        && ts_const_truth(a, source) != Some(true)
                                }));

                    if !is_playwright_conditional {
                        *tests_scanned += 1;
                        let tname = first_arg
                            .map(|n| {
                                node_text(n, source)
                                    .trim_matches(|c| c == '\'' || c == '"' || c == '`')
                                    .to_string()
                            })
                            .unwrap_or_else(|| fname.to_string());
                        let (severity, detail, hint) = if matches!(
                            fname,
                            "it.todo" | "test.todo" | "describe.todo"
                        ) {
                            (
                                FindingSeverity::Low,
                                format!("Placeholder todo test `{fname}(...)`."),
                                "Implement this pending test case when the feature is ready."
                                    .to_string(),
                            )
                        } else if matches!(fname, "it.fails" | "test.fails" | "test.fail") {
                            (
                                FindingSeverity::Low,
                                format!("Known-failing (strict xfail) test `{fname}(...)`."),
                                "Track and convert back to a normal test once the underlying issue is fixed."
                                    .to_string(),
                            )
                        } else {
                            (
                                FindingSeverity::High,
                                format!("Test/suite is disabled or focused via `{fname}(...)`."),
                                "Re-enable the skipped test or remove `.only` and verify it passes."
                                    .to_string(),
                            )
                        };
                        findings.push(HollowFinding {
                            key: None,
                            file: rel_path.to_string(),
                            line: node_line(node),
                            test_name: tname,
                            severity,
                            kind: FindingKind::TestSkipped,
                            detail,
                            hint,
                        });
                    }
                }
            }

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
                && (touched || super::test_declaration_touched(node, source, changed_lines))
                && let Some(args) = node.child_by_field_name("arguments")
                && let Some(name_arg) = args.named_child(0)
                && let Some(body_arg) = find_test_body_arg(args)
            {
                if !(audit_skips && matches!(fname, "it.only" | "test.only")) {
                    *tests_scanned += 1;
                }
                let test_name = node_text(name_arg, source)
                    .trim_matches(|c| c == '\'' || c == '"' || c == '`')
                    .to_string();
                let line = node_line(node);
                let mut expect_count = 0;
                let mut strong_count = 0;
                let mut mock_only_count = 0;
                let mut tautology_count = 0;
                let mut empty_catches = 0;
                let mut commented_empty_catches = 0;
                inspect_body(
                    body_arg,
                    source,
                    assertion_helpers,
                    bindings,
                    jest_expect,
                    facts,
                    &mut expect_count,
                    &mut strong_count,
                    &mut mock_only_count,
                    &mut tautology_count,
                    &mut empty_catches,
                    &mut commented_empty_catches,
                );

                if expect_count == 0 {
                    findings.push(HollowFinding {
                        key: None,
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
                } else if strong_count == 0
                    && tautology_count > 0
                    && tautology_count == expect_count
                {
                    findings.push(HollowFinding {
                        key: None,
                        file: rel_path.to_string(),
                        line,
                        test_name: test_name.clone(),
                        severity: FindingSeverity::High,
                        kind: FindingKind::TautologicalAssertion,
                        detail: format!(
                            "All {tautology_count} assertion(s) compare identical constants/values (e.g. expect(true).toBe(true))."
                        ),
                        hint: "Assert real function outputs or state transitions instead of tautologies."
                            .to_string(),
                    });
                } else if strong_count == 0 && mock_only_count == expect_count {
                    findings.push(HollowFinding {
                        key: None,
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
                        key: None,
                        file: rel_path.to_string(),
                        line,
                        test_name: test_name.clone(),
                        severity: FindingSeverity::Medium,
                        kind: FindingKind::WeakAssertionsOnly,
                        detail: format!(
                            "All {expect_count} assertion(s) use weak matchers (toBeDefined/toBeTruthy/bare toThrow)."
                        ),
                        hint: "Replace weak existence checks with exact value or error-message assertions."
                            .to_string(),
                    });
                }
                let flagged_catches = if strong_count > 0 {
                    empty_catches
                } else {
                    empty_catches + commented_empty_catches
                };
                if flagged_catches > 0 {
                    findings.push(HollowFinding {
                        key: None,
                        file: rel_path.to_string(),
                        line,
                        test_name,
                        severity: FindingSeverity::High,
                        kind: FindingKind::SwallowedError,
                        detail: format!(
                            "Test contains {flagged_catches} empty catch {{}} block(s) that swallow failures."
                        ),
                        hint: "Remove empty catch blocks or explicitly assert the expected error."
                            .to_string(),
                    });
                }
            }
            super::key_test_findings(&mut findings[first_finding..], node, source);
        }
        let mut cursor = node.walk();
        for ch in node.children(&mut cursor) {
            walk_tests(
                ch,
                rel_path,
                source,
                changed_lines,
                assertion_helpers,
                bindings,
                jest_expect,
                facts,
                subject_stem,
                audit_skips,
                tests_scanned,
                findings,
            );
        }
    }

    walk_tests(
        tree.root_node(),
        rel_path,
        source,
        changed_lines,
        &assertion_helpers,
        &bindings,
        file_uses_jest_style_expect(tree.root_node(), source),
        &facts,
        subject_stem.as_deref(),
        audit_skips,
        &mut tests_scanned,
        &mut findings,
    );
    Ok(FileAuditResult {
        findings,
        tests_scanned,
        inline_test_lines: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ts_housekeeping_calls_rank_low_business_calls_critical() {
        let src = "export async function work(db: Db, stream: Stream, conn: Conn, items: number[]) {\n  try {\n    await sleep(50);\n  } finally {\n    conn.close();\n  }\n  stream.close();\n  this.logger.info(items);\n  closeAccount(db);\n  await db.save(items);\n  chargeCard(items);\n}\n";
        let lines: BTreeSet<usize> = (1..=20).collect();
        let m = collect_mutants("src/work.ts", LanguageId::TypeScript, src, &lines).unwrap();
        let imp = |needle: &str| {
            m.iter()
                .find(|x| x.kind == MutantKind::CallDelete && x.original.contains(needle))
                .unwrap_or_else(|| panic!("no call-delete for {needle}"))
                .impact
        };
        assert_eq!(imp("sleep(50)"), Impact::Low);
        assert_eq!(imp("conn.close()"), Impact::Low, "in finally");
        assert_eq!(imp("stream.close()"), Impact::Critical);
        assert_eq!(imp("this.logger.info(items)"), Impact::Low);
        assert_eq!(imp("closeAccount(db)"), Impact::Critical);
        assert_eq!(imp("db.save(items)"), Impact::Critical);
        assert_eq!(imp("chargeCard(items)"), Impact::Critical);
    }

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

    #[test]
    fn deno_node_helpers_and_to_throw_with_error_pass_while_tautology_and_resolves_weak_fail() {
        let src = r#"
import { assertEquals } from "jsr:@std/assert";
import { strictEqual } from "node:assert/strict";
function verifyResult(val: number) {
  expect(val).toBe(42);
}
test('deno std', () => { assertEquals(1, 2); });
test('node strict', () => { strictEqual(a, b); });
test('specific throw', () => { expect(() => f()).toThrow(RangeError); });
test('helper call', () => { verifyResult(42); });
test('tautology', () => { expect(true).toBe(true); });
test('resolves weak', async () => { await expect(p).resolves.toBeDefined(); });
"#;
        let lines: BTreeSet<usize> = (1..=15).collect();
        let findings =
            audit_hollow_tests("m4.test.ts", LanguageId::TypeScript, src, &lines).unwrap();
        assert_eq!(findings.len(), 2, "findings: {findings:?}");
        assert!(findings
            .iter()
            .any(|f| f.test_name == "tautology" && f.kind == FindingKind::TautologicalAssertion));
        assert!(
            findings.iter().any(
                |f| f.test_name == "resolves weak" && f.kind == FindingKind::WeakAssertionsOnly
            )
        );
    }

    #[test]
    fn typescript_flips_logical_or_in_conditions_but_not_value_defaults() {
        let src = r#"
export function allow(a: boolean, b: boolean, name?: string) {
  const label = name || 'anon';
  if (a || b) {
    return label;
  }
  return !(a || b) ? 'x' : 'y';
}
export function notConditions(a: any, b: any, c: any) {
  if (typeof (a || b) === 'string') {
    return 1;
  }
  while ((a || b) === c) {
    return 2;
  }
  run(a || b);
  const neither = !(a || b);
  if (-(a || b)) {
    return 4;
  }
  return neither;
}
"#;
        let lines: BTreeSet<usize> = (1..=30).collect();
        let mutants = collect_mutants("src/allow.ts", LanguageId::TypeScript, src, &lines).unwrap();
        let or_flips: Vec<usize> = mutants
            .iter()
            .filter(|m| m.kind == MutantKind::LogicFlip && m.replacement.contains("&&"))
            .map(|m| m.line)
            .collect();
        assert_eq!(or_flips, vec![4, 7], "mutants: {mutants:?}");
    }

    #[test]
    fn typescript_flips_boolean_or_in_return_and_arrow_bodies() {
        let src = r#"
export function ok(a: number, b: number) {
  return isA(a) || b > 0;
}
export const both = (x: string) => (isA(x) || !isB(x));
export function label(name?: string) {
  return name || 'anon';
}
export const pick = (a?: string, b?: string) => a || b;
export function stored(a: number) {
  const flag = isA(a) || a > 0;
  return flag;
}
export function mixed(a: { name: string }) {
  return a.name || isA(a);
}
export function nested(a: { name: string }) {
  return (isA(a) && a.name) || isB(a);
}
"#;
        let lines: BTreeSet<usize> = (1..=30).collect();
        let mutants = collect_mutants("src/ok.ts", LanguageId::TypeScript, src, &lines).unwrap();
        let or_flips: Vec<usize> = mutants
            .iter()
            .filter(|m| m.kind == MutantKind::LogicFlip && m.replacement.contains("&&"))
            .map(|m| m.line)
            .collect();
        assert_eq!(or_flips, vec![3, 5], "mutants: {mutants:?}");
    }

    #[test]
    fn typescript_does_not_flip_a_narrowing_or() {
        let src = r#"
export function check(user?: User, a?: Item, list?: string[]) {
  if (!user || !user.active) {
    return 1;
  }
  if (a == null || a.count > 2) {
    return 2;
  }
  if (!list || list[0] === 'x') {
    return 3;
  }
  if (!ready || !done) {
    return 4;
  }
  return 0;
}
"#;
        let lines: BTreeSet<usize> = (1..=20).collect();
        let mutants = collect_mutants("src/check.ts", LanguageId::TypeScript, src, &lines).unwrap();
        let or_flips: Vec<usize> = mutants
            .iter()
            .filter(|m| m.kind == MutantKind::LogicFlip && m.replacement.contains("&&"))
            .map(|m| m.line)
            .collect();
        assert_eq!(
            or_flips,
            vec![12],
            "only the non-narrowing `||` flips: {mutants:?}"
        );
        // Plain JS keeps flipping it: the mutant fails at run time there and a test kills it.
        let js_src = src.replace("user?: User, a?: Item, list?: string[]", "user, a, list");
        let js = collect_mutants("src/check.js", LanguageId::JavaScript, &js_src, &lines).unwrap();
        assert_eq!(
            js.iter()
                .filter(|m| m.kind == MutantKind::LogicFlip && m.replacement.contains("&&"))
                .count(),
            4
        );
    }

    #[test]
    fn bare_expect_without_a_matcher_is_not_an_assertion() {
        let src = r#"
test('bare statement', async () => {
  expect(page);
});
test('bare awaited', async () => {
  await expect(page);
});
test('real matcher', () => {
  expect(total()).toBe(3);
});
test('chai property', () => {
  expect(ready()).to.be.true;
});
"#;
        let lines: BTreeSet<usize> = (1..=15).collect();
        let findings =
            audit_hollow_tests("ui.test.ts", LanguageId::TypeScript, src, &lines).unwrap();
        for name in ["bare statement", "bare awaited"] {
            assert!(
                findings
                    .iter()
                    .any(|f| f.test_name == name && f.kind == FindingKind::ZeroAssertions),
                "`{name}` must be zero-assertions: {findings:?}"
            );
        }
        assert_eq!(findings.len(), 2, "findings: {findings:?}");
    }

    #[test]
    fn uncalled_matcher_chain_is_not_an_assertion() {
        let src = r#"
test('not only', () => {
  expect(total()).not;
});
test('matcher never called', () => {
  expect(total()).toBe;
});
test('resolves never called', async () => {
  await expect(load()).resolves;
});
test('chai ok', () => {
  expect(ready()).to.be.ok;
});
test('chai empty', () => {
  expect(list()).to.be.empty;
});
test('sinon-chai called once', () => {
  expect(spy).to.have.been.calledOnce;
});
test('chai-as-promised rejected', async () => {
  await expect(load()).to.be.rejected;
});
test('chai frozen', () => {
  expect(config()).to.be.frozen;
});
test('negated jest matcher never called', () => {
  expect(total()).not.toEqual;
});
"#;
        let lines: BTreeSet<usize> = (1..=40).collect();
        let findings =
            audit_hollow_tests("ui.test.ts", LanguageId::TypeScript, src, &lines).unwrap();
        let mut zero: Vec<&str> = findings
            .iter()
            .filter(|f| f.kind == FindingKind::ZeroAssertions)
            .map(|f| f.test_name.as_str())
            .collect();
        zero.sort();
        assert_eq!(
            zero,
            vec![
                "matcher never called",
                "negated jest matcher never called",
                "not only",
                "resolves never called"
            ],
            "findings: {findings:?}"
        );
        assert_eq!(findings.len(), 4, "findings: {findings:?}");
    }

    fn ts_findings(src: &str) -> Vec<HollowFinding> {
        let lines: BTreeSet<usize> = (1..=src.lines().count() + 1).collect();
        audit_hollow_tests("ui.test.ts", LanguageId::TypeScript, src, &lines).unwrap()
    }

    #[test]
    fn application_calls_do_not_count_as_assertions() {
        let src = r#"
import { ok, equal, assertEquals } from "./application";
function fail(value: unknown) { return value; }
const assert = makeApplicationApi();
function verifyResult(value: unknown) { equal(value, 42); }
test("weak nested call", () => { expect(ok(load())).toBeTruthy(); });
test("pure application calls", () => { equal(a, b); fail(a); assert.ok(a); assertEquals(a, b); });
test("application wrapper", () => { verifyResult(load()); });
test("application catch", () => {
  try { fail(load()); } catch { /* fallback */ }
  expect(load()).toBe(42);
});
"#;
        let findings = ts_findings(src);
        let actual: Vec<_> = findings
            .iter()
            .map(|f| (f.test_name.as_str(), f.kind))
            .collect();
        assert_eq!(
            actual,
            [
                ("weak nested call", FindingKind::WeakAssertionsOnly),
                ("pure application calls", FindingKind::ZeroAssertions),
                ("application wrapper", FindingKind::ZeroAssertions),
            ],
            "{findings:?}"
        );
        let findings =
            ts_findings("test('bare names', () => { assert(a); strictEqual(a, b); fail(); });");
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].kind, FindingKind::ZeroAssertions);
    }

    #[test]
    fn recognized_assertion_imports_and_requires_count() {
        let src = r#"
import { ok, equal as same } from "node:assert";
import check from "node:assert/strict";
import * as nodeAssert from "assert";
import { assert as truth, assertEquals as denoEqual } from "jsr:@std/assert@1";
import * as deno from "https://deno.land/std@0.224.0/assert/mod.ts";
import { assert } from "chai";
import { assert as vitestAssert } from "vitest";
const { fail, deepStrictEqual: deep } = require("assert/strict");
const cjsAssert = require("node:assert");
function verify(value: unknown) { same(value, 42); }
function verifyTwice(value: unknown) { verify(value); }
test("named", () => { ok(load()); });
test("ES alias", () => { same(load(), 42); });
test("default call", () => { check(load()); });
test("default member", () => { check.equal(load(), 42); });
test("namespace member", () => { nodeAssert.strict.equal(load(), 42); });
test("Deno assert alias", () => { truth(load()); });
test("Deno equality alias", () => { denoEqual(load(), 42); });
test("Deno namespace", () => { deno.assertEquals(load(), 42); });
test("CJS shorthand", () => { if (!load()) fail(); });
test("CJS alias", () => { deep(load(), { ready: true }); });
test("CJS call", () => { cjsAssert(load()); });
test("CJS member", () => { cjsAssert.ok(load()); });
test("transitive helper", () => { verifyTwice(load()); });
test("Chai assert", () => { assert.isOk(load()); });
test("Vitest assert", () => { vitestAssert.isTrue(load()); });
"#;
        let findings = ts_findings(src);
        assert!(findings.is_empty(), "{findings:?}");
    }

    #[test]
    fn typescript_import_equals_resolves_node_assertions() {
        let src = r#"
import assert = require('node:assert/strict');
import foreignAssert = require('./application');
import /* comment */ type typeAssert = require('node:assert/strict');
test("Node partial deep", () => { assert.partialDeepStrictEqual(load(), { ready: true }); });
test("match", () => { assert.match(load(), /ready/); });
test("doesNotMatch", () => { assert.doesNotMatch(load(), /error/); });
test("ifError", () => { assert.ifError(loadError()); });
test("strictEqual", () => { assert.strictEqual(load(), 42); });
test("callable import", () => { assert(load()); });
test("unsupported module", () => { foreignAssert.match(load(), /ready/); });
test("shadowed binding", (assert) => { assert.strictEqual(load(), 42); });
test("type-only binding", () => { typeAssert.match(load(), /ready/); });
"#;
        let findings = ts_findings(src);
        let actual: Vec<_> = findings
            .iter()
            .map(|f| (f.test_name.as_str(), f.kind))
            .collect();
        assert_eq!(
            actual,
            [
                ("unsupported module", FindingKind::ZeroAssertions),
                ("shadowed binding", FindingKind::ZeroAssertions),
                ("type-only binding", FindingKind::ZeroAssertions),
            ],
            "{findings:?}"
        );
    }

    #[test]
    fn assertion_bindings_respect_shadowing_and_scope() {
        let src = r#"
import { ok as check } from "node:assert";
import * as assertions from "node:assert/strict";
const { equal } = require("./application");
function setup() { const { fail } = require("node:assert"); }
function verify(value: unknown) { check(value); }
test("import visible", () => { check(load()); });
test("local require visible", () => {
  const { ok: localCheck } = require("node:assert");
  localCheck(load());
});
test("parameter shadows import", (check: (value: unknown) => void) => { check(load()); });
test("destructured parameter shadows namespace", ({ assertions }) => { assertions.ok(load()); });
test("block shadows import", () => {
  { let check = loadChecker(); check(load()); }
});
test("helper name shadowed", (verify) => { verify(load()); });
test("foreign require", () => { equal(load(), 42); });
test("unrelated scoped require", () => { fail(load()); });
test("shadowed require", (require) => {
  const { ok } = require("node:assert");
  ok(load());
});
test("real assertion caught", () => {
  try { check(load()); } catch { /* fallback */ }
});
"#;
        let findings = ts_findings(src);
        let actual: Vec<_> = findings
            .iter()
            .map(|f| (f.test_name.as_str(), f.kind))
            .collect();
        assert_eq!(
            actual,
            [
                ("parameter shadows import", FindingKind::ZeroAssertions),
                (
                    "destructured parameter shadows namespace",
                    FindingKind::ZeroAssertions
                ),
                ("block shadows import", FindingKind::ZeroAssertions),
                ("helper name shadowed", FindingKind::ZeroAssertions),
                ("foreign require", FindingKind::ZeroAssertions),
                ("unrelated scoped require", FindingKind::ZeroAssertions),
                ("shadowed require", FindingKind::ZeroAssertions),
                ("real assertion caught", FindingKind::SwallowedError),
            ],
            "{findings:?}"
        );
    }

    #[test]
    fn javascript_requires_and_arrow_parameter_shadowing() {
        let src = r#"
const { equal: check } = require("node:assert/strict");
test("require visible", () => { check(load(), 42); });
test("parameter shadows require", check => { check(load(), 42); });
"#;
        let lines = (1..=5).collect();
        let findings =
            audit_hollow_tests("app.test.js", LanguageId::JavaScript, src, &lines).unwrap();
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].test_name, "parameter shadows require");
        assert_eq!(findings[0].kind, FindingKind::ZeroAssertions);
    }

    #[test]
    fn another_librarys_expect_is_not_held_to_jest_rules() {
        let sources = [
            r#"
function expect(cond: boolean, msg?: string) { if (!cond) throw new Error(msg); }
test("h16", () => { expect(sum(1, 2) === 3, "sum"); });
"#,
            r#"
import expect from "unexpected";
test("h17", () => { expect(sum(1, 2), "to equal", 3); });
test("h18", async () => { await expect(load(), "to be fulfilled with", 3); });
"#,
            r#"
import { assert as expect } from "./checks";
test("aliased", () => { expect(ready()); });
"#,
            r#"
const { expect } = require("chai");
test("chai require", () => { expect(total()).not; });
"#,
            r#"
const expect = makeExpect();
test("local value", () => { expect(ready()); });
"#,
            r#"
function expect(value) { if (!value) throw new Error("falsy"); }
test("local function, one arg", () => { expect(ready()); });
"#,
            r#"
class expect { constructor(v) { if (!v) throw new Error("falsy"); } }
test("local class", () => { expect(ready()); });
"#,
            r#"
test("two args, no import", () => { expect(sum(1, 2) === 3, "sum"); });
"#,
        ];
        for src in sources {
            let findings = ts_findings(src);
            assert!(findings.is_empty(), "{src}: {findings:?}");
        }
    }

    #[test]
    fn jest_style_expect_from_an_import_is_still_checked() {
        let sources = [
            "test('global', () => {\n  expect(ready());\n});\n",
            "import { expect, test } from 'vitest';\ntest('vitest', () => {\n  expect(ready());\n});\n",
            "import { expect } from '@playwright/test';\ntest('pw', async () => {\n  await expect(page).not;\n});\n",
            "const { expect } = require('@jest/globals');\ntest('jest require', () => {\n  expect(total()).toBe;\n});\n",
            "import { render } from './render';\ntest('other import', () => {\n  expect(render());\n});\n",
            "import expect from 'expect';\ntest('expect pkg', () => {\n  (expect(ready()));\n});\n",
        ];
        for src in sources {
            let findings = ts_findings(src);
            assert_eq!(findings.len(), 1, "{src}: {findings:?}");
            assert_eq!(findings[0].kind, FindingKind::ZeroAssertions, "{src}");
        }
    }

    #[test]
    fn a_kept_matcher_chain_is_rated_like_main() {
        let src = r#"
test('kept resolves', async () => {
  const r = expect(load()).resolves;
  await r.toBe(3);
});
test('kept rejects', async () => {
  const a = expect(load()).rejects;
  await a.toThrow("boom");
});
test('passed as a value', () => {
  [1, 2].forEach(expect(list()).toContain);
});
test('returned', () => {
  return expect(load()).resolves;
});
"#;
        let findings = ts_findings(src);
        assert!(findings.is_empty(), "{findings:?}");
    }

    const TS_CONSTANT_SKIPS: &str = r#"
test('one', () => {
  test.skip(1);
});
test('not zero', () => {
  test.skip(!0);
});
test('not false', () => {
  test.skip(!false, 'always');
});
test('if true', () => {
  if (true) {
    test.skip();
  }
});
test('if string', () => {
  if ('x') test.skip();
});
test('switch true', () => {
  switch (true) {
    case true:
      test.skip();
  }
});
test('lone default', () => {
  switch (mode) {
    default:
      test.skip();
  }
});
test('minus one', () => {
  test.skip(-1);
});
test('literal compare', () => {
  if (2 > 1) test.skip();
});
test('strings differ', () => {
  if ("a" !== "b") test.skip();
});
"#;

    const TS_REAL_SKIPS: &str = r#"
test('ci', () => {
  test.skip(!isCI, 'local only');
});
test('if cond', () => {
  if (browserName === 'webkit') test.skip();
});
test('else branch', () => {
  if (true) {
  } else {
    test.skip();
  }
});
test('case', () => {
  switch (mode) {
    case 'slow':
      test.skip();
  }
});
test('never', () => {
  test.skip(false);
});
test('minus zero', () => {
  test.skip(-0);
});
test('false compare', () => {
  if (1 > 2 || 'a' === 'b') test.skip();
});
test('variable compare', () => {
  if (retries > 1) test.skip();
});
test('template', () => {
  if (`${name}`) test.skip();
});
test('tagged case', () => {
  switch (x) {
    case x:
      test.skip();
  }
});
test('true switch, runtime case', () => {
  switch (true) {
    case ready:
      test.skip();
  }
});
test('true switch, later case', () => {
  switch (true) {
    case slow:
      break;
    case true:
      test.skip();
  }
});
"#;

    fn ts_skip_lines(src: &str) -> Vec<usize> {
        src.lines()
            .enumerate()
            .filter(|(_, l)| l.contains("test.skip("))
            .map(|(i, _)| i + 1)
            .collect()
    }

    #[test]
    fn constant_truthy_skips_are_unconditional() {
        let lines: BTreeSet<usize> = (1..=60).collect();
        let res = audit_hollow_tests_detailed(
            "ui.spec.ts",
            LanguageId::TypeScript,
            TS_CONSTANT_SKIPS,
            &lines,
            true,
        )
        .unwrap();
        let mut skipped: Vec<usize> = res
            .findings
            .iter()
            .filter(|f| f.kind == FindingKind::TestSkipped)
            .map(|f| f.line)
            .collect();
        skipped.sort();
        assert_eq!(
            skipped,
            ts_skip_lines(TS_CONSTANT_SKIPS),
            "{:?}",
            res.findings
        );
    }

    #[test]
    fn real_conditions_still_excuse_a_skip() {
        let lines: BTreeSet<usize> = (1..=60).collect();
        let res = audit_hollow_tests_detailed(
            "ui.spec.ts",
            LanguageId::TypeScript,
            TS_REAL_SKIPS,
            &lines,
            true,
        )
        .unwrap();
        let skipped: Vec<usize> = res
            .findings
            .iter()
            .filter(|f| f.kind == FindingKind::TestSkipped)
            .map(|f| f.line)
            .collect();
        assert!(skipped.is_empty(), "{:?}", res.findings);
    }

    #[test]
    fn constant_truth_of_js_expressions() {
        let cases: &[(&str, Option<bool>)] = &[
            ("1 === 1", Some(true)),
            ("1 === 2", Some(false)),
            ("1 === 1.0", Some(true)),
            ("1 !== 1", Some(false)),
            ("1 != 2", Some(true)),
            ("'a' === 'a'", Some(true)),
            ("'' === ''", Some(true)),
            ("'a' === 'b'", Some(false)),
            ("'a' !== 'b'", Some(true)),
            ("\"a\" === 'a'", Some(true)),
            ("'a\\x62' === 'ab'", None),
            ("2 > 1", Some(true)),
            ("-1 < 0", Some(true)),
            ("1 >= 1", Some(true)),
            ("1 <= 1", Some(true)),
            ("2 <= 1", Some(false)),
            ("'b' < 'a'", Some(false)),
            ("x > 1", None),
            ("true > false", None),
            ("null === undefined", None),
            ("'a' !== 'a'", Some(false)),
            ("true === true", Some(true)),
            ("true === false", Some(false)),
            ("null == null", Some(true)),
            ("1 === '1'", None),
            ("x === x", None),
            ("1 === x", None),
            ("x === 1", None),
            ("''", Some(false)),
            ("'x'", Some(true)),
            ("``", Some(false)),
            ("`a`", Some(true)),
            ("`${a}`", None),
            ("0", Some(false)),
            ("0x10", Some(true)),
            ("!0", Some(true)),
            ("void 0", Some(false)),
            ("-1", Some(true)),
            ("-0", Some(false)),
            ("+2", Some(true)),
            ("-x", None),
            ("false && x", Some(false)),
            ("true || x", Some(true)),
            ("true && x", None),
            ("0 || 1", Some(true)),
            ("x || true", None),
            ("undefined", Some(false)),
        ];
        let mut parser = make_parser(LanguageId::TypeScript).unwrap();
        for (expr, want) in cases {
            let src = format!("if ({expr}) {{}}\n");
            let tree = parser.parse(&src, None).unwrap();
            let cond = tree
                .root_node()
                .named_child(0)
                .and_then(|n| n.child_by_field_name("condition"))
                .and_then(|c| c.named_child(0))
                .unwrap();
            assert_eq!(ts_const_truth(cond, &src), *want, "{expr}");
        }
    }

    fn ts_flagged(src: &str, kind: FindingKind) -> Vec<String> {
        let lines: BTreeSet<usize> = (1..=src.lines().count() + 1).collect();
        let mut names: Vec<String> =
            audit_hollow_tests("ui.test.tsx", LanguageId::Tsx, src, &lines)
                .unwrap()
                .into_iter()
                .filter(|f| f.kind == kind)
                .map(|f| f.test_name)
                .collect();
        names.sort();
        names
    }

    #[test]
    fn testing_library_throwing_queries_are_not_weak() {
        let src = r#"
import { render, screen, within } from "@testing-library/react";
import { getByLabelText } from "./dom-helpers";

test("get by", () => { render(<App />); expect(screen.getByText("Saved")).toBeTruthy(); });
test("get all by", () => { expect(screen.getAllByRole("row")).toBeDefined(); });
test("within get by", () => { expect(within(screen.getByRole("table")).getByText("a")).toBeTruthy(); });
test("awaited find by", async () => { expect(await screen.findByText("Done")).toBeTruthy(); });
test("awaited within find by", async () => { expect(await within(list).findByRole("item")).toBeDefined(); });
test("not null", () => { expect(screen.getByText("x")).not.toBeNull(); });

test("query by", () => { expect(screen.queryByText("Saved")).toBeTruthy(); });
test("find by without await", () => { expect(screen.findByText("Done")).toBeTruthy(); });
test("awaited outside expect", async () => { await expect(screen.findByText("Done")).toBeTruthy(); });
test("awaited get by is not find by", async () => { expect(await screen.getAllByText("x")).toBeTruthy(); });
test("find all by", async () => { expect(await screen.findAllByText("Done")).toBeTruthy(); });
test("uncalled query", () => { expect(screen.getByText).toBeTruthy(); });
test("local helper", () => { expect(getByLabelText("Name")).toBeTruthy(); });
test("negated", () => { expect(screen.getByText("x")).not.toBeTruthy(); });
test("falsy", () => { expect(screen.getByText("x")).toBeFalsy(); });
test("wrapped", () => { expect(screen.getByText("x") || fallback).toBeTruthy(); });
"#;
        assert_eq!(
            ts_flagged(src, FindingKind::WeakAssertionsOnly),
            vec![
                "awaited get by is not find by",
                "awaited outside expect",
                "falsy",
                "find all by",
                "find by without await",
                "local helper",
                "negated",
                "query by",
                "uncalled query",
                "wrapped",
            ]
        );
    }

    #[test]
    fn testing_library_rule_is_off_when_the_library_is_mocked() {
        let tests = r#"
test("mocked screen", () => { render(<App />); expect(screen.getByText("hello")).toBeTruthy(); });
test("mocked within", () => { expect(within(row).getByText("a")).toBeTruthy(); });
"#;
        let both = vec!["mocked screen".to_string(), "mocked within".to_string()];
        let import = "import { screen, render, within } from \"@testing-library/react\";";
        for mock in [
            "vi.mock(\"@testing-library/react\", () => ({ screen: { getByText: () => ({}) }, render: () => {} }));",
            "vi.doMock('@testing-library/dom');",
            "jest.mock(`@testing-library/react`, () => ({}));",
            "jest.doMock(\"@testing-library/user-event\");",
            "vi.mock(import(\"@testing-library/react\"), () => ({}));",
        ] {
            let src = format!("{import}\n{mock}\n{tests}");
            assert_eq!(
                ts_flagged(&src, FindingKind::WeakAssertionsOnly),
                both,
                "{mock}"
            );
        }
        // Mocking another module leaves the rule on.
        for mock in [
            "vi.mock(\"./api\");",
            "jest.mock(\"testing-library-utils\");",
            "loadFixture(\"@testing-library/react\");",
        ] {
            let src = format!("{import}\n{mock}\n{tests}");
            assert!(
                ts_flagged(&src, FindingKind::WeakAssertionsOnly).is_empty(),
                "{mock}"
            );
        }
    }

    #[test]
    fn testing_library_rule_needs_the_real_import() {
        let tests = r#"
test("get by", () => { expect(screen.getByText("Saved")).toBeTruthy(); });
test("within", () => { expect(within(row).getByText("a")).toBeTruthy(); });
"#;
        let both = vec!["get by".to_string(), "within".to_string()];
        for header in [
            // Not Testing Library.
            "import { screen, within } from \"./test-utils\";",
            "import { screen, within } from \"testing-library\";",
            // Renamed bindings are not followed.
            "import { screen as s, within as w } from \"@testing-library/react\";\nconst screen = s;\nconst within = w;",
            // Local objects and functions with the same names.
            "const screen = { getByText: (t: string) => ({ t }) };\nfunction within(x: unknown) { return screen; }",
            // Imported, then shadowed or reassigned somewhere in the file.
            "import { screen, within } from \"@testing-library/react\";\nfunction setup(screen: any, within: any) { return [screen, within]; }",
            "import { screen, within } from \"@testing-library/react\";\nconst { screen: s2 } = x;\nconst helpers = { screen, within };",
            // CommonJS is not read.
            "const { screen, within } = require(\"@testing-library/react\");",
        ] {
            let src = format!("{header}\n{tests}");
            assert_eq!(
                ts_flagged(&src, FindingKind::WeakAssertionsOnly),
                both,
                "{header}"
            );
        }
        let src = format!("import {{ screen, within }} from \"@testing-library/dom\";\n{tests}");
        assert!(ts_flagged(&src, FindingKind::WeakAssertionsOnly).is_empty());
    }
}
