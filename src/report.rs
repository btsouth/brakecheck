use crate::hollow::{AuditReport, FindingSeverity, HollowFinding};
use crate::mutant::{Impact, MutantOutcome, MutantStatus};
use owo_colors::OwoColorize;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunReport {
    pub repo: String,
    pub diff_range: String,
    pub runner: String,
    pub dry_run: bool,
    pub source_files: usize,
    pub test_files: usize,
    #[serde(default)]
    pub tests_audited: usize,
    pub total_candidates: usize,
    #[serde(default)]
    pub accepted_count: usize,
    pub tested: usize,
    pub killed: usize,
    pub timed_out: usize,
    pub unviable: usize,
    pub survived_count: usize,
    #[serde(default)]
    pub uncovered_count: usize,
    pub score_pct: f64,
    pub baseline_ms: u64,
    pub total_ms: u64,
    pub workers: usize,
    pub gate_passed: bool,
    pub fail_under: Option<f64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cache_hit: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    pub survivors: Vec<MutantOutcome>,
    /// Every killed or timed-out mutant, with the test that failed and its first failure line,
    /// so a kill can be checked by hand and two runs can be compared.
    #[serde(default)]
    pub killed_mutants: Vec<MutantOutcome>,
    pub hollow_findings: Vec<HollowFinding>,
}

pub struct ReportInput {
    pub repo: String,
    pub diff_range: String,
    pub runner: String,
    pub source_files: usize,
    pub test_files: usize,
    pub tests_audited: usize,
    pub total_candidates: usize,
    pub accepted_count: usize,
    pub outcomes: Vec<MutantOutcome>,
    pub hollow_findings: Vec<HollowFinding>,
    pub warnings: Vec<String>,
    pub baseline_ms: u64,
    pub total_ms: u64,
    pub workers: usize,
    pub fail_under: Option<f64>,
    pub fail_on_hollow: bool,
    pub dry_run: bool,
    pub cache_hit: bool,
}

impl RunReport {
    pub fn build(input: ReportInput) -> Self {
        let ReportInput {
            repo,
            diff_range,
            runner,
            source_files,
            test_files,
            tests_audited,
            total_candidates,
            accepted_count,
            outcomes,
            hollow_findings,
            mut warnings,
            baseline_ms,
            total_ms,
            workers,
            fail_under,
            fail_on_hollow,
            dry_run,
            cache_hit,
        } = input;

        let unviable = outcomes
            .iter()
            .filter(|o| o.status == MutantStatus::CompileError)
            .count();
        let killed = outcomes
            .iter()
            .filter(|o| o.status == MutantStatus::Killed)
            .count();
        let timed_out = outcomes
            .iter()
            .filter(|o| o.status == MutantStatus::Timeout)
            .count();
        let (survivors, rest): (Vec<MutantOutcome>, Vec<MutantOutcome>) = outcomes
            .into_iter()
            .partition(|o| o.status == MutantStatus::Survived);
        let killed_mutants: Vec<MutantOutcome> = rest
            .into_iter()
            .filter(|o| matches!(o.status, MutantStatus::Killed | MutantStatus::Timeout))
            .collect();
        let survived_count = survivors.len();
        let uncovered_count = survivors
            .iter()
            .filter(|s| s.covered == Some(false))
            .count();

        let effective_killed = killed + timed_out;
        let tested = effective_killed + survived_count;

        let all_unviable = tested == 0 && unviable > 0 && !dry_run;
        let majority_unviable = !dry_run && unviable > 0 && unviable > tested;

        if majority_unviable && !all_unviable {
            warnings.push(format!(
                "{unviable} of {} candidate mutant(s) were quarantined as unviable; score only reflects {tested} viable mutant(s).",
                unviable + tested
            ));
        }

        // Unviable (compile-error quarantined) mutants are excluded from the denominator,
        // EXCEPT if EVERY mutant was quarantined (0 tested, >0 unviable), which reports 0.0%.
        // If a majority of mutants are unviable, `--fail-under` also fails so quarantined runs
        // cannot silently pass a gate.
        let score_pct = if all_unviable {
            0.0
        } else if tested == 0 || dry_run {
            100.0
        } else {
            ((effective_killed as f64 / tested as f64) * 1000.0).round() / 10.0
        };

        let score_ok = if dry_run {
            true
        } else if all_unviable || majority_unviable {
            fail_under.is_none()
        } else {
            fail_under.map(|min| score_pct >= min).unwrap_or(true)
        };
        let hollow_ok = if fail_on_hollow {
            !hollow_findings
                .iter()
                .any(|f| f.severity == FindingSeverity::High)
        } else {
            true
        };

        Self {
            repo,
            diff_range,
            runner,
            dry_run,
            source_files,
            test_files,
            tests_audited,
            total_candidates,
            accepted_count,
            tested,
            killed: effective_killed,
            timed_out,
            unviable,
            survived_count,
            uncovered_count,
            score_pct,
            baseline_ms,
            total_ms,
            workers,
            gate_passed: score_ok && hollow_ok,
            fail_under,
            cache_hit,
            warnings,
            survivors,
            killed_mutants,
            hollow_findings,
        }
    }
}

