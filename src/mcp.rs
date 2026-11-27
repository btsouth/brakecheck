use crate::config::{OutputFormat, RunOptions};
use anyhow::Result;
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;

/// Minimal, spec-compliant stdio JSON-RPC 2.0 MCP server exposing:
/// - `verify_diff_tests`: run diff-only AST mutation testing + hollow-test audit
/// - `audit_tests`: instant static hollow-test & test-tampering check (no test execution)
pub fn serve_stdio() -> Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => continue,
        };

        let id = req.get("id").cloned();
        let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");

        // Notifications have no id and expect no response
        if id.is_none() {
            continue;
        }

        let resp = match method {
            "initialize" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "brakecheck",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }
            }),
            "ping" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {}
            }),
            "tools/list" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "tools": [
                        {
                            "name": "verify_diff_tests",
                            "description": "Run fast AST diff-only mutation testing and hollow-test auditing on a git repo to prove newly written tests actually catch logic regressions.",
                            "inputSchema": {
                                "type": "object",
                                "properties": {
                                    "dir": { "type": "string", "description": "Path to repository root (default: current directory)" },
                                    "range": { "type": "string", "description": "Optional git diff range (e.g. main...HEAD, HEAD~1..HEAD). Auto-detected if omitted." },
                                    "max_mutants": { "type": "integer", "description": "Max mutants to test (default: 30)" },
                                    "cmd": { "type": "string", "description": "Optional test command override" },
                                    "fail_under": { "type": "number", "description": "Minimum mutation score percentage (e.g. 80)" }
                                }
                            }
                        },
                        {
                            "name": "audit_tests",
                            "description": "Fast (<50ms) static audit of changed test files for coverage theater (zero-assertion tests, mock-only assertions, swallowed errors, skipped/deleted tests).",
                            "inputSchema": {
                                "type": "object",
                                "properties": {
                                    "dir": { "type": "string", "description": "Path to repository root" },
                                    "range": { "type": "string", "description": "Optional git diff range" }
                                }
                            }
                        }
                    ]
                }
            }),
            "tools/call" => {
                let name = req
                    .pointer("/params/name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let args = req
                    .pointer("/params/arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));

                let result = handle_tool_call(name, &args);
                match result {
                    Ok(payload) => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": payload }]
                        }
                    }),
                    Err(e) => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "isError": true,
                            "content": [{ "type": "text", "text": format!("brakecheck error: {e:#}") }]
                        }
                    }),
                }
            }
            _ => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("Method not found: {method}") }
            }),
        };

        writeln!(out, "{}", serde_json::to_string(&resp)?)?;
        out.flush()?;
    }
    Ok(())
}

fn handle_tool_call(name: &str, args: &Value) -> Result<String> {
    let dir = args
        .get("dir")
        .and_then(|v| v.as_str())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let range = args.get("range").and_then(|v| v.as_str()).map(String::from);

    match name {
        "verify_diff_tests" => {
            let max_mutants = args
                .get("max_mutants")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize)
                .unwrap_or(30);
            let cmd = args.get("cmd").and_then(|v| v.as_str()).map(String::from);
            let fail_under = args.get("fail_under").and_then(|v| v.as_f64());

            let opts = RunOptions {
                repo_dir: std::fs::canonicalize(&dir).unwrap_or(dir),
                range,
                staged: false,
                uncommitted: false,
                max_mutants,
                workers: std::thread::available_parallelism()
                    .map(|n| n.get().saturating_sub(1).clamp(1, 6))
                    .unwrap_or(4),
                fail_under,
                fail_on_hollow: false,
                cmd,
                timeout_factor: 5.0,
                min_timeout_ms: 4000,
                format: OutputFormat::Json,
                show_all: true,
                isolated: false,
                no_hollow: false,
                ignore_globs: Vec::new(),
            };
            let report = crate::run_pipeline(&opts)?;
            Ok(crate::report::render_json(&report))
        }
        "audit_tests" => {
            let repo_dir = std::fs::canonicalize(&dir).unwrap_or(dir);
            let findings = crate::run_static_audit_only(&repo_dir, range.as_deref())?;
            Ok(serde_json::to_string_pretty(&json!({
                "findings_count": findings.len(),
                "findings": findings
            }))?)
        }
        other => anyhow::bail!("unknown tool: {other}"),
    }
}
