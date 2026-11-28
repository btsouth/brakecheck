use serde::{Deserialize, Serialize};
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
}