fn c_bold(s: &str, color: bool) -> String {
    if color {
        s.bold().to_string()
    } else {
        s.to_string()
    }
}
fn c_dim(s: &str, color: bool) -> String {
    if color {
        s.dimmed().to_string()
    } else {
        s.to_string()
    }
}
fn c_cyan_bold(s: &str, color: bool) -> String {
    if color {
        s.bold().cyan().to_string()
    } else {
        s.to_string()
    }
}
fn c_red_bold(s: &str, color: bool) -> String {
    if color {
        s.red().bold().to_string()
    } else {
        s.to_string()
    }
}
fn c_red(s: &str, color: bool) -> String {
    if color {
        s.red().to_string()
    } else {
        s.to_string()
    }
}
fn c_green_bold(s: &str, color: bool) -> String {
    if color {
        s.green().bold().to_string()
    } else {
        s.to_string()
    }
}
fn c_green(s: &str, color: bool) -> String {
    if color {
        s.green().to_string()
    } else {
        s.to_string()
    }
}
fn c_yellow_bold(s: &str, color: bool) -> String {
    if color {
        s.yellow().bold().to_string()
    } else {
        s.to_string()
    }
}
fn c_cyan(s: &str, color: bool) -> String {
    if color {
        s.cyan().to_string()
    } else {
        s.to_string()
    }
}

