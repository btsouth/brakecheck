use crate::hollow::{FileAuditResult, FindingKind, FindingSeverity, HollowFinding};
use crate::lang::{
    call_node_delete_impact, has_ancestor_kind, in_cleanup_block, node_col, node_line, node_text,
    starts_on_changed_line, touches_changed_lines,
};
use crate::mutant::{Impact, LanguageId, Mutant, MutantKind, WrapMode, clean_snippet};
use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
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

/// True when `return <expr>` returns a bool: `<expr>` is a comparison or `not`, or the enclosing
/// function is annotated `-> bool`.
fn python_returns_bool(ret: Node<'_>, expr: Node<'_>, source: &str) -> bool {
    if matches!(expr.kind(), "comparison_operator" | "not_operator") {
        return true;
    }
    let mut cur = ret.parent();
    while let Some(n) = cur {
        if n.kind() == "function_definition" {
            return n
                .child_by_field_name("return_type")
                .is_some_and(|t| node_text(t, source).trim() == "bool");
        }
        cur = n.parent();
    }
    false
}

/// Skip `if __name__ == "__main__":` and `if TYPE_CHECKING:` blocks since tests don't execute them.
fn is_untestable_python_if(node: Node<'_>, source: &str) -> bool {
    if node.kind() != "if_statement" {
        return false;
    }
    if let Some(cond) = node.child_by_field_name("condition") {
        let txt = node_text(cond, source).trim();
        let compact: String = txt.chars().filter(|c| !c.is_whitespace()).collect();
        if compact.contains("__name__==\"__main__\"")
            || compact.contains("__name__=='__main__'")
            || compact == "TYPE_CHECKING"
            || compact == "typing.TYPE_CHECKING"
            || compact == "t.TYPE_CHECKING"
        {
            return true;
        }
    }
    false
}

