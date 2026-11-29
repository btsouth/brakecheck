use crate::hollow::{FileAuditResult, FindingKind, FindingSeverity, HollowFinding};
use crate::lang::{
    has_ancestor_kind, node_col, node_line, node_text, starts_on_changed_line,
    touches_changed_lines,
};
use crate::mutant::{Impact, LanguageId, Mutant, MutantKind, WrapMode, clean_snippet};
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
                            key: String::new(),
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

/// True ONLY when an `except_clause` body consists purely of `pass` or `...` (and optional comments).
fn is_python_swallowed_except(except_node: Node<'_>) -> bool {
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
    non_comment_stmts > 0 && all_noop
}

/// True when an `except` clause is bare or names a catch-all / assertion type, so a `pass`
/// body can hide the failure the test exists to catch. `except FileNotFoundError: pass`
/// around cleanup is not broad.
fn is_python_broad_except(except_node: Node<'_>, source: &str) -> bool {
    let mut cursor = except_node.walk();
    let mut saw_type = false;
    for ch in except_node.named_children(&mut cursor) {
        if matches!(ch.kind(), "block" | "comment") {
            continue;
        }
        saw_type = true;
        let txt = node_text(ch, source);
        if txt
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .any(|tok| matches!(tok, "Exception" | "BaseException" | "AssertionError"))
        {
            return true;
        }
    }
    !saw_type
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
            // `is not` / `not in` arrive as two tokens or one, depending on the grammar.
            let mut joined: Vec<String> = Vec::new();
            let mut i = 0;
            while i < ops.len() {
                if i + 1 < ops.len() && ops[i] == "is" && ops[i + 1] == "not" {
                    joined.push("is not".to_string());
                    i += 2;
                } else {
                    joined.push(ops[i].to_string());
                    i += 1;
                }
            }
            if operands.len() < 2 || joined.len() != operands.len() - 1 {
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
/// (`if True:`), a `try` body, and a lone `case _:` always run, so a skip there is unconditional.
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
        "try_statement" => {
            matches!(child.kind(), "except_clause" | "except_group_clause")
                && !py_try_body_always_raises(parent)
        }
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

/// `try:` whose body starts with `raise`, so its `except` handlers always run.
fn py_try_body_always_raises(try_node: Node<'_>) -> bool {
    try_node
        .child_by_field_name("body")
        .and_then(|b| b.named_child(0))
        .is_some_and(|first| first.kind() == "raise_statement")
}

/// Lines the diff-mode skip check must not flag: comment/string text and runtime skips guarded
/// by a real condition (`if sys.platform == "win32": pytest.skip(...)`, an `except` handler,
/// a `case`). A constant guard such as `if True:` does not count. `None` when the file does not
/// parse cleanly.
pub fn skip_veto_lines(source: &str) -> Option<BTreeSet<usize>> {
    let mut parser = make_parser().ok()?;
    let tree = parser.parse(source, None)?;
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }
    let mut out = crate::lang::comment_or_string_lines(root, source);

    fn walk(node: Node<'_>, source: &str, inside_cond: bool, out: &mut BTreeSet<usize>) {
        // A nested function or class starts a fresh scope: a skip there is judged on its own.
        let inside_cond = match node.kind() {
            "function_definition" | "class_definition" | "lambda" => false,
            _ => inside_cond,
        };
        if inside_cond
            && node.kind() == "call"
            && let Some(f) = node.child_by_field_name("function")
        {
            let ft = node_text(f, source);
            let tail = ft.rsplit('.').next().unwrap_or(ft);
            if matches!(ft, "pytest.skip" | "pytest.xfail")
                || matches!(tail, "skipTest" | "SkipTest")
            {
                out.insert(node_line(node));
            }
        }
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            let guarded = inside_cond || py_child_guarded(node, ch, source);
            walk(ch, source, guarded, out);
        }
    }
    walk(root, source, false, &mut out);
    Some(out)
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
        asserts: &mut usize,
        strong: &mut usize,
        tautologies: &mut usize,
        swallowed: &mut usize,
        swallowed_cleanup: &mut usize,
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
            "call" => {
                if let Some(f) = node.child_by_field_name("function") {
                    let ft = node_text(f, source);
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
            "except_clause" if is_python_swallowed_except(node) => {
                // A specific exception swallowed around code with no assertion in the `try`
                // body is usually cleanup (`try: os.remove(p)` / `except FileNotFoundError: pass`).
                // It only counts when the test proves nothing else.
                let try_has_assertion = node
                    .parent()
                    .filter(|p| p.kind() == "try_statement")
                    .and_then(|p| p.child_by_field_name("body"))
                    .is_some_and(|body| {
                        py_node_contains_assertion(body, source)
                            || py_node_calls_helper(body, source, helpers)
                    });
                if try_has_assertion || is_python_broad_except(node, source) {
                    *swallowed += 1;
                } else {
                    *swallowed_cleanup += 1;
                }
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
                asserts,
                strong,
                tautologies,
                swallowed,
                swallowed_cleanup,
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
        file_module_stem: Option<&str>,
        audit_skips: bool,
        tests_scanned: &mut usize,
        findings: &mut Vec<HollowFinding>,
    ) {
        if node.kind() == "function_definition"
            && touches_changed_lines(node, changed_lines)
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
                let mut swallowed_cleanup = 0;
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
                    scan_fn(
                        body,
                        source,
                        helpers,
                        file_module_stem,
                        &test_subject_lower,
                        audit_skips,
                        false,
                        &mut asserts,
                        &mut strong,
                        &mut tautologies,
                        &mut swallowed,
                        &mut swallowed_cleanup,
                        &mut self_mocks,
                        &mut skip_sev,
                    );
                }
                if strong == 0 {
                    swallowed += swallowed_cleanup;
                }
                let line = node_line(node);
                if audit_skips && let Some(sev) = skip_sev {
                    findings.push(HollowFinding {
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
                    } else if strong == 0 && tautologies > 0 && tautologies == asserts {
                        findings.push(HollowFinding {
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
        }
        let mut cursor = node.walk();
        for ch in node.children(&mut cursor) {
            walk(
                ch,
                rel_path,
                source,
                changed_lines,
                helpers,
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

    #[test]
    fn cleanup_except_pass_is_fine_when_a_real_assertion_follows() {
        let src = r#"
def test_cleanup_then_assert():
    try:
        os.remove(tmp)
    except FileNotFoundError:
        pass
    assert compute() == 5

def test_broad_swallow():
    try:
        compute()
    except Exception:
        pass
    assert compute() == 5

def test_swallowed_assertion():
    try:
        assert compute() == 6
    except ValueError:
        pass
    assert compute() == 5

def test_cleanup_only():
    try:
        os.remove(tmp)
    except FileNotFoundError:
        pass

def test_bare_swallow():
    try:
        compute()
    except:
        pass
    assert compute() == 5

def test_cleanup_with_comment():
    try:
        os.remove(tmp)
    except FileNotFoundError:
        # not an Exception worth failing on
        pass
    assert compute() == 5

def test_tuple_with_catch_all():
    try:
        compute()
    except (ValueError, Exception):
        pass
    assert compute() == 5

def test_specific_name_containing_exception():
    try:
        os.remove(tmp)
    except Not_Exception:
        pass
    assert compute() == 5
"#;
        let lines: BTreeSet<usize> = (1..=70).collect();
        let findings = audit_hollow_tests("test_files.py", src, &lines).unwrap();
        let swallowed: Vec<&str> = findings
            .iter()
            .filter(|f| f.kind == FindingKind::SwallowedError)
            .map(|f| f.test_name.as_str())
            .collect();
        assert_eq!(
            swallowed,
            vec![
                "test_broad_swallow",
                "test_swallowed_assertion",
                "test_cleanup_only",
                "test_bare_swallow",
                "test_tuple_with_catch_all"
            ],
            "findings: {findings:?}"
        );
    }

    #[test]
    fn skip_veto_covers_conditional_skips_and_strings_only() {
        let src = r#"
def test_posix_only():
    if sys.platform == "win32":
        pytest.skip("posix only")
    assert run() == 0

def test_always_skipped():
    pytest.skip("later")

DOC = """
pytest.skip("inside a string")
"""
"#;
        let veto = skip_veto_lines(src).unwrap();
        assert!(veto.contains(&4), "conditional skip: {veto:?}");
        assert!(veto.contains(&11), "string text: {veto:?}");
        assert!(!veto.contains(&8), "unconditional skip: {veto:?}");
        assert!(
            skip_veto_lines("def test_x(:\n    if a:\n        pytest.skip('x')\n").is_none(),
            "a file that does not parse must fall back to the textual check"
        );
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

def test_try_body():
    try:
        pytest.skip("e")
    finally:
        cleanup()
    assert run() == 0

def test_catch_all_case():
    match mode:
        case _:
            pytest.skip("f")
    assert run() == 0

def test_raise_then_except():
    try:
        raise ValueError()
    except ValueError:
        pytest.skip("g")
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
"#;

    fn skip_lines(src: &str) -> Vec<usize> {
        src.lines()
            .enumerate()
            .filter(|(_, l)| l.contains("pytest.skip("))
            .map(|(i, _)| i + 1)
            .collect()
    }

    #[test]
    fn constant_guards_do_not_excuse_a_skip() {
        let veto = skip_veto_lines(PY_CONSTANT_GUARDS).unwrap();
        for ln in skip_lines(PY_CONSTANT_GUARDS) {
            assert!(!veto.contains(&ln), "line {ln} is an unconditional skip");
        }
        let lines: BTreeSet<usize> = (1..=120).collect();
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
                "test_raise_then_except",
                "test_same_string",
                "test_skip_in_condition",
                "test_strings_differ",
                "test_try_body",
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
"#;
        let lines: BTreeSet<usize> = (1..=60).collect();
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
    }

    #[test]
    fn real_guards_still_excuse_a_skip() {
        let veto = skip_veto_lines(PY_REAL_GUARDS).unwrap();
        for ln in skip_lines(PY_REAL_GUARDS) {
            assert!(
                veto.contains(&ln),
                "line {ln} is a conditional skip: {veto:?}"
            );
        }
        let lines: BTreeSet<usize> = (1..=120).collect();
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
}
