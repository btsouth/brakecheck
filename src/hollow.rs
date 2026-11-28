use serde::{Deserialize, Serialize};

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
    SwallowedError,
    TestSkipped,
    TestDeleted,
    AssertionRemoved,
    SuppressionAdded,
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
            Self::SwallowedError => "swallowed-error",
            Self::TestSkipped => "test-skipped",
            Self::TestDeleted => "test-deleted",
            Self::AssertionRemoved => "assertion-removed",
            Self::SuppressionAdded => "suppression-added",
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