/// Only wrap a Python statement with `if not _bc_hit('...'):\n    stmt` when:
/// 1. It starts on its own line (only whitespace precedes `node.start_byte()` on that line),
/// 2. Its span contains no triple-quoted strings or backslash line continuations, AND
/// 3. No second statement follows via `;` on the same line.
fn is_safe_python_stmt_skip(node: Node<'_>, source: &str) -> bool {
    let start = node.start_byte();
    let line_start = source[..start].rfind('\n').map(|i| i + 1).unwrap_or(0);
    if !source[line_start..start]
        .chars()
        .all(|c| c == ' ' || c == '\t')
    {
        return false;
    }
    let text = node_text(node, source);
    if text.contains("\"\"\"")
        || text.contains("'''")
        || text.contains("\\\n")
        || text.contains("\\\r\n")
    {
        return false;
    }
    let after = &source[node.end_byte()..];
    let rest_of_line = after.split('\n').next().unwrap_or("").trim();
    !rest_of_line.starts_with(';')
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
        if is_log_call(node, source) || is_untestable_python_if(node, source) {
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
                            key: String::new(),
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
                                    key: String::new(),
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
                                    key: String::new(),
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
                            // `None` for a bool is falsy like `False`, so callers that only test
                            // truthiness cannot tell them apart: rank it low and say why.
                            let bool_none =
                                repl == "None" && python_returns_bool(node, expr, source);
                            let mut hint = format!(
                                "Assert the return value at {}:{}; returning `{repl}` left all tests passing.",
                                rel_path, line
                            );
                            if bool_none {
                                hint.push_str(" Likely equivalent: this returns a bool and `None` is falsy like `False`.");
                            }
                            let impact = if bool_none {
                                Impact::Low
                            } else {
                                Impact::Critical
                            };
                            out.push(Mutant {
                                id: 0,
                                key: String::new(),
                                file: rel_path.to_string(),
                                language: LanguageId::Python,
                                line,
                                column: col,
                                start_byte: expr.start_byte(),
                                end_byte: expr.end_byte(),
                                kind: MutantKind::ReturnCorrupt,
                                impact,
                                wrap_mode: WrapMode::Expr,
                                original: format!("return {}", clean_snippet(expr_txt, 90)),
                                replacement: repl.clone(),
                                display_replacement: format!("return {repl}"),
                                hint,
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
                            key: String::new(),
                            file: rel_path.to_string(),
                            language: LanguageId::Python,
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
                                    &["function_definition", "lambda", "class_definition"],
                                ),
                            ),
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
                        let op_norm: String = op.split_whitespace().collect::<Vec<_>>().join(" ");
                        let mapped = match op_norm.as_str() {
                            ">=" => Some((">", MutantKind::BoundaryFlip, Impact::High)),
                            ">" => Some((">=", MutantKind::BoundaryFlip, Impact::High)),
                            "<=" => Some(("<", MutantKind::BoundaryFlip, Impact::High)),
                            "<" => Some(("<=", MutantKind::BoundaryFlip, Impact::High)),
                            "==" => Some(("!=", MutantKind::EqualityFlip, Impact::High)),
                            "!=" => Some(("==", MutantKind::EqualityFlip, Impact::High)),
                            "is" => Some(("is not", MutantKind::EqualityFlip, Impact::High)),
                            "is not" => Some(("is", MutantKind::EqualityFlip, Impact::High)),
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
                                    "Add a boundary/equality test at {}:{} so changing `{op_norm}` to `{new_op}` fails.",
                                    rel_path, line
                                ),
                            });
                        }
                    }
                }
                "not_operator" => {
                    if let Some(arg) = node.child_by_field_name("argument") {
                        let arg_txt = node_text(arg, source).trim();
                        if !arg_txt.is_empty() {
                            let repl = format!("({arg_txt})");
                            out.push(Mutant {
                                id: 0,
                                key: String::new(),
                                file: rel_path.to_string(),
                                language: LanguageId::Python,
                                line,
                                column: col,
                                start_byte: node.start_byte(),
                                end_byte: node.end_byte(),
                                kind: MutantKind::BoolFlip,
                                impact: Impact::High,
                                wrap_mode: WrapMode::Expr,
                                original: clean_snippet(node_text(node, source), 100),
                                replacement: repl,
                                display_replacement: clean_snippet(arg_txt, 100),
                                hint: format!(
                                    "Add a test at {}:{} so dropping `not` from `{}` fails.",
                                    rel_path,
                                    line,
                                    clean_snippet(node_text(node, source), 60)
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
                                key: String::new(),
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

fn is_python_assert_call(ft: &str) -> (bool, bool) {
    let method = ft.rsplit('.').next().unwrap_or(ft);
    if ft.starts_with("self.assert")
        || ft == "self.fail"
        || ft.contains("pytest.raises")
        || ft.contains("pytest.warns")
        || ft.contains("pytest.fail")
        || ft.contains("testing.assert_")
        || method.starts_with("assert_")
    {
        let is_weak = method == "assert_called";
        return (true, !is_weak);
    }
    (false, false)
}

fn is_python_tautological_assert(node: Node<'_>, source: &str) -> bool {
    let txt = node_text(node, source).trim();
    if txt == "assert True" || txt == "assert 1" {
        return true;
    }
    // Check `assert X == X` for simple literals/identifiers
    if let Some(expr) = node.named_child(0)
        && expr.kind() == "comparison_operator"
        && expr.child_count() == 3
        && let (Some(l), Some(op), Some(r)) = (expr.child(0), expr.child(1), expr.child(2))
        && node_text(op, source).trim() == "=="
    {
        let lt = node_text(l, source).trim();
        let rt = node_text(r, source).trim();
        if !lt.is_empty() && lt == rt && !lt.contains('(') {
            return true;
        }
    }
    false
}

/// Builtins are not the code under test: `next(it)` under `pytest.raises(StopIteration)` must not
/// make every test that calls `next` a no-raise test.
const PY_IGNORED_CALLEES: &[&str] = &[
    "int",
    "str",
    "float",
    "bool",
    "bytes",
    "bytearray",
    "list",
    "dict",
    "set",
    "frozenset",
    "tuple",
    "len",
    "range",
    "type",
    "object",
    "iter",
    "next",
    "enumerate",
    "zip",
    "map",
    "filter",
    "sorted",
    "reversed",
    "sum",
    "min",
    "max",
    "any",
    "all",
    "open",
    "getattr",
    "setattr",
    "delattr",
    "hasattr",
    "isinstance",
    "issubclass",
    "repr",
    "hash",
    "format",
    "print",
    "divmod",
    "round",
    "abs",
    "pow",
];

fn is_python_raises_call(ft: &str) -> bool {
    ft.contains("pytest.raises") || ft.starts_with("self.assertRaises")
}

/// Full callee text of a call (`validate_url`, `store.get`), or `None` for builtins.
fn py_callee_text(func_node: Node<'_>, source: &str) -> Option<String> {
    let name = node_text(func_node, source).trim();
    if name.is_empty() || PY_IGNORED_CALLEES.contains(&name) {
        return None;
    }
    Some(name.to_string())
}

/// The callee of the call an expression makes, unwrapping `await` and `x = ...`.
fn py_expr_callee(node: Node<'_>, source: &str) -> Option<String> {
    let mut cur = node;
    loop {
        match cur.kind() {
            "expression_statement" | "await" | "parenthesized_expression" => {
                cur = cur.named_child(0)?;
            }
            "assignment" | "augmented_assignment" => {
                cur = cur.child_by_field_name("right")?;
            }
            "lambda" => {
                cur = cur.child_by_field_name("body")?;
            }
            "call" => return py_callee_text(cur.child_by_field_name("function")?, source),
            "identifier" | "attribute" => return py_callee_text(cur, source),
            _ => return None,
        }
    }
}

fn py_node_contains_raises_call(node: Node<'_>, source: &str) -> bool {
    if node.kind() == "call"
        && let Some(f) = node.child_by_field_name("function")
        && is_python_raises_call(node_text(f, source))
    {
        return true;
    }
    let mut c = node.walk();
    node.children(&mut c)
        .any(|ch| py_node_contains_raises_call(ch, source))
}

/// Callees this file expects to raise: the last statement of each `with pytest.raises(...)` /
/// `with self.assertRaises(...)` body, and the callable passed to the call forms
/// `pytest.raises(E, fn, ...)` / `self.assertRaises(E, fn, ...)` (a lambda's call included).
fn collect_py_raises_callees(root: Node<'_>, source: &str) -> BTreeSet<String> {
    let mut callees = BTreeSet::new();
    fn visit(node: Node<'_>, source: &str, out: &mut BTreeSet<String>) {
        if node.kind() == "with_statement" {
            let body = node.child_by_field_name("body");
            let mut c = node.walk();
            let has_raises_header = node.named_children(&mut c).any(|ch| {
                body.is_none_or(|b| ch.id() != b.id()) && py_node_contains_raises_call(ch, source)
            });
            if has_raises_header
                && let Some(b) = body
                && let Some(last) = py_block_stmts(b).last()
                && let Some(callee) = py_expr_callee(*last, source)
            {
                out.insert(callee);
            }
        } else if node.kind() == "call"
            && let Some(f) = node.child_by_field_name("function")
            && is_python_raises_call(node_text(f, source))
            && let Some(args) = node.child_by_field_name("arguments")
        {
            let mut c = args.walk();
            let pos_args: Vec<Node<'_>> = args
                .named_children(&mut c)
                .filter(|a| !matches!(a.kind(), "keyword_argument" | "comment"))
                .collect();
            if let Some(target) = pos_args.get(1)
                && let Some(callee) = py_expr_callee(*target, source)
            {
                out.insert(callee);
            }
        }
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            visit(ch, source, out);
        }
    }
    visit(root, source, &mut callees);
    callees
}

/// A test name that states the no-raise contract outright, matched on whole `_` tokens:
/// `does_not_raise` and the like anywhere (`test_does_not_raise_on_empty`), `no_error` /
/// `no_exception` only at the end or before `on`/`for`/`when`/`with`/`if`/`in`/`from`
/// (`test_no_error_for_default`, not `test_shows_no_error_banner`).
fn is_python_no_raise_test_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let tokens: Vec<&str> = lower.split('_').filter(|t| !t.is_empty()).collect();
    let raise_phrases: [&[&str]; 4] = [
        &["does", "not", "raise"],
        &["doesnt", "raise"],
        &["not", "raise"],
        &["no", "raise"],
    ];
    let error_phrases: [&[&str]; 2] = [&["no", "error"], &["no", "exception"]];
    const LINKS: [&str; 7] = ["on", "for", "when", "with", "if", "in", "from"];
    let found_at = |phrase: &[&str]| -> Vec<usize> {
        (0..tokens.len().saturating_sub(phrase.len() - 1))
            .filter(|&i| tokens[i..i + phrase.len()] == *phrase)
            .collect()
    };
    raise_phrases.iter().any(|p| !found_at(p).is_empty())
        || error_phrases.iter().any(|p| {
            found_at(p).into_iter().any(|i| {
                tokens
                    .get(i + p.len())
                    .is_none_or(|next| LINKS.contains(next))
            })
        })
}

/// The callee of the call a test ends with, when that call is the only thing the test calls:
/// its last statement is a bare (optionally awaited) call, and every other call in the body is
/// a builtin or sits inside that call's own arguments (`requests.get(httpbin("get"))`).
fn py_sole_final_call_callee(body: Node<'_>, source: &str) -> Option<String> {
    let last = *py_block_stmts(body).last()?;
    if last.kind() != "expression_statement" {
        return None;
    }
    let mut expr = last.named_child(0)?;
    if expr.kind() == "await" {
        expr = expr.named_child(0)?;
    }
    if expr.kind() != "call" {
        return None;
    }
    let callee = py_callee_text(expr.child_by_field_name("function")?, source)?;
    let args = expr.child_by_field_name("arguments")?;
    fn other_call(node: Node<'_>, source: &str, last: Node<'_>, args: Node<'_>) -> bool {
        if node.id() == args.id() {
            return false;
        }
        if node.kind() == "call"
            && node.id() != last.id()
            && node
                .child_by_field_name("function")
                .and_then(|f| py_callee_text(f, source))
                .is_some()
        {
            return true;
        }
        let mut c = node.walk();
        node.children(&mut c)
            .any(|ch| other_call(ch, source, last, args))
    }
    (!other_call(body, source, expr, args)).then_some(callee)
}

/// True when the last statement of `block` can run: no earlier statement at the same level is
/// `return`, `raise`, `continue` or `break`.
fn py_last_stmt_reachable(block: Node<'_>) -> bool {
    let stmts = py_block_stmts(block);
    stmts.split_last().is_some_and(|(_, earlier)| {
        !earlier.iter().any(|st| {
            matches!(
                st.kind(),
                "return_statement" | "raise_statement" | "continue_statement" | "break_statement"
            )
        })
    })
}

fn is_python_assert_false(node: Node<'_>) -> bool {
    if node.kind() != "assert_statement" {
        return false;
    }
    let Some(mut expr) = node.named_child(0) else {
        return false;
    };
    while expr.kind() == "parenthesized_expression" {
        let Some(inner) = expr.named_child(0) else {
            break;
        };
        expr = inner;
    }
    expr.kind() == "false"
}

fn is_python_raise_assertion_error(node: Node<'_>, source: &str) -> bool {
    if node.kind() != "raise_statement" {
        return false;
    }
    let Some(exc) = node.named_child(0) else {
        return false;
    };
    let check_target = |n: Node<'_>| {
        let txt = node_text(n, source).trim();
        txt == "AssertionError" || txt.ends_with(".AssertionError")
    };
    match exc.kind() {
        "identifier" | "attribute" => check_target(exc),
        "call" => exc
            .child_by_field_name("function")
            .is_some_and(check_target),
        _ => false,
    }
}

/// `raise AssertionError(...)` in an expected-exception shape: the last statement of a `try` body
/// whose handlers cannot catch it, or a statement of a `try`'s `else:` block. Anywhere else (an
/// `except` body turning an error into a failure) it is a no-raise check, not an assertion.
fn is_python_expected_exception_raise(
    node: Node<'_>,
    source: &str,
    assigned: &BTreeSet<String>,
) -> bool {
    if !is_python_raise_assertion_error(node, source) {
        return false;
    }
    let Some(block) = node.parent().filter(|p| p.kind() == "block") else {
        return false;
    };
    let Some(holder) = block.parent() else {
        return false;
    };
    if holder.kind() == "else_clause" {
        return holder.parent().is_some_and(|t| t.kind() == "try_statement");
    }
    if holder.kind() != "try_statement"
        || holder
            .child_by_field_name("body")
            .is_none_or(|b| b.id() != block.id())
        || py_block_stmts(block)
            .last()
            .is_none_or(|l| l.id() != node.id())
        || !py_last_stmt_reachable(block)
    {
        return false;
    }
    let mut c = holder.walk();
    let handlers: Vec<Node<'_>> = holder
        .named_children(&mut c)
        .filter(|ch| ch.kind() == "except_clause")
        .collect();
    !handlers.is_empty()
        && handlers
            .iter()
            .all(|h| py_except_cannot_catch_failure(*h, source, assigned))
}

/// True when an `except` clause names only specific exception types that cannot catch a test
/// failure: each type is a plain or dotted name (alone or in a tuple) whose root is not bound in
/// the file by an assignment or an import alias (`assigned`), with no dunder part, no part named
/// `failureException`, `Failed` or `OutcomeException`, and not `Exception`, `BaseException` or
/// `AssertionError`. A bare `except:` or any other expression gives `false`.
fn py_except_cannot_catch_failure(
    except_node: Node<'_>,
    source: &str,
    assigned: &BTreeSet<String>,
) -> bool {
    fn specific(node: Node<'_>, source: &str, assigned: &BTreeSet<String>) -> bool {
        match node.kind() {
            "as_pattern" => node
                .named_child(0)
                .is_some_and(|inner| specific(inner, source, assigned)),
            "tuple" | "parenthesized_expression" => {
                let mut c = node.walk();
                let parts: Vec<Node<'_>> = node
                    .named_children(&mut c)
                    .filter(|ch| ch.kind() != "comment")
                    .collect();
                !parts.is_empty() && parts.iter().all(|p| specific(*p, source, assigned))
            }
            "identifier" | "attribute" => {
                let mut cur = node;
                while cur.kind() == "attribute" {
                    match cur.child_by_field_name("object") {
                        Some(o) => cur = o,
                        None => return false,
                    }
                }
                if cur.kind() != "identifier" {
                    return false;
                }
                let txt = node_text(node, source);
                let parts: Vec<&str> = txt.split('.').map(str::trim).collect();
                !assigned.contains(node_text(cur, source))
                    && !parts.iter().any(|p| {
                        p.starts_with("__")
                            || matches!(*p, "failureException" | "Failed" | "OutcomeException")
                    })
                    && !matches!(
                        parts.last().copied(),
                        Some("Exception" | "BaseException" | "AssertionError")
                    )
            }
            _ => false,
        }
    }
    let mut c = except_node.walk();
    except_node
        .named_children(&mut c)
        .take_while(|ch| ch.kind() != "block")
        .find(|ch| ch.kind() != "comment")
        .is_some_and(|expr| specific(expr, source, assigned))
}

/// Names bound by an assignment anywhere in the file (`ERRORS = (Exception,)`, `a, b = ...`,
/// `x += ...`, `(y := ...)`, `for z in ...`) or by an import alias (`import m as N`,
/// `from m import X as N`).
fn collect_py_assigned_names(root: Node<'_>, source: &str) -> BTreeSet<String> {
    fn targets(node: Node<'_>, source: &str, out: &mut BTreeSet<String>) {
        match node.kind() {
            "identifier" => {
                out.insert(node_text(node, source).to_string());
            }
            "pattern_list"
            | "tuple_pattern"
            | "list_pattern"
            | "tuple"
            | "list"
            | "parenthesized_expression"
            | "list_splat_pattern" => {
                let mut c = node.walk();
                for ch in node.named_children(&mut c) {
                    targets(ch, source, out);
                }
            }
            _ => {}
        }
    }
    fn visit(node: Node<'_>, source: &str, out: &mut BTreeSet<String>) {
        let target = match node.kind() {
            "assignment" | "augmented_assignment" | "for_statement" => {
                node.child_by_field_name("left")
            }
            "named_expression" => node.child_by_field_name("name"),
            "aliased_import" => node.child_by_field_name("alias"),
            _ => None,
        };
        if let Some(t) = target {
            targets(t, source, out);
        }
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            visit(ch, source, out);
        }
    }
    let mut out = BTreeSet::new();
    visit(root, source, &mut out);
    out
}

/// Per-test facts for the expected-exception shapes, computed once per test function.
struct PyTestCtx<'a> {
    /// Names bound by an assignment anywhere in the file.
    assigned: &'a BTreeSet<String>,
    /// Id of the test function's body block.
    body_id: usize,
    /// `X.cancel()` statements at the top level of the test body: (`X`, end byte).
    cancels: Vec<(String, usize)>,
    /// The same for nested `async def` bodies, keyed by body id, filled on demand.
    nested_cancels: std::cell::RefCell<BTreeMap<usize, Vec<(String, usize)>>>,
    /// For each statement of a block scanned by `strong_assertion_after` (keyed by statement id):
    /// a strong assertion follows it in its block. Each block is scanned once.
    strong_after: std::cell::RefCell<HashMap<usize, bool>>,
    /// Ids of the blocks already scanned into `strong_after`.
    scanned_blocks: std::cell::RefCell<HashSet<usize>>,
}

impl<'a> PyTestCtx<'a> {
    fn new(body: Node<'_>, source: &str, assigned: &'a BTreeSet<String>) -> Self {
        PyTestCtx {
            assigned,
            body_id: body.id(),
            cancels: py_cancel_stmts(body, source),
            nested_cancels: std::cell::RefCell::new(BTreeMap::new()),
            strong_after: std::cell::RefCell::new(HashMap::new()),
            scanned_blocks: std::cell::RefCell::new(HashSet::new()),
        }
    }

    /// True when a statement after `stmt` in its block is a strong assertion
    /// (`py_strong_assertion_stmt`) and no statement between them has a `return`, `raise`,
    /// `break` or `continue` at any depth. The block is scanned once, from its end, for all the
    /// statements in it.
    fn strong_assertion_after(&self, stmt: Node<'_>, source: &str) -> bool {
        let Some(block) = stmt.parent().filter(|p| p.kind() == "block") else {
            return false;
        };
        if self.scanned_blocks.borrow_mut().insert(block.id()) {
            #[cfg(test)]
            BLOCK_SCANS.with(|c| c.set(c.get() + 1));
            let mut map = self.strong_after.borrow_mut();
            let mut follows = false;
            for st in py_block_stmts(block).into_iter().rev() {
                map.insert(st.id(), follows);
                if py_strong_assertion_stmt(st, source) {
                    follows = true;
                } else if py_has_exit(st, true) {
                    follows = false;
                }
            }
        }
        self.strong_after
            .borrow()
            .get(&stmt.id())
            .copied()
            .unwrap_or(false)
    }

    /// `X.cancel()` statements at the top level of a nested function's body, scanned once per
    /// function.
    fn cancels_in(&self, body: Node<'_>, source: &str) -> Vec<(String, usize)> {
        self.nested_cancels
            .borrow_mut()
            .entry(body.id())
            .or_insert_with(|| py_cancel_stmts(body, source))
            .clone()
    }
}

/// `X.cancel()` statements at the top level of a function body: (`X`, end byte).
fn py_cancel_stmts(body: Node<'_>, source: &str) -> Vec<(String, usize)> {
    #[cfg(test)]
    CANCEL_SCANS.with(|c| c.set(c.get() + 1));
    py_block_stmts(body)
        .into_iter()
        .filter(|st| st.kind() == "expression_statement")
        .filter_map(|st| {
            let call = st.named_child(0).filter(|e| e.kind() == "call")?;
            let f = call
                .child_by_field_name("function")
                .filter(|f| f.kind() == "attribute")?;
            f.child_by_field_name("attribute")
                .filter(|a| node_text(*a, source) == "cancel")?;
            let obj = f.child_by_field_name("object")?;
            Some((node_text(obj, source).trim().to_string(), st.end_byte()))
        })
        .collect()
}

#[cfg(test)]
thread_local! {
    static CANCEL_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static BLOCK_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn is_python_fail_call(node: Node<'_>, source: &str) -> bool {
    node.kind() == "call"
        && node
            .child_by_field_name("function")
            .is_some_and(|f| matches!(node_text(f, source), "pytest.fail" | "self.fail"))
}

/// A statement that fails the test: `assert False`, `raise AssertionError(...)`, `pytest.fail(...)`
/// or `self.fail(...)`.
fn is_python_fail_stmt(stmt: Node<'_>, source: &str) -> bool {
    if is_python_assert_false(stmt) || is_python_raise_assertion_error(stmt, source) {
        return true;
    }
    stmt.kind() == "expression_statement"
        && stmt
            .named_child(0)
            .is_some_and(|e| is_python_fail_call(e, source))
}

fn py_block_stmts(block: Node<'_>) -> Vec<Node<'_>> {
    let mut c = block.walk();
    block
        .named_children(&mut c)
        .filter(|n| n.kind() != "comment")
        .collect()
}

/// What an `except` clause catches: `None` for a bare `except:`, otherwise the last dotted part
/// of each listed type (`asyncio.CancelledError` -> `CancelledError`).
fn py_except_types(except_node: Node<'_>, source: &str) -> Option<Vec<String>> {
    fn collect(node: Node<'_>, source: &str, out: &mut Vec<String>) {
        match node.kind() {
            // `except Exc as e:` -> only the type, not `e`.
            "as_pattern" => {
                if let Some(inner) = node.named_child(0) {
                    collect(inner, source, out);
                }
            }
            "tuple" | "parenthesized_expression" => {
                let mut c = node.walk();
                for ch in node.named_children(&mut c) {
                    if ch.kind() != "comment" {
                        collect(ch, source, out);
                    }
                }
            }
            _ => {
                let txt = node_text(node, source).trim();
                out.push(txt.rsplit('.').next().unwrap_or(txt).to_string());
            }
        }
    }
    let mut c = except_node.walk();
    let expr = except_node
        .named_children(&mut c)
        .take_while(|ch| ch.kind() != "block")
        .find(|ch| ch.kind() != "comment")?;
    let mut out = Vec::new();
    collect(expr, source, &mut out);
    Some(out)
}

/// Texts of the expressions awaited directly in `node` (`await task` -> `task`).
fn py_awaited_targets(node: Node<'_>, source: &str, out: &mut Vec<String>) {
    if node.kind() == "await"
        && let Some(inner) = node.named_child(0)
    {
        out.push(node_text(inner, source).trim().to_string());
    }
    let mut c = node.walk();
    for ch in node.children(&mut c) {
        py_awaited_targets(ch, source, out);
    }
}

/// True when an `except` clause swallows errors: its body is only `pass`/`...`, and it is not one
/// of these expected-exception shapes:
/// - the `else:` block has a fail statement (the error was required);
/// - the last statement of the `try` is a fail statement and the clause names specific types that
///   cannot catch that failure (not bare, not `Exception`/`BaseException`/`AssertionError`);
/// - every handler of the `try` names such specific types and a statement after the `try` in the
///   same block is a strong assertion (`py_strong_assertion_follows`);
/// - the clause catches only `CancelledError` and the function the `try` is in (the test, or an
///   `async def` nested in it) calls `.cancel()` on what the `try` awaits before the `try`.
fn is_python_swallowed_except(except_node: Node<'_>, source: &str, ctx: &PyTestCtx<'_>) -> bool {
    let mut cursor = except_node.walk();
    let block = except_node
        .named_children(&mut cursor)
        .find(|ch| ch.kind() == "block");
    let Some(block) = block else {
        return false;
    };
    let mut non_comment_stmts = 0usize;
    let mut all_noop = true;
    let mut bc = block.walk();
    for stmt in block.named_children(&mut bc) {
        if stmt.kind() == "comment" {
            continue;
        }
        non_comment_stmts += 1;
        let is_pass_or_ellipsis = stmt.kind() == "pass_statement"
            || (stmt.kind() == "expression_statement"
                && stmt
                    .named_child(0)
                    .map(|e| e.kind() == "ellipsis")
                    .unwrap_or(false));
        if !is_pass_or_ellipsis {
            all_noop = false;
            break;
        }
    }
    if !(non_comment_stmts > 0 && all_noop) {
        return false;
    }

    let Some(try_stmt) = except_node.parent().filter(|p| p.kind() == "try_statement") else {
        return true;
    };
    let mut c = try_stmt.walk();
    let else_body = try_stmt
        .named_children(&mut c)
        .find(|ch| ch.kind() == "else_clause")
        .and_then(|el| el.child_by_field_name("body"));
    if else_body.is_some_and(|b| {
        py_block_stmts(b)
            .iter()
            .any(|st| is_python_fail_stmt(*st, source))
    }) {
        return false;
    }
    let Some(types) = py_except_types(except_node, source) else {
        return true;
    };
    let try_ends_in_fail = try_stmt.child_by_field_name("body").is_some_and(|b| {
        py_last_stmt_reachable(b)
            && py_block_stmts(b)
                .last()
                .is_some_and(|last| is_python_fail_stmt(*last, source))
    });
    if try_ends_in_fail && py_except_cannot_catch_failure(except_node, source, ctx.assigned) {
        return false;
    }
    if py_try_handlers_all_specific(try_stmt, source, ctx.assigned)
        && py_strong_assertion_follows(try_stmt, source, ctx)
    {
        return false;
    }
    if types.iter().all(|t| t == "CancelledError") {
        // The `X.cancel()` must be a top-level statement of the function the `try` is in: the
        // test itself, or an `async def` nested in it (`asyncio.run(main())`).
        let mut func = try_stmt.parent();
        while let Some(f) = func {
            if f.kind() == "function_definition" {
                break;
            }
            func = f.parent();
        }
        let func_body = func.and_then(|f| f.child_by_field_name("body"));
        let cancels = match (func, func_body) {
            (_, Some(b)) if b.id() == ctx.body_id => ctx.cancels.clone(),
            (Some(f), Some(b)) if py_is_async_def(f) => ctx.cancels_in(b, source),
            _ => Vec::new(),
        };
        let mut awaited = Vec::new();
        if !cancels.is_empty()
            && let Some(b) = try_stmt.child_by_field_name("body")
        {
            py_awaited_targets(b, source, &mut awaited);
        }
        let before = try_stmt.start_byte();
        if awaited.iter().any(|t| {
            cancels
                .iter()
                .any(|(target, end)| target == t && *end <= before)
        }) {
            return false;
        }
    }
    true
}

fn py_is_async_def(func: Node<'_>) -> bool {
    func.kind() == "function_definition" && func.child(0).is_some_and(|c| c.kind() == "async")
}

/// True when every handler of a `try` names only specific exception types that cannot catch a
/// test failure (see `py_except_cannot_catch_failure`).
fn py_try_handlers_all_specific(
    try_stmt: Node<'_>,
    source: &str,
    assigned: &BTreeSet<String>,
) -> bool {
    let mut c = try_stmt.walk();
    let handlers: Vec<Node<'_>> = try_stmt
        .named_children(&mut c)
        .filter(|ch| ch.kind().contains("except"))
        .collect();
    !handlers.is_empty()
        && handlers.iter().all(|h| {
            h.kind() == "except_clause" && py_except_cannot_catch_failure(*h, source, assigned)
        })
}

/// True when a statement after `try_stmt` in the same block is a strong assertion
/// (`py_strong_assertion_stmt`) and it is reached: no `return`, `break` or `continue` in the `try`,
/// no `return`, `raise`, `break` or `continue` at any depth between the `try` and it, and no
/// enclosing `with` in the function whose context expression is a `suppress(...)` call.
///
/// Limit: code that never returns (`os._exit(0)`, `while True: pass`) between the `try` and the
/// assertion is not detected; this is not a reachability analysis.
fn py_strong_assertion_follows(try_stmt: Node<'_>, source: &str, ctx: &PyTestCtx<'_>) -> bool {
    if py_has_exit(try_stmt, false) || py_inside_suppress(try_stmt, source) {
        return false;
    }
    ctx.strong_assertion_after(try_stmt, source)
}

/// True when `node` has a `return`, `break` or `continue` (and `raise` when `with_raise`) at any
/// depth, outside nested functions, classes and lambdas.
fn py_has_exit(node: Node<'_>, with_raise: bool) -> bool {
    match node.kind() {
        "function_definition" | "class_definition" | "lambda" => false,
        "return_statement" | "break_statement" | "continue_statement" => true,
        "raise_statement" if with_raise => true,
        _ => {
            let mut c = node.walk();
            node.named_children(&mut c)
                .any(|ch| py_has_exit(ch, with_raise))
        }
    }
}

/// True when a `with` statement around `node`, inside its function, has a `suppress(...)` or
/// `x.suppress(...)` call as a context expression (`contextlib.suppress(AssertionError)`).
fn py_inside_suppress(node: Node<'_>, source: &str) -> bool {
    fn is_suppress_item(item: Node<'_>, source: &str) -> bool {
        let mut value = item.child_by_field_name("value");
        while let Some(v) =
            value.filter(|v| matches!(v.kind(), "as_pattern" | "parenthesized_expression"))
        {
            value = v.named_child(0);
        }
        value
            .filter(|v| v.kind() == "call")
            .and_then(|call| call.child_by_field_name("function"))
            .is_some_and(|f| {
                let name = node_text(f, source);
                let last = name.rsplit('.').next().unwrap_or(name).trim();
                last == "suppress"
            })
    }
    fn any_item(node: Node<'_>, source: &str) -> bool {
        if node.kind() == "with_item" {
            return is_suppress_item(node, source);
        }
        if node.kind() == "block" {
            return false;
        }
        let mut c = node.walk();
        node.named_children(&mut c).any(|ch| any_item(ch, source))
    }
    let mut cur = node.parent();
    while let Some(p) = cur {
        match p.kind() {
            "function_definition" | "class_definition" | "lambda" => return false,
            "with_statement" if any_item(p, source) => return true,
            _ => {}
        }
        cur = p.parent();
    }
    false
}

/// An assertion statement the other rules do not call weak: an `assert` whose condition
/// (`py_assert_condition_is_strong`) is not constant, not `X is not None` and not `X == X`, or a
/// strong `self.assert*` / `assert_*` call.
fn py_strong_assertion_stmt(stmt: Node<'_>, source: &str) -> bool {
    match stmt.kind() {
        "assert_statement" => {
            !is_python_tautological_assert(stmt, source)
                && stmt
                    .named_child(0)
                    .is_some_and(|cond| py_assert_condition_is_strong(cond, source))
        }
        "expression_statement" => stmt
            .named_child(0)
            .filter(|e| e.kind() == "call")
            .and_then(|call| call.child_by_field_name("function"))
            .is_some_and(|f| is_python_assert_call(node_text(f, source)) == (true, true)),
        _ => false,
    }
}

/// Judges an `assert` condition on its syntax tree, with parentheses stripped: a condition with no
/// name and no call is constant and not strong (`True`, `[1]`, `not False`); an `or` with such an
/// operand is not strong; `X is not None` is not strong.
fn py_assert_condition_is_strong(cond: Node<'_>, source: &str) -> bool {
    fn strip(mut n: Node<'_>) -> Node<'_> {
        while n.kind() == "parenthesized_expression" {
            match n.named_child(0) {
                Some(inner) => n = inner,
                None => break,
            }
        }
        n
    }
    fn is_constant(n: Node<'_>) -> bool {
        if matches!(n.kind(), "identifier" | "call") {
            return false;
        }
        let mut c = n.walk();
        n.named_children(&mut c).all(is_constant)
    }
    fn or_operands<'t>(n: Node<'t>, source: &str, out: &mut Vec<Node<'t>>) {
        let n = strip(n);
        let is_or = n.kind() == "boolean_operator"
            && n.child_by_field_name("operator")
                .is_some_and(|op| node_text(op, source).trim() == "or");
        if is_or {
            for field in ["left", "right"] {
                if let Some(side) = n.child_by_field_name(field) {
                    or_operands(side, source, out);
                }
            }
        } else {
            out.push(n);
        }
    }
    let cond = strip(cond);
    let mut operands = Vec::new();
    or_operands(cond, source, &mut operands);
    if operands.iter().any(|o| is_constant(*o)) {
        return false;
    }
    let is_not_none = cond.kind() == "comparison_operator"
        && cond.named_child_count() == 2
        && cond
            .named_child(1)
            .is_some_and(|r| strip(r).kind() == "none")
        && {
            let mut c = cond.walk();
            let ops: Vec<&str> = cond
                .children(&mut c)
                .filter(|ch| !ch.is_named())
                .flat_map(|op| node_text(op, source).split_whitespace())
                .collect();
            ops == ["is", "not"]
        };
    !is_not_none
}

fn py_node_contains_assertion(node: Node<'_>, source: &str) -> bool {
    match node.kind() {
        "assert_statement" => return true,
        "call" => {
            if let Some(f) = node.child_by_field_name("function") {
                let (is_a, _) = is_python_assert_call(node_text(f, source));
                if is_a {
                    return true;
                }
            }
        }
        _ => {}
    }
    let mut c = node.walk();
    for ch in node.children(&mut c) {
        if py_node_contains_assertion(ch, source) {
            return true;
        }
    }
    false
}

fn py_is_helper_call(func_node: Node<'_>, source: &str, helpers: &BTreeSet<String>) -> bool {
    // Only match bare identifier calls (`helper(...)`) or `self.helper(...)`, NEVER unrelated
    // module/method calls like `subprocess.run(...)` colliding with a local `def run()`.
    let ft = node_text(func_node, source);
    if func_node.kind() == "identifier" {
        return helpers.contains(ft);
    }
    if let Some(method) = ft.strip_prefix("self.")
        && !method.contains('.')
    {
        return helpers.contains(method);
    }
    false
}

fn py_node_calls_helper(node: Node<'_>, source: &str, helpers: &BTreeSet<String>) -> bool {
    if node.kind() == "call"
        && let Some(f) = node.child_by_field_name("function")
        && py_is_helper_call(f, source, helpers)
    {
        return true;
    }
    let mut c = node.walk();
    for ch in node.children(&mut c) {
        if py_node_calls_helper(ch, source, helpers) {
            return true;
        }
    }
    false
}

fn collect_py_assertion_helpers(root: Node<'_>, source: &str) -> BTreeSet<String> {
    let mut funcs: Vec<(String, Node<'_>)> = Vec::new();
    fn visit<'a>(node: Node<'a>, source: &str, out: &mut Vec<(String, Node<'a>)>) {
        if node.kind() == "function_definition"
            && let Some(name_n) = node.child_by_field_name("name")
            && let Some(body) = node.child_by_field_name("body")
        {
            let name = node_text(name_n, source);
            if !name.starts_with("test_") {
                out.push((name.to_string(), body));
            }
        }
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            visit(ch, source, out);
        }
    }
    visit(root, source, &mut funcs);

    let mut helpers = BTreeSet::new();
    for (name, body) in &funcs {
        if py_node_contains_assertion(*body, source) {
            helpers.insert(name.clone());
        }
    }
    loop {
        let mut added = false;
        for (name, body) in &funcs {
            if !helpers.contains(name) && py_node_calls_helper(*body, source, &helpers) {
                helpers.insert(name.clone());
                added = true;
            }
        }
        if !added {
            break;
        }
    }
    helpers
}

fn py_test_file_module_stem(rel_path: &str) -> Option<String> {
    let fname = rel_path.rsplit('/').next().unwrap_or(rel_path);
    let low = fname.to_ascii_lowercase();
    let stem = low.strip_suffix(".py")?;
    let subj = stem
        .strip_prefix("test_")
        .or_else(|| stem.strip_suffix("_test"))?;
    if subj.len() < 3 {
        return None;
    }
    Some(subj.to_string())
}

/// Extract `(module_segments_lower, leaf_lower)` from `patch("pkg.mod.fn")` calls.
fn extract_patch_target(call_node: Node<'_>, source: &str) -> Option<(Vec<String>, String)> {
    let f = call_node.child_by_field_name("function")?;
    let ft = node_text(f, source);
    let is_patch = ft == "patch"
        || ft.ends_with(".patch")
        || ft == "mock.patch"
        || ft == "mocker.patch"
        || ft == "unittest.mock.patch";
    if !is_patch {
        return None;
    }
    let args = call_node.child_by_field_name("arguments")?;
    let first = args.named_child(0)?;
    if first.kind() != "string" {
        return None;
    }
    let raw = node_text(first, source)
        .trim()
        .trim_matches(|c| c == '\'' || c == '"');
    let parts: Vec<String> = raw
        .split('.')
        .filter(|p| !p.is_empty())
        .map(|p| p.to_ascii_lowercase())
        .collect();
    if parts.len() < 2 {
        return None;
    }
    let leaf = parts.last()?.clone();
    if leaf.len() < 4 {
        return None;
    }
    let mod_parts = parts[..parts.len() - 1].to_vec();
    Some((mod_parts, leaf))
}

/// True when a Python `@patch("pkg.mod.fn")` targets the module under test (matching the test file stem)
/// AND patches the exact function named in `test_<fn>`, avoiding false positives on dependency mocks
/// like `@patch("app.db.get_user")` inside `test_routes.py`.
fn is_python_self_mock(
    call_node: Node<'_>,
    source: &str,
    file_module_stem: Option<&str>,
    test_subject_lower: &str,
) -> Option<String> {
    if test_subject_lower.is_empty() {
        return None;
    }
    let (mod_parts, leaf) = extract_patch_target(call_node, source)?;
    if leaf != test_subject_lower {
        return None;
    }
    let target_mod = mod_parts.last().map(String::as_str).unwrap_or("");
    let file_stem = file_module_stem?;
    if target_mod == file_stem {
        Some(leaf)
    } else {
        None
    }
}

fn contains_exact_decorator_marker(dt: &str, marker: &str) -> bool {
    let bytes = dt.as_bytes();
    let mut start = 0;
    while let Some(pos) = dt[start..].find(marker) {
        let abs = start + pos;
        let after = abs + marker.len();
        let before_ok =
            abs == 0 || !(bytes[abs - 1].is_ascii_alphanumeric() || bytes[abs - 1] == b'_');
        let after_ok =
            after >= bytes.len() || !(bytes[after].is_ascii_alphanumeric() || bytes[after] == b'_');
        if before_ok && after_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn py_xfail_kwargs(call_node: Node<'_>, source: &str) -> (bool, bool) {
    let Some(args) = call_node.child_by_field_name("arguments") else {
        return (false, false);
    };
    let mut strict_true = false;
    let mut run_false = false;
    let mut c = args.walk();
    for ch in args.named_children(&mut c) {
        if ch.kind() == "keyword_argument"
            && let Some(name) = ch.child_by_field_name("name")
            && let Some(val) = ch.child_by_field_name("value")
        {
            let n = node_text(name, source);
            if n == "strict" && val.kind() == "true" {
                strict_true = true;
            } else if n == "run" && val.kind() == "false" {
                run_false = true;
            }
        }
    }
    (strict_true, run_false)
}

/// True when `call` is a conditional-skip decorator whose condition is a constant that always
/// skips: `pytest.mark.skipif(True)`, `skipif(1 == 1)`, the string forms pytest evaluates
/// (`skipif("True")`), `unittest.skipIf(True, ...)`, `unittest.skipUnless(False, ...)`.
/// Named constants and anything read at run time are not decided here.
fn py_is_constant_skip_call(call: Node<'_>, source: &str) -> bool {
    let Some(func) = call.child_by_field_name("function") else {
        return false;
    };
    let Some(args) = call.child_by_field_name("arguments") else {
        return false;
    };
    let fname = node_text(func, source);
    let mut c = args.walk();
    let conditions: Vec<Node<'_>> = args
        .named_children(&mut c)
        .filter_map(|a| {
            if a.kind() == "keyword_argument" {
                let is_cond = a
                    .child_by_field_name("name")
                    .is_some_and(|n| node_text(n, source) == "condition");
                return if is_cond {
                    a.child_by_field_name("value")
                } else {
                    None
                };
            }
            (a.kind() != "comment").then_some(a)
        })
        .collect();
    match fname {
        // pytest skips when any condition holds; a string condition is evaluated as code.
        "pytest.mark.skipif" => conditions.iter().any(|cond| {
            if cond.kind() == "string" {
                return match py_literal(*cond, source) {
                    Some(PyLit::Str(code)) => py_const_truth_of_code(&code) == Some(true),
                    _ => false,
                };
            }
            py_const_truth(*cond, source) == Some(true)
        }),
        "unittest.skipIf" => conditions
            .first()
            .is_some_and(|cond| py_const_truth(*cond, source) == Some(true)),
        "unittest.skipUnless" => conditions
            .first()
            .is_some_and(|cond| py_const_truth(*cond, source) == Some(false)),
        _ => false,
    }
}

/// Truth value of a one-expression Python snippet such as `"True"` or `"1 == 1"`.
fn py_const_truth_of_code(code: &str) -> Option<bool> {
    let mut parser = make_parser().ok()?;
    let tree = parser.parse(code, None)?;
    let root = tree.root_node();
    if root.has_error() || root.named_child_count() != 1 {
        return None;
    }
    let stmt = root.named_child(0)?;
    if stmt.kind() != "expression_statement" || stmt.named_child_count() != 1 {
        return None;
    }
    py_const_truth(stmt.named_child(0)?, code)
}

/// True when a decorator line (`@pytest.mark.skipif("True", reason="x")`) always skips. Used by
/// the diff-mode check, which sees one line at a time.
pub fn line_has_constant_skip_decorator(line: &str) -> bool {
    let t = line.trim();
    let Some(expr) = t.strip_prefix('@') else {
        return false;
    };
    if !(expr.contains("skipif") || expr.contains("skipIf") || expr.contains("skipUnless")) {
        return false;
    }
    let Ok(mut parser) = make_parser() else {
        return false;
    };
    let Some(tree) = parser.parse(expr, None) else {
        return false;
    };
    let root = tree.root_node();
    if root.has_error() {
        return false;
    }
    root.named_child(0)
        .filter(|st| st.kind() == "expression_statement")
        .and_then(|st| st.named_child(0))
        .is_some_and(|call| call.kind() == "call" && py_is_constant_skip_call(call, expr))
}

fn py_decorator_skip_severity(dec_node: Node<'_>, source: &str) -> Option<FindingSeverity> {
    let dt = node_text(dec_node, source);
    if let Some(call) = dec_node.named_child(0)
        && call.kind() == "call"
        && py_is_constant_skip_call(call, source)
    {
        return Some(FindingSeverity::High);
    }
    if contains_exact_decorator_marker(dt, "pytest.mark.skip")
        || contains_exact_decorator_marker(dt, "unittest.skip")
    {
        return Some(FindingSeverity::High);
    }
    if contains_exact_decorator_marker(dt, "pytest.mark.xfail") {
        if let Some(call) = dec_node.named_child(0)
            && call.kind() == "call"
        {
            let (strict_true, run_false) = py_xfail_kwargs(call, source);
            if run_false {
                return Some(FindingSeverity::High);
            }
            if strict_true {
                return None;
            }
        }
        return Some(FindingSeverity::Medium);
    }
    None
}

/// Truth value of a constant expression (`True`, `1`, `"x"`, `not False`, `1 == 1`), or `None`
/// when it depends on anything at run time.
fn py_const_truth(node: Node<'_>, source: &str) -> Option<bool> {
    match node.kind() {
        "true" => Some(true),
        "false" | "none" => Some(false),
        "integer" => py_int_value(node_text(node, source)).map(|v| v != 0),
        "float" => node_text(node, source)
            .replace('_', "")
            .parse::<f64>()
            .ok()
            .map(|v| v != 0.0),
        "string" => {
            let mut c = node.walk();
            let mut has_text = false;
            for ch in node.named_children(&mut c) {
                match ch.kind() {
                    "interpolation" => return None,
                    "string_content" | "escape_sequence" if ch.end_byte() > ch.start_byte() => {
                        has_text = true;
                    }
                    _ => {}
                }
            }
            Some(has_text)
        }
        "parenthesized_expression" => node
            .named_child(0)
            .and_then(|inner| py_const_truth(inner, source)),
        "not_operator" => node
            .child_by_field_name("argument")
            .and_then(|a| py_const_truth(a, source))
            .map(|v| !v),
        "boolean_operator" => {
            let l = py_const_truth(node.child_by_field_name("left")?, source);
            let r = py_const_truth(node.child_by_field_name("right")?, source);
            let op = node_text(node.child_by_field_name("operator")?, source);
            match (op, l, r) {
                ("and", Some(false), _) | ("or", Some(true), _) => l,
                ("and" | "or", Some(_), r) => r,
                _ => None,
            }
        }
        "unary_operator" => {
            let op = node_text(node.child_by_field_name("operator")?, source);
            let arg = node.child_by_field_name("argument")?;
            match op {
                // `-1` is as truthy as `1`.
                "-" | "+" => py_literal(arg, source)
                    .filter(|l| matches!(l, PyLit::Int(_) | PyLit::Float(_)))
                    .and_then(|_| py_const_truth(arg, source)),
                _ => None,
            }
        }
        "comparison_operator" => {
            // `1 == 1`, `2 > 1`, `"a" != "b"`, chains such as `0 < 1 < 2`.
            let mut c = node.walk();
            let operands: Vec<Node<'_>> = node.named_children(&mut c).collect();
            let mut c = node.walk();
            let ops: Vec<&str> = node
                .children(&mut c)
                .filter(|ch| !ch.is_named())
                .map(|ch| node_text(ch, source))
                .collect();
            // `is not` / `not in` arrive as one token each.
            let joined = ops;
            if joined.len() + 1 != operands.len() {
                return None;
            }
            let lits: Vec<PyLit> = operands
                .iter()
                .map(|n| py_literal(*n, source))
                .collect::<Option<_>>()?;
            let mut all = true;
            for (k, op) in joined.iter().enumerate() {
                all &= py_compare(&lits[k], op, &lits[k + 1])?;
            }
            Some(all)
        }
        _ => None,
    }
}

/// A literal operand whose value is known without running anything.
#[derive(Debug, Clone, PartialEq)]
enum PyLit {
    Int(i128),
    Float(f64),
    Str(String),
    Bool(bool),
    None,
}

fn py_literal(node: Node<'_>, source: &str) -> Option<PyLit> {
    match node.kind() {
        "integer" => py_int_value(node_text(node, source)).map(PyLit::Int),
        "float" => node_text(node, source)
            .replace('_', "")
            .parse::<f64>()
            .ok()
            .map(PyLit::Float),
        "true" => Some(PyLit::Bool(true)),
        "false" => Some(PyLit::Bool(false)),
        "none" => Some(PyLit::None),
        "parenthesized_expression" => py_literal(node.named_child(0)?, source),
        "unary_operator" => {
            let op = node_text(node.child_by_field_name("operator")?, source);
            match (
                op,
                py_literal(node.child_by_field_name("argument")?, source)?,
            ) {
                ("-", PyLit::Int(v)) => Some(PyLit::Int(-v)),
                ("-", PyLit::Float(v)) => Some(PyLit::Float(-v)),
                ("+", v @ (PyLit::Int(_) | PyLit::Float(_))) => Some(v),
                _ => None,
            }
        }
        "string" => {
            // Plain `"..."` / `'...'` only: no prefix, escapes or interpolation.
            let text = node_text(node, source);
            if !(text.starts_with('"') || text.starts_with('\'')) || text.contains('\\') {
                return None;
            }
            let mut c = node.walk();
            let mut out = String::new();
            for ch in node.named_children(&mut c) {
                match ch.kind() {
                    "string_start" | "string_end" => {}
                    "string_content" => out.push_str(node_text(ch, source)),
                    _ => return None,
                }
            }
            Some(PyLit::Str(out))
        }
        _ => None,
    }
}

fn py_compare(a: &PyLit, op: &str, b: &PyLit) -> Option<bool> {
    use std::cmp::Ordering;
    let ord = match (a, b) {
        (PyLit::Int(x), PyLit::Int(y)) => Some(x.cmp(y)),
        (PyLit::Int(_) | PyLit::Float(_), PyLit::Int(_) | PyLit::Float(_)) => {
            let f = |l: &PyLit| match l {
                PyLit::Int(v) => *v as f64,
                PyLit::Float(v) => *v,
                _ => f64::NAN,
            };
            f(a).partial_cmp(&f(b))
        }
        (PyLit::Str(x), PyLit::Str(y)) => Some(x.cmp(y)),
        _ => None,
    };
    match op {
        "==" | "!=" => {
            let equal = match ord {
                Some(o) => o == Ordering::Equal,
                // `True == 1` and friends: only the same kind of literal is decided.
                None if std::mem::discriminant(a) == std::mem::discriminant(b) => a == b,
                None => return None,
            };
            Some(if op == "==" { equal } else { !equal })
        }
        "is" | "is not" => {
            // Literals of different kinds or values are never the same object.
            let same = std::mem::discriminant(a) == std::mem::discriminant(b) && a == b;
            Some(same == (op == "is"))
        }
        "<" => ord.map(|o| o == Ordering::Less),
        "<=" => ord.map(|o| o != Ordering::Greater),
        ">" => ord.map(|o| o == Ordering::Greater),
        ">=" => ord.map(|o| o != Ordering::Less),
        _ => None,
    }
}

fn py_int_value(text: &str) -> Option<i128> {
    let t = text.replace('_', "").to_ascii_lowercase();
    let (digits, radix) = if let Some(h) = t.strip_prefix("0x") {
        (h, 16)
    } else if let Some(o) = t.strip_prefix("0o") {
        (o, 8)
    } else if let Some(b) = t.strip_prefix("0b") {
        (b, 2)
    } else {
        (t.as_str(), 10)
    };
    i128::from_str_radix(digits, radix).ok()
}

/// True when `child` of `parent` only runs on some executions. A constant-true `if` body
/// (`if True:`) and a lone `case _:` always run, so a skip there is unconditional.
fn py_child_guarded(parent: Node<'_>, child: Node<'_>, source: &str) -> bool {
    if child.kind() == "case_clause" {
        return !py_is_catch_all_first_case(child, source);
    }
    match parent.kind() {
        "if_statement" => {
            let cond = parent.child_by_field_name("condition");
            if cond.is_some_and(|c| c.id() == child.id()) {
                return false;
            }
            if parent
                .child_by_field_name("consequence")
                .is_some_and(|c| c.id() == child.id())
            {
                return cond.and_then(|c| py_const_truth(c, source)) != Some(true);
            }
            // `elif` / `else`
            child.is_named()
        }
        // Any part of a `try` may be skipped by an earlier raise, so all of it is guarded.
        "try_statement" => true,
        _ => false,
    }
}

/// `case _:` (no guard) as the first case of its `match`: it always runs.
fn py_is_catch_all_first_case(case: Node<'_>, source: &str) -> bool {
    if case.child_by_field_name("guard").is_some() {
        return false;
    }
    let mut prev = case.prev_named_sibling();
    while let Some(p) = prev {
        if p.kind() == "case_clause" {
            return false;
        }
        prev = p.prev_named_sibling();
    }
    let mut c = case.walk();
    let patterns: Vec<Node<'_>> = case
        .named_children(&mut c)
        .filter(|n| n.kind() == "case_pattern")
        .collect();
    // `case _:` and a bare capture (`case other:`) match anything. A dotted name
    // (`case Color.RED:`) is a value pattern, and `None` / `True` / `False` are literals.
    patterns.len() == 1 && {
        let t = node_text(patterns[0], source).trim();
        let mut chars = t.chars();
        chars.next().is_some_and(|c| c == '_' || c.is_alphabetic())
            && chars.all(|c| c == '_' || c.is_alphanumeric())
            && !matches!(t, "None" | "True" | "False")
    }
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
        .context("failed to parse Python test file")?;
    let assertion_helpers = collect_py_assertion_helpers(tree.root_node(), source);
    let raises_callees = collect_py_raises_callees(tree.root_node(), source);
    let file_module_stem = py_test_file_module_stem(rel_path);
    let mut findings = Vec::new();
    let mut tests_scanned = 0usize;

    #[allow(clippy::too_many_arguments)]
    fn scan_fn(
        node: Node<'_>,
        source: &str,
        helpers: &BTreeSet<String>,
        file_module_stem: Option<&str>,
        test_subject_lower: &str,
        audit_skips: bool,
        inside_cond: bool,
        ctx: &PyTestCtx<'_>,
        asserts: &mut usize,
        strong: &mut usize,
        tautologies: &mut usize,
        swallowed: &mut usize,
        called_targets: &mut BTreeSet<String>,
        self_mocks: &mut Vec<(usize, String)>,
        skip_sev: &mut Option<FindingSeverity>,
    ) {
        let now_cond = inside_cond;
        match node.kind() {
            "assert_statement" => {
                *asserts += 1;
                let txt = node_text(node, source);
                if is_python_tautological_assert(node, source) {
                    *tautologies += 1;
                } else if !txt.ends_with("is not None") {
                    *strong += 1;
                }
            }
            "raise_statement" if is_python_expected_exception_raise(node, source, ctx.assigned) => {
                *asserts += 1;
                *strong += 1;
            }
            "call" => {
                if let Some(f) = node.child_by_field_name("function") {
                    let ft = node_text(f, source);
                    if !is_log_call(node, source)
                        && let Some(callee) = py_callee_text(f, source)
                    {
                        called_targets.insert(callee);
                    }
                    if audit_skips
                        && !now_cond
                        && matches!(
                            ft,
                            "pytest.skip" | "pytest.xfail" | "self.skipTest" | "unittest.SkipTest"
                        )
                    {
                        let sev = if ft == "pytest.xfail" {
                            FindingSeverity::Medium
                        } else {
                            FindingSeverity::High
                        };
                        *skip_sev = Some(match *skip_sev {
                            Some(prev) => prev.min(sev),
                            None => sev,
                        });
                    }
                    if let Some(leaf) =
                        is_python_self_mock(node, source, file_module_stem, test_subject_lower)
                    {
                        self_mocks.push((node_line(node), leaf));
                    }
                    let (is_assert_call, is_strong) = is_python_assert_call(ft);
                    if is_assert_call {
                        *asserts += 1;
                        if is_strong {
                            *strong += 1;
                        }
                    } else if py_is_helper_call(f, source, helpers) {
                        *asserts += 1;
                        *strong += 1;
                    }
                }
            }
            "except_clause" if is_python_swallowed_except(node, source, ctx) => {
                *swallowed += 1;
            }
            _ => {}
        }
        let mut cursor = node.walk();
        for ch in node.children(&mut cursor) {
            scan_fn(
                ch,
                source,
                helpers,
                file_module_stem,
                test_subject_lower,
                audit_skips,
                now_cond || py_child_guarded(node, ch, source),
                ctx,
                asserts,
                strong,
                tautologies,
                swallowed,
                called_targets,
                self_mocks,
                skip_sev,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn walk(
        node: Node<'_>,
        rel_path: &str,
        source: &str,
        changed_lines: &BTreeSet<usize>,
        helpers: &BTreeSet<String>,
        raises_callees: &BTreeSet<String>,
        assigned: &BTreeSet<String>,
        file_module_stem: Option<&str>,
        audit_skips: bool,
        tests_scanned: &mut usize,
        findings: &mut Vec<HollowFinding>,
    ) {
        if node.kind() == "function_definition"
            && super::test_declaration_touched(node, source, changed_lines)
            && let Some(name_node) = node.child_by_field_name("name")
        {
            let name = node_text(name_node, source);
            if name.starts_with("test_") {
                *tests_scanned += 1;
                let test_subject_lower = name.trim_start_matches("test_").to_ascii_lowercase();
                let mut asserts = 0;
                let mut strong = 0;
                let mut tautologies = 0;
                let mut swallowed = 0;
                let mut called_targets = BTreeSet::new();
                let mut self_mocks = Vec::new();
                let mut skip_sev: Option<FindingSeverity> = None;

                // Inspect enclosing `decorated_definition` decorators for skip/xfail & self-patch!
                if let Some(parent) = node.parent()
                    && parent.kind() == "decorated_definition"
                {
                    let mut dc = parent.walk();
                    for ch in parent.named_children(&mut dc) {
                        if ch.kind() == "decorator" {
                            if audit_skips && let Some(sev) = py_decorator_skip_severity(ch, source)
                            {
                                skip_sev = Some(match skip_sev {
                                    Some(prev) => prev.min(sev),
                                    None => sev,
                                });
                            }
                            if let Some(call) = ch.named_child(0)
                                && call.kind() == "call"
                                && let Some(leaf) = is_python_self_mock(
                                    call,
                                    source,
                                    file_module_stem,
                                    &test_subject_lower,
                                )
                            {
                                self_mocks.push((node_line(ch), leaf));
                            }
                        }
                    }
                }

                if let Some(body) = node.child_by_field_name("body") {
                    let ctx = PyTestCtx::new(body, source, assigned);
                    scan_fn(
                        body,
                        source,
                        helpers,
                        file_module_stem,
                        &test_subject_lower,
                        audit_skips,
                        false,
                        &ctx,
                        &mut asserts,
                        &mut strong,
                        &mut tautologies,
                        &mut swallowed,
                        &mut called_targets,
                        &mut self_mocks,
                        &mut skip_sev,
                    );
                }
                let first_finding = findings.len();
                let line = node_line(node);
                if audit_skips && let Some(sev) = skip_sev {
                    findings.push(HollowFinding {
                        key: None,
                        file: rel_path.to_string(),
                        line,
                        test_name: name.to_string(),
                        severity: sev,
                        kind: FindingKind::TestSkipped,
                        detail: if sev == FindingSeverity::High {
                            "Python test is unconditionally skipped.".to_string()
                        } else {
                            "Python test is marked xfail (non-strict).".to_string()
                        },
                        hint: "Re-enable the skipped test or use strict=True / an explicit skipif condition."
                            .to_string(),
                    });
                }
                for (ml, leaf) in self_mocks {
                    findings.push(HollowFinding {
                        key: None,
                        file: rel_path.to_string(),
                        line: ml,
                        test_name: name.to_string(),
                        severity: FindingSeverity::High,
                        kind: FindingKind::SelfMock,
                        detail: format!("Test `{name}` patches `{leaf}` on the module under test."),
                        hint: "Patch external I/O dependencies, not the target function itself."
                            .to_string(),
                    });
                }
                if skip_sev.is_none() {
                    if asserts == 0 {
                        // A "must not raise" test: it ends by calling a function this file also
                        // expects to raise, or its name says the call should succeed.
                        let is_no_raise_candidate = node
                            .child_by_field_name("body")
                            .and_then(|b| py_sole_final_call_callee(b, source))
                            .is_some_and(|c| raises_callees.contains(&c))
                            || (!called_targets.is_empty() && is_python_no_raise_test_name(name));
                        if is_no_raise_candidate {
                            findings.push(HollowFinding {
                                key: None,
                                file: rel_path.to_string(),
                                line,
                                test_name: name.to_string(),
                                severity: FindingSeverity::Medium,
                                kind: FindingKind::ZeroAssertions,
                                detail: "No-raise / allow-path test executes code with 0 explicit assertions."
                                    .to_string(),
                                hint: "Assert the return value or state if applicable, or keep if only verifying no exception is raised."
                                    .to_string(),
                            });
                        } else {
                            findings.push(HollowFinding {
                                key: None,
                                file: rel_path.to_string(),
                                line,
                                test_name: name.to_string(),
                                severity: FindingSeverity::High,
                                kind: FindingKind::ZeroAssertions,
                                detail: "Test executes code with 0 assertions.".to_string(),
                                hint:
                                    "Add concrete `assert` statements verifying expected behavior."
                                        .to_string(),
                            });
                        }
                    } else if strong == 0 && tautologies > 0 && tautologies == asserts {
                        findings.push(HollowFinding {
                            key: None,
                            file: rel_path.to_string(),
                            line,
                            test_name: name.to_string(),
                            severity: FindingSeverity::High,
                            kind: FindingKind::TautologicalAssertion,
                            detail: format!(
                                "All {tautologies} assertion(s) are tautologies (e.g. `assert True` or `assert x == x`)."
                            ),
                            hint: "Assert real outputs or state changes instead of tautologies."
                                .to_string(),
                        });
                    } else if strong == 0 {
                        findings.push(HollowFinding {
                            key: None,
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
                            key: None,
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
                raises_callees,
                assigned,
                file_module_stem,
                audit_skips,
                tests_scanned,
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
        &raises_callees,
        &collect_py_assigned_names(tree.root_node(), source),
        file_module_stem.as_deref(),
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

    fn call_impact(mutants: &[Mutant], needle: &str) -> Impact {
        mutants
            .iter()
            .find(|m| m.kind == MutantKind::CallDelete && m.original.contains(needle))
            .unwrap_or_else(|| panic!("no call-delete for {needle}: {mutants:#?}"))
            .impact
    }

    #[test]
    fn housekeeping_calls_and_bool_none_rank_low_business_calls_stay_critical() {
        let src = r#"
import time

handle.close()

def is_ready(x) -> bool:
    def inner(key):
        return cache.get(key)
    return check_ready(x)

def ratio_ok(a, b):
    return a > b

def maybe(x) -> Optional[bool]:
    return check_ready(x)

def lookup(key):
    return cache.get(key)

def work(self, rows, order, account):
    try:
        time.sleep(1)
    finally:
        rows.close()
        def later():
            order.close()
    account.close()
    self.metrics.inc()
    self.logger.info("x")
    sleep_until_ready_and_commit()
    self.close_account(order)
    self.db.save(order)
"#;
        let lines: BTreeSet<usize> = (1..=40).collect();
        let m = collect_mutants("svc.py", src, &lines).unwrap();
        assert_eq!(call_impact(&m, "time.sleep(1)"), Impact::Low);
        assert_eq!(call_impact(&m, "self.metrics.inc()"), Impact::Low);
        assert_eq!(call_impact(&m, "self.logger.info"), Impact::Low);
        assert_eq!(call_impact(&m, "rows.close()"), Impact::Low, "in finally");
        assert_eq!(call_impact(&m, "account.close()"), Impact::Critical);
        assert_eq!(
            call_impact(&m, "handle.close()"),
            Impact::Critical,
            "module level is not cleanup code"
        );
        assert_eq!(
            call_impact(&m, "order.close()"),
            Impact::Critical,
            "a def inside finally is not cleanup code"
        );
        assert_eq!(
            call_impact(&m, "sleep_until_ready_and_commit()"),
            Impact::Critical
        );
        assert_eq!(call_impact(&m, "self.close_account"), Impact::Critical);
        assert_eq!(call_impact(&m, "self.db.save(order)"), Impact::Critical);

        let rets = |needle: &str| -> Vec<&Mutant> {
            m.iter()
                .filter(|x| x.kind == MutantKind::ReturnCorrupt && x.original.contains(needle))
                .collect()
        };
        let ready = rets("check_ready(x)");
        assert_eq!(ready.len(), 2);
        assert!(ready.iter().all(|r| r.replacement == "None"));
        assert_eq!(ready[0].impact, Impact::Low, "-> bool");
        assert!(ready[0].hint.contains("Likely equivalent"));
        assert_eq!(ready[1].impact, Impact::Critical, "-> Optional[bool]");
        assert!(!ready[1].hint.contains("Likely equivalent"));
        assert_eq!(rets("a > b")[0].impact, Impact::Low);
        let gets = rets("cache.get(key)");
        assert_eq!(gets.len(), 2);
        assert!(
            gets.iter().all(|g| g.impact == Impact::Critical),
            "a nested def without -> bool keeps its rank"
        );
    }

    #[test]
    fn except_password_is_not_swallowed_and_direct_assert_frame_equal_passes() {
        let src = r#"
def test_password_error():
    try:
        login("bad")
    except ValueError as e:
        assert "password" in str(e)

def test_pandas():
    assert_frame_equal(df1, df2)

def test_real_swallow():
    try:
        login("bad")
    except ValueError:
        pass
    assert 1 == 1
"#;
        let lines: BTreeSet<usize> = (1..=20).collect();
        let findings = audit_hollow_tests("test_auth.py", src, &lines).unwrap();
        assert!(
            !findings
                .iter()
                .any(|f| f.test_name == "test_password_error"),
            "password substring must not trigger except: pass! findings: {findings:?}"
        );
        assert!(
            !findings.iter().any(|f| f.test_name == "test_pandas"),
            "assert_frame_equal must count as assertion! findings: {findings:?}"
        );
        assert!(
            findings.iter().any(
                |f| f.test_name == "test_real_swallow" && f.kind == FindingKind::SwallowedError
            )
        );
        assert!(
            findings.iter().any(|f| f.test_name == "test_real_swallow"
                && f.kind == FindingKind::TautologicalAssertion)
        );
    }

    #[test]
    fn skips_main_and_type_checking_blocks_and_mutates_is_none() {
        let src = r#"
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    if True:
        x = 1

def check(val):
    if val is None:
        return False
    return not val

if __name__ == "__main__":
    if check(None):
        print("hi")
"#;
        let lines: BTreeSet<usize> = (1..=20).collect();
        let mutants = collect_mutants("mod.py", src, &lines).unwrap();
        assert!(!mutants.iter().any(|m| m.line <= 6 || m.line >= 13));
        assert!(
            mutants
                .iter()
                .any(|m| m.kind == MutantKind::EqualityFlip && m.replacement.contains("is not"))
        );
        assert!(mutants.iter().any(|m| m.kind == MutantKind::BoolFlip));
    }

    const PY_CONSTANT_GUARDS: &str = r#"
def test_if_true():
    if True:
        pytest.skip("a")
    assert run() == 0

def test_if_one():
    if 1:
        pytest.skip("b")
    assert run() == 0

def test_if_not_false():
    if not False:
        pytest.skip("c")
    assert run() == 0

def test_one_eq_one():
    if 1 == 1:
        pytest.skip("d")
    assert run() == 0

def test_catch_all_case():
    match mode:
        case _:
            pytest.skip("f")
    assert run() == 0

def test_skip_in_condition():
    if pytest.skip("h"):
        pass
    assert run() == 0

def test_is_not():
    if 1 is not 2:
        pytest.skip("i")
    assert run() == 0

def test_same_string():
    if "a" == "a":
        pytest.skip("j")
    assert run() == 0

def test_if_minus_one():
    if -1:
        pytest.skip("k")
    assert run() == 0

def test_two_gt_one():
    if 2 > 1:
        pytest.skip("l")
    assert run() == 0

def test_strings_differ():
    if "a" != "b":
        pytest.skip("m")
    assert run() == 0

def test_ordered_chain():
    if 0 <= 1 < 2.5:
        pytest.skip("n")
    assert run() == 0

def test_capture_case():
    match mode:
        case other:
            pytest.skip("o")
    assert run() == 0
"#;

    const PY_REAL_GUARDS: &str = r#"
def test_platform():
    if sys.platform == "win32":
        pytest.skip("a")
    assert run() == 0

def test_missing_dep():
    try:
        import numpy
    except ImportError:
        pytest.skip("b")
    assert run() == 0

def test_if_false_else():
    if 0:
        pass
    else:
        pytest.skip("c")
    assert run() == 0

def test_case():
    match mode:
        case "slow":
            pytest.skip("d")
        case _:
            pytest.skip("e")
    assert run() == 0

def test_if_true_elif():
    if flag:
        pass
    elif True:
        pytest.skip("f")
    assert run() == 0

def test_same_call_twice():
    if flaky() == flaky():
        pytest.skip("g")
    assert run() == 0

def test_guarded_catch_all():
    match mode:
        case _ if slow:
            pytest.skip("h")
    assert run() == 0

def test_chained_compare():
    if 1 == 1 == 2:
        pytest.skip("i")
    assert run() == 0

def test_zero_float():
    if 0.0:
        pytest.skip("j")
    assert run() == 0

def test_minus_zero():
    if -0:
        pytest.skip("k")
    assert run() == 0

def test_one_gt_two():
    if 1 > 2 or "b" < "a":
        pytest.skip("l")
    assert run() == 0

def test_variable_compare():
    if count > 1:
        pytest.skip("m")
    assert run() == 0

def test_value_and_literal_patterns():
    match mode:
        case Color.RED:
            pytest.skip("n")
    match flag:
        case None:
            pytest.skip("o")
    assert run() == 0

def test_named_constant():
    if SKIP_SLOW:
        pytest.skip("p")
    assert run() == 0

def test_escaped_string_is_the_same_text():
    if "a\x61" != "aa":
        pytest.skip("q")
    assert run() == 0

def test_bytes_never_equal_text():
    if b"a" == "a":
        pytest.skip("r")
    assert run() == 0

def test_skip_after_a_call_that_may_raise():
    try:
        subprocess.check_call(["docker", "info"])
        pytest.skip("docker present")
    except FileNotFoundError:
        docker = None
    assert run() == 0

def test_skip_in_try_else():
    try:
        import tomllib
    except ImportError:
        tomllib = None
    else:
        pytest.skip("tomllib present")
    assert run() == 0
"#;

    #[test]
    fn constant_guards_do_not_excuse_a_skip() {
        let lines: BTreeSet<usize> = (1..=200).collect();
        let res = audit_hollow_tests_detailed("test_guards.py", PY_CONSTANT_GUARDS, &lines, true)
            .unwrap();
        let mut skipped: Vec<&str> = res
            .findings
            .iter()
            .filter(|f| f.kind == FindingKind::TestSkipped)
            .map(|f| f.test_name.as_str())
            .collect();
        skipped.sort();
        assert_eq!(
            skipped,
            vec![
                "test_capture_case",
                "test_catch_all_case",
                "test_if_minus_one",
                "test_if_not_false",
                "test_if_one",
                "test_if_true",
                "test_is_not",
                "test_one_eq_one",
                "test_ordered_chain",
                "test_same_string",
                "test_skip_in_condition",
                "test_strings_differ",
                "test_two_gt_one",
            ],
            "{:?}",
            res.findings
        );
    }

    #[test]
    fn constant_skipif_conditions_are_unconditional_skips() {
        let src = r#"
import sys
import unittest
import pytest

@pytest.mark.skipif(True, reason="a")
def test_bool():
    assert run() == 0

@pytest.mark.skipif("True", reason="b")
def test_string_true():
    assert run() == 0

@pytest.mark.skipif("1 == 1", reason="c")
def test_string_compare():
    assert run() == 0

@pytest.mark.skipif(2 > 1, reason="d")
def test_literal_compare():
    assert run() == 0

@pytest.mark.skipif(condition=-1, reason="e")
def test_keyword_condition():
    assert run() == 0

@unittest.skipUnless(False, "f")
def test_skip_unless_false():
    assert run() == 0

@pytest.mark.skipif(sys.platform == "win32", reason="g")
def test_platform():
    assert run() == 0

@pytest.mark.skipif("sys.version_info < (3, 9)", reason="h")
def test_string_runtime():
    assert run() == 0

@pytest.mark.skipif("False", reason="i")
def test_string_false():
    assert run() == 0

@pytest.mark.skipif(not HAS_GPU, reason="j")
def test_named_flag():
    assert run() == 0

@unittest.skipIf(0, "k")
def test_skip_if_zero():
    assert run() == 0

@pytest.mark.skipif("True; False", reason="l")
def test_string_two_statements():
    assert run() == 0

@pytest.mark.skipif(False, reason="True")
def test_reason_is_not_a_condition():
    assert run() == 0

@pytest.mark.skipif("assert True", reason="m")
def test_string_statement_is_not_an_expression():
    assert run() == 0
"#;
        let lines: BTreeSet<usize> = (1..=100).collect();
        let res = audit_hollow_tests_detailed("test_skipif.py", src, &lines, true).unwrap();
        let mut skipped: Vec<&str> = res
            .findings
            .iter()
            .filter(|f| f.kind == FindingKind::TestSkipped)
            .map(|f| f.test_name.as_str())
            .collect();
        skipped.sort();
        assert_eq!(
            skipped,
            vec![
                "test_bool",
                "test_keyword_condition",
                "test_literal_compare",
                "test_skip_unless_false",
                "test_string_compare",
                "test_string_true",
            ],
            "{:?}",
            res.findings
        );
        assert!(line_has_constant_skip_decorator(
            "    @pytest.mark.skipif(\"True\", reason=\"x\")"
        ));
        assert!(!line_has_constant_skip_decorator(
            "@pytest.mark.skipif(sys.platform == \"win32\", reason=\"x\")"
        ));
        assert!(!line_has_constant_skip_decorator("@pytest.mark.skipif("));
        assert!(!line_has_constant_skip_decorator("@pytest.fixture"));
        assert!(!line_has_constant_skip_decorator(
            "@pytest.mark.skipif(True) junk"
        ));
        assert!(!line_has_constant_skip_decorator(
            "@pytest.mark.skipif(True, reason=\"x\""
        ));
    }

    #[test]
    fn real_guards_still_excuse_a_skip() {
        let lines: BTreeSet<usize> = (1..=200).collect();
        let res =
            audit_hollow_tests_detailed("test_guards.py", PY_REAL_GUARDS, &lines, true).unwrap();
        assert!(
            !res.findings
                .iter()
                .any(|f| f.kind == FindingKind::TestSkipped),
            "{:?}",
            res.findings
        );
    }

    #[test]
    fn python_no_raise_tests_downgrade_to_medium_while_hollow_and_empty_stay_high() {
        let src = r#"
import pytest

def test_rejects_bad_url():
    with pytest.raises(ValueError):
        validate_url("bad")

def test_valid_url_via_sibling_raises():
    validate_url("https://example.com")

def test_accepts_good_input():
    check_input("ok")

def test_allows_admin_role():
    guard.verify("admin")

def test_does_not_raise_on_empty():
    parse_config("")

def test_no_error_for_default():
    apply_defaults()

def test_accepts_empty_pass():
    pass

def test_accepts_docstring_only():
    """Not actually calling anything."""

def test_ordinary_hollow():
    compute(1)

def test_accepts_print_only():
    print("ok")

def test_accepts_builtin_only():
    len("ok")

def test_rejects_bad_number():
    with pytest.raises(ValueError):
        int("x")

def test_good_int():
    int("1")

def test_reads_file():
    with open("data.txt") as fh:
        load_rows(fh)

def test_load_rows_again():
    load_rows([])

def test_rejects_bad_date():
    pytest.raises(ValueError, lambda: parse_date("x"))

def test_good_date():
    parse_date("2020-01-01")

def test_does_not_return_none():
    compute(2)

def test_allows_upload():
    client.post("/upload", data=b"x")

def test_get_missing_raises():
    with pytest.raises(KeyError):
        store.put("a", 1)
        store.get("missing")

def test_get_returns_value():
    store.put("a", 1)
    store.get("a")

def test_put_only():
    store.put("b", 2)

def test_other_object_get():
    cache.get("a")

def test_parse_raise_in_except():
    try:
        parse("x")
    except Exception:
        raise AssertionError("parse raised")

class TestValidator:
    def test_bad_raises(self):
        with self.assertRaises(ValueError):
            self.validator.check_token("bad")

    def test_bad_number_raises(self):
        self.assertRaises(ValueError, parse_num, "x")

    def test_good_number(self):
        parse_num("1")

    def test_good_token(self):
        self.validator.check_token("good")
"#;
        let lines: BTreeSet<usize> = (1..=src.lines().count() + 1).collect();
        let findings = audit_hollow_tests("test_validate.py", src, &lines).unwrap();
        let mut med: Vec<&str> = findings
            .iter()
            .filter(|f| {
                f.kind == FindingKind::ZeroAssertions && f.severity == FindingSeverity::Medium
            })
            .map(|f| f.test_name.as_str())
            .collect();
        med.sort();
        assert_eq!(
            med,
            vec![
                "test_does_not_raise_on_empty",
                "test_good_date",
                "test_good_number",
                "test_good_token",
                "test_no_error_for_default",
                "test_valid_url_via_sibling_raises",
            ],
            "findings: {findings:?}"
        );
        let mut high: Vec<&str> = findings
            .iter()
            .filter(|f| {
                f.kind == FindingKind::ZeroAssertions && f.severity == FindingSeverity::High
            })
            .map(|f| f.test_name.as_str())
            .collect();
        high.sort();
        assert_eq!(
            high,
            vec![
                "test_accepts_builtin_only",
                "test_accepts_docstring_only",
                "test_accepts_empty_pass",
                "test_accepts_good_input",
                "test_accepts_print_only",
                "test_allows_admin_role",
                "test_allows_upload",
                "test_does_not_return_none",
                "test_get_returns_value",
                "test_good_int",
                "test_load_rows_again",
                "test_ordinary_hollow",
                "test_other_object_get",
                "test_parse_raise_in_except",
                "test_put_only",
                "test_reads_file",
            ],
            "findings: {findings:?}"
        );
    }

    #[test]
    fn python_expected_exception_blocks_are_not_swallowed_while_real_swallows_are() {
        let src = r#"
import asyncio
import pytest

def test_expected_error_with_assert_false():
    try:
        bad_call()
        assert False
    except ValueError:
        pass

def test_expected_error_with_raise_in_try():
    try:
        bad_call()
        raise AssertionError("expected ValueError")
    except (ValueError, KeyError):
        pass

def test_expected_error_with_else_raise_assertion_error():
    try:
        bad_call()
    except ValueError:
        pass
    else:
        raise AssertionError("expected ValueError")

def test_expected_error_with_pytest_fail():
    try:
        bad_call()
        pytest.fail("should have raised")
    except KeyError:
        pass

def test_broad_except_with_else_fail():
    try:
        bad_call()
    except Exception:
        pass
    else:
        raise AssertionError("expected error")

async def test_cancelled_task_cleanup():
    task = start()
    task.cancel()
    try:
        await task
    except asyncio.CancelledError:
        pass
    assert task.cancelled()

def test_specific_swallow_without_fail():
    try:
        bad_call()
    except ValueError:
        pass
    assert run() == 1

def test_bare_except_swallow():
    try:
        bad_call()
    except:
        pass
    assert run() == 1

def test_broad_exception_swallow():
    try:
        bad_call()
    except Exception as e:
        pass
    assert run() == 1

def test_broad_except_swallows_assert_false():
    try:
        bad_call()
        assert False
    except Exception:
        pass

def test_bare_except_swallows_assert_false():
    try:
        bad_call()
        assert False
    except:
        pass

def test_assertion_error_swallows_fail():
    try:
        bad_call()
        assert False
    except (ValueError, AssertionError):
        pass

def test_fail_not_last_in_try():
    try:
        assert False
        bad_call()
    except ValueError:
        pass

def test_bare_false_is_not_a_fail():
    try:
        bad_call()
        False
    except ValueError:
        pass

async def test_cancelled_other_task():
    other = start()
    other.cancel()
    try:
        await work()
    except asyncio.CancelledError:
        pass

async def test_cancel_after_the_await():
    task = start()
    try:
        await task
    except asyncio.CancelledError:
        pass
    task.cancel()

async def test_cancelled_without_cancel():
    try:
        await work()
    except asyncio.CancelledError:
        pass
"#;
        let lines: BTreeSet<usize> = (1..=src.lines().count() + 1).collect();
        let findings = audit_hollow_tests("test_errors.py", src, &lines).unwrap();
        let mut swallowed: Vec<&str> = findings
            .iter()
            .filter(|f| {
                f.kind == FindingKind::SwallowedError && f.severity == FindingSeverity::High
            })
            .map(|f| f.test_name.as_str())
            .collect();
        swallowed.sort();
        assert_eq!(
            swallowed,
            vec![
                "test_assertion_error_swallows_fail",
                "test_bare_except_swallow",
                "test_bare_except_swallows_assert_false",
                "test_bare_false_is_not_a_fail",
                "test_broad_except_swallows_assert_false",
                "test_broad_exception_swallow",
                "test_cancel_after_the_await",
                "test_cancelled_other_task",
                "test_cancelled_without_cancel",
                "test_fail_not_last_in_try",
            ],
            "findings: {findings:?}"
        );
        // The expected-exception tests assert through their fail statement; only the four
        // cancel and bare-`False` shapes have no assertion at all.
        let mut zero: Vec<&str> = findings
            .iter()
            .filter(|f| f.kind == FindingKind::ZeroAssertions)
            .map(|f| f.test_name.as_str())
            .collect();
        zero.sort();
        assert_eq!(
            zero,
            vec![
                "test_bare_false_is_not_a_fail",
                "test_cancel_after_the_await",
                "test_cancelled_other_task",
                "test_cancelled_without_cancel",
            ],
            "findings: {findings:?}"
        );
    }

    fn py_zero_by_severity(src: &str, sev: FindingSeverity) -> Vec<String> {
        let lines: BTreeSet<usize> = (1..=src.lines().count() + 1).collect();
        let findings = audit_hollow_tests("test_demo.py", src, &lines).unwrap();
        let mut names: Vec<String> = findings
            .iter()
            .filter(|f| f.kind == FindingKind::ZeroAssertions && f.severity == sev)
            .map(|f| f.test_name.clone())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn python_sibling_no_raise_rule_needs_the_call_as_last_statement() {
        let src = r#"
import json
import pytest

def test_bad_json_rejected():
    with pytest.raises(ValueError):
        json.loads("{")

def test_export_report():
    data = json.loads(FIXTURE)
    export_report(data)

def test_json_call_then_other_work():
    json.loads("{}")
    export_report({})

def test_json_assigned_last():
    data = json.loads("{}")

def test_json_in_with_block():
    with open_fixture() as fh:
        json.loads(fh.read())

def test_good_json():
    json.loads("{}")

async def test_good_json_awaited():
    await json.loads("{}")
"#;
        assert_eq!(
            py_zero_by_severity(src, FindingSeverity::High),
            vec![
                "test_export_report",
                "test_json_assigned_last",
                "test_json_call_then_other_work",
                "test_json_in_with_block",
            ]
        );
        assert_eq!(
            py_zero_by_severity(src, FindingSeverity::Medium),
            vec!["test_good_json", "test_good_json_awaited"]
        );
    }

    #[test]
    fn python_sibling_no_raise_rule_needs_the_call_to_be_the_only_call() {
        let src = r#"
import pytest

def test_close_twice_raises():
    with pytest.raises(RuntimeError):
        conn.open()
        conn.close()
        conn.close()

def test_query_rows():
    conn.open()
    conn.query("select 1")
    conn.close()

def test_setup_then_close():
    db = make_db()
    conn.close()

def test_close_on_a_fresh_connection():
    conn.close()

def test_bad_url_raises():
    with pytest.raises(ValueError):
        fetch("x")

def test_fetch_with_a_built_url():
    fetch(build_url("get"))

def test_fetch_after_builtins():
    n = len("abc")
    fetch(str(n))

def test_fetch_from_a_factory():
    client().fetch("x")

def test_returns_the_close():
    return conn.close()

def test_exhausted_iterator_raises():
    with pytest.raises(StopIteration):
        next(it)

def test_first_item():
    next(it)
"#;
        // `next` is a builtin, not the code under test: a sibling that expects it to raise does
        // not make `test_first_item` a no-raise test.
        assert_eq!(
            py_zero_by_severity(src, FindingSeverity::High),
            vec![
                "test_fetch_from_a_factory",
                "test_first_item",
                "test_query_rows",
                "test_returns_the_close",
                "test_setup_then_close",
            ]
        );
        assert_eq!(
            py_zero_by_severity(src, FindingSeverity::Medium),
            vec![
                "test_close_on_a_fresh_connection",
                "test_fetch_after_builtins",
                "test_fetch_with_a_built_url",
            ]
        );
    }

    fn py_findings_by_name(src: &str) -> Vec<(String, FindingKind, FindingSeverity)> {
        let lines: BTreeSet<usize> = (1..=src.lines().count() + 1).collect();
        let findings = audit_hollow_tests("test_demo.py", src, &lines).unwrap();
        let mut out: Vec<(String, FindingKind, FindingSeverity)> = findings
            .iter()
            .map(|f| (f.test_name.clone(), f.kind, f.severity))
            .collect();
        out.sort_by_key(|(n, k, _)| (n.clone(), format!("{k:?}")));
        out
    }

    #[test]
    fn python_expected_exception_needs_named_types_the_file_does_not_rebind() {
        let src = r#"
import pytest

ERRORS = (Exception,)
Broad = ValueError
Broad += 1

class ParseError(Exception):
    pass

def test_alias_errors_swallow_the_failure():
    try:
        run()
        raise AssertionError("expected an error")
    except ERRORS:
        pass

def test_rebound_name_swallows_the_failure():
    try:
        run()
        raise AssertionError("expected an error")
    except (KeyError, Broad):
        pass

def test_pytest_fail_exception_alias():
    try:
        run()
        pytest.fail("expected")
    except pytest.fail.Exception:
        pass

def test_dunder_type_swallows():
    try:
        run()
        raise AssertionError("x")
    except (ValueError, AssertionError.__class__):
        pass

def test_call_expression_type():
    try:
        run()
        raise AssertionError("x")
    except pick_error():
        pass

def test_bare_reraise_last():
    try:
        run()
        raise
    except ValueError:
        pass

def test_unraised_assertion_error():
    try:
        run()
        AssertionError("x")
    except ValueError:
        pass

def test_local_error_class_expected():
    try:
        run()
        raise AssertionError("expected ParseError")
    except ParseError:
        pass

def test_dotted_error_expected():
    try:
        run()
        raise AssertionError("expected")
    except (json.JSONDecodeError, KeyError) as exc:
        pass
"#;
        let sw = |n: &str| {
            (
                n.to_string(),
                FindingKind::SwallowedError,
                FindingSeverity::High,
            )
        };
        let zero = |n: &str| {
            (
                n.to_string(),
                FindingKind::ZeroAssertions,
                FindingSeverity::High,
            )
        };
        // `pytest.fail(...)` counts as an assertion, so that test only swallows (as on v0.5.0).
        assert_eq!(
            py_findings_by_name(src),
            vec![
                sw("test_alias_errors_swallow_the_failure"),
                zero("test_alias_errors_swallow_the_failure"),
                sw("test_bare_reraise_last"),
                zero("test_bare_reraise_last"),
                sw("test_call_expression_type"),
                zero("test_call_expression_type"),
                sw("test_dunder_type_swallows"),
                zero("test_dunder_type_swallows"),
                sw("test_pytest_fail_exception_alias"),
                sw("test_rebound_name_swallows_the_failure"),
                zero("test_rebound_name_swallows_the_failure"),
                sw("test_unraised_assertion_error"),
                zero("test_unraised_assertion_error"),
            ]
        );
    }

    #[test]
    fn python_raise_in_an_if_else_is_not_an_expected_exception() {
        let src = r#"
def test_branch_raise():
    if ready():
        run()
    else:
        raise AssertionError("not ready")

def test_try_else_raise():
    try:
        run()
    except ValueError:
        pass
    else:
        raise AssertionError("expected ValueError")
"#;
        assert_eq!(
            py_findings_by_name(src),
            vec![(
                "test_branch_raise".to_string(),
                FindingKind::ZeroAssertions,
                FindingSeverity::High
            )]
        );
    }

    #[test]
    fn python_cancel_must_be_an_unconditional_statement_of_the_test() {
        let src = r#"
import asyncio

async def test_cancel_in_dead_branch():
    task = asyncio.create_task(run())
    if False:
        task.cancel()
    try:
        await task
    except asyncio.CancelledError:
        pass

async def test_cancel_in_a_nested_function():
    task = asyncio.create_task(run())
    def stop():
        task.cancel()
    try:
        await task
    except asyncio.CancelledError:
        pass

async def test_try_in_a_nested_function():
    task = asyncio.create_task(run())
    task.cancel()
    async def wait():
        try:
            await task
        except asyncio.CancelledError:
            pass
    await wait()
    assert done()

async def test_cancel_then_await():
    task = asyncio.create_task(run())
    task.cancel()
    try:
        await task
    except asyncio.CancelledError:
        pass
    assert task.cancelled()
"#;
        let swallowed: Vec<String> = py_findings_by_name(src)
            .into_iter()
            .filter(|(_, k, _)| *k == FindingKind::SwallowedError)
            .map(|(n, _, _)| n)
            .collect();
        assert_eq!(
            swallowed,
            vec![
                "test_cancel_in_a_nested_function",
                "test_cancel_in_dead_branch",
                "test_try_in_a_nested_function",
            ]
        );
    }

    #[test]
    fn python_cancel_facts_are_computed_once_per_test() {
        fn file_with(blocks: usize) -> String {
            let mut src = String::from("import asyncio\n\nasync def test_many():\n");
            for i in 0..blocks {
                src.push_str(&format!(
                    "    t{i} = start()\n    t{i}.cancel()\n    try:\n        await t{i}\n    except asyncio.CancelledError:\n        pass\n"
                ));
            }
            src.push_str("    try:\n        await other()\n    except asyncio.CancelledError:\n        pass\n");
            src
        }
        let small = py_findings_by_name(&file_with(2));
        CANCEL_SCANS.with(|c| c.set(0));
        let big = py_findings_by_name(&file_with(2000));
        assert_eq!(CANCEL_SCANS.with(|c| c.get()), 1);
        assert_eq!(big, small);
        assert_eq!(
            small,
            vec![
                (
                    "test_many".to_string(),
                    FindingKind::SwallowedError,
                    FindingSeverity::High
                ),
                (
                    "test_many".to_string(),
                    FindingKind::ZeroAssertions,
                    FindingSeverity::High
                ),
            ]
        );
    }

    #[test]
    fn python_specific_except_pass_followed_by_a_real_assert_is_not_swallowed() {
        let src = r#"
import asyncio
import os

Broad = Exception

def test_setup_error_tolerated():
    try:
        os.remove(path)
    except FileNotFoundError:
        pass
    assert load(path) == []

def test_tuple_of_specific_types():
    try:
        os.remove(path)
    except (FileNotFoundError, PermissionError):
        pass
    except KeyError:
        pass
    total = count()
    self.assertEqual(total, 0)

def test_return_in_a_callback():
    try:
        def on_done(x):
            return x
        lambda: 1
        run(on_done)
    except ValueError:
        pass
    assert load(path) == []

def test_nothing_after():
    try:
        os.remove(path)
    except FileNotFoundError:
        pass

def test_only_assert_true_after():
    try:
        os.remove(path)
    except FileNotFoundError:
        pass
    assert True

def test_except_assertion_error():
    try:
        check(path)
    except AssertionError:
        pass
    assert load(path) == []

def test_bare_except():
    try:
        check(path)
    except:
        pass
    assert load(path) == []

def test_except_exception():
    try:
        check(path)
    except Exception:
        pass
    assert load(path) == []

def test_one_broad_handler():
    try:
        check(path)
    except ValueError:
        pass
    except BaseException:
        pass
    assert load(path) == []

def test_rebound_name():
    try:
        check(path)
    except Broad:
        pass
    assert load(path) == []

def test_is_not_none_after():
    try:
        check(path)
    except ValueError:
        pass
    assert load(path) is not None

def test_weak_call_after():
    try:
        check(path)
    except ValueError:
        pass
    sender.assert_called()

def test_assert_nested_after():
    try:
        check(path)
    except ValueError:
        pass
    if ready():
        assert load(path) == []

def test_assert_before_only():
    assert load(path) == []
    try:
        check(path)
    except ValueError:
        pass

def test_return_in_try():
    try:
        return check(path)
    except ValueError:
        pass
    assert load(path) == []

def test_return_between():
    try:
        check(path)
    except ValueError:
        pass
    return
    assert load(path) == []

def test_break_in_try():
    for item in items:
        try:
            use(item)
            break
        except KeyError:
            pass
        assert item == 1

def test_assert_in_other_function():
    try:
        check(path)
    except ValueError:
        pass
    def later():
        assert load(path) == []
    later
"#;
        let swallowed: Vec<String> = py_findings_by_name(src)
            .into_iter()
            .filter(|(_, k, _)| *k == FindingKind::SwallowedError)
            .map(|(n, _, _)| n)
            .collect();
        assert_eq!(
            swallowed,
            vec![
                "test_assert_before_only",
                "test_assert_in_other_function",
                "test_assert_nested_after",
                "test_bare_except",
                "test_break_in_try",
                "test_except_assertion_error",
                "test_except_exception",
                "test_is_not_none_after",
                "test_nothing_after",
                "test_one_broad_handler",
                "test_only_assert_true_after",
                "test_rebound_name",
                "test_return_between",
                "test_return_in_try",
                "test_weak_call_after",
            ]
        );
    }

    #[test]
    fn python_except_pass_exemption_needs_a_real_reachable_assert_and_a_plain_handler() {
        let src = r#"
import contextlib
import os
from contextlib import suppress
from builtins import AssertionError as AE
from _pytest.outcomes import Failed
import numpy as np

def test_assert_true_with_message():
    try:
        os.remove(path)
    except FileNotFoundError:
        pass
    assert True, "ok"

def test_assert_true_in_parens():
    try:
        os.remove(path)
    except FileNotFoundError:
        pass
    assert (True)

def test_assert_not_false():
    try:
        os.remove(path)
    except FileNotFoundError:
        pass
    assert not False

def test_assert_non_empty_list():
    try:
        os.remove(path)
    except FileNotFoundError:
        pass
    assert [1]

def test_assert_or_true():
    try:
        os.remove(path)
    except FileNotFoundError:
        pass
    assert load(path) == [] or True

def test_assert_or_true_nested():
    try:
        os.remove(path)
    except FileNotFoundError:
        pass
    assert (load(path) == [] or (1 or check(path)))

def test_is_not_none_with_message():
    try:
        os.remove(path)
    except FileNotFoundError:
        pass
    assert x is not None, "m"

def test_is_not_none_in_parens():
    try:
        os.remove(path)
    except FileNotFoundError:
        pass
    assert (x is not None)

def test_return_in_an_if_between():
    try:
        os.remove(path)
    except FileNotFoundError:
        pass
    if True:
        return
    assert load(path) == []

def test_raise_deep_between():
    try:
        os.remove(path)
    except FileNotFoundError:
        pass
    for p in [path]:
        if p:
            raise SystemExit
    assert load(path) == []

def test_real_assert():
    try:
        os.remove(path)
    except FileNotFoundError:
        pass
    assert load(path) == []

def test_real_assert_with_message():
    try:
        os.remove(path)
    except FileNotFoundError:
        pass
    assert load(path) == [], "left over"

def test_real_assert_in_parens():
    try:
        os.remove(path)
    except FileNotFoundError:
        pass
    assert (load(path) == [])

def test_not_over_a_call():
    try:
        os.remove(path)
    except FileNotFoundError:
        pass
    assert not exists(path)

def test_is_none():
    try:
        os.remove(path)
    except FileNotFoundError:
        pass
    assert x is None

def test_assert_call():
    try:
        os.remove(path)
    except FileNotFoundError:
        pass
    self.assertEqual(load(path), [])

def test_inside_suppress():
    with suppress(AssertionError):
        try:
            os.remove(path)
        except FileNotFoundError:
            pass
        assert load(path) == []

def test_inside_contextlib_suppress():
    with open(path) as f, contextlib.suppress(AssertionError) as s:
        if f:
            try:
                os.remove(path)
            except FileNotFoundError:
                pass
            assert load(path) == []

def test_suppress_in_a_sibling_with():
    with open(path):
        with suppress(AssertionError):
            pass
        try:
            os.remove(path)
        except FileNotFoundError:
            pass
        assert load(path) == []

def test_inside_other_with():
    with open(path):
        try:
            os.remove(path)
        except FileNotFoundError:
            pass
        assert load(path) == []

def test_import_alias_handler():
    try:
        os.remove(path)
    except AE:
        pass
    assert load(path) == []

def test_module_alias_handler():
    try:
        os.remove(path)
    except np.LinAlgError:
        pass
    assert load(path) == []

def test_failure_exception_handler():
    try:
        os.remove(path)
    except self.failureException:
        pass
    assert load(path) == []

def test_bare_failure_exception_handler():
    try:
        os.remove(path)
    except (KeyError, failureException):
        pass
    assert load(path) == []

def test_pytest_failed_handler():
    try:
        os.remove(path)
    except Failed:
        pass
    assert load(path) == []

def test_outcome_exception_handler():
    try:
        os.remove(path)
    except outcomes.OutcomeException:
        pass
    assert load(path) == []
"#;
        let swallowed: Vec<String> = py_findings_by_name(src)
            .into_iter()
            .filter(|(_, k, _)| *k == FindingKind::SwallowedError)
            .map(|(n, _, _)| n)
            .collect();
        assert_eq!(
            swallowed,
            vec![
                "test_assert_non_empty_list",
                "test_assert_not_false",
                "test_assert_or_true",
                "test_assert_or_true_nested",
                "test_assert_true_in_parens",
                "test_assert_true_with_message",
                "test_bare_failure_exception_handler",
                "test_failure_exception_handler",
                "test_import_alias_handler",
                "test_inside_contextlib_suppress",
                "test_inside_suppress",
                "test_is_not_none_in_parens",
                "test_is_not_none_with_message",
                "test_module_alias_handler",
                "test_outcome_exception_handler",
                "test_pytest_failed_handler",
                "test_raise_deep_between",
                "test_return_in_an_if_between",
            ]
        );
    }

    #[test]
    fn python_many_try_blocks_before_one_assert_scan_the_block_once() {
        fn file_with(n: usize) -> String {
            let mut src = String::from("def test_many():\n");
            for i in 0..n {
                src.push_str(&format!(
                    "    try:\n        del cache[{i}]\n    except KeyError:\n        pass\n"
                ));
            }
            src.push_str("    assert load() == []\n");
            src
        }
        BLOCK_SCANS.with(|c| c.set(0));
        assert!(py_findings_by_name(&file_with(3)).is_empty());
        assert_eq!(BLOCK_SCANS.with(|c| c.get()), 1);

        let n = 10_000;
        let src = file_with(n);
        BLOCK_SCANS.with(|c| c.set(0));
        let start = std::time::Instant::now();
        let found = py_findings_by_name(&src);
        let elapsed = start.elapsed();
        assert!(found.is_empty(), "findings: {found:?}");
        assert_eq!(BLOCK_SCANS.with(|c| c.get()), 1);
        // Rescanning the block for each `try` is n * n statement visits (10^8 here) and takes
        // minutes in a debug build; one scan is a few seconds at most.
        assert!(
            elapsed < std::time::Duration::from_secs(20),
            "{n} try blocks took {elapsed:?}"
        );
    }

    #[test]
    fn python_cancel_then_await_in_a_nested_async_def() {
        let src = r#"
import asyncio

def test_nested_main():
    async def main():
        task = asyncio.create_task(run())
        task.cancel()
        try:
            await task
        except asyncio.CancelledError:
            pass
        return task
    task = asyncio.run(main())
    assert task.cancelled() == True

def test_nested_main_no_assert():
    async def main():
        task = asyncio.create_task(run())
        task.cancel()
        try:
            await task
        except asyncio.CancelledError:
            pass
    asyncio.run(main())

def test_cancel_in_another_nested_function():
    async def stop(task):
        task.cancel()
    async def main():
        task = asyncio.create_task(run())
        await stop(task)
        try:
            await task
        except asyncio.CancelledError:
            pass
    asyncio.run(main())

def test_cancel_after_the_try():
    async def main():
        task = asyncio.create_task(run())
        try:
            await task
        except asyncio.CancelledError:
            pass
        task.cancel()
    asyncio.run(main())

def test_cancel_other_task():
    async def main():
        task = asyncio.create_task(run())
        other = asyncio.create_task(run())
        other.cancel()
        try:
            await task
        except asyncio.CancelledError:
            pass
    asyncio.run(main())

def test_cancel_in_sync_nested_def():
    def main(loop):
        task = loop.create_task(run())
        task.cancel()
        try:
            loop.run_until_complete(task)
        except asyncio.CancelledError:
            pass
    main(asyncio.new_event_loop())

async def test_plain_cancel_then_await():
    task = asyncio.create_task(run())
    task.cancel()
    try:
        await task
    except asyncio.CancelledError:
        pass
"#;
        let found = py_findings_by_name(src);
        let names = |kind: FindingKind| -> Vec<&str> {
            found
                .iter()
                .filter(|(_, k, _)| *k == kind)
                .map(|(n, _, _)| n.as_str())
                .collect()
        };
        assert_eq!(
            names(FindingKind::SwallowedError),
            vec![
                "test_cancel_after_the_try",
                "test_cancel_in_another_nested_function",
                "test_cancel_in_sync_nested_def",
                "test_cancel_other_task",
            ]
        );
        assert!(names(FindingKind::ZeroAssertions).contains(&"test_nested_main_no_assert"));
        assert!(names(FindingKind::ZeroAssertions).contains(&"test_plain_cancel_then_await"));
        assert!(!names(FindingKind::ZeroAssertions).contains(&"test_nested_main"));
    }

    #[test]
    fn python_no_raise_names_match_whole_tokens() {
        for name in [
            "test_does_not_raise_on_empty",
            "test_doesnt_raise",
            "test_parse_does_not_raise",
            "test_no_raise_when_empty",
            "test_no_error_for_default",
            "test_no_error",
            "test_load_no_exception_if_missing",
            "test_no_error_on_empty",
        ] {
            assert!(is_python_no_raise_test_name(name), "{name}");
        }
        for name in [
            "test_shows_no_error_banner",
            "test_cannot_raise_limit",
            "test_no_errors_logged_table",
            "test_no_error_banner_for_admin",
            "test_knot_raise",
            "test_raise_no",
        ] {
            assert!(!is_python_no_raise_test_name(name), "{name}");
        }
        let src = r#"
def test_shows_no_error_banner():
    render_page()

def test_cannot_raise_limit():
    set_limit(10)

def test_no_errors_logged_table():
    log_table()

def test_does_not_raise_on_empty():
    parse_config("")

def test_no_error_for_default():
    apply_defaults()
"#;
        assert_eq!(
            py_zero_by_severity(src, FindingSeverity::High),
            vec![
                "test_cannot_raise_limit",
                "test_no_errors_logged_table",
                "test_shows_no_error_banner",
            ]
        );
    }

    #[test]
    fn python_unreachable_fail_in_try_is_not_an_assertion() {
        let src = r#"
def test_unreachable_raise():
    try:
        run()
        return
        raise AssertionError("never")
    except ValueError:
        pass

def test_unreachable_after_raise():
    try:
        raise KeyError("x")
        raise AssertionError("never")
    except KeyError:
        pass

def test_reachable_raise():
    try:
        run()
        raise AssertionError("expected ValueError")
    except ValueError:
        pass
"#;
        let lines: BTreeSet<usize> = (1..=src.lines().count() + 1).collect();
        let findings = audit_hollow_tests("test_demo.py", src, &lines).unwrap();
        let mut high: Vec<(&str, FindingKind)> = findings
            .iter()
            .filter(|f| f.severity == FindingSeverity::High)
            .map(|f| (f.test_name.as_str(), f.kind))
            .collect();
        high.sort_by_key(|(n, k)| (n.to_string(), format!("{k:?}")));
        assert_eq!(
            high,
            vec![
                ("test_unreachable_after_raise", FindingKind::SwallowedError),
                ("test_unreachable_after_raise", FindingKind::ZeroAssertions),
                ("test_unreachable_raise", FindingKind::SwallowedError),
                ("test_unreachable_raise", FindingKind::ZeroAssertions),
            ],
            "findings: {findings:?}"
        );
    }
}
