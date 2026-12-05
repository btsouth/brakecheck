use crate::hollow::{FileAuditResult, FindingKind, FindingSeverity, HollowFinding};
use crate::lang::{
    AuditContext, call_node_delete_impact, has_ancestor_kind, in_cleanup_block, node_col,
    node_line, node_text, starts_on_changed_line, touches_changed_lines,
};
use crate::mutant::{Impact, LanguageId, Mutant, MutantKind, WrapMode, clean_snippet};
use anyhow::{Context, Result};
use std::collections::BTreeSet;
use tree_sitter::{Node, Parser};

const LOG_PKGS: &[&str] = &["fmt", "log", "slog", "zap", "zerolog"];

fn make_parser() -> Result<Parser> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_go::LANGUAGE.into())
        .context("load Go grammar")?;
    Ok(parser)
}

fn is_log_or_diverging_call(node: Node<'_>, source: &str) -> bool {
    if node.kind() != "call_expression" {
        return false;
    }
    if let Some(f) = node.child_by_field_name("function") {
        let txt = node_text(f, source);
        let root = txt.split('.').next().unwrap_or("");
        if LOG_PKGS.contains(&root) || txt.starts_with("t.Log") {
            return true;
        }
        // Deleting `panic(...)` or `os.Exit(...)` causes Go "missing return" compile errors!
        if txt == "panic" || txt == "os.Exit" || txt.ends_with(".Fatalf") || txt.ends_with(".Fatal")
        {
            return true;
        }
    }
    false
}