pub fn render_terminal(report: &RunReport, show_all: bool, color: bool) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "\n{} {} {}\n",
        c_cyan_bold("brakecheck", color),
        c_bold(&report.repo, color),
        c_dim(&format!("({})", report.diff_range), color)
    ));
    out.push_str(&format!(
        "  {}   {} source file(s), {} test file(s)\n",
        c_dim("diff", color),
        report.source_files,
        report.test_files
    ));

    if report.dry_run {
        out.push_str(&format!(
            "  {}    {} AST candidates -> {} selected (dry-run: no files modified, no tests executed)\n",
            c_dim("ast", color),
            report.total_candidates,
            report.survivors.len()
        ));
        if !report.survivors.is_empty() {
            out.push_str(&format!(
                "\n{}\n",
                c_yellow_bold(
                    &format!("PLANNED MUTANTS ({})", report.survivors.len()),
                    color
                )
            ));
            let limit = if show_all {
                report.survivors.len()
            } else {
                20.min(report.survivors.len())
            };
            for s in &report.survivors[..limit] {
                let sev = match s.impact {
                    Impact::Critical => c_red_bold(s.impact.label(), color),
                    Impact::High => c_yellow_bold(s.impact.label(), color),
                    Impact::Medium => c_cyan(s.impact.label(), color),
                    Impact::Low => s.impact.label().to_string(),
                };
                let key_tag = if s.key.is_empty() {
                    String::new()
                } else {
                    format!(" {}", c_dim(&format!("[{}]", s.key), color))
                };
                out.push_str(&format!(
                    "  {}  {:<14} {}:{}{key_tag}\n        {} {}\n        {} {}\n",
                    sev,
                    c_dim(s.kind.as_str(), color),
                    c_bold(&s.file, color),
                    s.line,
                    c_red("-", color),
                    c_red(&s.original, color),
                    c_green("+", color),
                    c_dim(&s.replacement, color)
                ));
            }
        }
    } else {
        out.push_str(&format!(
            "  {}    {} AST candidates -> {} tested ({})\n",
            c_dim("ast", color),
            report.total_candidates,
            report.tested,
            report.runner
        ));
        let cache_note = if report.cache_hit { ", cached" } else { "" };
        out.push_str(&format!(
            "  {}    {:.2}s total (baseline {}ms, {} workers{cache_note})\n",
            c_dim("time", color),
            report.total_ms as f64 / 1000.0,
            report.baseline_ms,
            report.workers
        ));

        if report.tested == 0 && report.unviable > 0 {
            out.push_str(&format!(
                "  {}  {}\n",
                c_dim("score", color),
                c_red_bold(
                    &format!(
                        "0.0% (0 tested, {} unviable - all mutants quarantined)",
                        report.unviable
                    ),
                    color
                )
            ));
            out.push_str(&format!(
                "\n  {} All {} candidate mutant(s) failed instrumentation/baseline and were quarantined; no mutations were verified.\n",
                c_yellow_bold("WARN", color),
                report.unviable
            ));
        } else if report.tested == 0 {
            out.push_str(&format!(
                "  {}  {}\n",
                c_dim("score", color),
                c_dim("N/A (no executable logic mutations tested)", color)
            ));
        } else {
            let score_str = format!("{:.1}%", report.score_pct);
            let score_colored = if report.score_pct >= 80.0 {
                c_green_bold(&score_str, color)
            } else if report.score_pct >= 50.0 {
                c_yellow_bold(&score_str, color)
            } else {
                c_red_bold(&score_str, color)
            };
            let uncov_note = if report.uncovered_count > 0 {
                format!(" ({} uncovered)", report.uncovered_count)
            } else {
                String::new()
            };
            let unviable_note = if report.unviable > 0 {
                format!(", {} unviable skipped", report.unviable)
            } else {
                String::new()
            };
            let accepted_note = if report.accepted_count > 0 {
                format!(", {} accepted", report.accepted_count)
            } else {
                String::new()
            };
            out.push_str(&format!(
                "  {}  {} ({}/{} killed, {} survived{uncov_note}{unviable_note}{accepted_note})\n",
                c_dim("score", color),
                score_colored,
                report.killed,
                report.tested,
                report.survived_count
            ));
        }

        for w in &report.warnings {
            out.push_str(&format!("\n  {} {w}\n", c_yellow_bold("WARN", color)));
        }

        if report.tested == 0 && report.unviable == 0 && report.hollow_findings.is_empty() {
            out.push_str(&format!(
                "\n  {} No executable logic changes found in diff.\n",
                c_green_bold("OK", color)
            ));
            return out;
        }

        if !report.survivors.is_empty() {
            out.push_str(&format!(
                "\n{} {}\n",
                c_yellow_bold(&format!("SURVIVED ({})", report.survivors.len()), color),
                c_dim("Tests stayed green even after breaking these lines:", color)
            ));
            let limit = if show_all {
                report.survivors.len()
            } else {
                12.min(report.survivors.len())
            };
            for s in &report.survivors[..limit] {
                let sev = match s.impact {
                    Impact::Critical => c_red_bold(s.impact.label(), color),
                    Impact::High => c_yellow_bold(s.impact.label(), color),
                    Impact::Medium => c_cyan(s.impact.label(), color),
                    Impact::Low => s.impact.label().to_string(),
                };
                let cov_tag = match s.covered {
                    Some(false) => format!(" {}", c_red("[not covered]", color)),
                    Some(true) => format!(" {}", c_yellow_bold("[covered, unasserted]", color)),
                    None => String::new(),
                };
                let key_tag = if s.key.is_empty() {
                    String::new()
                } else {
                    format!(" {}", c_dim(&format!("[{}]", s.key), color))
                };
                out.push_str(&format!(
                    "\n  {}  {:<14} {}:{}{key_tag}{cov_tag}\n",
                    sev,
                    c_dim(s.kind.as_str(), color),
                    c_bold(&s.file, color),
                    s.line
                ));
                out.push_str(&format!(
                    "        {} {}\n",
                    c_red("-", color),
                    c_red(&s.original, color)
                ));
                out.push_str(&format!(
                    "        {} {}\n",
                    c_green("+", color),
                    c_dim(&s.replacement, color)
                ));
                if let Some(ref nt) = s.nearest_test {
                    out.push_str(&format!(
                        "        {}\n",
                        c_dim(&format!("test: {nt}"), color)
                    ));
                }
            }
            if !show_all && report.survivors.len() > limit {
                out.push_str(&format!(
                    "\n  {}\n",
                    c_dim(
                        &format!(
                            "... +{} more survivors (re-run with --all to show every line)",
                            report.survivors.len() - limit
                        ),
                        color
                    )
                ));
            }
        }
    }

    if report.hollow_findings.is_empty() {
        out.push_str(&format!(
            "\n{} {}\n",
            c_green_bold("TEST INTEGRITY (0 issues)", color),
            c_dim(
                "No skipped/deleted tests, assertion-free tests, or swallowed errors in diff.",
                color
            )
        ));
    } else {
        out.push_str(&format!(
            "\n{}\n",
            c_red_bold(
                &format!("TEST INTEGRITY ({} issue(s))", report.hollow_findings.len()),
                color
            )
        ));
        for h in &report.hollow_findings {
            let sev = match h.severity {
                FindingSeverity::High => c_red_bold(h.severity.label(), color),
                FindingSeverity::Medium => c_yellow_bold(h.severity.label(), color),
                FindingSeverity::Low => c_dim(h.severity.label(), color),
            };
            out.push_str(&format!(
                "  {}  {:<18} {}:{} \"{}\"\n        {}\n",
                sev,
                c_dim(h.kind.as_str(), color),
                c_bold(&h.file, color),
                h.line,
                h.test_name,
                c_dim(&h.detail, color)
            ));
        }
    }

    if let Some(min) = report.fail_under {
        if report.gate_passed {
            out.push_str(&format!(
                "\n{} Score {:.1}% meets gate {:.1}%.\n",
                c_green_bold("PASS", color),
                report.score_pct,
                min
            ));
        } else {
            out.push_str(&format!(
                "\n{} Gate failed (score {:.1}%, threshold {:.1}%).\n",
                c_red_bold("FAIL", color),
                report.score_pct,
                min
            ));
        }
    }

    out
}

