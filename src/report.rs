use crate::hollow::{AcceptedHollowFinding, AuditReport, FindingSeverity, HollowFinding};
use crate::mutant::{Impact, MutantOutcome, MutantStatus, PlannedMutant, SelectionSummary};
use owo_colors::OwoColorize;
use serde::{Deserialize, Serialize};

/// ` [1a2b3c4d]` after a finding that can be accepted, empty otherwise.
fn finding_key_suffix(h: &HollowFinding, color: bool) -> String {
    match h.key.as_deref() {
        Some(k) => format!(" {}", c_dim(&format!("[{k}]"), color)),
        None => String::new(),
    }
}

fn md_finding_key(h: &HollowFinding) -> String {
    match h.key.as_deref() {
        Some(k) => format!(" `[{k}]`"),
        None => String::new(),
    }
}

fn push_accepted_terminal(out: &mut String, accepted: &[AcceptedHollowFinding], color: bool) {
    for a in accepted {
        let h = &a.finding;
        out.push_str(&format!(
            "  {}  {:<22} {}:{} \"{}\"{}\n        {}\n",
            c_dim(&pad_label("OK"), color),
            c_dim(h.kind.as_str(), color),
            c_bold(&h.file, color),
            h.line,
            h.test_name,
            finding_key_suffix(h, color),
            c_dim(&format!("reason: {}", a.reason), color)
        ));
    }
}

fn push_accepted_markdown(md: &mut String, accepted: &[AcceptedHollowFinding]) {
    md.push_str("| Issue | Location | Test | Reason |\n|---|---|---|---|\n");
    for a in accepted {
        let h = &a.finding;
        md.push_str(&format!(
            "| `{}`{} | `{}:{}` | `{}` | {} |\n",
            h.kind.as_str(),
            md_finding_key(h),
            h.file,
            h.line,
            h.test_name.replace('|', "\\|").replace('`', "'"),
            a.reason.replace('|', "\\|")
        ));
    }
}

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
    /// Mutants that were never run, listed under `not_run`. Not counted in `tested`.
    #[serde(default)]
    pub not_run_count: usize,
    /// `killed / tested` in percent. `null` when nothing was tested: a dry run, no candidates,
    /// or every mutant unviable or not run.
    pub score_pct: Option<f64>,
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
    /// Planned mutants on `--dry-run` (no verdicts). Absent on real runs. On a dry run
    /// `survivors` and `not_run` are empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidates: Option<Vec<PlannedMutant>>,
    /// Mutants whose tests ran and stayed green.
    pub survivors: Vec<MutantOutcome>,
    /// Mutants that were ruled out before any test ran (`ran: false`); the run's warnings say
    /// why. Serialized with `status: "not_run"`.
    #[serde(default, with = "not_run_rows")]
    pub not_run: Vec<MutantOutcome>,
    /// Every killed mutant, with the test that failed and its first failure line when known.
    #[serde(default)]
    pub killed_mutants: Vec<MutantOutcome>,
    /// Runs that exceeded the timeout. They count as attempted, but earn no kill credit.
    #[serde(default)]
    pub timed_out_mutants: Vec<MutantOutcome>,
    pub hollow_findings: Vec<HollowFinding>,
    /// Audit findings of tests this change touched that `.brakecheck-accept.toml` accepts.
    /// Not in `hollow_findings` or the gate; `accepted_count` counts mutants only.
    #[serde(default)]
    pub accepted_findings: Vec<AcceptedHollowFinding>,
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
    pub accepted_findings: Vec<AcceptedHollowFinding>,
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
            accepted_findings,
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
        let (survived, rest): (Vec<MutantOutcome>, Vec<MutantOutcome>) = outcomes
            .into_iter()
            .partition(|o| o.status == MutantStatus::Survived);
        let (killed_mutants, timed_out_mutants): (Vec<MutantOutcome>, Vec<MutantOutcome>) = rest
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
            .partition(|o| o.status == MutantStatus::Killed);
        let killed = killed_mutants.len();
        let timed_out = timed_out_mutants.len();

        // A dry run ran no tests: its mutants are candidates only, never survivors.
        let (candidates, survivors, not_run) = if dry_run {
            let planned = survived.iter().map(PlannedMutant::from).collect::<Vec<_>>();
            (Some(planned), Vec::new(), Vec::new())
        } else {
            let (not_run, survivors): (Vec<MutantOutcome>, Vec<MutantOutcome>) =
                survived.into_iter().partition(|o| o.ran == Some(false));
            let not_run = not_run
                .into_iter()
                .map(|mut o| {
                    o.hint = NOT_RUN_HINT.to_string();
                    o.covered = None;
                    // Not a test gap, so no test to point at.
                    o.nearest_test = None;
                    o
                })
                .collect::<Vec<_>>();
            (None, survivors, not_run)
        };
        let survived_count = survivors.len();
        let not_run_count = not_run.len();
        let uncovered_count = survivors
            .iter()
            .filter(|s| s.covered == Some(false))
            .count();

        let tested = killed + timed_out + survived_count;
        // Unviable and not-run mutants got no verdict. When they outnumber the tested ones (or
        // nothing was tested at all) the score says too little, so `--fail-under` fails.
        // A dry run has neither (no tests ran, so nothing was quarantined or ruled out).
        let unjudged = unviable + not_run_count;
        let too_few_tested = unjudged > tested;

        if too_few_tested && tested > 0 {
            let total = tested + unjudged;
            let detail = match (unviable, not_run_count) {
                (u, 0) => format!("{u} of {total} candidate mutants were quarantined as unviable"),
                (0, n) => format!("{n} of {total} candidate mutants were not run"),
                (u, n) => format!(
                    "{u} of {total} candidate mutants were quarantined as unviable and {n} were not run"
                ),
            };
            warnings.push(format!(
                "{detail}; score only reflects {}.",
                plural(tested, "tested mutant", "tested mutants")
            ));
        }

        let score_pct = (!dry_run && tested > 0)
            .then(|| ((killed as f64 / tested as f64) * 1000.0).round() / 10.0);

        let score_ok = if dry_run {
            true
        } else if too_few_tested {
            fail_under.is_none()
        } else {
            match (fail_under, score_pct) {
                (Some(min), Some(score)) => score >= min,
                // No candidates at all: nothing to hold to the bar. 0.7.1 scored this 100.0
                // and compared it, so a bar above 100 (or NaN) still fails.
                (Some(min), None) => 100.0 >= min,
                (None, _) => true,
            }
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
            killed,
            timed_out,
            unviable,
            survived_count,
            uncovered_count,
            not_run_count,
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
            not_run,
            killed_mutants,
            timed_out_mutants,
            hollow_findings,
            accepted_findings,
        }
    }
}

