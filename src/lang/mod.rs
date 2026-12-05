pub mod context;
pub mod go;
pub mod python;
pub mod rust_lang;
pub mod typescript;

use crate::hollow::{FileAuditResult, FindingKind, FindingSeverity, HollowFinding};
use crate::mutant::{Impact, LanguageId, Mutant};
use anyhow::Result;
pub use context::AuditContext;
use std::collections::BTreeSet;
use tree_sitter::Node;

const FILE_IGNORE_MARKERS: &[&str] = &[
    "brakecheck:ignore-file",
    "brakecheck: ignore-file",
    "brakecheck-ignore-file",
    "brakecheck_ignore_file",
];

const INLINE_IGNORE_MARKERS: &[&str] = &[
    "brakecheck:ignore",
    "brakecheck: ignore",
    "brakecheck-ignore",
    "brakecheck_ignore",
    "pragma: no mutate",
    "mutants::skip",
];

/// Single source of truth for file-wide suppression lines (shared by AST filtering and git tampering detection).
pub fn is_file_suppression_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    FILE_IGNORE_MARKERS.iter().any(|m| lower.contains(m))
}

/// Single source of truth for inline suppression lines (shared by AST filtering and git tampering detection).
pub fn is_inline_suppression_line(line: &str) -> bool {
    if is_file_suppression_line(line) {
        return false;
    }
    let lower = line.to_ascii_lowercase();
    INLINE_IGNORE_MARKERS.iter().any(|m| lower.contains(m))
}

/// Returns true if the top of the file contains a file-level suppression directive.
pub fn is_file_suppressed(source: &str) -> bool {
    source.lines().take(12).any(is_file_suppression_line)
}

/// Returns true if the file header indicates generated code that should not be mutated.
pub fn is_generated_source(source: &str) -> bool {
    source.lines().take(6).any(|line| {
        let low = line.to_ascii_lowercase();
        (low.contains("code generated") && low.contains("do not edit"))
            || low.contains("@generated")
            || low.contains("automatically generated")
            || low.contains("auto-generated")
    })
}

/// Returns true if a Go file is gated to a different OS/architecture than the current host
/// (either via filename suffix like `path_windows.go` or `//go:build <os>` / `// +build <os>` header).
pub fn is_other_os_go_file(rel_path: &str, source: &str) -> bool {
    let host_goos = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    const KNOWN_GOOS: &[&str] = &[
        "windows",
        "darwin",
        "linux",
        "freebsd",
        "openbsd",
        "netbsd",
        "dragonfly",
        "solaris",
        "illumos",
        "plan9",
        "aix",
        "android",
        "ios",
        "js",
        "wasip1",
        "wasm",
    ];

    let stem = rel_path
        .rsplit('/')
        .next()
        .unwrap_or(rel_path)
        .strip_suffix(".go")
        .unwrap_or(rel_path);
    let stem = stem.strip_suffix("_test").unwrap_or(stem);
    // Check last one or two `_<tag>` segments (e.g. `foo_windows.go` or `foo_windows_amd64.go`)
    let parts: Vec<&str> = stem.split('_').collect();
    if parts.len() >= 2 {
        for &part in parts.iter().rev().take(2) {
            if KNOWN_GOOS.contains(&part) && part != host_goos {
                return true;
            }
        }
    }

    // Check simple top-of-file `//go:build <os>` or `// +build <os>` directives
    for line in source.lines().take(12) {
        let t = line.trim();
        if t.starts_with("package ") {
            break;
        }
        let expr = if let Some(rest) = t.strip_prefix("//go:build ") {
            Some(rest.trim())
        } else {
            t.strip_prefix("// +build ").map(str::trim)
        };
        if let Some(expr) = expr {
            // Simple single-OS or `!host_goos` check (skip complex boolean expressions with `||` or `,`)
            if !expr.contains("||") && !expr.contains(' ') {
                if let Some(neg) = expr.strip_prefix('!') {
                    if neg == host_goos || (neg == "unix" && cfg!(unix)) {
                        return true;
                    }
                } else if (KNOWN_GOOS.contains(&expr) && expr != host_goos)
                    || (expr == "unix" && !cfg!(unix))
                {
                    return true;
                }
            }
        }
    }

    false
}

