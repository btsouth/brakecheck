use crate::hollow::{AuditReport, FindingSeverity, HollowFinding};
use crate::mutant::{Impact, MutantOutcome, MutantStatus, PlannedMutant, SelectionSummary};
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
    /// Changed benchmark files (`*.bench.ts`, `bench_*.py`, `benches/`) skipped as not mutable.
    #[serde(default)]
    pub benchmark_files_skipped: usize,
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
    /// `100.0` on `--dry-run`, where no tests ran (as in v0.5.0); check `dry_run` first.
    pub score_pct: f64,
    pub baseline_ms: u64,
    pub total_ms: u64,
    pub workers: usize,
    pub gate_passed: bool,
    pub fail_under: Option<f64>,
    #[serde(default)]
    pub cache_hit: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// How the mutants were sampled; `null` only when `--only` picked them.
    #[serde(default)]
    pub selection: Option<SelectionSummary>,
    /// Planned mutants on `--dry-run` (no verdicts). Absent on real runs. `survivors` still lists
    /// the same mutants on dry-run for scripts written against v0.5.0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidates: Option<Vec<PlannedMutant>>,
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
    pub benchmark_files_skipped: usize,
    pub tests_audited: usize,
    pub total_candidates: usize,
    pub accepted_count: usize,
    pub selection: Option<SelectionSummary>,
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
            benchmark_files_skipped,
            tests_audited,
            total_candidates,
            accepted_count,
            selection,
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
            .map(|mut o| {
                // The hint is written for a survivor ("... kept tests green"); a kill gets a plain
                // description of the mutation instead.
                o.hint = describe_mutation(&o);
                if o.nearest_test.is_none() {
                    o.nearest_test = o.failed_test.as_deref().and_then(test_file_of);
                }
                o
            })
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
        let candidates = dry_run.then(|| {
            survivors
                .iter()
                .map(PlannedMutant::from)
                .collect::<Vec<_>>()
        });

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
            benchmark_files_skipped,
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
            selection,
            candidates,
            survivors,
            killed_mutants,
            hollow_findings,
        }
    }
}

/// What a mutant changed, without a verdict: `call-delete at a.go:4: `save(x)` -> `/* call deleted */`.`
fn describe_mutation(o: &MutantOutcome) -> String {
    format!(
        "{} at {}:{}: `{}` -> `{}`.",
        o.kind.as_str(),
        o.file,
        o.line,
        o.original,
        o.replacement
    )
}

/// The test file named in a runner's failed-test id, when the id carries one: pytest
/// `tests/test_a.py::test_x`, Vitest `src/a.test.ts > suite > name`, or a Jest `FAIL` line that
/// names only the file. Go test names, Rust test paths and unittest ids carry no file.
fn test_file_of(failed_test: &str) -> Option<String> {
    let t = failed_test.trim();
    let candidate = match t.split_once("::") {
        Some((file, _)) => file,
        None => t.split_once(" > ").map_or(t, |(file, _)| file),
    }
    .trim();
    let looks_like_file = !candidate.is_empty()
        && !candidate.contains(char::is_whitespace)
        && crate::mutant::LanguageId::from_path(candidate).is_some();
    looks_like_file.then(|| candidate.to_string())
}