pub fn render_markdown(report: &RunReport) -> String {
    let status_badge = if !report.gate_passed {
        "FAIL"
    } else if report.tested == 0 && report.unviable > 0 {
        "WARN"
    } else if report.tested == 0 && report.hollow_findings.is_empty() {
        "N/A"
    } else if report.score_pct >= 80.0 && report.hollow_findings.is_empty() {
        "PASS"
    } else {
        "WARN"
    };

    let filled = ((report.score_pct / 5.0).round() as usize).min(20);
    let bar = format!("{}{}", "█".repeat(filled), "░".repeat(20 - filled));

    let mut md = String::new();
    if report.tested == 0 && report.unviable > 0 {
        md.push_str(&format!(
            "## brakecheck · `{status_badge}` · **0 tested ({} unviable)** (`{}`)\n\n",
            report.unviable, report.diff_range
        ));
        md.push_str(&format!(
            "All **{}** candidate mutant(s) failed instrumentation or baseline and were quarantined as unviable (`{}`). No mutations were verified.\n\n",
            report.unviable, report.runner
        ));
    } else if report.tested == 0 {
        md.push_str(&format!(
            "## brakecheck · `{status_badge}` · No mutable logic in `{}`\n\n",
            report.diff_range
        ));
    } else {
        md.push_str(&format!(
            "## brakecheck · `{status_badge}` · **{:.1}%** (`{}`)\n\n",
            report.score_pct, report.diff_range
        ));
        let uncov_str = if report.uncovered_count > 0 {
            format!(" ({} uncovered)", report.uncovered_count)
        } else {
            String::new()
        };
        let unviable_str = if report.unviable > 0 {
            format!(" · **{}** unviable skipped", report.unviable)
        } else {
            String::new()
        };
        let accepted_str = if report.accepted_count > 0 {
            format!(" · **{}** accepted", report.accepted_count)
        } else {
            String::new()
        };
        md.push_str(&format!(
            "`{bar}` **{}/{}** mutants killed · **{}** survived{uncov_str}{unviable_str}{accepted_str} · **{}** hollow/tampering issue(s) · **{:.2}s** (`{}`)\n\n",
            report.killed,
            report.tested,
            report.survived_count,
            report.hollow_findings.len(),
            report.total_ms as f64 / 1000.0,
            report.runner
        ));
    }

    for w in &report.warnings {
        md.push_str(&format!("> **Warning:** {w}\n\n"));
    }

    if !report.survivors.is_empty() {
        md.push_str("### Surviving mutations (tests stayed green)\n\n");
        md.push_str(
            "| Impact | Kind | Coverage | Location | Broken code |\n|---|---|---|---|---|\n",
        );
        for s in report.survivors.iter().take(15) {
            let orig = s.original.replace('|', "\\|").replace('`', "'");
            let cov = match s.covered {
                Some(false) => "not covered",
                Some(true) => "covered",
                None => "-",
            };
            md.push_str(&format!(
                "| **{}** | `{}` | {} | `{}:{}` | `{}` |\n",
                s.impact.label(),
                s.kind.as_str(),
                cov,
                s.file,
                s.line,
                orig
            ));
        }
        if report.survivors.len() > 15 {
            md.push_str(&format!(
                "\n<details><summary>Show {} more surviving mutations</summary>\n\n",
                report.survivors.len() - 15
            ));
            for s in report.survivors.iter().skip(15) {
                md.push_str(&format!(
                    "- **{}** `{}` `{}:{}`: `{}` -> `{}`\n",
                    s.impact.label(),
                    s.kind.as_str(),
                    s.file,
                    s.line,
                    s.original.replace('`', "'"),
                    s.replacement.replace('`', "'")
                ));
            }
            md.push_str("\n</details>\n");
        }
        md.push('\n');
    }

    if !report.hollow_findings.is_empty() {
        md.push_str("### Test integrity findings\n\n");
        md.push_str("| Severity | Issue | Location | Detail |\n|---|---|---|---|\n");
        for h in &report.hollow_findings {
            md.push_str(&format!(
                "| **{}** | `{}` | `{}:{}` | {} |\n",
                h.severity.label(),
                h.kind.as_str(),
                h.file,
                h.line,
                h.detail.replace('|', "\\|")
            ));
        }
    }

    md
}

