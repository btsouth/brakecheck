use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LanguageId {
    TypeScript,
    Tsx,
    JavaScript,
    Jsx,
    Python,
    Go,
    Rust,
}

impl LanguageId {
    pub fn from_path(rel_path: &str) -> Option<Self> {
        let lower = rel_path.to_ascii_lowercase();
        if lower.ends_with(".d.ts") || lower.ends_with(".d.mts") || lower.ends_with(".d.cts") {
            return None;
        }
        if lower.ends_with(".ts") || lower.ends_with(".mts") || lower.ends_with(".cts") {
            Some(Self::TypeScript)
        } else if lower.ends_with(".tsx") {
            Some(Self::Tsx)
        } else if lower.ends_with(".js") || lower.ends_with(".mjs") || lower.ends_with(".cjs") {
            Some(Self::JavaScript)
        } else if lower.ends_with(".jsx") {
            Some(Self::Jsx)
        } else if lower.ends_with(".py") {
            Some(Self::Python)
        } else if lower.ends_with(".go") {
            Some(Self::Go)
        } else if lower.ends_with(".rs") {
            Some(Self::Rust)
        } else {
            None
        }
    }

    pub fn family(self) -> &'static str {
        match self {
            Self::TypeScript | Self::Tsx | Self::JavaScript | Self::Jsx => "js",
            Self::Python => "python",
            Self::Go => "go",
            Self::Rust => "rust",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Impact {
    Critical = 1,
    High = 2,
    Medium = 3,
    Low = 4,
}

impl Impact {
    pub fn label(self) -> &'static str {
        match self {
            Self::Critical => "CRIT",
            Self::High => "HIGH",
            Self::Medium => "MED",
            Self::Low => "LOW",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MutantKind {
    GuardDelete,
    ReturnCorrupt,
    CallDelete,
    BranchForceFalse,
    BranchForceTrue,
    BoundaryFlip,
    EqualityFlip,
    LogicFlip,
    BoolFlip,
    ArithmeticFlip,
    JsxPropFlip,
    MatchArmDrop,
}

impl MutantKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::GuardDelete => "guard-delete",
            Self::ReturnCorrupt => "return-corrupt",
            Self::CallDelete => "call-delete",
            Self::BranchForceFalse => "branch-false",
            Self::BranchForceTrue => "branch-true",
            Self::BoundaryFlip => "boundary-flip",
            Self::EqualityFlip => "equality-flip",
            Self::LogicFlip => "logic-flip",
            Self::BoolFlip => "bool-flip",
            Self::ArithmeticFlip => "arithmetic-flip",
            Self::JsxPropFlip => "jsx-prop-flip",
            Self::MatchArmDrop => "match-arm-drop",
        }
    }
}

/// How the schemata injector wraps this byte span inside the source file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WrapMode {
    /// Replace an expression span with a conditional choosing replacement when active.
    Expr,
    /// Wrap a statement span so it is skipped when active.
    StmtSkip,
    /// Wrap a statement span so its body executes with an alternative replacement when active.
    StmtReplace,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Mutant {
    pub id: usize,
    #[serde(default)]
    pub key: String,
    pub file: String,
    pub language: LanguageId,
    pub line: usize,
    pub column: usize,
    pub start_byte: usize,
    pub end_byte: usize,
    pub kind: MutantKind,
    pub impact: Impact,
    pub wrap_mode: WrapMode,
    /// Clean original source text (captured BEFORE schemata instrumentation).
    pub original: String,
    /// Mutated code replacement used for instrumentation.
    pub replacement: String,
    /// Human-readable short display of the mutation.
    pub display_replacement: String,
    /// Actionable remediation hint for coding agents / humans.
    pub hint: String,
}

impl Mutant {
    /// Deterministic 8-hex-char stable identifier derived from file, kind, original, replacement,
    /// and occurrence index within the file (stable across line edits above this mutant).
    pub fn compute_key_with_occurrence(&self, occurrence_idx: usize) -> String {
        let mut h = Sha256::new();
        h.update(self.file.as_bytes());
        h.update(b"\0");
        h.update(self.kind.as_str().as_bytes());
        h.update(b"\0");
        h.update(self.original.as_bytes());
        h.update(b"\0");
        h.update(self.replacement.as_bytes());
        h.update(b"\0");
        h.update(occurrence_idx.to_le_bytes());
        let d = h.finalize();
        format!("{:02x}{:02x}{:02x}{:02x}", d[0], d[1], d[2], d[3])
    }