/// Severity labels are three or four letters (`MED`, `HIGH`); pad them so rows line up.
fn pad_label(label: &str) -> String {
    format!("{label:<4}")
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
    let bench_note = if report.benchmark_files_skipped > 0 {
        format!(
            ", {} benchmark file(s) skipped",
            report.benchmark_files_skipped
        )
    } else {
        String::new()
    };
    out.push_str(&format!(
        "  {}   {} source file(s), {} test file(s){bench_note}\n",
        c_dim("diff", color),
        report.source_files,
        report.test_files
    ));

    if report.dry_run {
        out.push_str(&format!(
            "  {}    {} -> {} selected (dry-run: no files modified, no tests executed)\n",
            c_dim("ast", color),
            candidates_label(report.total_candidates),
            report.survivors.len()
        ));
        push_sample_line(&mut out, report, color);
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
                    Impact::Critical => c_red_bold(&pad_label(s.impact.label()), color),
                    Impact::High => c_yellow_bold(&pad_label(s.impact.label()), color),
                    Impact::Medium => c_cyan(&pad_label(s.impact.label()), color),
                    Impact::Low => pad_label(s.impact.label()),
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
        let not_run = not_run_count(report);
        let not_run_note = if not_run > 0 {
            format!(", {not_run} not run")
        } else {
            String::new()
        };
        out.push_str(&format!(
            "  {}    {} -> {} tested{not_run_note} ({})\n",
            c_dim("ast", color),
            candidates_label(report.total_candidates),
            report.tested - not_run,
            report.runner
        ));
        push_sample_line(&mut out, report, color);
        let cache_note = if report.cache_hit { ", cached" } else { "" };
        let worker_word = if report.workers == 1 {
            "worker"
        } else {
            "workers"
        };
        out.push_str(&format!(
            "  {}   {:.2}s total (baseline {}ms, {} {worker_word}{cache_note})\n",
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
        } else if report.tested == not_run && report.unviable == 0 {
            out.push_str(&format!(
                "  {}  {}\n",
                c_dim("score", color),
                c_red_bold(&format!("N/A (0 tested, {not_run} not run)"), color)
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
            let uncovered = report.uncovered_count - not_run;
            let uncov_note = if uncovered > 0 {
                format!(" ({uncovered} uncovered)")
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
                "  {}  {} ({}/{} killed, {} survived{uncov_note}{not_run_note}{unviable_note}{accepted_note})\n",
                c_dim("score", color),
                score_colored,
                report.killed,
                report.tested,
                report.survived_count - not_run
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

        let (ran, skipped) = split_not_run(&report.survivors);
        push_survivor_rows(
            &mut out,
            &ran,
            &format!("SURVIVED ({})", ran.len()),
            "Tests stayed green even after breaking these lines:",
            "survivors",
            show_all,
            color,
        );
        push_survivor_rows(
            &mut out,
            &skipped,
            &format!("NOT RUN ({})", skipped.len()),
            "These mutants were not run. The warnings above say why:",
            "mutants not run",
            show_all,
            color,
        );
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
                FindingSeverity::High => c_red_bold(&pad_label(h.severity.label()), color),
                FindingSeverity::Medium => c_yellow_bold(&pad_label(h.severity.label()), color),
                FindingSeverity::Low => c_dim(&pad_label(h.severity.label()), color),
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

/// "1 candidate", "2 candidates".
fn candidates_label(n: usize) -> String {
    if n == 1 {
        "1 candidate".to_string()
    } else {
        format!("{n} candidates")
    }
}

/// Mutants that were never run (a wrong-tree `--cmd` check ruled them out, or their file is
/// reached through a linked folder): listed as survivors in JSON, as in v0.6.0. The rows do not
/// say which, so the headings point at the warnings and name no cause.
fn split_not_run(survivors: &[MutantOutcome]) -> (Vec<&MutantOutcome>, Vec<&MutantOutcome>) {
    survivors.iter().partition(|s| s.ran != Some(false))
}

fn not_run_count(report: &RunReport) -> usize {
    report
        .survivors
        .iter()
        .filter(|s| s.ran == Some(false))
        .count()
}

/// One block of survivor rows under a heading, at most 12 unless `--all`.
fn push_survivor_rows(
    out: &mut String,
    rows: &[&MutantOutcome],
    heading: &str,
    note: &str,
    more: &str,
    show_all: bool,
    color: bool,
) {
    if !rows.is_empty() {
        out.push_str(&format!(
            "\n{} {}\n",
            c_yellow_bold(heading, color),
            c_dim(note, color)
        ));
        let limit = if show_all {
            rows.len()
        } else {
            12.min(rows.len())
        };
        for s in &rows[..limit] {
            let sev = match s.impact {
                Impact::Critical => c_red_bold(&pad_label(s.impact.label()), color),
                Impact::High => c_yellow_bold(&pad_label(s.impact.label()), color),
                Impact::Medium => c_cyan(&pad_label(s.impact.label()), color),
                Impact::Low => pad_label(s.impact.label()),
            };
            let cov_tag = match s.covered {
                _ if s.ran == Some(false) => String::new(),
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
        if !show_all && rows.len() > limit {
            out.push_str(&format!(
                "\n  {}\n",
                c_dim(
                    &format!(
                        "... +{} more {more} (re-run with --all to show every line)",
                        rows.len() - limit
                    ),
                    color
                )
            ));
        }
    }
}

/// The sample rule, shown only when `--max-mutants` left some mutants out.
fn push_sample_line(out: &mut String, report: &RunReport, color: bool) {
    if let Some(sel) = report.selection.filter(|s| s.capped()) {
        out.push_str(&format!(
            "  {} {}\n",
            c_dim("sample", color),
            sel.format_line()
        ));
    }
}

/// One Markdown table of survivor rows (15, the rest folded), under `heading`.
fn push_markdown_rows(md: &mut String, rows: &[&MutantOutcome], heading: &str, more: &str) {
    if !rows.is_empty() {
        md.push_str(&format!("{heading}\n\n"));
        md.push_str(
            "| Impact | Kind | Coverage | Location | Broken code |\n|---|---|---|---|---|\n",
        );
        for s in rows.iter().take(15) {
            let orig = s.original.replace('|', "\\|").replace('`', "'");
            let cov = match s.covered {
                _ if s.ran == Some(false) => "not run",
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
        if rows.len() > 15 {
            md.push_str(&format!(
                "\n<details><summary>Show {} more {more}</summary>\n\n",
                rows.len() - 15
            ));
            for s in rows.iter().skip(15) {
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
}

pub fn render_markdown(report: &RunReport) -> String {
    let score = report.score_pct;
    let status_badge = if !report.gate_passed {
        "FAIL"
    } else if report.tested == 0 && report.unviable > 0 {
        "WARN"
    } else if report.tested == 0 && report.hollow_findings.is_empty() {
        "N/A"
    } else if score >= 80.0 && report.hollow_findings.is_empty() {
        "PASS"
    } else {
        "WARN"
    };

    let filled = ((score / 5.0).round() as usize).min(20);
    let bar = format!("{}{}", "█".repeat(filled), "░".repeat(20 - filled));

    let not_run = not_run_count(report);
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
        if report.tested == not_run && report.unviable == 0 {
            md.push_str(&format!(
                "## brakecheck · `{status_badge}` · **0 tested ({not_run} not run)** (`{}`)\n\n",
                report.diff_range
            ));
        } else {
            md.push_str(&format!(
                "## brakecheck · `{status_badge}` · **{score:.1}%** (`{}`)\n\n",
                report.diff_range
            ));
        }
        let uncovered = report.uncovered_count - not_run;
        let uncov_str = if uncovered > 0 {
            format!(" ({uncovered} uncovered)")
        } else {
            String::new()
        };
        let not_run_str = if not_run > 0 {
            format!(" · **{not_run}** not run")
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
            "`{bar}` **{}/{}** mutants killed · **{}** survived{uncov_str}{not_run_str}{unviable_str}{accepted_str} · **{}** hollow/tampering issue(s) · **{:.2}s** (`{}`)\n\n",
            report.killed,
            report.tested,
            report.survived_count - not_run,
            report.hollow_findings.len(),
            report.total_ms as f64 / 1000.0,
            report.runner
        ));
    }

    if let Some(sel) = report.selection.filter(|s| s.capped()) {
        md.push_str(&format!("Sample: {}\n\n", sel.format_line()));
    }

    for w in &report.warnings {
        md.push_str(&format!("> **Warning:** {w}\n\n"));
    }

    let (ran, skipped) = split_not_run(&report.survivors);
    push_markdown_rows(
        &mut md,
        &ran,
        "### Surviving mutations (tests stayed green)",
        "surviving mutations",
    );
    push_markdown_rows(
        &mut md,
        &skipped,
        "### Not run (the warnings above say why)",
        "mutations not run",
    );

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
                FindingSeverity::High => c_red_bold(&pad_label(h.severity.label()), color),
                FindingSeverity::Medium => c_yellow_bold(&pad_label(h.severity.label()), color),
                FindingSeverity::Low => c_dim(&pad_label(h.severity.label()), color),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mutant::{ImpactCounts, MutantKind};

    fn outcome(id: usize, status: MutantStatus) -> MutantOutcome {
        MutantOutcome {
            id,
            key: format!("k{id:07}"),
            file: "calc.py".into(),
            line: id,
            column: 1,
            kind: MutantKind::GuardDelete,
            impact: Impact::Critical,
            original: "if x < 0: return -1".into(),
            replacement: "# guard deleted".into(),
            hint: String::new(),
            status,
            duration_ms: 0,
            covered: Some(true),
            nearest_test: None,
            failed_test: None,
            failure_line: None,
            confirmed: None,
            unreproduced_failure: None,
            ran: None,
            failed_test_file: None,
            failed_test_names: Vec::new(),
        }
    }

    fn build(
        outcomes: Vec<MutantOutcome>,
        dry_run: bool,
        fail_under: Option<f64>,
        selection: Option<SelectionSummary>,
    ) -> RunReport {
        RunReport::build(ReportInput {
            repo: "demo".into(),
            diff_range: "main...HEAD".into(),
            runner: "python3 -m unittest".into(),
            source_files: 1,
            test_files: 1,
            benchmark_files_skipped: 0,
            tests_audited: 0,
            total_candidates: 9,
            accepted_count: 0,
            selection,
            outcomes,
            hollow_findings: Vec::new(),
            warnings: Vec::new(),
            baseline_ms: 0,
            total_ms: 0,
            workers: 1,
            fail_under,
            fail_on_hollow: false,
            dry_run,
            cache_hit: false,
        })
    }

    fn capped() -> Option<SelectionSummary> {
        Some(SelectionSummary {
            available: ImpactCounts {
                critical: 7,
                high: 2,
                medium: 0,
                low: 0,
            },
            selected: ImpactCounts {
                critical: 2,
                high: 0,
                medium: 0,
                low: 0,
            },
            max_mutants: 2,
        })
    }

    #[test]
    fn one_candidate_is_singular() {
        let mut r = build(vec![outcome(1, MutantStatus::Survived)], true, None, None);
        r.total_candidates = 1;
        let text = render_terminal(&r, false, false);
        assert!(
            text.contains("  ast    1 candidate -> 1 selected"),
            "{text}"
        );
        let mut r = build(vec![outcome(1, MutantStatus::Killed)], false, None, None);
        r.total_candidates = 1;
        let text = render_terminal(&r, false, false);
        assert!(
            text.contains("  ast    1 candidate -> 1 tested ("),
            "{text}"
        );
    }

    #[test]
    fn dry_run_keeps_survivors_and_score_adds_candidates() {
        let planned = vec![
            outcome(1, MutantStatus::Survived),
            outcome(2, MutantStatus::Survived),
        ];
        let r = build(planned, true, Some(80.0), capped());
        // v0.5.0 type and value: scripts doing `.score_pct >= 80` keep working.
        assert_eq!(r.score_pct, 100.0);
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["score_pct"].as_f64(), Some(100.0), "{v}");
        assert_eq!(v["dry_run"], true);
        assert!(r.gate_passed);
        // v0.5.0 scripts read `survivors[].key` from dry-run output.
        assert_eq!(r.survivors.len(), 2);
        let keys: Vec<&str> = r
            .candidates
            .as_ref()
            .unwrap()
            .iter()
            .map(|c| c.key.as_str())
            .collect();
        assert_eq!(keys, ["k0000001", "k0000002"]);

        // Text formats keep what v0.5.0 printed for a dry run; only the sample line is new.
        let md = render_markdown(&r);
        assert!(md.contains("· **100.0%** (`main...HEAD`)"), "{md}");
        assert!(
            md.contains("### Surviving mutations (tests stayed green)"),
            "{md}"
        );
        assert!(
            md.contains("Sample: picked 2 of 7 critical, 0 of 2 high (--max-mutants 2,"),
            "{md}"
        );
        let text = render_terminal(&r, false, false);
        assert!(
            text.contains("PASS Score 100.0% meets gate 80.0%."),
            "{text}"
        );
    }

    #[test]
    fn real_run_scores_and_shows_the_sample_rule() {
        let r = build(
            vec![
                outcome(1, MutantStatus::Killed),
                outcome(2, MutantStatus::Survived),
            ],
            false,
            Some(50.0),
            capped(),
        );
        assert_eq!(r.score_pct, 50.0);
        assert!(r.gate_passed, "a score equal to the gate passes");
        assert!(r.candidates.is_none());
        let text = render_terminal(&r, false, false);
        assert!(
            text.contains("sample picked 2 of 7 critical, 0 of 2 high"),
            "{text}"
        );
        let md = render_markdown(&r);
        assert!(
            md.contains("### Surviving mutations (tests stayed green)"),
            "{md}"
        );
        assert!(md.contains("Sample: picked 2 of 7"), "{md}");
        assert!(md.contains("· **50.0%** (`main...HEAD`)"), "{md}");
        assert!(!md.contains("DRY-RUN"), "{md}");

        // Nothing left out: no sample line.
        let mut all = capped().unwrap();
        all.available = all.selected;
        let r = build(
            vec![outcome(1, MutantStatus::Killed)],
            false,
            None,
            Some(all),
        );
        assert!(!render_terminal(&r, false, false).contains("sample"));
        assert!(!render_markdown(&r).contains("Sample:"));
    }

    #[test]
    fn terminal_rows_line_up_and_read_plainly() {
        let mut med = outcome(2, MutantStatus::Survived);
        med.impact = Impact::Medium;
        let mut high = outcome(3, MutantStatus::Survived);
        high.impact = Impact::High;
        let r = build(
            vec![outcome(1, MutantStatus::Killed), med, high],
            false,
            None,
            None,
        );
        let text = render_terminal(&r, false, false);
        assert!(
            text.contains("  ast    9 candidates -> 3 tested ("),
            "{text}"
        );
        assert!(!text.contains("AST"), "{text}");
        assert!(
            text.contains("  time   0.00s total (baseline 0ms, 1 worker)"),
            "{text}"
        );
        let col = |label: &str| {
            let row = text
                .lines()
                .find(|l| l.trim_start().starts_with(label))
                .unwrap_or_else(|| panic!("no {label} row: {text}"));
            row.find("guard-delete").unwrap()
        };
        assert_eq!(col("MED "), col("HIGH"), "{text}");

        let mut two = build(vec![outcome(1, MutantStatus::Killed)], false, None, None);
        two.workers = 2;
        assert!(render_terminal(&two, false, false).contains(", 2 workers)"));
    }

    /// Hints are read in terminals and CI logs that may not render typographic dashes.
    #[test]
    fn mutant_hints_use_plain_punctuation() {
        use crate::lang::collect_mutants;
        use crate::mutant::LanguageId;
        let sources = [
            (
                "a.ts",
                LanguageId::TypeScript,
                "export function f(x: number) {\n  save(x);\n  if (x > 1) { return 2; }\n  return x + 1;\n}\nexport const g = (y: number) => y * 2;\n",
            ),
            (
                "a.py",
                LanguageId::Python,
                "def f(x):\n    save(x)\n    if x > 1:\n        return 2\n    return x + 1\n",
            ),
            (
                "a.rs",
                LanguageId::Rust,
                "pub fn f(x: i32) -> i32 {\n    save(x);\n    if x > 1 { return 2; }\n    x + 1\n}\n",
            ),
            (
                "a.go",
                LanguageId::Go,
                "package a\n\nfunc F(x int) int {\n\tsave(x)\n\tif x > 1 {\n\t\treturn 2\n\t}\n\treturn x + 1\n}\n",
            ),
        ];
        for (path, lang, src) in sources {
            let lines = (1..=src.lines().count()).collect();
            let mutants = collect_mutants(path, lang, src, &lines).unwrap();
            assert!(
                lang == LanguageId::Go
                    || mutants.iter().any(|m| m.kind == MutantKind::ReturnCorrupt),
                "{path}: {mutants:?}"
            );
            assert!(
                mutants.iter().any(|m| m.kind == MutantKind::CallDelete),
                "{path}: {mutants:?}"
            );
            for m in mutants {
                assert!(!m.hint.contains('\u{2014}'), "{path}: {}", m.hint);
            }
        }
    }

    #[test]
    fn survivor_rows_show_the_change_and_fold_long_lists() {
        let mut first = outcome(1, MutantStatus::Survived);
        first.nearest_test = Some("tests/test_calc.py".into());
        let mut rows = vec![first];
        rows.extend((2..=17).map(|id| outcome(id, MutantStatus::Survived)));
        let r = build(rows, false, None, None);
        let text = render_terminal(&r, false, false);
        assert!(text.contains("- if x < 0: return -1\n"), "{text}");
        assert!(text.contains("+ # guard deleted\n"), "{text}");
        assert!(text.contains("test: tests/test_calc.py\n"), "{text}");
        assert!(text.contains("... +5 more"), "{text}");
        // No benchmark file was skipped, so the summary does not mention any.
        assert!(!text.contains("benchmark file"), "{text}");
        let md = render_markdown(&r);
        assert!(
            md.contains(
                "| Impact | Kind | Coverage | Location | Broken code |\n|---|---|---|---|---|\n| **"
            ),
            "{md}"
        );
        assert!(md.contains("<details><summary>Show 2 more"), "{md}");
        assert!(
            md.contains("`calc.py:16`: `if x < 0: return -1` -> `# guard deleted`\n"),
            "{md}"
        );
        assert!(md.contains("\n</details>\n\n"), "{md}");
    }

    #[test]
    fn a_test_id_with_spaces_before_its_separator_names_no_file() {
        assert_eq!(
            test_file_of("tests/test_calc.py::test_low"),
            Some("tests/test_calc.py".to_string())
        );
        assert_eq!(test_file_of("some suite.py::test_low"), None);
        assert_eq!(test_file_of("TestClamp/low"), None);
    }

    #[test]
    fn kill_rows_describe_the_mutation_and_name_the_failing_test_file() {
        let survivor_hint = "Add a test exercising the guard at calc.py:2 so removing it fails.";
        let with = |failed: Option<&str>| {
            let mut o = outcome(2, MutantStatus::Killed);
            o.hint = survivor_hint.into();
            o.failed_test = failed.map(str::to_string);
            o
        };
        let mut timed_out = with(Some("tests/test_calc.py::test_neg"));
        timed_out.status = MutantStatus::Timeout;
        let mut survivor = outcome(9, MutantStatus::Survived);
        survivor.hint = survivor_hint.into();
        let r = build(
            vec![
                with(Some("tests/test_calc.py::TestCalc::test_neg")),
                with(Some("src/calc.test.ts > clamp > keeps zero")),
                with(Some("src/calc.test.js")),
                with(Some("TestClamp/negative")),
                with(Some("tests::clamps_negative")),
                with(Some("tests.test_calc.TestCalc.test_neg")),
                with(Some("clamp > keeps zero")),
                with(None),
                timed_out,
                survivor,
            ],
            false,
            None,
            None,
        );
        let nearest: Vec<Option<&str>> = r
            .killed_mutants
            .iter()
            .map(|k| k.nearest_test.as_deref())
            .collect();
        assert_eq!(
            nearest,
            [
                Some("tests/test_calc.py"),
                Some("src/calc.test.ts"),
                Some("src/calc.test.js"),
                None,
                None,
                None,
                None,
                None,
                Some("tests/test_calc.py"),
            ]
        );
        for k in &r.killed_mutants {
            assert_eq!(
                k.hint,
                "guard-delete at calc.py:2: `if x < 0: return -1` -> `# guard deleted`."
            );
        }
        // Survivors keep the hint that tells what test to add.
        assert_eq!(r.survivors[0].hint, survivor_hint);
        let v = serde_json::to_value(&r).unwrap();
        assert!(v["killed_mutants"][0]["hint"].is_string(), "{v}");
    }

    #[test]
    fn mutants_the_wrong_tree_check_ruled_out_read_as_not_run() {
        let not_run = |id| {
            let mut o = outcome(id, MutantStatus::Survived);
            o.covered = Some(false);
            o.ran = Some(false);
            o
        };
        let r = build(vec![not_run(1), not_run(2), not_run(3)], false, None, None);
        // JSON keeps the v0.6.0 counts; `ran: false` is the only addition.
        assert_eq!((r.tested, r.survived_count, r.killed), (3, 3, 0));
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["survivors"][0]["ran"], false, "{v}");
        let text = render_terminal(&r, false, false);
        assert!(
            text.contains("9 candidates -> 0 tested, 3 not run ("),
            "{text}"
        );
        assert!(text.contains("score  N/A (0 tested, 3 not run)"), "{text}");
        assert!(text.contains("NOT RUN (3)"), "{text}");
        assert!(!text.contains("SURVIVED"), "{text}");
        assert!(!text.contains("stayed green"), "{text}");
        assert!(!text.contains("[not covered]"), "{text}");
        let md = render_markdown(&r);
        assert!(
            md.contains("· **0 tested (3 not run)** (`main...HEAD`)"),
            "{md}"
        );
        assert!(md.contains("**0** survived · **3** not run"), "{md}");
        assert!(
            md.contains("### Not run (the warnings above say why)"),
            "{md}"
        );
        // A file under a linked folder gives the same rows as a wrong-tree command, so the
        // headings must not name either cause.
        assert!(
            text.contains("These mutants were not run. The warnings above say why:"),
            "{text}"
        );
        assert!(!text.contains("unparseable") && !md.contains("unparseable"));
        assert!(md.contains("| not run |"), "{md}");
        assert!(!md.contains("Surviving mutations"), "{md}");
        assert!(!md.contains("stayed green"), "{md}");

        // Next to mutants that did run, each group gets its own heading.
        let mut survivor = outcome(5, MutantStatus::Survived);
        survivor.covered = Some(false);
        let r = build(
            vec![outcome(4, MutantStatus::Killed), survivor, not_run(6)],
            false,
            None,
            None,
        );
        let text = render_terminal(&r, false, false);
        assert!(text.contains("-> 2 tested, 1 not run ("), "{text}");
        assert!(
            text.contains("(1/3 killed, 1 survived (1 uncovered), 1 not run)"),
            "{text}"
        );
        assert!(text.contains("SURVIVED (1)"), "{text}");
        assert!(text.contains("NOT RUN (1)"), "{text}");
        let md = render_markdown(&r);
        assert!(
            md.contains("### Surviving mutations (tests stayed green)"),
            "{md}"
        );
        assert!(md.contains("### Not run ("), "{md}");
    }

    #[test]
    fn score_edge_cases() {
        let r = build(
            vec![outcome(1, MutantStatus::CompileError)],
            false,
            None,
            None,
        );
        assert_eq!(r.score_pct, 0.0, "all unviable");
        let r = build(Vec::new(), false, None, None);
        assert_eq!(r.score_pct, 100.0, "nothing to test");
    }
}
