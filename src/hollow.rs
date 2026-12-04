use crate::config::AcceptedFindingEntry;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FindingSeverity {
    High = 1,
    Medium = 2,
    Low = 3,
}

impl FindingSeverity {
    pub fn label(self) -> &'static str {
        match self {
            Self::High => "HIGH",
            Self::Medium => "MED",
            Self::Low => "LOW",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FindingKind {
    ZeroAssertions,
    WeakAssertionsOnly,
    TautologicalAssertion,
    MockCallOnly,
    SelfMock,
    SwallowedError,
    TestSkipped,
    TestDeleted,
    AssertionRemoved,
    SuppressionAdded,
    SuppressionPresent,
    ConfigWeakened,
    HarnessTampering,
}

impl FindingKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ZeroAssertions => "zero-assertions",
            Self::WeakAssertionsOnly => "weak-assertions-only",
            Self::TautologicalAssertion => "tautological-assertion",
            Self::MockCallOnly => "mock-call-only",
            Self::SelfMock => "self-mock",
            Self::SwallowedError => "swallowed-error",
            Self::TestSkipped => "test-skipped",
            Self::TestDeleted => "test-deleted",
            Self::AssertionRemoved => "assertion-removed",
            Self::SuppressionAdded => "suppression-added",
            Self::SuppressionPresent => "suppression-present",
            Self::ConfigWeakened => "config-weakened",
            Self::HarnessTampering => "harness-tampering",
        }
    }

    /// Kinds a static look at one test produces, which a user may accept in
    /// `.brakecheck-accept.toml`. Tampering and bookkeeping kinds never are.
    pub fn is_acceptable(self) -> bool {
        matches!(
            self,
            Self::ZeroAssertions
                | Self::WeakAssertionsOnly
                | Self::TautologicalAssertion
                | Self::MockCallOnly
                | Self::SelfMock
                | Self::SwallowedError
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HollowFinding {
    pub file: String,
    pub line: usize,
    pub test_name: String,
    pub severity: FindingSeverity,
    pub kind: FindingKind,
    pub detail: String,
    pub hint: String,
    /// Stable key for acceptable kinds, used by `brakecheck accept --finding <key>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

/// A finding left out of a report because an `[[accept_finding]]` entry accepts it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcceptedHollowFinding {
    #[serde(flatten)]
    pub finding: HollowFinding,
    pub reason: String,
}

fn finding_key(kind: &str, file: &str, test: &str, occurrence: usize) -> String {
    let mut h = Sha256::new();
    h.update(kind.as_bytes());
    h.update([0u8]);
    h.update(file.replace('\\', "/").as_bytes());
    h.update([0u8]);
    h.update(test.as_bytes());
    h.update([0u8]);
    h.update(occurrence.to_string().as_bytes());
    let digest = h.finalize();
    digest[..4].iter().map(|b| format!("{b:02x}")).collect()
}

/// Give every acceptable finding its key: kind, file, test name and the occurrence index among
/// same-named findings of that kind in that file, ordered by line. Other kinds get no key.
pub fn assign_finding_keys(findings: &mut [HollowFinding]) {
    let mut groups: BTreeMap<(&'static str, String, String), Vec<usize>> = BTreeMap::new();
    for (idx, f) in findings.iter_mut().enumerate() {
        f.key = None;
        if f.kind.is_acceptable() {
            groups
                .entry((
                    f.kind.as_str(),
                    f.file.replace('\\', "/"),
                    f.test_name.clone(),
                ))
                .or_default()
                .push(idx);
        }
    }
    for ((kind, file, test), mut indices) in groups {
        indices.sort_by(|&a, &b| {
            (findings[a].line, &findings[a].detail).cmp(&(findings[b].line, &findings[b].detail))
        });
        for (occ, idx) in indices.into_iter().enumerate() {
            findings[idx].key = Some(finding_key(kind, &file, &test, occ));
        }
    }
}

fn entry_field_agrees(field: &Option<String>, actual: &str) -> bool {
    match field.as_deref().map(str::trim) {
        None | Some("") => true,
        Some(v) => v == actual,
    }
}

/// Whether `entry` accepts `finding`: an acceptable kind with a key equal to the entry's key,
/// a non-empty reason, and any `kind`/`file`/`test` the entry states agreeing with the finding.
pub fn entry_accepts(entry: &AcceptedFindingEntry, finding: &HollowFinding) -> bool {
    if !finding.kind.is_acceptable() || entry.reason.trim().is_empty() {
        return false;
    }
    let Some(key) = finding.key.as_deref() else {
        return false;
    };
    let ek = entry.key.trim().to_ascii_lowercase();
    if ek.len() != 8 || ek != key {
        return false;
    }
    let file = finding.file.replace('\\', "/");
    let entry_file = entry.file.as_ref().map(|f| f.trim().replace('\\', "/"));
    entry_field_agrees(&entry.kind, finding.kind.as_str())
        && entry_field_agrees(&entry_file, &file)
        && entry_field_agrees(&entry.test, &finding.test_name)
}

pub struct FindingAcceptResult {
    pub kept: Vec<HollowFinding>,
    pub accepted: Vec<AcceptedHollowFinding>,
    /// Entries that accepted no finding.
    pub unused: Vec<AcceptedFindingEntry>,
}

/// Split keyed findings into those still reported and those an entry accepts.
pub fn apply_finding_accepts(
    findings: Vec<HollowFinding>,
    entries: &[AcceptedFindingEntry],
) -> FindingAcceptResult {
    let mut used = vec![false; entries.len()];
    let mut kept = Vec::new();
    let mut accepted = Vec::new();
    for f in findings {
        let hit = entries.iter().position(|e| entry_accepts(e, &f));
        match hit {
            Some(i) => {
                for (j, e) in entries.iter().enumerate() {
                    if entry_accepts(e, &f) {
                        used[j] = true;
                    }
                }
                accepted.push(AcceptedHollowFinding {
                    reason: entries[i].reason.trim().to_string(),
                    finding: f,
                });
            }
            None => kept.push(f),
        }
    }
    let unused = entries
        .iter()
        .zip(used)
        .filter(|(_, u)| !u)
        .map(|(e, _)| e.clone())
        .collect();
    FindingAcceptResult {
        kept,
        accepted,
        unused,
    }
}

#[derive(Debug, Clone, Default)]
pub struct FileAuditResult {
    pub findings: Vec<HollowFinding>,
    pub tests_scanned: usize,
    pub inline_test_lines: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditReport {
    pub repo: String,
    pub scope: String,
    pub files_scanned: usize,
    pub tests_scanned: usize,
    pub test_lines: usize,
    pub total_ms: u64,
    pub high_count: usize,
    pub medium_count: usize,
    pub low_count: usize,
    pub health_score_pct: f64,
    pub gate_passed: bool,
    pub fail_under: Option<f64>,
    pub by_kind: BTreeMap<String, usize>,
    pub findings: Vec<HollowFinding>,
    /// Findings accepted in `.brakecheck-accept.toml`; not in `findings`, the counts, score or gates.
    #[serde(default)]
    pub accepted_count: usize,
    #[serde(default)]
    pub accepted_findings: Vec<AcceptedHollowFinding>,
    /// `[[accept_finding]]` entries that matched no finding. Only checked in an unfiltered
    /// whole-repo audit; empty otherwise.
    #[serde(default)]
    pub unused_accepts: Vec<AcceptedFindingEntry>,
}
