use crate::hollow::{FindingSeverity, HollowFinding};
use crate::mutant::{Impact, MutantOutcome, MutantStatus};
use owo_colors::OwoColorize;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunReport {
    pub repo: String,
    pub diff_range: String,
    pub runner: String,
    pub source_files: usize,
    pub test_files: usize,
    pub total_candidates: usize,
    pub tested: usize,
    pub killed: usize,
    pub timed_out: usize,
    pub survived_count: usize,
    pub score_pct: f64,
    pub baseline_ms: u64,
    pub total_ms: u64,
    pub workers: usize,
    pub gate_passed: bool,
    pub fail_under: Option<f64>,
    pub survivors: Vec<MutantOutcome>,
    pub hollow_findings: Vec<HollowFinding>,
}

pub struct ReportInput {
    pub repo: String,
    pub diff_range: String,
    pub runner: String,
    pub source_files: usize,
    pub test_files: usize,
    pub total_candidates: usize,
    pub outcomes: Vec<MutantOutcome>,
    pub hollow_findings: Vec<HollowFinding>,
    pub baseline_ms: u64,
    pub total_ms: u64,
    pub workers: usize,
    pub fail_under: Option<f64>,
    pub fail_on_hollow: bool,
}

impl RunReport {
    pub fn build(input: ReportInput) -> Self {
        let ReportInput {
            repo,
            diff_range,
            runner,
            source_files,
            test_files,
            total_candidates,
            outcomes,
            hollow_findings,
            baseline_ms,
            total_ms,
            workers,
            fail_under,
            fail_on_hollow,
        } = input;
        let tested = outcomes.len();
        let killed = outcomes
            .iter()
            .filter(|o| o.status == MutantStatus::Killed)
            .count();
        let timed_out = outcomes
            .iter()
            .filter(|o| o.status == MutantStatus::Timeout)
            .count();
        let survivors: Vec<MutantOutcome> = outcomes
            .into_iter()
            .filter(|o| o.status == MutantStatus::Survived)
            .collect();
        let survived_count = survivors.len();

        let effective_killed = killed + timed_out;
        let score_pct = if tested == 0 {
            100.0
        } else {
            ((effective_killed as f64 / tested as f64) * 1000.0).round() / 10.0
        };

        let score_ok = fail_under.map(|min| score_pct >= min).unwrap_or(true);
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
            source_files,
            test_files,
            total_candidates,
            tested,
            killed: effective_killed,
            timed_out,
            survived_count,
            score_pct,
            baseline_ms,
            total_ms,
            workers,
            gate_passed: score_ok && hollow_ok,
            fail_under,
            survivors,
            hollow_findings,
        }
    }
}

