use serde::{Deserialize, Serialize};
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
        if lower.ends_with(".d.ts") {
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
}

impl Impact {
    pub fn label(self) -> &'static str {
        match self {
            Self::Critical => "CRIT",
            Self::High => "HIGH",
            Self::Medium => "MED",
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
/// 3. One is `StmtSkip` and strictly encloses an inner `Expr` mutant (the inner expression is mutated inside the skipped block — safe because `StmtSkip` only wraps outside the span, and only 1 mutant ID is active at runtime!).
fn can_coexist(a: &Mutant, b: &Mutant) -> bool {
    // Disjoint
    if a.end_byte <= b.start_byte || a.start_byte >= b.end_byte {
        return true;
    }
    // Identical Expr span -> chained in schemata (e.g., branch-false + branch-true + boundary-flip!)
    if a.start_byte == b.start_byte
        && a.end_byte == b.end_byte
        && a.wrap_mode == WrapMode::Expr
        && b.wrap_mode == WrapMode::Expr
        && a.replacement != b.replacement
    {
        return true;
    }
    // Strictly nested: StmtSkip outside, Expr strictly inside
    let a_encloses_b = a.start_byte < b.start_byte
        && a.end_byte > b.end_byte
        && a.wrap_mode == WrapMode::StmtSkip
        && b.wrap_mode == WrapMode::Expr;
    let b_encloses_a = b.start_byte < a.start_byte
        && b.end_byte > a.end_byte
        && b.wrap_mode == WrapMode::StmtSkip
        && a.wrap_mode == WrapMode::Expr;
    if a_encloses_b || b_encloses_a {
        // Python StmtSkip re-indents lines inside its span, so skip nesting StmtSkip+Expr in Python
        // only if the Expr spans multiple lines; single-line Exprs are completely safe!
        if a.language == LanguageId::Python {
            let inner = if a_encloses_b { b } else { a };
            return !inner.original.contains('\n');
        }
        return true;
    }
    false
}

/// Deduplicate incompatible overlapping spans within each file while preserving:
/// - Same-span multi-expression mutants (e.g. `branch-false`, `branch-true`, AND `boundary-flip` on `if (a >= b)`)
/// - Strictly nested `StmtSkip` + inner `Expr` mutants (e.g. `guard-delete` AND `boundary-flip` inside the guard!)
///
/// Then select up to `max_mutants` fairly across files by impact priority.
pub fn select_mutants(candidates: Vec<Mutant>, max_mutants: usize) -> (Vec<Mutant>, usize) {
    let total_candidates = candidates.len();

    let mut by_file: BTreeMap<String, Vec<Mutant>> = BTreeMap::new();
    for m in candidates {
        by_file.entry(m.file.clone()).or_default().push(m);
    }

    let mut compatible_by_file: Vec<Vec<Mutant>> = Vec::new();
    for (_file, mut list) in by_file {
        // Prefer more specific (narrower) Expr flips or higher-impact guards consistently
        list.sort_by_key(|m| (m.impact, m.start_byte, std::cmp::Reverse(m.end_byte)));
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
        kept.sort_by_key(|m| (m.impact, m.line, m.start_byte));
        if !kept.is_empty() {
            compatible_by_file.push(kept);
        }
    }

    // Round-robin across files by impact so one large file doesn't starve the rest of the diff
    let mut chosen = Vec::new();
    let limit = if max_mutants == 0 {
        usize::MAX
    } else {
        max_mutants
    };

    for target_impact in [Impact::Critical, Impact::High, Impact::Medium] {
        let mut queues: Vec<VecDeque<Mutant>> = compatible_by_file
            .iter()
            .map(|list| {
                list.iter()
                    .filter(|m| m.impact == target_impact)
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

    chosen.sort_by(|a, b| {
        a.file
            .cmp(&b.file)
            .then(a.line.cmp(&b.line))
            .then(a.start_byte.cmp(&b.start_byte))
    });
    for (idx, m) in chosen.iter_mut().enumerate() {
        m.id = idx + 1;
    }

    (chosen, total_candidates)
}