/// Filter out any mutants on lines suppressed by an inline comment on the same line
/// or immediately preceding line.
pub fn filter_suppressed_mutants(source: &str, mutants: Vec<Mutant>) -> Vec<Mutant> {
    if is_file_suppressed(source) {
        return Vec::new();
    }
    let lines: Vec<&str> = source.lines().collect();
    mutants
        .into_iter()
        .filter(|m| {
            let idx = m.line.saturating_sub(1);
            let same_line = lines.get(idx).copied().unwrap_or("");
            let prev_line = if idx > 0 {
                lines.get(idx - 1).copied().unwrap_or("")
            } else {
                ""
            };
            !is_inline_suppression_line(same_line) && !is_inline_suppression_line(prev_line)
        })
        .collect()
}

pub fn collect_mutants(
    rel_path: &str,
    lang: LanguageId,
    source: &str,
    changed_lines: &BTreeSet<usize>,
) -> Result<Vec<Mutant>> {
    if is_file_suppressed(source) || is_generated_source(source) {
        return Ok(Vec::new());
    }
    if lang == LanguageId::Go && is_other_os_go_file(rel_path, source) {
        return Ok(Vec::new());
    }
    let raw = match lang {
        LanguageId::TypeScript | LanguageId::Tsx | LanguageId::JavaScript | LanguageId::Jsx => {
            typescript::collect_mutants(rel_path, lang, source, changed_lines)?
        }
        LanguageId::Python => python::collect_mutants(rel_path, source, changed_lines)?,
        LanguageId::Go => go::collect_mutants(rel_path, source, changed_lines)?,
        LanguageId::Rust => rust_lang::collect_mutants(rel_path, source, changed_lines)?,
    };
    Ok(filter_suppressed_mutants(source, raw))
}

pub fn audit_hollow_tests(
    rel_path: &str,
    lang: LanguageId,
    source: &str,
    changed_lines: &BTreeSet<usize>,
    ctx: &AuditContext,
) -> Result<Vec<HollowFinding>> {
    Ok(audit_hollow_tests_detailed(rel_path, lang, source, changed_lines, false, ctx)?.findings)
}

/// `ctx` gives read access to the tree `source` was read from, for rules that look at other files.
pub fn audit_hollow_tests_detailed(
    rel_path: &str,
    lang: LanguageId,
    source: &str,
    changed_lines: &BTreeSet<usize>,
    audit_skips: bool,
    ctx: &AuditContext,
) -> Result<FileAuditResult> {
    if is_file_suppressed(source) {
        return Ok(FileAuditResult::default());
    }
    match lang {
        LanguageId::TypeScript | LanguageId::Tsx | LanguageId::JavaScript | LanguageId::Jsx => {
            typescript::audit_hollow_tests_detailed(
                rel_path,
                lang,
                source,
                changed_lines,
                audit_skips,
            )
        }
        LanguageId::Python => {
            python::audit_hollow_tests_detailed(rel_path, source, changed_lines, audit_skips)
        }
        LanguageId::Go => {
            go::audit_hollow_tests_with_ctx(rel_path, source, changed_lines, audit_skips, ctx)
        }
        LanguageId::Rust => rust_lang::audit_hollow_tests_with_ctx(
            rel_path,
            source,
            changed_lines,
            audit_skips,
            ctx,
        ),
    }
}

/// Whole-file test-integrity audit (used by `brakecheck audit`).
/// Audits every test in the file including existing `.skip`/`#[ignore]`/`t.Skip`, self-mocking,
/// and optionally reports existing suppression comments at Low severity.
pub fn audit_file_full(
    rel_path: &str,
    lang: LanguageId,
    source: &str,
    include_suppressions: bool,
    ctx: &AuditContext,
) -> Result<FileAuditResult> {
    let line_count = source.lines().count();
    let all_lines: BTreeSet<usize> = (1..=line_count).collect();
    let mut res = if is_file_suppressed(source) {
        FileAuditResult::default()
    } else {
        audit_hollow_tests_detailed(rel_path, lang, source, &all_lines, true, ctx)?
    };
    if include_suppressions {
        for (idx, line) in source.lines().enumerate() {
            if is_file_suppression_line(line) || is_inline_suppression_line(line) {
                res.findings.push(HollowFinding {
                    key: None,
                    file: rel_path.to_string(),
                    line: idx + 1,
                    test_name: line.trim().chars().take(60).collect(),
                    severity: FindingSeverity::Low,
                    kind: FindingKind::SuppressionPresent,
                    detail: "File contains a brakecheck/mutation suppression directive."
                        .to_string(),
                    hint: "Confirm this suppression is still justified.".to_string(),
                });
            }
        }
    }
    Ok(res)
}