pub fn render_terminal(report: &RunReport, show_all: bool) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "\n{} {} {}\n",
        "brakecheck".bold().cyan(),
        report.repo.bold(),
        format!("({})", report.diff_range).dimmed()
    ));
    out.push_str(&format!(
        "  {}   {} source file(s), {} test file(s)\n",
        "diff".dimmed(),
        report.source_files,
        report.test_files
    ));
    out.push_str(&format!(
        "  {}    {} AST candidates -> {} tested ({})\n",
        "ast".dimmed(),
        report.total_candidates,
        report.tested,
        report.runner
    ));
    out.push_str(&format!(
        "  {}    {:.2}s total (baseline {}ms, {} workers)\n",
        "time".dimmed(),
        report.total_ms as f64 / 1000.0,
        report.baseline_ms,
        report.workers
    ));

    let score_str = format!("{:.1}%", report.score_pct);
    let score_colored = if report.score_pct >= 80.0 {
        score_str.green().bold().to_string()
    } else if report.score_pct >= 50.0 {
        score_str.yellow().bold().to_string()
    } else {
        score_str.red().bold().to_string()
    };

    out.push_str(&format!(
        "  {}  {} ({}/{} killed, {} survived)\n",
        "score".dimmed(),
        score_colored,
        report.killed,
        report.tested,
        report.survived_count
    ));

    if report.tested == 0 && report.hollow_findings.is_empty() {
        out.push_str(&format!(
            "\n  {} No executable logic changes found in diff.\n",
            "OK".green().bold()
        ));
        return out;
    }

    if !report.survivors.is_empty() {
        out.push_str(&format!(
            "\n{} {}\n",
            format!("SURVIVED ({})", report.survivors.len())
                .yellow()
                .bold(),
            "Tests stayed green even after breaking these lines:".dimmed()
        ));
        let limit = if show_all {
            report.survivors.len()
        } else {
            12.min(report.survivors.len())
        };
        for s in &report.survivors[..limit] {
            let sev = match s.impact {
                Impact::Critical => s.impact.label().red().bold().to_string(),
                Impact::High => s.impact.label().yellow().bold().to_string(),
                Impact::Medium => s.impact.label().cyan().to_string(),
            };
            out.push_str(&format!(
                "\n  {}  {:<14} {}:{}\n",
                sev,
                s.kind.as_str().dimmed(),
                s.file.bold(),
                s.line
            ));
            out.push_str(&format!("        {} {}\n", "-".red(), s.original.red()));
            out.push_str(&format!(
                "        {} {}\n",
                "+".green(),
                s.replacement.dimmed()
            ));
        }
        if !show_all && report.survivors.len() > limit {
            out.push_str(&format!(
                "\n  {}\n",
                format!(
                    "... +{} more survivors (re-run with --all to show every line)",
                    report.survivors.len() - limit
                )
                .dimmed()
            ));
        }
    }

    if report.hollow_findings.is_empty() {
        out.push_str(&format!(
            "\n{} {}\n",
            "TEST INTEGRITY (0 issues)".green().bold(),
            "No skipped/deleted tests, assertion-free tests, or swallowed errors in diff.".dimmed()
        ));
    } else {
        out.push_str(&format!(
            "\n{}\n",
            format!("TEST INTEGRITY ({} issue(s))", report.hollow_findings.len())
                .red()
                .bold()
        ));
        for h in &report.hollow_findings {
            let sev = match h.severity {
                FindingSeverity::High => h.severity.label().red().bold().to_string(),
                FindingSeverity::Medium => h.severity.label().yellow().bold().to_string(),
                FindingSeverity::Low => h.severity.label().dimmed().to_string(),
            };
            out.push_str(&format!(
                "  {}  {:<18} {}:{} \"{}\"\n        {}\n",
                sev,
                h.kind.as_str().dimmed(),
                h.file.bold(),
                h.line,
                h.test_name,
                h.detail.dimmed()
            ));
        }
    }

    if let Some(min) = report.fail_under {
        if report.gate_passed {
            out.push_str(&format!(
                "\n{} Score {:.1}% meets gate {:.1}%.\n",
                "PASS".green().bold(),
                report.score_pct,
                min
            ));
        } else {
            out.push_str(&format!(
                "\n{} Gate failed (score {:.1}%, threshold {:.1}%).\n",
                "FAIL".red().bold(),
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
    } else if report.score_pct >= 80.0 && report.hollow_findings.is_empty() {
        "PASS"
    } else {
        "WARN"
    };

    let filled = ((report.score_pct / 5.0).round() as usize).min(20);
    let bar = format!("{}{}", "█".repeat(filled), "░".repeat(20 - filled));

    let mut md = String::new();
    md.push_str(&format!(
        "## brakecheck · `{status_badge}` · **{:.1}%** (`{}`)\n\n",
        report.score_pct, report.diff_range
    ));
    md.push_str(&format!("`{bar}` **{}/{}** mutants killed · **{}** survived · **{}** hollow/tampering issue(s) · **{:.2}s** (`{}`)\n\n",
        report.killed, report.tested, report.survived_count, report.hollow_findings.len(),
        report.total_ms as f64 / 1000.0, report.runner
    ));

    if !report.survivors.is_empty() {
        md.push_str("### Surviving mutations (tests stayed green)\n\n");
        md.push_str("| Impact | Kind | Location | Broken code |\n|---|---|---|---|\n");
        for s in report.survivors.iter().take(15) {
            let orig = s.original.replace('|', "\\|").replace('`', "'");
            md.push_str(&format!(
                "| **{}** | `{}` | `{}:{}` | `{}` |\n",
                s.impact.label(),
                s.kind.as_str(),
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
            Impact::Medium => "note",
        };
        results.push(serde_json::json!({
            "ruleId": format!("brakecheck/{}", s.kind.as_str()),
            "level": level,
            "message": {
                "text": format!(
                    "Surviving {} mutation: `{}` -> `{}` left all tests green. {}",
                    s.kind.as_str(), s.original, s.replacement, s.hint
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
