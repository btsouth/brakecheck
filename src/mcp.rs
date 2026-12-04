use crate::config::RunOptions;
use anyhow::Result;
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;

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
            Err(e) => {
                let err_resp = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": format!("Parse error: {e}") }
                });
                writeln!(out, "{}", serde_json::to_string(&err_resp)?)?;
                out.flush()?;
                continue;
            }
        };

        let id = req.get("id").cloned();
        let method = req.get("method").and_then(|m| m.as_str());

        let Some(method) = method else {
            continue;
        };
        let Some(id) = id else {
            continue;
        };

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
                            "description": "Run fast isolated AST diff-only mutation testing and hollow-test auditing on a git repo (or explicit files) to prove newly written tests actually catch logic regressions. Runs in isolated shadow workspaces so your working tree is untouched.",
                            "inputSchema": {
                                "type": "object",
                                "properties": {
                                    "dir": { "type": "string", "description": "Path to repository root or subdirectory (default: current directory)" },
                                    "range": { "type": "string", "description": "Optional git diff range (e.g. main...HEAD, HEAD~1..HEAD). Auto-detected if omitted." },
                                    "files": { "type": "array", "items": { "type": "string" }, "description": "Optional explicit file paths to audit instead of git diff" },
                                    "only": { "type": "array", "items": { "type": "string" }, "description": "Optional mutant key(s) or numeric ID(s) to re-verify (e.g. ['a1b2c3d4'])" },
                                    "max_mutants": { "type": "integer", "description": "Max mutants to test (default: 30)" },
                                    "fail_under": { "type": "number", "description": "Minimum mutation score percentage (e.g. 80)" },
                                    "dry_run": { "type": "boolean", "description": "List planned mutants without running tests" }
                                }
                            }
                        },
                        {
                            "name": "audit_tests",
                            "description": "Fast (<1s) static test-integrity audit for coverage theater (zero-assertion tests, tautologies, mock-only assertions, self-mocking tests, swallowed errors, skipped/deleted tests, and tampering). Set `all: true` or pass `paths` to audit the entire repository without executing tests.",
                            "inputSchema": {
                                "type": "object",
                                "properties": {
                                    "dir": { "type": "string", "description": "Path to repository root or subdirectory" },
                                    "range": { "type": "string", "description": "Optional git diff range (diff mode)" },
                                    "all": { "type": "boolean", "description": "Audit the entire repository instead of only the git diff" },
                                    "paths": { "type": "array", "items": { "type": "string" }, "description": "Optional paths/directories/globs to audit across the repository" },
                                    "include_suppressions": { "type": "boolean", "description": "Include existing suppression directives in whole-repo audit" }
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

                if name != "verify_diff_tests" && name != "audit_tests" {
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32602, "message": format!("Unknown tool: {name}") }
                    })
                } else {
                    match handle_tool_call(name, &args) {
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
            if args.get("cmd").is_some() {
                anyhow::bail!(
                    "custom `cmd` is disabled over MCP for security; configure `cmd` or `cmds` in .brakecheck.toml instead"
                );
            }
            let files: Vec<String> = args
                .get("files")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let only: Vec<String> = args
                .get("only")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let max_mutants = args
                .get("max_mutants")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize);
            let fail_under = args.get("fail_under").and_then(|v| v.as_f64());
            let dry_run = args
                .get("dry_run")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            let opts =
                RunOptions::for_mcp(dir, range, files, only, max_mutants, fail_under, dry_run)?;
            let report = crate::run_pipeline(&opts)?;
            Ok(crate::report::render_json(&report))
        }
        "audit_tests" => {
            let repo_dir = std::fs::canonicalize(&dir).unwrap_or(dir);
            let audit_all = match args.get("all") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(b)) => *b,
                Some(other) => {
                    anyhow::bail!("invalid `all` argument: expected boolean, got {other}")
                }
            };
            let paths: Vec<String> = match args.get("paths") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(arr)) => {
                    let mut v = Vec::with_capacity(arr.len());
                    for item in arr {
                        let s = item.as_str().ok_or_else(|| {
                            anyhow::anyhow!("invalid `paths` entry: expected string, got {item}")
                        })?;
                        v.push(s.to_string());
                    }
                    v
                }
                Some(other) => {
                    anyhow::bail!(
                        "invalid `paths` argument: expected array of strings, got {other}"
                    )
                }
            };
            let include_suppressions = match args.get("include_suppressions") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(b)) => *b,
                Some(other) => anyhow::bail!(
                    "invalid `include_suppressions` argument: expected boolean, got {other}"
                ),
            };
            if audit_all || !paths.is_empty() {
                let report = crate::run_whole_repo_audit(&crate::WholeRepoAuditOptions {
                    dir: repo_dir,
                    paths,
                    fail_on_hollow: false,
                    fail_under: None,
                    include_suppressions,
                })?;
                Ok(crate::report::render_audit_json(&report))
            } else {
                let res = crate::run_static_audit_only(&repo_dir, range.as_deref())?;
                Ok(serde_json::to_string_pretty(&json!({
                    "findings_count": res.findings.len(),
                    "findings": res.findings,
                    "accepted_findings": res.accepted_findings
                }))?)
            }
        }
        other => anyhow::bail!("unknown tool: {other}"),
    }
}