pub fn node_text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    source.get(node.start_byte()..node.end_byte()).unwrap_or("")
}

/// Bind an exception to the declaration that was reviewed, independent of its line number.
fn key_test_findings(findings: &mut [HollowFinding], node: Node<'_>, source: &str) {
    if !findings.iter().any(|f| f.kind.is_acceptable()) {
        return;
    }
    let mut identity = Vec::new();
    for parent in std::iter::successors(node.parent(), |n| n.parent()) {
        let name = declaration_scope_name(parent, source);
        if let Some(name) = name {
            identity.push(parent.kind());
            identity.push(node_text(name, source));
            visit_declaration_attributes(parent, |attr| identity.push(node_text(attr, source)));
        }
    }
    visit_declaration_attributes(node, |attr| identity.push(node_text(attr, source)));
    identity.push(node_text(node, source));
    for finding in findings.iter_mut().filter(|f| f.kind.is_acceptable()) {
        finding.key = Some(crate::hollow::finding_key(finding, &identity));
    }
}

fn declaration_scope_name<'tree>(node: Node<'tree>, source: &str) -> Option<Node<'tree>> {
    match node.kind() {
        "class_declaration" | "class_definition" | "mod_item" | "function_definition" => {
            node.child_by_field_name("name")
        }
        "call_expression"
            if node.child_by_field_name("function").is_some_and(|f| {
                let name = node_text(f, source);
                matches!(name, "describe" | "suite") || name.starts_with("describe.")
            }) =>
        {
            node.child_by_field_name("arguments")
                .and_then(|a| a.named_child(0))
        }
        _ => None,
    }
}

fn visit_declaration_attributes<'tree>(node: Node<'tree>, mut visit: impl FnMut(Node<'tree>)) {
    if matches!(node.kind(), "function_item" | "mod_item") {
        rust_attributes(node).for_each(&mut visit);
        if node.kind() == "mod_item"
            && let Some(body) = node.child_by_field_name("body")
        {
            let mut cursor = body.walk();
            body.named_children(&mut cursor)
                .take_while(|n| {
                    matches!(
                        n.kind(),
                        "inner_attribute_item" | "line_comment" | "block_comment"
                    )
                })
                .filter(|n| n.kind() == "inner_attribute_item")
                .for_each(visit);
        }
    } else if let Some(parent) = node.parent().filter(|n| n.kind() == "decorated_definition") {
        let mut cursor = parent.walk();
        parent
            .named_children(&mut cursor)
            .filter(|n| n.kind() == "decorator")
            .for_each(visit);
    }
}

fn test_declaration_touched(node: Node<'_>, source: &str, lines: &BTreeSet<usize>) -> bool {
    let attrs_touched = |n| {
        let mut touched = false;
        visit_declaration_attributes(n, |attr| touched |= touches_changed_lines(attr, lines));
        touched
    };
    touches_changed_lines(node, lines)
        || attrs_touched(node)
        || std::iter::successors(node.parent(), |n| n.parent()).any(|scope| {
            declaration_scope_name(scope, source)
                .is_some_and(|name| touches_changed_lines(name, lines) || attrs_touched(scope))
        })
}