/// The hint on a mutant that was not run: no test was judged, so there is no test to add.
const NOT_RUN_HINT: &str =
    "Not run, so no test was judged against this mutant. The warnings of this run say why.";

/// `not_run` rows keep `MutantStatus::Survived` and `ran: Some(false)` in memory, as the runner
/// and the cache produce them, and read `status: "not_run"` in JSON.
mod not_run_rows {
    use crate::mutant::MutantOutcome;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(rows: &[MutantOutcome], ser: S) -> Result<S::Ok, S::Error> {
        let values = rows
            .iter()
            .map(|o| {
                let mut v = serde_json::to_value(o).map_err(serde::ser::Error::custom)?;
                v["status"] = serde_json::Value::from("not_run");
                Ok(v)
            })
            .collect::<Result<Vec<_>, S::Error>>()?;
        values.serialize(ser)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<Vec<MutantOutcome>, D::Error> {
        Vec::<serde_json::Value>::deserialize(de)?
            .into_iter()
            .map(|mut v| {
                if v["status"] == "not_run" {
                    v["status"] = serde_json::Value::from("survived");
                }
                serde_json::from_value(v).map_err(serde::de::Error::custom)
            })
            .collect()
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
            ", {} skipped",
            plural(
                report.benchmark_files_skipped,
                "benchmark file",
                "benchmark files"
            )
        )
    } else {
        String::new()
    };
    out.push_str(&format!(
        "  {}   {}, {}{bench_note}\n",
        c_dim("diff", color),
        plural(report.source_files, "source file", "source files"),
        plural(report.test_files, "test file", "test files")
    ));