fn contains_func_literal_arg(call_node: Node<'_>) -> bool {
    let Some(args) = call_node.child_by_field_name("arguments") else {
        return false;
    };
    let mut cursor = args.walk();
    for ch in args.named_children(&mut cursor) {
        if ch.kind() == "func_literal" {
            return true;
        }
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
        if ch.kind() != "comment" {
            if ch.kind() == "statement_list" {
                let mut sc = ch.walk();
                for s in ch.named_children(&mut sc) {
                    if s.kind() != "comment" {
                        count += 1;
                        last = Some(s);
                    }
                }
            } else {
                count += 1;
                last = Some(ch);
            }
        }
    }
    count > 0
        && count <= 3
        && last
            .map(|l| {
                matches!(
                    l.kind(),
                    "return_statement" | "continue_statement" | "break_statement"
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
        .context("failed to parse Go file")?;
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
            "import_declaration" | "package_clause" | "type_declaration" | "comment"
        ) {
            return;
        }
        if is_log_or_diverging_call(node, source) {
            return;
        }

        if starts_on_changed_line(node, changed_lines)
            && !has_ancestor_kind(
                node,
                &[
                    "import_declaration",
                    "type_declaration",
                    "const_declaration",
                ],
            )
        {
            let line = node_line(node);
            let col = node_col(node);
            match node.kind() {
                "if_statement" => {
                    let has_else = node.child_by_field_name("alternative").is_some();
                    // If the `if` has an initializer (`if err := f(); err != nil`), deleting the whole
                    // statement would also skip calling `f()`, overstating kills. Use BranchForceFalse instead!
                    let has_init = node.child_by_field_name("initializer").is_some();
                    let is_guard = !has_else
                        && !has_init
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
                            language: LanguageId::Go,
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
                                "Add a Go test exercising the guard at {}:{} so removing it fails.",
                                rel_path, line
                            ),
                        });
                    }

                    if let Some(cond) = node.child_by_field_name("condition") {
                        let cond_txt = node_text(cond, source).trim();
                        if !cond_txt.is_empty() && cond_txt != "true" && cond_txt != "false" {
                            if !is_guard {
                                out.push(Mutant {
                                    id: 0,
                                    key: String::new(),
                                    file: rel_path.to_string(),
                                    language: LanguageId::Go,
                                    line: node_line(cond),
                                    column: node_col(cond),
                                    start_byte: cond.start_byte(),
                                    end_byte: cond.end_byte(),
                                    kind: MutantKind::BranchForceFalse,
                                    impact: if has_init {
                                        Impact::Critical
                                    } else {
                                        Impact::High
                                    },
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
                                    language: LanguageId::Go,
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
                                        "Add a test where `{}` is false so the else branch is exercised.",
                                        clean_snippet(cond_txt, 60)
                                    ),
                                });
                            }
                        }
                    }
                }
                "expression_statement" => {
                    if let Some(expr) = node.named_child(0)
                        && expr.kind() == "call_expression"
                        && !is_log_or_diverging_call(expr, source)
                        && !contains_func_literal_arg(expr)
                    {
                        let orig = node_text(node, source);
                        out.push(Mutant {
                            id: 0,
                            key: String::new(),
                            file: rel_path.to_string(),
                            language: LanguageId::Go,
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
                                    &["defer_statement"],
                                    &["function_declaration", "method_declaration"],
                                ),
                            ),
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
                                key: String::new(),
                                file: rel_path.to_string(),
                                language: LanguageId::Go,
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
    let paths = import_paths(tree.root_node(), source);
    if imports_prometheus(&paths) {
        // With a third-party atomic package in the same file a bare `.Inc()` cannot be told from
        // a metric, so only the `.WithLabelValues(...)` chains rank low there.
        let chains_only = imports_third_party_atomic(&paths);
        for m in out.iter_mut().filter(|m| m.kind == MutantKind::CallDelete) {
            // The statement and its call share a span, so this finds the call itself.
            let node = tree
                .root_node()
                .descendant_for_byte_range(m.start_byte, m.end_byte);
            let call = match node {
                Some(n) if n.kind() == "expression_statement" => n.named_child(0),
                other => other,
            };
            if call.is_some_and(|c| is_prometheus_update(c, source, chains_only)) {
                m.impact = Impact::Low;
            }
        }
    }
    Ok(out)
}

/// Import paths of the file, without their quotes.
fn import_paths<'a>(root: Node<'_>, source: &'a str) -> Vec<&'a str> {
    let mut cursor = root.walk();
    root.named_children(&mut cursor)
        .filter(|n| n.kind() == "import_declaration")
        .flat_map(|decl| {
            // Every quoted string in an import declaration is a path.
            node_text(decl, source).split('"').skip(1).step_by(2)
        })
        .collect()
}

/// True when the file imports a Prometheus client package: a path with a segment that is exactly
/// `prometheus` (`github.com/prometheus/client_golang/prometheus` and its subpackages), so a
/// lookalike such as `acme/prometheus-lite` does not count.
fn imports_prometheus(paths: &[&str]) -> bool {
    paths
        .iter()
        .any(|p| p.contains('/') && p.split('/').any(|seg| seg == "prometheus"))
}

/// True when the file imports a third-party `atomic` package (`go.uber.org/atomic`), whose
/// counters have `Inc()` too and are real logic. The standard `sync/atomic` types have no `Inc`.
fn imports_third_party_atomic(paths: &[&str]) -> bool {
    paths
        .iter()
        .any(|p| *p != "sync/atomic" && p.rsplit('/').next() == Some("atomic") && p.contains('/'))
}

/// A Prometheus metric update used as a statement: `x.Inc()`, `x.Observe(v)`, or any call
/// chained on `.WithLabelValues(...)`. Only meaningful in a file that imports Prometheus: a bare
/// `.Inc()` elsewhere can be real logic (an atomic counter).
fn is_prometheus_update(call: Node<'_>, source: &str, chains_only: bool) -> bool {
    if call.kind() != "call_expression" {
        return false;
    }
    let Some(func) = call
        .child_by_field_name("function")
        .filter(|f| f.kind() == "selector_expression")
    else {
        return false;
    };
    let method = func
        .child_by_field_name("field")
        .map(|f| node_text(f, source))
        .unwrap_or("");
    let no_args = call
        .child_by_field_name("arguments")
        .is_some_and(|a| a.named_child_count() == 0);
    if !chains_only && ((method == "Inc" && no_args) || method == "Observe") {
        return true;
    }
    let mut operand = func.child_by_field_name("operand");
    while let Some(op) = operand {
        operand = match op.kind() {
            "call_expression" => {
                let f = op.child_by_field_name("function");
                if f.and_then(|f| f.child_by_field_name("field"))
                    .is_some_and(|n| node_text(n, source) == "WithLabelValues")
                {
                    return true;
                }
                f
            }
            "selector_expression" => op.child_by_field_name("operand"),
            _ => None,
        };
    }
    false
}

/// A literal operand whose value is known without running anything.
#[derive(Debug, Clone, PartialEq)]
enum GoLit {
    Int(i128),
    Float(f64),
    Str(String),
    Bool(bool),
}

fn go_literal(node: Node<'_>, source: &str) -> Option<GoLit> {
    let text = node_text(node, source);
    match node.kind() {
        "int_literal" => {
            let t = text.replace('_', "").to_ascii_lowercase();
            let (digits, radix) = if let Some(h) = t.strip_prefix("0x") {
                (h.to_string(), 16)
            } else if let Some(b) = t.strip_prefix("0b") {
                (b.to_string(), 2)
            } else if let Some(o) = t.strip_prefix("0o") {
                (o.to_string(), 8)
            } else if t.len() > 1 && t.starts_with('0') {
                (t[1..].to_string(), 8)
            } else {
                (t, 10)
            };
            i128::from_str_radix(&digits, radix).ok().map(GoLit::Int)
        }
        "float_literal" if !text.contains(['x', 'X', 'p', 'P']) => {
            text.replace('_', "").parse::<f64>().ok().map(GoLit::Float)
        }
        // Plain quoted text only; escapes could spell one value two ways.
        "interpreted_string_literal" if text.len() >= 2 && !text.contains('\\') => {
            Some(GoLit::Str(text[1..text.len() - 1].to_string()))
        }
        "raw_string_literal" if text.len() >= 2 && !text.contains('\r') => {
            Some(GoLit::Str(text[1..text.len() - 1].to_string()))
        }
        "true" => Some(GoLit::Bool(true)),
        "false" => Some(GoLit::Bool(false)),
        "parenthesized_expression" => go_literal(node.named_child(0)?, source),
        "unary_expression" => {
            let op = node_text(node.child_by_field_name("operator")?, source);
            match (
                op,
                go_literal(node.child_by_field_name("operand")?, source)?,
            ) {
                ("-", GoLit::Int(v)) => Some(GoLit::Int(-v)),
                ("-", GoLit::Float(v)) => Some(GoLit::Float(-v)),
                ("+", v @ (GoLit::Int(_) | GoLit::Float(_))) => Some(v),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Truth value of a constant boolean expression (`true`, `!false`, `1 == 1`), or `None` when it
/// depends on anything at run time.
fn go_const_truth(node: Node<'_>, source: &str) -> Option<bool> {
    match node.kind() {
        "true" => Some(true),
        "false" => Some(false),
        "parenthesized_expression" => node
            .named_child(0)
            .and_then(|inner| go_const_truth(inner, source)),
        "unary_expression" => {
            let op = node.child_by_field_name("operator")?;
            if node_text(op, source) != "!" {
                return None;
            }
            go_const_truth(node.child_by_field_name("operand")?, source).map(|v| !v)
        }
        "binary_expression" => {
            let left = node.child_by_field_name("left")?;
            let right = node.child_by_field_name("right")?;
            let op = node_text(node.child_by_field_name("operator")?, source);
            match op {
                "&&" | "||" => {
                    let l = go_const_truth(left, source);
                    match (op, l) {
                        ("&&", Some(false)) | ("||", Some(true)) => l,
                        (_, Some(_)) => go_const_truth(right, source),
                        _ => None,
                    }
                }
                "==" | "!=" | "<" | "<=" | ">" | ">=" => {
                    use std::cmp::Ordering;
                    let (l, r) = (go_literal(left, source)?, go_literal(right, source)?);
                    let ord = match (&l, &r) {
                        (GoLit::Int(a), GoLit::Int(b)) => Some(a.cmp(b)),
                        (GoLit::Float(a), GoLit::Float(b)) => a.partial_cmp(b),
                        (GoLit::Int(a), GoLit::Float(b)) => (*a as f64).partial_cmp(b),
                        (GoLit::Float(a), GoLit::Int(b)) => a.partial_cmp(&(*b as f64)),
                        (GoLit::Str(a), GoLit::Str(b)) => Some(a.cmp(b)),
                        (GoLit::Bool(a), GoLit::Bool(b)) if matches!(op, "==" | "!=") => {
                            Some(a.cmp(b))
                        }
                        _ => None,
                    }?;
                    Some(match op {
                        "==" => ord == Ordering::Equal,
                        "!=" => ord != Ordering::Equal,
                        "<" => ord == Ordering::Less,
                        "<=" => ord != Ordering::Greater,
                        ">" => ord == Ordering::Greater,
                        _ => ord != Ordering::Less,
                    })
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// True when `child` of `parent` only runs on some executions. A constant-true `if` body
/// (`if true {`), the first `case true:` of a tagless switch, and a lone `default:` always run,
/// so a skip there is unconditional.
fn go_child_guarded(parent: Node<'_>, child: Node<'_>, source: &str) -> bool {
    let has_sibling_kind = |kinds: &[&str]| {
        let mut c = parent.walk();
        parent
            .named_children(&mut c)
            .any(|n| kinds.contains(&n.kind()))
    };
    match parent.kind() {
        "if_statement" => {
            let is_field = |f: &str| {
                parent
                    .child_by_field_name(f)
                    .is_some_and(|n| n.id() == child.id())
            };
            if is_field("consequence") {
                return parent
                    .child_by_field_name("condition")
                    .and_then(|c| go_const_truth(c, source))
                    != Some(true);
            }
            is_field("alternative")
        }
        "expression_switch_statement" => match child.kind() {
            "default_case" => has_sibling_kind(&["expression_case"]),
            "expression_case" => {
                let tagless = parent.child_by_field_name("value").is_none();
                let mut prev = child.prev_named_sibling();
                while let Some(p) = prev {
                    if p.kind() == "expression_case" {
                        return true;
                    }
                    prev = p.prev_named_sibling();
                }
                // A tagless switch is `switch true`; `switch false { case false: }` alike.
                let tag = if tagless {
                    Some(true)
                } else {
                    parent
                        .child_by_field_name("value")
                        .and_then(|v| go_const_truth(v, source))
                };
                let always = tag.is_some_and(|tag| {
                    child.child_by_field_name("value").is_some_and(|list| {
                        let mut c = list.walk();
                        list.named_children(&mut c)
                            .any(|v| go_const_truth(v, source) == Some(tag))
                    })
                });
                !always
            }
            _ => false,
        },
        "type_switch_statement" => match child.kind() {
            "default_case" => has_sibling_kind(&["type_case"]),
            "type_case" => true,
            _ => false,
        },
        "select_statement" => match child.kind() {
            "default_case" => has_sibling_kind(&["communication_case"]),
            "communication_case" => true,
            _ => false,
        },
        _ => false,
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
    _ctx: &AuditContext,
) -> Result<FileAuditResult> {
    let mut parser = make_parser()?;
    let tree = parser
        .parse(source, None)
        .context("failed to parse Go test file")?;
    let mut findings = Vec::new();
    let mut tests_scanned = 0usize;

    fn collect_testing_param_names(node: Node<'_>, source: &str, names: &mut BTreeSet<String>) {
        if node.kind() == "parameter_declaration"
            && let Some(ty) = node.child_by_field_name("type")
        {
            let ty_txt = node_text(ty, source);
            if ty_txt.contains("testing.T")
                || ty_txt.contains("testing.B")
                || ty_txt.contains("testing.TB")
            {
                let mut c = node.walk();
                for ch in node.named_children(&mut c) {
                    if ch.kind() == "identifier" {
                        names.insert(node_text(ch, source).to_string());
                    }
                }
            }
        }
        let mut cursor = node.walk();
        for ch in node.children(&mut cursor) {
            collect_testing_param_names(ch, source, names);
        }
    }

    fn passes_t_to_helper(
        call_node: Node<'_>,
        fn_txt: &str,
        source: &str,
        t_names: &BTreeSet<String>,
    ) -> bool {
        // Ignore methods called ON `t` itself (`t.Log`, `t.Parallel`, `t.Run`, etc.)
        if let Some((recv, _)) = fn_txt.split_once('.')
            && t_names.contains(recv)
        {
            return false;
        }
        // Ignore setup/mock-controller constructors that take `t` without asserting anything
        let tail = fn_txt.rsplit('.').next().unwrap_or(fn_txt);
        if matches!(
            tail,
            "NewController" | "New" | "NewWithT" | "WithContext" | "Background" | "Cleanup"
        ) {
            return false;
        }
        let Some(args) = call_node.child_by_field_name("arguments") else {
            return false;
        };
        let mut c = args.walk();
        for arg in args.named_children(&mut c) {
            if arg.kind() == "identifier" && t_names.contains(node_text(arg, source)) {
                return true;
            }
        }
        false
    }

    fn has_go_assertion(
        node: Node<'_>,
        source: &str,
        t_names: &BTreeSet<String>,
        suite_recv: Option<&str>,
    ) -> bool {
        if node.kind() == "call_expression"
            && let Some(f) = node.child_by_field_name("function")
        {
            let ft = node_text(f, source);
            let is_testing_t = ft.split_once('.').is_some_and(|(recv, method)| {
                t_names.contains(recv)
                    && matches!(
                        method,
                        "Error" | "Errorf" | "Fatal" | "Fatalf" | "Fail" | "FailNow"
                    )
            });
            let is_suite_assert = suite_recv.is_some_and(|sr| {
                ft.strip_prefix(sr)
                    .and_then(|rest| rest.strip_prefix('.'))
                    .is_some_and(|m| {
                        // Accept `<recv>.T().Error* / Fatal* / Fail*`
                        if let Some(tm) = m.strip_prefix("T().") {
                            return matches!(
                                tm,
                                "Error" | "Errorf" | "Fatal" | "Fatalf" | "Fail" | "FailNow"
                            );
                        }
                        if m.starts_with("Require().") || m.starts_with("Assert().") {
                            return true;
                        }
                        // Testify suite exposes ~80 assertion methods directly on `s`; accept any exported
                        // method on the suite receiver except lifecycle/logging/accessor methods.
                        let head = m.split('.').next().unwrap_or(m);
                        let is_exported =
                            head.chars().next().is_some_and(|c| c.is_ascii_uppercase());
                        is_exported
                            && !matches!(
                                head,
                                "T" | "Run"
                                    | "Log"
                                    | "Logf"
                                    | "SetupSuite"
                                    | "SetupTest"
                                    | "SetupSubTest"
                                    | "TearDownSuite"
                                    | "TearDownTest"
                                    | "TearDownSubTest"
                                    | "BeforeTest"
                                    | "AfterTest"
                                    | "SetT"
                                    | "SetS"
                                    | "HandleStats"
                            )
                    })
            });
            let is_gomega = matches!(ft, "Expect" | "Eventually" | "Consistently" | "Ω")
                || ft.ends_with(".Expect")
                || ft.ends_with(".Eventually")
                || ft.ends_with(".Consistently");
            if is_testing_t
                || is_suite_assert
                || is_gomega
                || ft.starts_with("assert.")
                || ft.starts_with("require.")
                || ft.starts_with("is.")
                || ft == "panic"
                || passes_t_to_helper(node, ft, source, t_names)
            {
                return true;
            }
        }
        let mut cursor = node.walk();
        for ch in node.children(&mut cursor) {
            if has_go_assertion(ch, source, t_names, suite_recv) {
                return true;
            }
        }
        false
    }

    fn go_node_calls_fn(node: Node<'_>, source: &str, target: &str) -> bool {
        if node.kind() == "func_literal" {
            return false;
        }
        if node.kind() == "call_expression"
            && let Some(f) = node.child_by_field_name("function")
            && node_text(f, source) == target
        {
            return true;
        }
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if go_node_calls_fn(ch, source, target) {
                return true;
            }
        }
        false
    }

    fn go_node_has_return(node: Node<'_>) -> bool {
        if node.kind() == "func_literal" {
            return false;
        }
        if node.kind() == "return_statement" {
            return true;
        }
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if go_node_has_return(ch) {
                return true;
            }
        }
        false
    }

    fn go_has_getenv_return_guard(node: Node<'_>, source: &str) -> bool {
        if node.kind() == "func_literal" {
            return false;
        }
        if node.kind() == "if_statement" {
            let init_or_cond_has_getenv = node
                .child_by_field_name("initializer")
                .is_some_and(|n| go_node_calls_fn(n, source, "os.Getenv"))
                || node
                    .child_by_field_name("condition")
                    .is_some_and(|n| go_node_calls_fn(n, source, "os.Getenv"));
            let cons_returns = node
                .child_by_field_name("consequence")
                .is_some_and(go_node_has_return);
            if init_or_cond_has_getenv && cons_returns {
                return true;
            }
        }
        // Also support `marker := os.Getenv(...); if marker == "" { return }`
        let mut c = node.walk();
        let children: Vec<Node<'_>> = node.named_children(&mut c).collect();
        let mut getenv_vars: BTreeSet<String> = BTreeSet::new();
        for ch in &children {
            if matches!(ch.kind(), "short_var_declaration" | "var_declaration")
                && go_node_calls_fn(*ch, source, "os.Getenv")
                && let Some(lhs) = ch.child_by_field_name("left")
            {
                getenv_vars.insert(node_text(lhs, source).trim().to_string());
            } else if ch.kind() == "if_statement"
                && !getenv_vars.is_empty()
                && let Some(cond) = ch.child_by_field_name("condition")
                && let Some(cons) = ch.child_by_field_name("consequence")
                && go_node_has_return(cons)
            {
                let cond_txt = node_text(cond, source);
                if getenv_vars.iter().any(|v| cond_txt.contains(v.as_str())) {
                    return true;
                }
            }
        }
        for ch in children {
            if go_has_getenv_return_guard(ch, source) {
                return true;
            }
        }
        false
    }

    /// Standard Go subprocess test helper pattern (`GO_WANT_HELPER_PROCESS`), matched via AST:
    /// an `if` guard on `os.Getenv(...)` that returns early, plus a real `os.Exit(...)` call.
    fn is_go_subprocess_helper(body: Node<'_>, source: &str) -> bool {
        go_has_getenv_return_guard(body, source) && go_node_calls_fn(body, source, "os.Exit")
    }

    fn has_unconditional_go_skip(
        node: Node<'_>,
        source: &str,
        t_names: &BTreeSet<String>,
        inside_cond: bool,
        saw_return: &mut bool,
    ) -> bool {
        // Never descend into closures or `defer func() { ... }()` — returns inside closures
        // do not exit the enclosing test function!
        if node.kind() == "func_literal" {
            return false;
        }
        if node.kind() == "return_statement" {
            *saw_return = true;
            return false;
        }
        let now_cond = inside_cond;
        if !now_cond
            && !*saw_return
            && node.kind() == "call_expression"
            && let Some(f) = node.child_by_field_name("function")
        {
            let ft = node_text(f, source);
            if ft.split_once('.').is_some_and(|(recv, method)| {
                t_names.contains(recv) && matches!(method, "Skip" | "Skipf" | "SkipNow")
            }) {
                return true;
            }
        }
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            let guarded = now_cond || go_child_guarded(node, ch, source);
            if has_unconditional_go_skip(ch, source, t_names, guarded, saw_return) {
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
        audit_skips: bool,
        tests_scanned: &mut usize,
        findings: &mut Vec<HollowFinding>,
    ) {
        if matches!(node.kind(), "function_declaration" | "method_declaration")
            && touches_changed_lines(node, changed_lines)
            && let Some(name_node) = node.child_by_field_name("name")
        {
            let name = node_text(name_node, source);
            if name.starts_with("Test")
                && name != "TestMain"
                && let Some(body) = node.child_by_field_name("body")
            {
                *tests_scanned += 1;
                let mut t_names = BTreeSet::new();
                collect_testing_param_names(node, source, &mut t_names);
                let suite_recv: Option<String> = if node.kind() == "method_declaration" {
                    node.child_by_field_name("receiver").and_then(|r| {
                        let mut c = r.walk();
                        for p in r.named_children(&mut c) {
                            if p.kind() == "parameter_declaration" {
                                let mut pc = p.walk();
                                for ch in p.named_children(&mut pc) {
                                    if ch.kind() == "identifier" {
                                        return Some(node_text(ch, source).to_string());
                                    }
                                }
                            }
                        }
                        None
                    })
                } else {
                    None
                };

                let first_finding = findings.len();
                let mut saw_return = false;
                if audit_skips
                    && has_unconditional_go_skip(body, source, &t_names, false, &mut saw_return)
                {
                    findings.push(HollowFinding {
                        key: None,
                        file: rel_path.to_string(),
                        line: node_line(node),
                        test_name: name.to_string(),
                        severity: FindingSeverity::High,
                        kind: FindingKind::TestSkipped,
                        detail: "Go test unconditionally calls t.Skip*/t.SkipNow().".to_string(),
                        hint: "Re-enable the skipped test or guard it with an explicit condition."
                            .to_string(),
                    });
                }
                if !is_go_subprocess_helper(body, source)
                    && !has_go_assertion(body, source, &t_names, suite_recv.as_deref())
                {
                    findings.push(HollowFinding {
                        key: None,
                        file: rel_path.to_string(),
                        line: node_line(node),
                        test_name: name.to_string(),
                        severity: FindingSeverity::High,
                        kind: FindingKind::ZeroAssertions,
                        detail: "Go test never calls t.Error*/t.Fatal*/t.Fail*, assert/require, or a testing helper."
                            .to_string(),
                        hint: "Add explicit failure assertions verifying expected return values or state."
                            .to_string(),
                    });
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
    fn go_housekeeping_calls_rank_low_look_alikes_and_plain_close_stay_critical() {
        let src = r#"package demo

func Work(db *DB, rows *Rows, zw *gzip.Writer, names []string) {
	defer func() {
		rows.Close()
	}()
	time.Sleep(time.Second)
	zw.Close()
	go func() {
		db.Close()
	}()
	s.metrics.Inc()
	s.logger.Infof("saved %d", len(names))
	closeAccount(db)
	db.Save(names)
}
"#;
        let lines: BTreeSet<usize> = (1..=20).collect();
        let m = collect_mutants("demo.go", src, &lines).unwrap();
        let imp = |needle: &str| {
            m.iter()
                .find(|x| x.kind == MutantKind::CallDelete && x.original.contains(needle))
                .unwrap_or_else(|| panic!("no call-delete for {needle}"))
                .impact
        };
        assert_eq!(imp("time.Sleep"), Impact::Low);
        assert_eq!(imp("rows.Close()"), Impact::Low, "close inside a defer");
        assert_eq!(imp("zw.Close()"), Impact::Critical, "close outside a defer");
        assert_eq!(imp("db.Close()"), Impact::Critical, "close in a goroutine");
        assert_eq!(imp("s.metrics.Inc()"), Impact::Low);
        assert_eq!(imp("s.logger.Infof"), Impact::Low);
        assert_eq!(imp("closeAccount(db)"), Impact::Critical);
        assert_eq!(imp("db.Save(names)"), Impact::Critical);
    }

    #[test]
    fn prometheus_updates_rank_low_only_in_a_file_that_imports_prometheus() {
        let with_import = r#"package demo

import (
	"sync/atomic"

	"github.com/prometheus/client_golang/prometheus"
)

func Serve(code string, secs float64, n *atomic.Int64) {
	requestsTotal.Inc()
	latency.Observe(secs)
	requests.WithLabelValues(code).Add(2)
	s.metrics.reqs.WithLabelValues(code, "x").Inc()
	n.Add(1)
	gauge.Set(secs)
	counter.Inc(3)
	db.Save(code)
}
"#;
        let lines: BTreeSet<usize> = (1..=20).collect();
        let m = collect_mutants("demo.go", with_import, &lines).unwrap();
        let imp = |m: &[Mutant], needle: &str| {
            m.iter()
                .find(|x| x.kind == MutantKind::CallDelete && x.original.contains(needle))
                .unwrap_or_else(|| panic!("no call-delete for {needle}"))
                .impact
        };
        assert_eq!(imp(&m, "requestsTotal.Inc()"), Impact::Low);
        assert_eq!(imp(&m, "latency.Observe(secs)"), Impact::Low);
        assert_eq!(
            imp(&m, "requests.WithLabelValues(code).Add(2)"),
            Impact::Low
        );
        assert_eq!(
            imp(&m, "reqs.WithLabelValues(code, \"x\").Inc()"),
            Impact::Low
        );
        // Other updates keep their rank, and so does an `Inc` that takes arguments.
        assert_eq!(imp(&m, "n.Add(1)"), Impact::Critical);
        assert_eq!(imp(&m, "gauge.Set(secs)"), Impact::Critical);
        assert_eq!(imp(&m, "counter.Inc(3)"), Impact::Critical);
        assert_eq!(imp(&m, "db.Save(code)"), Impact::Critical);

        // Without a Prometheus import a bare `.Inc()` is real logic (an atomic counter).
        let plain =
            with_import.replace("\t\"github.com/prometheus/client_golang/prometheus\"\n", "");
        assert!(!plain.contains("prometheus"));
        let m = collect_mutants("demo.go", &plain, &lines).unwrap();
        for needle in [
            "requestsTotal.Inc()",
            "latency.Observe(secs)",
            "requests.WithLabelValues(code).Add(2)",
        ] {
            assert_eq!(imp(&m, needle), Impact::Critical, "{needle}");
        }

        // A package that only has `prometheus` inside a longer name is not the client.
        let lookalike = with_import.replace(
            "github.com/prometheus/client_golang/prometheus",
            "github.com/acme/prometheus-lite",
        );
        let m = collect_mutants("demo.go", &lookalike, &lines).unwrap();
        assert_eq!(imp(&m, "requestsTotal.Inc()"), Impact::Critical);

        // Next to a third-party atomic package a bare `.Inc()` may be a real counter, so only
        // the label chains rank low.
        let with_atomic = with_import.replace("\"sync/atomic\"", "\"go.uber.org/atomic\"");
        assert!(with_atomic.contains("go.uber.org/atomic"));
        let m = collect_mutants("demo.go", &with_atomic, &lines).unwrap();
        assert_eq!(imp(&m, "requestsTotal.Inc()"), Impact::Critical);
        assert_eq!(imp(&m, "latency.Observe(secs)"), Impact::Critical);
        assert_eq!(
            imp(&m, "requests.WithLabelValues(code).Add(2)"),
            Impact::Low
        );
    }

    #[test]
    fn err_error_is_flagged_while_subtest_gomega_helper_and_suite_pass() {
        let src = r#"package demo
import "testing"

func TestHollowErrCall(t *testing.T) {
    var err error
    _ = err.Error()
}

func TestSubtestReceiver(t *testing.T) {
    t.Run("sub", func(st *testing.T) {
        st.Fatalf("boom")
    })
}

func TestGomegaWithT(t *testing.T) {
    g := NewWithT(t)
    g.Expect(1).To(Equal(1))
}

func TestHelperDelegation(t *testing.T) {
    checkEqual(t, 1, 1)
}

func (s *MySuite) TestSuiteHollow() {
    doWork()
}

func (s *MySuite) TestSuiteGood() {
    s.Equal(1, doWork())
}
"#;
        let lines: BTreeSet<usize> = (1..=35).collect();
        let findings = audit_hollow_tests("demo_test.go", src, &lines).unwrap();
        assert_eq!(findings.len(), 2, "findings: {findings:?}");
        assert!(findings.iter().any(|f| f.test_name == "TestHollowErrCall"));
        assert!(findings.iter().any(|f| f.test_name == "TestSuiteHollow"));
    }

    #[test]
    fn go_if_with_init_uses_branch_false_instead_of_skipping_init_call() {
        let src = r#"package demo
func f() error {
    if err := work(); err != nil {
        return err
    }
    return nil
}
"#;
        let lines: BTreeSet<usize> = (1..=8).collect();
        let mutants = collect_mutants("demo.go", src, &lines).unwrap();
        assert!(!mutants.iter().any(|m| m.kind == MutantKind::GuardDelete));
        assert!(
            mutants
                .iter()
                .any(|m| m.kind == MutantKind::BranchForceFalse)
        );
    }

    const GO_CONSTANT_GUARDS: &str = r#"package demo

import "testing"

func TestIfTrue(t *testing.T) {
	if true {
		t.Skip("a")
	}
	if Run() != 0 { t.Fatal("x") }
}

func TestNotFalse(t *testing.T) {
	if !false {
		t.Skip("b")
	}
	if Run() != 0 { t.Fatal("x") }
}

func TestOneEqOne(t *testing.T) {
	if 1 == 1 {
		t.Skip("c")
	}
	if Run() != 0 { t.Fatal("x") }
}

func TestLoneDefault(t *testing.T) {
	switch {
	default:
		t.Skip("d")
	}
	if Run() != 0 { t.Fatal("x") }
}

func TestCaseTrue(t *testing.T) {
	switch {
	case true:
		t.Skip("e")
	}
	if Run() != 0 { t.Fatal("x") }
}

func TestSelectDefault(t *testing.T) {
	select {
	default:
		t.Skip("f")
	}
	if Run() != 0 { t.Fatal("x") }
}

func TestBoolsDiffer(t *testing.T) {
	if true != false {
		t.Skip("g")
	}
	if Run() != 0 { t.Fatal("x") }
}

func TestSwitchTrue(t *testing.T) {
	switch true {
	case true:
		t.Skip("h")
	}
	if Run() != 0 { t.Fatal("x") }
}

func TestLiteralCompare(t *testing.T) {
	if 2 > 1 {
		t.Skip("i")
	}
	if Run() != 0 { t.Fatal("x") }
}

func TestStringsDiffer(t *testing.T) {
	if "a" != "b" {
		t.Skip("j")
	}
	if Run() != 0 { t.Fatal("x") }
}

func TestOctalCompare(t *testing.T) {
	if 010 == 8 && 3 >= 2 && 1 <= 1 {
		t.Skip("m")
	}
	if Run() != 0 { t.Fatal("x") }
}

func TestNegativeCompare(t *testing.T) {
	if -1 < 0 {
		t.Skip("k")
	}
	if Run() != 0 { t.Fatal("x") }
}
"#;

    const GO_REAL_GUARDS: &str = r#"package demo

import "testing"

func TestShort(t *testing.T) {
	if testing.Short() {
		t.Skip("a")
	}
	if Run() != 0 { t.Fatal("x") }
}

func TestElse(t *testing.T) {
	if true {
	} else {
		t.Skip("b")
	}
	if Run() != 0 { t.Fatal("x") }
}

func TestDefaultAfterCase(t *testing.T) {
	switch os {
	case "linux":
	default:
		t.Skip("c")
	}
	if Run() != 0 { t.Fatal("x") }
}

func TestSecondCase(t *testing.T) {
	switch {
	case slow:
	case true:
		t.Skip("d")
	}
	if Run() != 0 { t.Fatal("x") }
}

func TestNotLinux(t *testing.T) {
	if goos != "linux" {
		t.Skip("e")
	}
	if Run() != 0 { t.Fatal("x") }
}

func TestSameValueSpelledTwoWays(t *testing.T) {
	if 1 != 0x1 {
		t.Skip("f")
	}
	if Run() != 0 { t.Fatal("x") }
}

func TestStringsSpelledTwoWays(t *testing.T) {
	if "a" != "\x61" {
		t.Skip("i")
	}
	if Run() != 0 { t.Fatal("x") }
}

func TestOneNotOne(t *testing.T) {
	if 1 != 1 {
		t.Skip("g")
	}
	if Run() != 0 { t.Fatal("x") }
}

func TestFalseCompare(t *testing.T) {
	if 1 > 2 || "b" < "a" {
		t.Skip("j")
	}
	if Run() != 0 { t.Fatal("x") }
}

func TestSwitchFalseCaseTrue(t *testing.T) {
	switch false {
	case true:
		t.Skip("k")
	}
	if Run() != 0 { t.Fatal("x") }
}

func TestOrderedFalse(t *testing.T) {
	if 2 >= 3 || 2 <= 1 || 010 == 10 {
		t.Skip("n")
	}
	if Run() != 0 { t.Fatal("x") }
}

func TestVariableCompare(t *testing.T) {
	if n > 1 {
		t.Skip("l")
	}
	if Run() != 0 { t.Fatal("x") }
}

func TestTaggedCaseTrue(t *testing.T) {
	switch fast {
	case true:
		t.Skip("h")
	}
	if Run() != 0 { t.Fatal("x") }
}
"#;

    #[test]
    fn constant_guards_do_not_excuse_a_skip() {
        let lines: BTreeSet<usize> = (1..=120).collect();
        let res =
            audit_hollow_tests_detailed("demo_test.go", GO_CONSTANT_GUARDS, &lines, true).unwrap();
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
                "TestBoolsDiffer",
                "TestCaseTrue",
                "TestIfTrue",
                "TestLiteralCompare",
                "TestLoneDefault",
                "TestNegativeCompare",
                "TestNotFalse",
                "TestOctalCompare",
                "TestOneEqOne",
                "TestSelectDefault",
                "TestStringsDiffer",
                "TestSwitchTrue",
            ],
            "{:?}",
            res.findings
        );
    }

    #[test]
    fn real_guards_still_excuse_a_skip() {
        let lines: BTreeSet<usize> = (1..=120).collect();
        let res =
            audit_hollow_tests_detailed("demo_test.go", GO_REAL_GUARDS, &lines, true).unwrap();
        assert!(
            !res.findings
                .iter()
                .any(|f| f.kind == FindingKind::TestSkipped),
            "{:?}",
            res.findings
        );
    }
}