pub fn render_json(report: &RunReport) -> String {
    serde_json::to_string_pretty(report).unwrap_or_else(|_| "{}".to_string())
}

pub fn render_sarif(report: &RunReport) -> String {
    let mut results = Vec::new();
    for s in &report.survivors {
        let level = match s.impact {
            Impact::Critical => "error",
            Impact::High => "warning",
            Impact::Medium | Impact::Low => "note",
        };
        results.push(serde_json::json!({
            "ruleId": format!("brakecheck/{}", s.kind.as_str()),
            "level": level,
            "message": {
                "text": format!(
                    "Surviving {} mutation [{}]: `{}` -> `{}` left all tests green. {}",
                    s.kind.as_str(), s.key, s.original, s.replacement, s.hint
                )
            },
            "locations": [{
                "physicalLocation": {
                    "artifactLocation": { "uri": s.file },
                    "region": { "startLine": s.line, "startColumn": s.column }
                }
            }]
        }));
    }

    for h in &report.hollow_findings {
        let level = match h.severity {
            FindingSeverity::High => "error",
            FindingSeverity::Medium => "warning",
            FindingSeverity::Low => "note",
        };
        results.push(serde_json::json!({
            "ruleId": format!("brakecheck/{}", h.kind.as_str()),
            "level": level,
            "message": { "text": format!("{} ({}): {} {}", h.kind.as_str(), h.test_name, h.detail, h.hint) },
            "locations": [{
                "physicalLocation": {
                    "artifactLocation": { "uri": h.file },
                    "region": { "startLine": h.line }
                }
            }]
        }));
    }

    let sarif = serde_json::json!({
        "$schema": "https://json.schemastore.org/sarif-2.1.0.json",
        "version": "2.1.0",
        "runs": [{
            "tool": {
                "driver": {
                    "name": "brakecheck",
                    "version": env!("CARGO_PKG_VERSION"),
                    "informationUri": "https://github.com/btsouth/brakecheck"
                }
            },
            "results": results
        }]
    });

    serde_json::to_string_pretty(&sarif).unwrap_or_else(|_| "{}".to_string())
}

fn escape_gha_data(s: &str) -> String {
    s.replace('%', "%25")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}