    if report.dry_run {
        let planned: &[PlannedMutant] = report.candidates.as_deref().unwrap_or_default();
        out.push_str(&format!(
            "  {}    {} -> {} selected (dry-run: no files modified, no tests executed)\n",
            c_dim("ast", color),
            candidates_label(report.total_candidates),
            planned.len()
        ));
        push_sample_line(&mut out, report, color);
        if !planned.is_empty() {
            out.push_str(&format!(
                "\n{}\n",
                c_yellow_bold(&format!("PLANNED MUTANTS ({})", planned.len()), color)
            ));
            let limit = if show_all {
                planned.len()
            } else {
                20.min(planned.len())
            };
            for s in &planned[..limit] {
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
        let not_run = report.not_run.len();
        let not_run_note = if not_run > 0 {
            format!(", {not_run} not run")
        } else {
            String::new()
        };
        let tested = if report.uncovered_count > 0 {
            format!(
                "{} scored ({} uncovered)",
                report.tested, report.uncovered_count
            )
        } else {
            format!("{} tested", report.tested)
        };
        out.push_str(&format!(
            "  {}    {} -> {tested}{not_run_note} ({})\n",
            c_dim("ast", color),
            candidates_label(report.total_candidates),
            report.runner
        ));
        push_sample_line(&mut out, report, color);
        let cache_note = if report.cache_hit { ", cached" } else { "" };
        let worker_word = if report.workers == 1 {
            "worker"
        } else {
            "workers"
        };
        // When every mutant was quarantined no baseline was timed for the run, so there is no
        // baseline time to show.
        let baseline_note = if report.baseline_ms == 0 && report.tested == 0 && report.unviable > 0
        {
            String::new()
        } else {
            format!("baseline {}ms, ", report.baseline_ms)
        };
        out.push_str(&format!(
            "  {}   {:.2}s total ({baseline_note}{} {worker_word}{cache_note})\n",
            c_dim("time", color),
            report.total_ms as f64 / 1000.0,
            report.workers
        ));

        match report.score_pct {
            None if report.unviable > 0 => {
                let what = if not_run > 0 {
                    format!("{} unviable{not_run_note}", report.unviable)
                } else {
                    format!("{} unviable - all mutants quarantined", report.unviable)
                };
                out.push_str(&format!(
                    "  {}  {}\n",
                    c_dim("score", color),
                    c_red_bold(&format!("N/A (0 tested, {what})"), color)
                ));
                let quarantined = if not_run > 0 {
                    format!(
                        "{} quarantined as unviable and {not_run} not run",
                        plural(report.unviable, "candidate mutant", "candidate mutants")
                    )
                } else if report.unviable == 1 {
                    "The only candidate mutant failed instrumentation/baseline and was quarantined"
                        .to_string()
                } else {
                    format!(
                        "All {} candidate mutants failed instrumentation/baseline and were quarantined",
                        report.unviable
                    )
                };
                out.push_str(&format!(
                    "\n  {} {quarantined}; no mutations were verified.\n",
                    c_yellow_bold("WARN", color),
                ));
            }
            None if not_run > 0 => {
                out.push_str(&format!(
                    "  {}  {}\n",
                    c_dim("score", color),
                    c_red_bold(&format!("N/A (0 tested, {not_run} not run)"), color)
                ));
            }
            None => {
                out.push_str(&format!(
                    "  {}  {}\n",
                    c_dim("score", color),
                    c_dim("N/A (no executable logic mutations tested)", color)
                ));
            }
            Some(score) => {
                let score_str = format!("{score:.1}%");
                let score_colored = if score >= 80.0 {
                    c_green_bold(&score_str, color)
                } else if score >= 50.0 {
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
                let timeout_note = if report.timed_out > 0 {
                    format!(", {} timed out", report.timed_out)
                } else {
                    String::new()
                };
                let accepted_note = if report.accepted_count > 0 {
                    format!(", {} accepted", report.accepted_count)
                } else {
                    String::new()
                };
                out.push_str(&format!(
                    "  {}  {} ({}/{} killed, {} survived{uncov_note}{timeout_note}{not_run_note}{unviable_note}{accepted_note})\n",
                    c_dim("score", color),
                    score_colored,
                    report.killed,
                    report.tested,
                    report.survived_count
                ));
            }
        }

        for w in &report.warnings {
            out.push_str(&format!("\n  {} {w}\n", c_yellow_bold("WARN", color)));
        }

        if report.tested == 0
            && report.unviable == 0
            && not_run == 0
            && report.hollow_findings.is_empty()
            && report.accepted_findings.is_empty()
        {
            out.push_str(&format!(
                "\n  {} No executable logic changes found in diff.\n",
                c_green_bold("OK", color)
            ));
            return out;
        }

        let survivors: Vec<&MutantOutcome> = report.survivors.iter().collect();
        let timed_out: Vec<&MutantOutcome> = report.timed_out_mutants.iter().collect();
        let skipped: Vec<&MutantOutcome> = report.not_run.iter().collect();
        push_survivor_rows(
            &mut out,
            &survivors,
            &format!("SURVIVED ({})", survivors.len()),
            "Tests stayed green even after breaking these lines:",
            "survivors",
            show_all,
            color,
        );
        push_survivor_rows(
            &mut out,
            &timed_out,
            &format!("TIMED OUT ({})", timed_out.len()),
            "These mutations exceeded the test timeout and earned no kill credit:",
            "timed-out mutations",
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
                &format!(
                    "TEST INTEGRITY ({})",
                    plural(report.hollow_findings.len(), "issue", "issues")
                ),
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
                "  {}  {:<18} {}:{} \"{}\"{}\n        {}\n",
                sev,
                c_dim(h.kind.as_str(), color),
                c_bold(&h.file, color),
                h.line,
                h.test_name,
                finding_key_suffix(h, color),
                c_dim(&h.detail, color)
            ));
        }
    }

    // A diff run only audits tests the change touched, so an accepted one is always listed.
    if !report.accepted_findings.is_empty() {
        out.push_str(&format!(
            "\n{} {}\n",
            c_yellow_bold(
                &format!("ACCEPTED FINDINGS ({})", report.accepted_findings.len()),
                color
            ),
            c_dim(
                "tests this change touched that .brakecheck-accept.toml accepts:",
                color
            )
        ));
        push_accepted_terminal(&mut out, &report.accepted_findings, color);
    }

    if let Some(min) = report.fail_under {
        let line = match (report.gate_passed, report.score_pct) {
            (true, Some(score)) => format!(
                "{} Score {score:.1}% meets gate {min:.1}%.",
                c_green_bold("PASS", color)
            ),
            // The score clears the bar but rests on too few mutants (see `RunReport::build`).
            (false, Some(score))
                if score >= min && report.unviable + report.not_run.len() > report.tested =>
            {
                format!(
                    "{} Gate failed (score {score:.1}% rests on {} of {} mutants; the rest got no verdict).",
                    c_red_bold("FAIL", color),
                    report.tested,
                    report.tested + report.unviable + report.not_run.len()
                )
            }
            (false, Some(score)) => format!(
                "{} Gate failed (score {score:.1}%, threshold {min:.1}%).",
                c_red_bold("FAIL", color)
            ),
            (true, None) if report.dry_run => format!(
                "{} Dry run: no tests ran, so the {min:.1}% gate was not checked.",
                c_green_bold("PASS", color)
            ),
            (true, None) => format!(
                "{} No mutants to test, so the {min:.1}% gate was not checked.",
                c_green_bold("PASS", color)
            ),
            (false, None) if report.dry_run || report.unviable + report.not_run.len() == 0 => {
                format!(
                    "{} Gate failed (nothing was tested; a high severity test integrity finding failed it).",
                    c_red_bold("FAIL", color)
                )
            }
            (false, None) => format!(
                "{} Gate failed (nothing was tested, threshold {min:.1}%).",
                c_red_bold("FAIL", color)
            ),
        };
        out.push_str(&format!("\n{line}\n"));
    }

    out
}

/// "1 issue", "2 issues".
fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

/// "1 candidate", "2 candidates".
fn candidates_label(n: usize) -> String {
    plural(n, "candidate", "candidates")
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
                _ if s.status == MutantStatus::Timeout => String::new(),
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
            if s.status == MutantStatus::Timeout
                && let Some(ref failure) = s.failure_line
            {
                out.push_str(&format!("        {}\n", c_dim(failure, color)));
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

/// One row of a Markdown mutant table.
struct MdRow<'a> {
    impact: Impact,
    kind: &'a str,
    coverage: &'a str,
    file: &'a str,
    line: usize,
    original: &'a str,
    replacement: &'a str,
}

impl<'a> MdRow<'a> {
    fn outcome(s: &'a MutantOutcome) -> Self {
        let coverage = match s.covered {
            _ if s.ran == Some(false) => "not run",
            Some(false) => "not covered",
            Some(true) => "covered",
            None => "-",
        };
        Self {
            impact: s.impact,
            kind: s.kind.as_str(),
            coverage,
            file: &s.file,
            line: s.line,
            original: &s.original,
            replacement: &s.replacement,
        }
    }

    fn planned(s: &'a PlannedMutant) -> Self {
        Self {
            impact: s.impact,
            kind: s.kind.as_str(),
            coverage: "-",
            file: &s.file,
            line: s.line,
            original: &s.original,
            replacement: &s.replacement,
        }
    }
}

/// One Markdown table of mutant rows (15, the rest folded), under `heading`.
fn push_markdown_rows(md: &mut String, rows: &[MdRow], heading: &str, more: &str) {
    if !rows.is_empty() {
        md.push_str(&format!("{heading}\n\n"));
        md.push_str(
            "| Impact | Kind | Coverage | Location | Broken code |\n|---|---|---|---|---|\n",
        );
        for s in rows.iter().take(15) {
            let orig = s.original.replace('|', "\\|").replace('`', "'");
            md.push_str(&format!(
                "| **{}** | `{}` | {} | `{}:{}` | `{}` |\n",
                s.impact.label(),
                s.kind,
                s.coverage,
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
                    s.kind,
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
    let not_run = report.not_run.len();
    let status_badge = if !report.gate_passed {
        "FAIL"
    } else if report.dry_run {
        "DRY-RUN"
    } else {
        match report.score_pct {
            None if report.unviable > 0 || not_run > 0 => "WARN",
            None if report.hollow_findings.is_empty() => "N/A",
            Some(_) if report.fail_under.is_some() => "PASS",
            Some(score) if score >= 80.0 && report.hollow_findings.is_empty() => "PASS",
            _ => "WARN",
        }
    };
    let issues = plural(
        report.hollow_findings.len(),
        "hollow/tampering issue",
        "hollow/tampering issues",
    );
    let runtime = if report.cache_hit {
        "cached result".to_string()
    } else {
        format!("{:.2}s", report.total_ms as f64 / 1000.0)
    };

    let mut md = String::new();
    if report.dry_run {
        let planned = report.candidates.as_deref().unwrap_or_default();
        md.push_str(&format!(
            "## brakecheck · `{status_badge}` · **{}** (`{}`)\n\n",
            candidates_label(report.total_candidates),
            report.diff_range
        ));
        md.push_str(&format!(
            "Dry run: no tests ran and no files were modified. {} of {} selected · **{issues}**\n\n",
            planned.len(),
            candidates_label(report.total_candidates),
        ));
    } else if report.tested == 0 && report.unviable > 0 {
        let not_run_head = if not_run > 0 {
            format!(", {not_run} not run")
        } else {
            String::new()
        };
        md.push_str(&format!(
            "## brakecheck · `{status_badge}` · **0 tested ({} unviable{not_run_head})** (`{}`)\n\n",
            report.unviable, report.diff_range
        ));
        let who = if not_run > 0 {
            format!(
                "**{}** quarantined as unviable and **{not_run}** not run",
                plural(report.unviable, "candidate mutant", "candidate mutants")
            )
        } else if report.unviable == 1 {
            "The only candidate mutant failed instrumentation or baseline and was quarantined as unviable".to_string()
        } else {
            format!(
                "All **{} candidate mutants** failed instrumentation or baseline and were quarantined as unviable",
                report.unviable
            )
        };
        md.push_str(&format!(
            "{who} (`{}`). No mutations were verified.\n\n",
            report.runner
        ));
    } else if report.tested == 0 && not_run > 0 {
        md.push_str(&format!(
            "## brakecheck · `{status_badge}` · **0 tested ({not_run} not run)** (`{}`)\n\n",
            report.diff_range
        ));
        md.push_str(&format!(
            "No mutants were tested · **{not_run}** not run · **{issues}** · **{runtime}** (`{}`)\n\n",
            report.runner
        ));
    } else if let Some(score) = report.score_pct {
        md.push_str(&format!(
            "## brakecheck · `{status_badge}` · **{score:.1}%** (`{}`)\n\n",
            report.diff_range
        ));
        let filled = ((score / 5.0).round() as usize).min(20);
        let bar = format!("{}{}", "█".repeat(filled), "░".repeat(20 - filled));
        let uncov_str = if report.uncovered_count > 0 {
            format!(" ({} uncovered)", report.uncovered_count)
        } else {
            String::new()
        };
        let not_run_str = if not_run > 0 {
            format!(" · **{not_run}** not run")
        } else {
            String::new()
        };
        let timeout_str = if report.timed_out > 0 {
            format!(" · **{}** timed out", report.timed_out)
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
            "`{bar}` **{}/{}** mutants killed · **{}** survived{uncov_str}{timeout_str}{not_run_str}{unviable_str}{accepted_str} · **{issues}** · **{runtime}** (`{}`)\n\n",
            report.killed,
            report.tested,
            report.survived_count,
            report.runner
        ));
    } else {
        md.push_str(&format!(
            "## brakecheck · `{status_badge}` · No mutable logic in `{}`\n\n",
            report.diff_range
        ));
    }

    if let Some(min) = report.fail_under {
        let score_context = if report.score_pct.is_none() {
            " (no mutation score)"
        } else {
            ""
        };
        md.push_str(&format!(
            "Mutation score threshold **{min}%**{score_context}.\n\n"
        ));
    }

    if let Some(sel) = report.selection.filter(|s| s.capped()) {
        md.push_str(&format!("Sample: {}\n\n", sel.format_line()));
    }

    for w in &report.warnings {
        md.push_str(&format!("> **Warning:** {w}\n\n"));
    }

    let planned: Vec<MdRow> = report
        .candidates
        .iter()
        .flatten()
        .map(MdRow::planned)
        .collect();
    push_markdown_rows(
        &mut md,
        &planned,
        "### Planned mutants (dry run, not tested)",
        "planned mutants",
    );
    let survivors: Vec<MdRow> = report.survivors.iter().map(MdRow::outcome).collect();
    push_markdown_rows(
        &mut md,
        &survivors,
        "### Surviving mutations (tests stayed green)",
        "surviving mutations",
    );
    let skipped: Vec<MdRow> = report.not_run.iter().map(MdRow::outcome).collect();
    let timed_out: Vec<MdRow> = report
        .timed_out_mutants
        .iter()
        .map(MdRow::outcome)
        .collect();
    push_markdown_rows(
        &mut md,
        &timed_out,
        "### Timed-out mutations (no kill credit)",
        "timed-out mutations",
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
                "| **{}** | `{}`{} | `{}:{}` | {} |\n",
                h.severity.label(),
                h.kind.as_str(),
                md_finding_key(h),
                h.file,
                h.line,
                h.detail.replace('|', "\\|")
            ));
        }
    }

    if !report.accepted_findings.is_empty() {
        md.push_str(&format!(
            "\n### Accepted findings ({})\n\nTests this change touched that `.brakecheck-accept.toml` accepts:\n\n",
            report.accepted_findings.len()
        ));
        push_accepted_markdown(&mut md, &report.accepted_findings);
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
        "  {}   {}, {}, {} lines ({}ms)\n",
        c_dim("scan", color),
        plural(report.files_scanned, "test file", "test files"),
        plural(report.tests_scanned, "test", "tests"),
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
                "  {}  {:<22} {}:{} \"{}\"{}\n        {}\n",
                sev,
                c_dim(h.kind.as_str(), color),
                c_bold(&h.file, color),
                h.line,
                h.test_name,
                finding_key_suffix(h, color),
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

    if report.accepted_count > 0 {
        out.push_str(&format!(
            "\n  {} {} accepted in .brakecheck-accept.toml{}\n",
            c_dim("accepted", color),
            report.accepted_count,
            if show_all { ":" } else { " (--all lists them)" }
        ));
        if show_all {
            push_accepted_terminal(&mut out, &report.accepted_findings, color);
        }
    }
    for e in &report.unused_accepts {
        out.push_str(&format!(
            "  {} {}\n",
            c_yellow_bold("warning:", color),
            unused_accept_text(e)
        ));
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
                "\n{} Audit gate failed (health {:.1}%, {}).\n",
                c_red_bold("FAIL", color),
                report.health_score_pct,
                plural(report.high_count, "high finding", "high findings")
            ));
        }
    }