    pub fn compute_key(&self) -> String {
        self.compute_key_with_occurrence(0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MutantStatus {
    Killed,
    Survived,
    Timeout,
    CompileError,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MutantOutcome {
    pub id: usize,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key: String,
    pub file: String,
    pub line: usize,
    pub column: usize,
    pub kind: MutantKind,
    pub impact: Impact,
    pub original: String,
    pub replacement: String,
    pub hint: String,
    pub status: MutantStatus,
    pub duration_ms: u64,
    /// Whether the baseline test run executed this mutant site (`Some(false)` = uncovered code).
    /// `None` (always serialized as `null`) = no site in this file was observed by the baseline
    /// probe, so coverage is unknown.
    #[serde(default)]
    pub covered: Option<bool>,
    /// Test file in the same package whose name matches this source file by convention, if one
    /// exists. Filled for survivors; on a kill it is the file of `failed_test` when that id names
    /// one. `null` otherwise.
    #[serde(default)]
    pub nearest_test: Option<String>,
    /// The test that failed with this mutant active, as the runner printed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_test: Option<String>,
    /// First failure line of the run that killed this mutant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_line: Option<String>,
    /// Set on kills that were rechecked: every kill from a parallel run, and at one worker a
    /// kill that followed a failed run where the failing test can be rerun alone. `true` when
    /// the failure was reproduced with nothing else running, right after a clean run of the same
    /// test or command passed; `false` when the rerun could not start and the kill stands
    /// unchecked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed: Option<bool>,
    /// Set on a survivor that failed once while other mutants were running and then passed
    /// when rerun alone: the failure that did not reproduce.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unreproduced_failure: Option<String>,
    /// `false` on a mutant that was not run: a custom `--cmd` still passed with its file made
    /// unparseable (the command tests another tree), or in isolated mode its file is reached
    /// through a linked folder and instrumenting it would write into the real file. Absent on
    /// every other entry. The report lists such a mutant under `not_run` (with `status: "not_run"`),
    /// not under `survivors`, and does not count it in `tested` or `survived_count`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ran: Option<bool>,
    /// The file of the test that failed, when the runner prints it apart from the test's name
    /// (Vitest, Jest). `failed_test` keeps what the runner printed first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_test_file: Option<String>,
    /// The failing test's names in `failed_test_file`, outermost `describe` first, for running
    /// that one test again. Not part of the report.
    #[serde(skip)]
    pub failed_test_names: Vec<String>,
}

impl MutantOutcome {
    pub fn new(m: &Mutant, status: MutantStatus, duration_ms: u64) -> Self {
        Self {
            id: m.id,
            key: m.key.clone(),
            file: m.file.clone(),
            line: m.line,
            column: m.column,
            kind: m.kind,
            impact: m.impact,
            original: m.original.clone(),
            replacement: m.display_replacement.clone(),
            hint: m.hint.clone(),
            status,
            duration_ms,
            covered: None,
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
}

/// A mutant listed in `candidates` on `--dry-run`: no tests ran, so it carries no verdict.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlannedMutant {
    pub id: usize,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key: String,
    pub file: String,
    pub line: usize,
    pub column: usize,
    pub kind: MutantKind,
    pub impact: Impact,
    pub original: String,
    pub replacement: String,
    pub hint: String,
    #[serde(default)]
    pub nearest_test: Option<String>,
}

impl From<&MutantOutcome> for PlannedMutant {
    fn from(o: &MutantOutcome) -> Self {
        Self {
            id: o.id,
            key: o.key.clone(),
            file: o.file.clone(),
            line: o.line,
            column: o.column,
            kind: o.kind,
            impact: o.impact,
            original: o.original.clone(),
            replacement: o.replacement.clone(),
            hint: o.hint.clone(),
            nearest_test: o.nearest_test.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImpactCounts {
    pub critical: usize,
    pub high: usize,
    pub medium: usize,
    pub low: usize,
}

impl ImpactCounts {
    fn count<'a>(mutants: impl IntoIterator<Item = &'a Mutant>) -> Self {
        let mut c = Self::default();
        for m in mutants {
            match m.impact {
                Impact::Critical => c.critical += 1,
                Impact::High => c.high += 1,
                Impact::Medium => c.medium += 1,
                Impact::Low => c.low += 1,
            }
        }
        c
    }

    fn total(&self) -> usize {
        self.critical + self.high + self.medium + self.low
    }
}

/// How the run's mutants were picked from the deduplicated candidates (`available`).
/// Selection takes every `critical` mutant before any `high`, then `medium`, then `low`,
/// round-robin across files, until `max_mutants` (0 = no cap) is reached.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SelectionSummary {
    pub available: ImpactCounts,
    pub selected: ImpactCounts,
    pub max_mutants: usize,
}

impl SelectionSummary {
    /// True when the cap left some available mutants out of the run.
    pub fn capped(&self) -> bool {
        self.selected.total() < self.available.total()
    }

    /// One line such as `picked 100 of 645 critical, 0 of 1059 high (--max-mutants 100, ...)`.
    pub fn format_line(&self) -> String {
        let tiers = [
            ("critical", self.selected.critical, self.available.critical),
            ("high", self.selected.high, self.available.high),
            ("medium", self.selected.medium, self.available.medium),
            ("low", self.selected.low, self.available.low),
        ];
        let parts: Vec<String> = tiers
            .iter()
            .filter(|(_, _, avail)| *avail > 0)
            .map(|(name, sel, avail)| format!("{sel} of {avail} {name}"))
            .collect();
        format!(
            "picked {} (--max-mutants {}, highest impact first, round-robin across files)",
            parts.join(", "),
            self.max_mutants
        )
    }
}

pub fn clean_snippet(raw: &str, max_chars: usize) -> String {
    let collapsed: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() > max_chars {
        let truncated: String = collapsed
            .chars()
            .take(max_chars.saturating_sub(1))
            .collect();
        format!("{truncated}…")
    } else {
        collapsed
    }
}

/// Two mutants can coexist in a single-pass schemata file if:
/// 1. Their byte spans are completely disjoint, OR
/// 2. Both are `WrapMode::Expr` covering the EXACT same `(start_byte, end_byte)` (chained conditional!), OR
/// 3. One strictly encloses the other (`outer` is `StmtSkip` or `Expr`, `inner` is `Expr`) —
///    applied inner-first in `instrument_source` so boundary flips inside logic expressions and
///    guards all coexist cleanly!
fn can_coexist(a: &Mutant, b: &Mutant) -> bool {
    // Disjoint
    if a.end_byte <= b.start_byte || a.start_byte >= b.end_byte {
        return true;
    }
    // Identical Expr span -> chained in schemata (e.g., branch-false + branch-true + boundary-flip)
    if a.start_byte == b.start_byte
        && a.end_byte == b.end_byte
        && a.wrap_mode == WrapMode::Expr
        && b.wrap_mode == WrapMode::Expr
        && a.replacement != b.replacement
    {
        return true;
    }
    // Strictly nested (no partial crossing): outer is StmtSkip or Expr, inner is Expr
    let a_encloses_b = a.start_byte <= b.start_byte
        && a.end_byte >= b.end_byte
        && (a.start_byte < b.start_byte || a.end_byte > b.end_byte)
        && matches!(a.wrap_mode, WrapMode::StmtSkip | WrapMode::Expr)
        && b.wrap_mode == WrapMode::Expr;
    let b_encloses_a = b.start_byte <= a.start_byte
        && b.end_byte >= a.end_byte
        && (b.start_byte < a.start_byte || b.end_byte > a.end_byte)
        && matches!(b.wrap_mode, WrapMode::StmtSkip | WrapMode::Expr)
        && a.wrap_mode == WrapMode::Expr;
    if a_encloses_b || b_encloses_a {
        let (outer, inner) = if a_encloses_b { (a, b) } else { (b, a) };
        if outer.language == LanguageId::Python
            && outer.wrap_mode == WrapMode::StmtSkip
            && inner.original.contains('\n')
        {
            return false;
        }
        return true;
    }
    false
}

/// Deduplicate incompatible overlapping spans within each file while preserving:
/// - Same-span multi-expression mutants (e.g. `branch-false`, `branch-true`, AND `boundary-flip`)
/// - Arbitrarily nested `StmtSkip` and `Expr` mutants (e.g. `guard-delete`, `logic-flip`, AND inner `boundary-flip`s!)
///
/// Then select up to `max_mutants` fairly across files by impact priority (or filter by `--only`).
pub fn select_mutants(candidates: Vec<Mutant>, max_mutants: usize) -> (Vec<Mutant>, usize) {
    select_mutants_filtered(candidates, max_mutants, &[])
}

/// Assign deterministic content+occurrence 8-char stable keys per file in source order.
pub fn assign_stable_keys(candidates: &mut [Mutant]) {
    let mut by_file: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (idx, m) in candidates.iter().enumerate() {
        by_file.entry(m.file.clone()).or_default().push(idx);
    }
    for indices in by_file.values_mut() {
        indices.sort_by(|&a, &b| {
            let ma = &candidates[a];
            let mb = &candidates[b];
            (
                ma.start_byte,
                ma.end_byte,
                ma.kind.as_str(),
                &ma.replacement,
            )
                .cmp(&(
                    mb.start_byte,
                    mb.end_byte,
                    mb.kind.as_str(),
                    &mb.replacement,
                ))
        });
        let mut occ: BTreeMap<(String, String, String), usize> = BTreeMap::new();
        for &idx in indices.iter() {
            let m = &mut candidates[idx];
            if m.key.is_empty() {
                let sig = (
                    m.kind.as_str().to_string(),
                    m.original.clone(),
                    m.replacement.clone(),
                );
                let occ_idx = *occ.entry(sig).and_modify(|c| *c += 1).or_insert(0);
                m.key = m.compute_key_with_occurrence(occ_idx);
            }
        }
    }
}

/// Ordering rank used while picking mutants: `Low` sorts with `Critical`, its rank before it was
/// demoted, so overlap resolution and ids match runs without the `Low` rank.
fn order_rank(impact: Impact) -> Impact {
    if impact == Impact::Low {
        Impact::Critical
    } else {
        impact
    }
}

pub fn select_mutants_filtered(
    candidates: Vec<Mutant>,
    max_mutants: usize,
    only_filters: &[String],
) -> (Vec<Mutant>, usize) {
    let (chosen, total, _) = select_mutants_with_summary(candidates, max_mutants, only_filters);
    (chosen, total)
}

/// Like `select_mutants_filtered`, plus a `SelectionSummary` of the sample rule. The summary is
/// `None` when `--only` picked the mutants, since no sampling happened then.
pub fn select_mutants_with_summary(
    candidates: Vec<Mutant>,
    max_mutants: usize,
    only_filters: &[String],
) -> (Vec<Mutant>, usize, Option<SelectionSummary>) {
    let total_candidates = candidates.len();

    let mut by_file: BTreeMap<String, Vec<Mutant>> = BTreeMap::new();
    for m in candidates {
        by_file.entry(m.file.clone()).or_default().push(m);
    }

    // `seq` is each kept mutant's place in the pre-`Low` order; it breaks ties in the final id
    // order so a `Low` mutant sharing a span with another gets the same id as before.
    let mut compatible_by_file: Vec<Vec<(usize, Mutant)>> = Vec::new();
    let mut seq = 0usize;
    for (_file, mut list) in by_file {
        // Assign stable content+occurrence keys in deterministic source order before filtering
        list.sort_by_key(|m| {
            (
                m.start_byte,
                m.end_byte,
                m.kind.as_str(),
                m.replacement.clone(),
            )
        });
        let mut occ: BTreeMap<(String, String, String), usize> = BTreeMap::new();
        for m in &mut list {
            if m.key.is_empty() {
                let sig = (
                    m.kind.as_str().to_string(),
                    m.original.clone(),
                    m.replacement.clone(),
                );
                let idx = *occ.entry(sig).and_modify(|c| *c += 1).or_insert(0);
                m.key = m.compute_key_with_occurrence(idx);
            }
        }
        // Prefer narrower spans first when impact and start_byte tie. `Low` only ever demotes a
        // former `Critical` mutant, so overlaps resolve in the old order and ranking never changes
        // which mutants can run together.
        list.sort_by_key(|m| (order_rank(m.impact), m.start_byte, m.end_byte));
        let mut kept: Vec<Mutant> = Vec::new();
        for cand in list {
            // Avoid exact duplicate (same span + same replacement)
            if kept.iter().any(|k| {
                k.start_byte == cand.start_byte
                    && k.end_byte == cand.end_byte
                    && k.wrap_mode == cand.wrap_mode
                    && k.replacement == cand.replacement
            }) {
                continue;
            }
            if kept.iter().all(|k| can_coexist(k, &cand)) {
                kept.push(cand);
            }
        }
        kept.sort_by_key(|m| (order_rank(m.impact), m.line, m.start_byte, m.end_byte));
        if !kept.is_empty() {
            compatible_by_file.push(
                kept.into_iter()
                    .map(|m| {
                        seq += 1;
                        (seq, m)
                    })
                    .collect(),
            );
        }
    }

    // Round-robin across files by impact so one large file doesn't starve the rest of the diff.
    // If `--only` contains numeric IDs, preserve the exact `max_mutants` cap so numeric IDs match
    // the normal run; only lift the cap when filtering purely by stable hex keys.
    let only_has_numeric = only_filters
        .iter()
        .any(|s| s.trim().chars().all(|c| c.is_ascii_digit()) && !s.trim().is_empty());
    let mut chosen = Vec::new();
    let limit = if max_mutants == 0 || (!only_filters.is_empty() && !only_has_numeric) {
        usize::MAX
    } else {
        max_mutants
    };

    for target_impact in [Impact::Critical, Impact::High, Impact::Medium, Impact::Low] {
        let mut queues: Vec<VecDeque<(usize, Mutant)>> = compatible_by_file
            .iter()
            .map(|list| {
                list.iter()
                    .filter(|(_, m)| m.impact == target_impact)
                    .cloned()
                    .collect()
            })
            .collect();

        loop {
            let mut progressed = false;
            for q in &mut queues {
                if chosen.len() >= limit {
                    break;
                }
                if let Some(m) = q.pop_front() {
                    chosen.push(m);
                    progressed = true;
                }
            }
            if !progressed || chosen.len() >= limit {
                break;
            }
        }
        if chosen.len() >= limit {
            break;
        }
    }

    chosen.sort_by(|(sa, a), (sb, b)| {
        a.file
            .cmp(&b.file)
            .then(a.line.cmp(&b.line))
            .then(a.start_byte.cmp(&b.start_byte))
            .then(a.end_byte.cmp(&b.end_byte))
            .then(sa.cmp(sb))
    });
    let mut chosen: Vec<Mutant> = chosen.into_iter().map(|(_, m)| m).collect();
    for (idx, m) in chosen.iter_mut().enumerate() {
        m.id = idx + 1;
    }

    let selection = only_filters.is_empty().then(|| SelectionSummary {
        available: ImpactCounts::count(compatible_by_file.iter().flatten().map(|(_, m)| m)),
        selected: ImpactCounts::count(&chosen),
        max_mutants,
    });

    if !only_filters.is_empty() {
        let norms: Vec<String> = only_filters
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        chosen.retain(|m| {
            let id_str = m.id.to_string();
            let key_low = m.key.to_ascii_lowercase();
            norms
                .iter()
                .any(|f| f == &id_str || key_low == *f || (f.len() >= 4 && key_low.starts_with(f)))
        });
        for (idx, m) in chosen.iter_mut().enumerate() {
            m.id = idx + 1;
        }
    }

    (chosen, total_candidates, selection)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_expr(start: usize, end: usize, kind: MutantKind, repl: &str) -> Mutant {
        Mutant {
            id: 0,
            key: String::new(),
            file: "a.ts".into(),
            language: LanguageId::TypeScript,
            line: 1,
            column: start + 1,
            start_byte: start,
            end_byte: end,
            kind,
            impact: Impact::High,
            wrap_mode: WrapMode::Expr,
            original: "orig".into(),
            replacement: repl.into(),
            display_replacement: repl.into(),
            hint: String::new(),
        }
    }

    #[test]
    fn nested_expr_boundary_and_logic_mutants_all_coexist() {
        // Simulates `a >= b && c < d` (0..15) with inner `a >= b` (0..6) and `c < d` (10..15)
        let outer = mk_expr(0, 15, MutantKind::LogicFlip, "(a >= b || c < d)");
        let left = mk_expr(0, 6, MutantKind::BoundaryFlip, "(a > b)");
        let right = mk_expr(10, 15, MutantKind::BoundaryFlip, "(c <= d)");
        let (selected, total) = select_mutants(vec![outer, left, right], 40);
        assert_eq!(total, 3);
        assert_eq!(selected.len(), 3, "all nested Expr mutants must coexist");
        assert!(selected.iter().all(|m| m.key.len() == 8));
    }

    #[test]
    fn max_mutants_cap_picks_critical_and_high_before_low() {
        let mut all = Vec::new();
        for i in 0..6 {
            let mut m = mk_expr(i * 20, i * 20 + 5, MutantKind::CallDelete, "");
            m.wrap_mode = WrapMode::StmtSkip;
            m.original = format!("time.sleep({i})");
            m.impact = Impact::Low;
            m.line = i + 1;
            all.push(m);
        }
        let mut crit = mk_expr(200, 210, MutantKind::CallDelete, "");
        crit.wrap_mode = WrapMode::StmtSkip;
        crit.original = "db.save(x)".into();
        crit.impact = Impact::Critical;
        crit.line = 20;
        let mut high = mk_expr(220, 226, MutantKind::BoundaryFlip, "(a > b)");
        high.line = 21;
        all.push(crit);
        all.push(high);
        let (selected, total) = select_mutants(all, 3);
        assert_eq!(total, 8);
        assert_eq!(selected.len(), 3);
        let impacts: Vec<Impact> = selected.iter().map(|m| m.impact).collect();
        assert!(impacts.contains(&Impact::Critical), "{impacts:?}");
        assert!(impacts.contains(&Impact::High), "{impacts:?}");
        assert_eq!(
            impacts.iter().filter(|i| **i == Impact::Low).count(),
            1,
            "only the leftover slot goes to a low mutant: {impacts:?}"
        );
        assert_eq!(serde_json::to_string(&Impact::Low).unwrap(), "\"low\"");
        assert_eq!(Impact::Low.label(), "LOW");
    }

    /// Demoting a call-delete to `Low` must not change which of two overlapping mutants is kept.
    #[test]
    fn low_rank_does_not_change_which_overlapping_mutant_is_kept() {
        let build = |impact: Impact| {
            let mut outer = mk_expr(0, 40, MutantKind::CallDelete, "");
            outer.language = LanguageId::Python;
            outer.wrap_mode = WrapMode::StmtSkip;
            outer.original = "time.sleep(a > b)".into();
            outer.impact = impact;
            let mut inner = mk_expr(11, 30, MutantKind::BoundaryFlip, "(a >= b)");
            inner.language = LanguageId::Python;
            inner.original = "a >\n b".into();
            vec![outer, inner]
        };
        let keys = |impact| {
            let (sel, total) = select_mutants(build(impact), 0);
            assert_eq!(total, 2);
            sel.iter().map(|m| m.key.clone()).collect::<Vec<_>>()
        };
        let before = keys(Impact::Critical);
        assert_eq!(before.len(), 1, "the two mutants must conflict");
        assert_eq!(keys(Impact::Low), before);
    }

    #[test]
    fn unknown_coverage_and_nearest_test_serialize_as_null() {
        let m = mk_expr(0, 5, MutantKind::BoundaryFlip, "r");
        let o = MutantOutcome::new(&m, MutantStatus::Survived, 0);
        let v = serde_json::to_value(&o).unwrap();
        assert!(v.get("covered").is_some_and(|c| c.is_null()), "{v}");
        assert!(v.get("nearest_test").is_some_and(|c| c.is_null()), "{v}");
    }

    #[test]
    fn selection_summary_counts_the_sample_rule() {
        // Three non-overlapping critical mutants, one high and one medium, capped at 2.
        let mut ms = Vec::new();
        for i in 0..5 {
            let mut m = mk_expr(
                i * 10,
                i * 10 + 5,
                MutantKind::BoundaryFlip,
                &format!("r{i}"),
            );
            m.line = i + 1;
            m.impact = match i {
                0..=2 => Impact::Critical,
                3 => Impact::High,
                _ => Impact::Medium,
            };
            ms.push(m);
        }
        let (chosen, total, sel) = select_mutants_with_summary(ms.clone(), 2, &[]);
        assert_eq!((chosen.len(), total), (2, 5));
        let sel = sel.unwrap();
        assert_eq!(
            (
                sel.available.critical,
                sel.available.high,
                sel.available.medium
            ),
            (3, 1, 1)
        );
        assert_eq!(
            (
                sel.selected.critical,
                sel.selected.high,
                sel.selected.medium
            ),
            (2, 0, 0)
        );
        assert!(sel.capped());
        assert_eq!(
            sel.format_line(),
            "picked 2 of 3 critical, 0 of 1 high, 0 of 1 medium (--max-mutants 2, highest impact first, round-robin across files)"
        );

        // No cap: everything selected, nothing left out.
        let (_, _, sel) = select_mutants_with_summary(ms.clone(), 0, &[]);
        let sel = sel.unwrap();
        assert!(!sel.capped());
        assert_eq!(
            (
                sel.selected.critical,
                sel.selected.high,
                sel.selected.medium
            ),
            (3, 1, 1)
        );

        // `--only` picks by key, so there is no sample rule to report.
        let (_, _, sel) = select_mutants_with_summary(ms, 2, &["1".to_string()]);
        assert!(sel.is_none());
    }
}