fn escape_gha_prop(s: &str) -> String {
    escape_gha_data(s).replace(':', "%3A").replace(',', "%2C")
}

/// Render GitHub Actions workflow commands (`::error` / `::warning`) that appear inline on PR diffs.
pub fn render_github_annotations(report: &RunReport) -> String {
    let mut out = String::new();
    for s in &report.survivors {
        let level = match s.impact {
            Impact::Critical => "error",
            Impact::High | Impact::Medium | Impact::Low => "warning",
        };
        let title = escape_gha_prop(&format!(
            "brakecheck: {} ({})",
            s.kind.as_str(),
            s.impact.label()
        ));
        let file = escape_gha_prop(&s.file);
        let cov_prefix = match s.covered {
            Some(false) => "[not covered] ",
            Some(true) => "[covered, unasserted] ",
            None => "",
        };
        let msg = escape_gha_data(&format!(
            "{cov_prefix}Surviving {} mutation left tests green: `{}` -> `{}`. {}",
            s.kind.as_str(),
            s.original,
            s.replacement,
            s.hint
        ));
        out.push_str(&format!(
            "::{level} file={file},line={},col={},title={title}::{msg}\n",
            s.line, s.column
        ));
    }

    for h in &report.hollow_findings {
        let level = match h.severity {
            FindingSeverity::High => "error",
            FindingSeverity::Medium | FindingSeverity::Low => "warning",
        };
        let title = escape_gha_prop(&format!("brakecheck: {}", h.kind.as_str()));
        let file = escape_gha_prop(&h.file);
        let msg = escape_gha_data(&format!("{} - {} {}", h.test_name, h.detail, h.hint));
        out.push_str(&format!(
            "::{level} file={file},line={},title={title}::{msg}\n",
            h.line
        ));
    }

    out
}

pub fn render_audit_terminal(report: &AuditReport, show_all: bool, color: bool) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "\n{} {} {}\n",
        c_cyan_bold("brakecheck audit", color),
        c_bold(&report.repo, color),
        c_dim(&format!("({})", report.scope), color)
    ));
    out.push_str(&format!(
        "  {}   {} test file(s), {} test(s), {} lines ({}ms)\n",
        c_dim("scan", color),
        report.files_scanned,
        report.tests_scanned,
        report.test_lines,
        report.total_ms
    ));

    let health_str = format!("{:.1}%", report.health_score_pct);
    let health_colored = if report.health_score_pct >= 90.0 {
        c_green_bold(&health_str, color)
    } else if report.health_score_pct >= 70.0 {
        c_yellow_bold(&health_str, color)
    } else {
        c_red_bold(&health_str, color)
    };
    out.push_str(&format!(
        "  {} {} ({} high, {} medium, {} low)\n",
        c_dim("health", color),
        health_colored,
        report.high_count,
        report.medium_count,
        report.low_count
    ));

    if !report.by_kind.is_empty() {
        let summary: Vec<String> = report
            .by_kind
            .iter()
            .map(|(k, v)| format!("{k}: {v}"))
            .collect();
        out.push_str(&format!(
            "  {}  {}\n",
            c_dim("kinds", color),
            c_dim(&summary.join(", "), color)
        ));
    }

    if report.findings.is_empty() {
        out.push_str(&format!(
            "\n  {} Clean test suite. No hollow, skipped, tautological, or self-mocking tests found.\n",
            c_green_bold("OK", color)
        ));
    } else {
        out.push_str(&format!(
            "\n{}\n",
            c_red_bold(&format!("FINDINGS ({})", report.findings.len()), color)
        ));
        let limit = if show_all {
            report.findings.len()
        } else {
            25.min(report.findings.len())
        };
        for h in &report.findings[..limit] {
            let sev = match h.severity {
                FindingSeverity::High => c_red_bold(h.severity.label(), color),
                FindingSeverity::Medium => c_yellow_bold(h.severity.label(), color),
                FindingSeverity::Low => c_dim(h.severity.label(), color),
            };
            out.push_str(&format!(
                "  {}  {:<22} {}:{} \"{}\"\n        {}\n",
                sev,
                c_dim(h.kind.as_str(), color),
                c_bold(&h.file, color),
                h.line,
                h.test_name,
                c_dim(&h.detail, color)
            ));
        }
        if !show_all && report.findings.len() > limit {
            out.push_str(&format!(
                "\n  {}\n",
                c_dim(
                    &format!(
                        "... +{} more findings (re-run with --all to show every finding)",
                        report.findings.len() - limit
                    ),
                    color
                )
            ));
        }
    }

    if report.fail_under.is_some() || !report.gate_passed {
        if report.gate_passed {
            out.push_str(&format!(
                "\n{} Test health {:.1}% meets gate.\n",
                c_green_bold("PASS", color),
                report.health_score_pct
            ));
        } else {
            out.push_str(&format!(
                "\n{} Audit gate failed (health {:.1}%, {} high finding(s)).\n",
                c_red_bold("FAIL", color),
                report.health_score_pct,
                report.high_count
            ));
        }
    }

    out
}