fn rust_attributes(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    std::iter::successors(node.prev_named_sibling(), |n| n.prev_named_sibling())
        .take_while(|n| {
            matches!(
                n.kind(),
                "attribute_item" | "line_comment" | "block_comment"
            )
        })
        .filter(|n| n.kind() == "attribute_item")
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

/// Split a callee expression (`self.logger.info`, `tokio::time::sleep`, `metrics.counter("x").inc`)
/// into lowercase path segments, dropping call arguments, indexes and generics.
fn callee_segments(callee: &str) -> Vec<String> {
    let mut flat = String::with_capacity(callee.len());
    let mut depth = 0usize;
    for ch in callee.chars() {
        match ch {
            '(' | '[' | '<' => depth += 1,
            ')' | ']' | '>' if depth > 0 => depth -= 1,
            _ if depth == 0 => flat.push(ch),
            _ => {}
        }
    }
    flat.replace("::", ".")
        .replace("?.", ".")
        .split('.')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

const SLEEP_RECEIVERS: &[&str] = &["time", "asyncio", "thread", "trio", "anyio"];
const LOG_RECEIVERS: &[&str] = &[
    "log", "logger", "logging", "console", "slog", "_log", "_logger",
];
const LOG_METHODS: &[&str] = &[
    "debug",
    "info",
    "warn",
    "warning",
    "error",
    "exception",
    "critical",
    "trace",
    "log",
    "print",
    "printf",
    "println",
    "debugf",
    "infof",
    "warnf",
    "errorf",
    "tracef",
];
const METRIC_RECEIVERS: &[&str] = &["metrics", "telemetry", "statsd"];
const METRIC_METHODS: &[&str] = &[
    "inc",
    "incr",
    "increment",
    "dec",
    "decr",
    "decrement",
    "observe",
    "gauge",
    "timing",
    "histogram",
];
const CLOSE_METHODS: &[&str] = &["close", "aclose"];

/// Rank a `call-delete` mutant by its callee. Deleting a sleep, a log line or a metrics update
/// rarely changes what a test can observe, so those rank `Low`. A `close()` ranks `Low` only when
/// `in_cleanup` says it sits in cleanup code (a Go `defer`, a `finally` block); elsewhere
/// it may finish real output (a gzip writer, an account) and stays `Critical` like every other
/// call. Names are matched as whole path segments (`time.sleep`, `self.logger.info`,
/// `log.Printf`, `metrics.counter(..).inc`), never as substrings, so `sleep_until_ready()` or
/// `closeAccount()` keep their rank.
pub fn call_delete_impact(callee: &str, in_cleanup: bool) -> Impact {
    let segs = callee_segments(callee);
    let Some((method, receivers)) = segs.split_last() else {
        return Impact::Critical;
    };
    let method = method.as_str();
    let receiver = receivers.last().map(String::as_str);
    let housekeeping = (method == "sleep" && receiver.is_none_or(|r| SLEEP_RECEIVERS.contains(&r)))
        || (receiver.is_some_and(|r| LOG_RECEIVERS.contains(&r)) && LOG_METHODS.contains(&method))
        || (receivers
            .iter()
            .any(|r| METRIC_RECEIVERS.contains(&r.as_str()))
            && METRIC_METHODS.contains(&method))
        || (in_cleanup && receiver.is_some() && CLOSE_METHODS.contains(&method));
    if housekeeping {
        Impact::Low
    } else {
        Impact::Critical
    }
}

/// `call_delete_impact` for a tree-sitter call node with a `function` field.
pub fn call_node_delete_impact(call: Node<'_>, source: &str, in_cleanup: bool) -> Impact {
    match call.child_by_field_name("function") {
        Some(func) => call_delete_impact(node_text(func, source), in_cleanup),
        None => Impact::Critical,
    }
}

/// True when the nearest enclosing node of a `cleanup` kind (`finally_clause`, `defer_statement`)
/// comes before any enclosing node of a `boundary` kind (a function or class definition).
pub fn in_cleanup_block(node: Node<'_>, cleanup: &[&str], boundary: &[&str]) -> bool {
    let mut cur = node.parent();
    while let Some(p) = cur {
        if cleanup.contains(&p.kind()) {
            return true;
        }
        if boundary.contains(&p.kind()) {
            return false;
        }
        cur = p.parent();
    }
    false
}

#[cfg(test)]
mod impact_tests {
    use super::*;

    #[test]
    fn housekeeping_calls_rank_low_and_look_alikes_stay_critical() {
        for low in [
            "time.sleep",
            "asyncio.sleep",
            "sleep",
            "time.Sleep",
            "thread::sleep",
            "std::thread::sleep",
            "tokio::time::sleep",
            "self.logger.info",
            "this.logger.warn",
            "log.Printf",
            "logging.warning",
            "console.log",
            "s.log.Debugf",
            "self.metrics.inc",
            "metrics.counter(\"x\").increment",
            "statsd.incr",
        ] {
            assert_eq!(call_delete_impact(low, false), Impact::Low, "{low}");
        }
        for close in ["rows.Close", "f.close", "client.aclose"] {
            assert_eq!(call_delete_impact(close, true), Impact::Low, "{close}");
            assert_eq!(
                call_delete_impact(close, false),
                Impact::Critical,
                "{close}"
            );
        }
        assert_eq!(call_delete_impact("close", true), Impact::Critical);
        for crit in [
            "sleep_until_ready_and_commit",
            "closeAccount",
            "self.close_account",
            "close",
            "worker.sleep",
            "log.Fatalf",
            "logger.child",
            "audit_log",
            "self.metrics.append",
            "counter.inc",
            "db.save",
            "charge_card",
            "catalog.info",
            "w.Flush",
            "drop",
            "items.sort",
        ] {
            assert_eq!(call_delete_impact(crit, true), Impact::Critical, "{crit}");
        }
    }
}