    out
}

pub fn render_audit_json(report: &AuditReport) -> String {
    serde_json::to_string_pretty(report).unwrap_or_else(|_| "{}".to_string())
}

fn unused_accept_text(e: &crate::config::AcceptedFindingEntry) -> String {
    let mut parts = Vec::new();
    for v in [&e.kind, &e.file, &e.test].into_iter().flatten() {
        if !v.trim().is_empty() {
            parts.push(v.trim().to_string());
        }
    }
    let what = if parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", parts.join(", "))
    };
    format!(
        "accept_finding entry [{}]{what} in .brakecheck-accept.toml matched no finding",
        e.key.trim()
    )
}

pub fn render_audit_markdown(report: &AuditReport) -> String {
    render_audit_markdown_all(report, false)
}

/// Markdown audit report; `show_all` also lists the accepted findings with their reasons.
pub fn render_audit_markdown_all(report: &AuditReport, show_all: bool) -> String {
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
        "Scanned **{}** {} (**{}** {}) in **{}ms** · **{}** high · **{}** medium · **{}** low\n\n",
        report.files_scanned,
        if report.files_scanned == 1 {
            "test file"
        } else {
            "test files"
        },
        report.tests_scanned,
        if report.tests_scanned == 1 {
            "test"
        } else {
            "tests"
        },
        report.total_ms,
        report.high_count,
        report.medium_count,
        report.low_count
    ));
    if !report.findings.is_empty() {
        md.push_str("| Severity | Issue | Location | Test | Detail |\n|---|---|---|---|---|\n");
        for h in report.findings.iter().take(50) {
            md.push_str(&format!(
                "| **{}** | `{}`{} | `{}:{}` | `{}` | {} |\n",
                h.severity.label(),
                h.kind.as_str(),
                md_finding_key(h),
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
    if report.accepted_count > 0 {
        md.push_str(&format!(
            "\n{} accepted in `.brakecheck-accept.toml`{}\n",
            report.accepted_count,
            if show_all { ":\n" } else { "." }
        ));
        if show_all {
            push_accepted_markdown(&mut md, &report.accepted_findings);
        }
    }
    for e in &report.unused_accepts {
        md.push_str(&format!("\n> **Warning:** {}\n", unused_accept_text(e)));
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
            accepted_findings: Vec::new(),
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
    fn dry_run_lists_candidates_only_and_has_no_score() {
        let planned = vec![
            outcome(1, MutantStatus::Survived),
            outcome(2, MutantStatus::Survived),
        ];
        let r = build(planned, true, Some(80.0), capped());
        assert_eq!(r.score_pct, None);
        let v = serde_json::to_value(&r).unwrap();
        assert!(v["score_pct"].is_null(), "{v}");
        assert_eq!(v["dry_run"], true);
        for field in [
            "tested",
            "killed",
            "survived_count",
            "uncovered_count",
            "not_run_count",
        ] {
            assert_eq!(v[field], 0, "{field}: {v}");
        }
        assert_eq!(v["survivors"], serde_json::json!([]), "{v}");
        assert_eq!(v["not_run"], serde_json::json!([]), "{v}");
        assert_eq!(v["total_candidates"], 9, "{v}");
        // Only the hollow-test gate applies on a dry run.
        assert!(r.gate_passed);
        let keys: Vec<&str> = v["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["key"].as_str().unwrap())
            .collect();
        assert_eq!(keys, ["k0000001", "k0000002"]);

        let md = render_markdown(&r);
        assert!(
            md.contains("## brakecheck · `DRY-RUN` · **9 candidates**"),
            "{md}"
        );
        assert!(md.contains("Dry run: no tests ran"), "{md}");
        assert!(
            md.contains("### Planned mutants (dry run, not tested)"),
            "{md}"
        );
        assert!(md.contains("| `calc.py:2` |"), "{md}");
        assert!(
            md.contains("Mutation score threshold **80%** (no mutation score)."),
            "{md}"
        );
        for wrong in ["killed", "survived", "Surviving", "**100.0%**", "**0.0%**"] {
            assert!(!md.contains(wrong), "{wrong}: {md}");
        }
        assert!(
            md.contains("Sample: picked 2 of 7 critical, 0 of 2 high (--max-mutants 2,"),
            "{md}"
        );
        let text = render_terminal(&r, false, false);
        assert!(
            text.contains("9 candidates -> 2 selected (dry-run"),
            "{text}"
        );
        assert!(text.contains("PLANNED MUTANTS (2)"), "{text}");
        assert!(text.contains("calc.py:1 [k0000001]"), "{text}");
        assert!(
            text.contains("PASS Dry run: no tests ran, so the 80.0% gate was not checked."),
            "{text}"
        );
        assert!(!text.contains("100.0%"), "{text}");
        // Nothing survived, so nothing is reported as surviving.
        let sarif: serde_json::Value = serde_json::from_str(&render_sarif(&r)).unwrap();
        assert_eq!(
            sarif["runs"][0]["results"],
            serde_json::json!([]),
            "{sarif}"
        );
        assert_eq!(render_github_annotations(&r), "");
    }

    #[test]
    fn a_dry_run_gate_fails_only_on_a_high_hollow_finding() {
        let finding = HollowFinding {
            key: None,
            file: "tests/test_calc.py".into(),
            line: 3,
            test_name: "test_x".into(),
            severity: FindingSeverity::High,
            kind: crate::hollow::FindingKind::ZeroAssertions,
            detail: "no assertions".into(),
            hint: String::new(),
        };
        let input_report = |fail_on_hollow: bool| {
            RunReport::build(ReportInput {
                repo: "demo".into(),
                diff_range: "main...HEAD".into(),
                runner: "pytest".into(),
                source_files: 1,
                test_files: 1,
                benchmark_files_skipped: 0,
                tests_audited: 1,
                total_candidates: 1,
                accepted_count: 0,
                selection: None,
                outcomes: vec![outcome(1, MutantStatus::Survived)],
                hollow_findings: vec![finding.clone()],
                accepted_findings: Vec::new(),
                warnings: Vec::new(),
                baseline_ms: 0,
                total_ms: 0,
                workers: 1,
                fail_under: Some(80.0),
                fail_on_hollow,
                dry_run: true,
                cache_hit: false,
            })
        };
        assert!(input_report(false).gate_passed);
        let r = input_report(true);
        assert!(!r.gate_passed);
        let text = render_terminal(&r, false, false);
        assert!(
            text.contains(
                "FAIL Gate failed (nothing was tested; a high severity test integrity finding failed it)."
            ),
            "{text}"
        );
        assert!(text.contains("TEST INTEGRITY (1 issue)"), "{text}");
        assert!(
            text.contains("  diff   1 source file, 1 test file\n"),
            "{text}"
        );
        assert!(render_markdown(&r).contains("**1 hollow/tampering issue**"));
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
        assert_eq!(r.score_pct, Some(50.0));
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
        assert!(md.contains("`PASS` · **50.0%** (`main...HEAD`)"), "{md}");
        assert!(md.contains("Mutation score threshold **50%**."), "{md}");
        assert!(md.contains("**0.00s**"), "{md}");
        assert!(!md.contains("cached result"), "{md}");
        assert!(!md.contains("DRY-RUN"), "{md}");

        let mut cached = r;
        cached.cache_hit = true;
        let md = render_markdown(&cached);
        assert!(md.contains("**cached result**"), "{md}");
        assert!(!md.contains("0.00s"), "{md}");

        let above_score = build(
            vec![
                outcome(1, MutantStatus::Killed),
                outcome(2, MutantStatus::Survived),
            ],
            false,
            Some(50.04),
            None,
        );
        let md = render_markdown(&above_score);
        assert!(md.contains("`FAIL` · **50.0%**"), "{md}");
        assert!(md.contains("Mutation score threshold **50.04%**."), "{md}");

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
    fn timeouts_stay_in_the_denominator_and_are_reported_separately() {
        let mut timeout = outcome(2, MutantStatus::Timeout);
        timeout.covered = Some(true);
        timeout.failure_line = Some("timed out after 4000 ms".into());
        let r = build(
            vec![outcome(1, MutantStatus::Killed), timeout],
            false,
            Some(60.0),
            None,
        );
        assert_eq!(
            (r.tested, r.killed, r.timed_out, r.score_pct),
            (2, 1, 1, Some(50.0))
        );
        assert!(!r.gate_passed);
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(json["killed_mutants"].as_array().unwrap().len(), 1);
        assert_eq!(json["timed_out_mutants"][0]["status"], "timeout");
        assert_eq!(
            json["timed_out_mutants"][0]["failure_line"],
            "timed out after 4000 ms"
        );
        let terminal = render_terminal(&r, false, false);
        assert!(
            terminal.contains("1/2 killed, 0 survived, 1 timed out"),
            "{terminal}"
        );
        assert!(terminal.contains("timed out after 4000 ms"), "{terminal}");
        assert!(!terminal.contains("covered, unasserted"), "{terminal}");
        let markdown = render_markdown(&r);
        assert!(markdown.contains("`FAIL` · **50.0%**"), "{markdown}");
        assert!(
            markdown.contains("Mutation score threshold **60%**."),
            "{markdown}"
        );
        assert!(markdown.contains("**1** timed out"), "{markdown}");
        assert!(
            markdown.contains("### Timed-out mutations (no kill credit)"),
            "{markdown}"
        );
        assert_eq!(render_github_annotations(&r), "");
    }

    #[test]
    fn mutants_the_wrong_tree_check_ruled_out_read_as_not_run() {
        let not_run = |id| {
            let mut o = outcome(id, MutantStatus::Survived);
            o.covered = Some(false);
            o.ran = Some(false);
            o.hint = "Add a test exercising the guard at calc.py:2 so removing it fails.".into();
            o.nearest_test = Some("tests/test_calc.py".into());
            o
        };
        let r = build(vec![not_run(1), not_run(2), not_run(3)], false, None, None);
        assert!(r.not_run.iter().all(|o| o.nearest_test.is_none()));
        assert!(!render_terminal(&r, false, false).contains("tests/test_calc.py"));
        assert_eq!(
            (r.tested, r.survived_count, r.killed, r.uncovered_count),
            (0, 0, 0, 0)
        );
        assert_eq!((r.not_run_count, r.score_pct), (3, None));
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["survivors"], serde_json::json!([]), "{v}");
        assert!(v["score_pct"].is_null(), "{v}");
        assert_eq!(v["not_run_count"], 3, "{v}");
        let row = &v["not_run"][0];
        assert_eq!(row["status"], "not_run", "{v}");
        assert_eq!(row["ran"], false, "{v}");
        assert!(row["covered"].is_null(), "{v}");
        assert_eq!(row["key"], "k0000001", "{v}");
        let hint = row["hint"].as_str().unwrap();
        assert!(
            hint.contains("Not run") && hint.contains("warnings"),
            "{hint}"
        );
        assert!(!hint.contains("Add a test"), "{hint}");
        // The report reads back: `not_run` rows keep their in-memory status.
        let back: RunReport = serde_json::from_value(v.clone()).unwrap();
        assert_eq!(back.not_run.len(), 3);
        assert_eq!(back.not_run[0].status, MutantStatus::Survived);
        assert_eq!(back.not_run[0].ran, Some(false));
        assert_eq!(serde_json::to_value(&back).unwrap(), v);

        let text = render_terminal(&r, false, false);
        assert!(
            text.contains("9 candidates -> 0 tested, 3 not run ("),
            "{text}"
        );
        assert!(text.contains("score  N/A (0 tested, 3 not run)"), "{text}");
        assert!(text.contains("NOT RUN (3)"), "{text}");
        assert!(!text.contains("No executable logic"), "{text}");
        assert!(!text.contains("SURVIVED"), "{text}");
        assert!(!text.contains("stayed green"), "{text}");
        assert!(!text.contains("[not covered]"), "{text}");
        let md = render_markdown(&r);
        assert!(
            md.contains("## brakecheck · `WARN` · **0 tested (3 not run)** (`main...HEAD`)"),
            "{md}"
        );
        assert!(
            md.contains("No mutants were tested · **3** not run"),
            "{md}"
        );
        assert!(!md.contains("No mutable logic"), "{md}");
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
        // A mutant that never ran did not survive anything.
        let sarif: serde_json::Value = serde_json::from_str(&render_sarif(&r)).unwrap();
        assert_eq!(
            sarif["runs"][0]["results"],
            serde_json::json!([]),
            "{sarif}"
        );
        assert_eq!(render_github_annotations(&r), "");

        // Next to mutants that did run, each group gets its own heading, and the score counts
        // only the mutants that ran.
        let mut survivor = outcome(5, MutantStatus::Survived);
        survivor.covered = Some(false);
        let r = build(
            vec![outcome(4, MutantStatus::Killed), survivor, not_run(6)],
            false,
            None,
            None,
        );
        assert_eq!(r.score_pct, Some(50.0));
        assert_eq!(
            (
                r.tested,
                r.survived_count,
                r.uncovered_count,
                r.not_run_count
            ),
            (2, 1, 1, 1)
        );
        let text = render_terminal(&r, false, false);
        assert!(
            text.contains("-> 2 scored (1 uncovered), 1 not run ("),
            "{text}"
        );
        assert!(
            text.contains("50.0% (1/2 killed, 1 survived (1 uncovered), 1 not run)"),
            "{text}"
        );
        assert!(text.contains("SURVIVED (1)"), "{text}");
        assert!(text.contains("NOT RUN (1)"), "{text}");
        let md = render_markdown(&r);
        assert!(md.contains("· **50.0%** (`main...HEAD`)"), "{md}");
        assert!(
            md.contains("**1/2** mutants killed · **1** survived (1 uncovered) · **1** not run"),
            "{md}"
        );
        assert!(
            md.contains("### Surviving mutations (tests stayed green)"),
            "{md}"
        );
        assert!(md.contains("### Not run ("), "{md}");
        let sarif: serde_json::Value = serde_json::from_str(&render_sarif(&r)).unwrap();
        assert_eq!(sarif["runs"][0]["results"].as_array().unwrap().len(), 1);
        assert_eq!(render_github_annotations(&r).lines().count(), 1);
        assert!(render_github_annotations(&r).contains("calc.py,line=5"));
    }

    #[test]
    fn accepted_findings_are_listed_when_nothing_else_is_reported() {
        // A change that only edits an accepted test: no mutants, no findings left. The
        // accepted test must still show, with its reason.
        let mut r = build(Vec::new(), false, None, None);
        r.accepted_findings
            .push(crate::hollow::AcceptedHollowFinding {
                finding: HollowFinding {
                    key: Some("1a2b3c4d".into()),
                    file: "tests/test_jobs.py".into(),
                    line: 9,
                    test_name: "test_other".into(),
                    severity: FindingSeverity::High,
                    kind: crate::hollow::FindingKind::ZeroAssertions,
                    detail: "Test executes code with 0 assertions.".into(),
                    hint: String::new(),
                },
                reason: "smoke test of the runner".into(),
            });
        let text = render_terminal(&r, false, false);
        assert!(text.contains("ACCEPTED FINDINGS (1)"), "{text}");
        assert!(text.contains("smoke test of the runner"), "{text}");
        assert!(text.contains("test_other"), "{text}");
        let md = render_markdown(&r);
        assert!(md.contains("smoke test of the runner"), "{md}");
    }

    #[test]
    fn score_edge_cases() {
        let r = build(
            vec![outcome(1, MutantStatus::CompileError)],
            false,
            None,
            None,
        );
        assert_eq!(r.score_pct, None, "all unviable");
        assert!(r.gate_passed, "no gate set");
        let text = render_terminal(&r, false, false);
        assert!(
            text.contains("score  N/A (0 tested, 1 unviable - all mutants quarantined)"),
            "{text}"
        );
        assert!(
            text.contains("WARN The only candidate mutant failed instrumentation/baseline and was quarantined; no mutations were verified."),
            "{text}"
        );
        // No baseline was timed for a run where every mutant was quarantined.
        assert!(text.contains("  time   0.00s total (1 worker)"), "{text}");
        assert!(!text.contains("0.0%"), "{text}");
        let md = render_markdown(&r);
        assert!(md.contains("**0 tested (1 unviable)**"), "{md}");
        assert!(
            md.contains("The only candidate mutant failed instrumentation or baseline"),
            "{md}"
        );
        let r = build(
            vec![
                outcome(1, MutantStatus::CompileError),
                outcome(2, MutantStatus::CompileError),
            ],
            false,
            None,
            None,
        );
        assert!(render_terminal(&r, false, false).contains("WARN All 2 candidate mutants failed"));
        let md = render_markdown(&r);
        assert!(md.contains("All **2 candidate mutants** failed"), "{md}");
        assert!(!md.contains("0.0%") && !md.contains("█"), "{md}");

        // No candidates: 0.7.1 scored this 100.0, so every bar up to 100 passes and no other.
        assert!(build(Vec::new(), false, Some(100.0), None).gate_passed);
        assert!(!build(Vec::new(), false, Some(100.1), None).gate_passed);
        assert!(!build(Vec::new(), false, Some(f64::NAN), None).gate_passed);
        let r = build(Vec::new(), false, Some(80.0), None);
        assert_eq!(r.score_pct, None, "nothing to test");
        assert!(r.gate_passed, "no candidates passes the gate");
        let text = render_terminal(&r, false, false);
        assert!(text.contains("No executable logic changes found"), "{text}");
        assert!(
            text.contains("score  N/A (no executable logic mutations tested)"),
            "{text}"
        );
        let mut r = r;
        r.hollow_findings.push(HollowFinding {
            key: None,
            file: "tests/test_calc.py".into(),
            line: 3,
            test_name: "test_x".into(),
            severity: FindingSeverity::Low,
            kind: crate::hollow::FindingKind::WeakAssertionsOnly,
            detail: "weak".into(),
            hint: String::new(),
        });
        let text = render_terminal(&r, false, false);
        assert!(
            text.contains("PASS No mutants to test, so the 80.0% gate was not checked."),
            "{text}"
        );
        assert!(render_markdown(&r).contains("No mutable logic in `main...HEAD`"));
    }

    fn not_run_outcome(id: usize) -> MutantOutcome {
        let mut o = outcome(id, MutantStatus::Survived);
        o.ran = Some(false);
        o
    }

    #[test]
    fn the_gate_fails_when_nothing_was_tested() {
        // 0.7.1 scored this 0.0% and `--fail-under 0` passed it.
        let r = build(vec![not_run_outcome(1)], false, Some(0.0), None);
        assert!(!r.gate_passed);
        let text = render_terminal(&r, false, false);
        assert!(
            text.contains("FAIL Gate failed (nothing was tested, threshold 0.0%)."),
            "{text}"
        );
        assert!(build(vec![not_run_outcome(1)], false, None, None).gate_passed);
        let r = build(
            vec![outcome(1, MutantStatus::CompileError)],
            false,
            Some(0.0),
            None,
        );
        assert!(!r.gate_passed, "all unviable");
        assert!(render_markdown(&r).contains("`FAIL`"));
    }

    #[test]
    fn the_gate_fails_when_unjudged_mutants_outnumber_tested_ones() {
        // 1 killed, 2 unviable, 3 not run: 100% over the one tested mutant is not enough.
        let mut rows = vec![
            outcome(1, MutantStatus::Killed),
            outcome(2, MutantStatus::CompileError),
            outcome(3, MutantStatus::CompileError),
        ];
        rows.extend((4..=6).map(not_run_outcome));
        let r = build(rows.clone(), false, Some(20.0), None);
        assert_eq!(r.score_pct, Some(100.0));
        assert!(!r.gate_passed);
        assert_eq!(
            r.warnings,
            [
                "2 of 6 candidate mutants were quarantined as unviable and 3 were not run; score only reflects 1 tested mutant."
            ]
        );
        let text = render_terminal(&r, false, false);
        assert!(
            text.contains(
                "FAIL Gate failed (score 100.0% rests on 1 of 6 mutants; the rest got no verdict)."
            ),
            "{text}"
        );
        assert!(build(rows, false, None, None).gate_passed, "no gate set");

        // Unviable only, as in 0.7.1.
        let r = build(
            vec![
                outcome(1, MutantStatus::Killed),
                outcome(2, MutantStatus::CompileError),
                outcome(3, MutantStatus::CompileError),
            ],
            false,
            Some(20.0),
            None,
        );
        assert!(!r.gate_passed);
        assert_eq!(
            r.warnings,
            [
                "2 of 3 candidate mutants were quarantined as unviable; score only reflects 1 tested mutant."
            ]
        );
        let r = build(
            vec![
                outcome(1, MutantStatus::Killed),
                outcome(2, MutantStatus::Survived),
                not_run_outcome(3),
                not_run_outcome(4),
                not_run_outcome(5),
            ],
            false,
            Some(20.0),
            None,
        );
        assert!(!r.gate_passed);
        assert_eq!(
            r.warnings,
            ["3 of 5 candidate mutants were not run; score only reflects 2 tested mutants."]
        );

        // Not-run mutants are not survivors: 1 killed, 1 survived, 1 not run is 50%, where
        // 0.7.1 counted 1 of 3 and failed a 40% gate.
        let r = build(
            vec![
                outcome(1, MutantStatus::Killed),
                outcome(2, MutantStatus::Survived),
                not_run_outcome(3),
            ],
            false,
            Some(40.0),
            None,
        );
        assert_eq!(r.score_pct, Some(50.0));
        assert!(r.gate_passed);

        // As many unjudged as tested: the score decides.
        let both = |fail_under| {
            build(
                vec![
                    outcome(1, MutantStatus::Killed),
                    outcome(2, MutantStatus::Survived),
                    outcome(3, MutantStatus::CompileError),
                    not_run_outcome(4),
                ],
                false,
                Some(fail_under),
                None,
            )
        };
        assert!(both(50.0).gate_passed, "a score equal to the gate passes");
        assert!(both(50.0).warnings.is_empty());
        assert!(!both(50.1).gate_passed);
        let text = render_terminal(&both(50.1), false, false);
        assert!(
            text.contains("FAIL Gate failed (score 50.0%, threshold 50.1%)."),
            "{text}"
        );
        assert!(text.contains(", 1 not run, 1 unviable skipped)"), "{text}");
    }

    #[test]
    fn tested_none_with_both_unviable_and_not_run_names_both() {
        let r = build(
            vec![outcome(1, MutantStatus::CompileError), not_run_outcome(2)],
            false,
            None,
            None,
        );
        let text = render_terminal(&r, false, false);
        assert!(
            text.contains("score  N/A (0 tested, 1 unviable, 1 not run)"),
            "{text}"
        );
        assert!(
            text.contains("WARN 1 candidate mutant quarantined as unviable and 1 not run; no mutations were verified."),
            "{text}"
        );
        assert!(text.contains("NOT RUN (1)"), "{text}");
        let md = render_markdown(&r);
        assert!(md.contains("**0 tested (1 unviable, 1 not run)**"), "{md}");
        assert!(md.contains("### Not run ("), "{md}");
    }
}