pub fn render_audit_json(report: &AuditReport) -> String {
    serde_json::to_string_pretty(report).unwrap_or_else(|_| "{}".to_string())
}

pub fn render_audit_markdown(report: &AuditReport) -> String {
    let badge = if !report.gate_passed {
        "FAIL"
    } else if report.high_count == 0 && report.medium_count == 0 {
        "PASS"
    } else {
        "WARN"
    };
    let mut md = String::new();
    md.push_str(&format!(
        "## brakecheck audit · `{badge}` · **{:.1}%** (`{}`)\n\n",
        report.health_score_pct, report.scope
    ));
    md.push_str(&format!(
        "Scanned **{}** test file(s) (**{}** tests) in **{}ms** · **{}** high · **{}** medium · **{}** low\n\n",
        report.files_scanned,
        report.tests_scanned,
        report.total_ms,
        report.high_count,
        report.medium_count,
        report.low_count
    ));
    if !report.findings.is_empty() {
        md.push_str("| Severity | Issue | Location | Test | Detail |\n|---|---|---|---|---|\n");
        for h in report.findings.iter().take(50) {
            md.push_str(&format!(
                "| **{}** | `{}` | `{}:{}` | `{}` | {} |\n",
                h.severity.label(),
                h.kind.as_str(),
                h.file,
                h.line,
                h.test_name.replace('|', "\\|").replace('`', "'"),
                h.detail.replace('|', "\\|")
            ));
        }
        if report.findings.len() > 50 {
            md.push_str(&format!(
                "\n...and {} more findings.\n",
                report.findings.len() - 50
            ));
        }
    }
    md
}

pub fn render_audit_sarif(report: &AuditReport) -> String {
    let results: Vec<serde_json::Value> = report
        .findings
        .iter()
        .map(|h| {
            let level = match h.severity {
                FindingSeverity::High => "error",
                FindingSeverity::Medium => "warning",
                FindingSeverity::Low => "note",
            };
            serde_json::json!({
                "ruleId": format!("brakecheck/{}", h.kind.as_str()),
                "level": level,
                "message": { "text": format!("{} ({}): {} {}", h.kind.as_str(), h.test_name, h.detail, h.hint) },
                "locations": [{
                    "physicalLocation": {
                        "artifactLocation": { "uri": h.file },
                        "region": { "startLine": h.line }
                    }
                }]
            })
        })
        .collect();

    let sarif = serde_json::json!({
        "$schema": "https://json.schemastore.org/sarif-2.1.0.json",
        "version": "2.1.0",
        "runs": [{
            "tool": {
                "driver": {
                    "name": "brakecheck",
                    "version": env!("CARGO_PKG_VERSION"),
                    "informationUri": "https://github.com/btsouth/brakecheck"
                }
            },
            "results": results
        }]
    });
    serde_json::to_string_pretty(&sarif).unwrap_or_else(|_| "{}".to_string())
}

pub fn render_audit_github_annotations(report: &AuditReport) -> String {
    let mut out = String::new();
    for h in &report.findings {
        let level = match h.severity {
            FindingSeverity::High => "error",
            FindingSeverity::Medium | FindingSeverity::Low => "warning",
        };
        let title = escape_gha_prop(&format!("brakecheck: {}", h.kind.as_str()));
        let file = escape_gha_prop(&h.file);
        let msg = escape_gha_data(&format!("{} - {} {}", h.test_name, h.detail, h.hint));
        out.push_str(&format!(
            "::{level} file={file},line={},title={title}::{msg}\n",
            h.line
        ));
    }
    out
}
