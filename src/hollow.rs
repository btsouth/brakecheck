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

/// A field the entry leaves out agrees with anything. One it states must equal the finding's
/// exactly: a test title can begin or end with a space, and the writer stores it as it is.
fn entry_field_agrees(field: &Option<String>, actual: &str) -> bool {
    match field.as_deref() {
        None => true,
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
    let entry_file = entry.file.as_ref().map(|f| f.replace('\\', "/"));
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

#[cfg(test)]
mod tests {
    use super::*;

    fn finding(kind: FindingKind, file: &str, test: &str, line: usize) -> HollowFinding {
        HollowFinding {
            file: file.to_string(),
            line,
            test_name: test.to_string(),
            severity: FindingSeverity::High,
            kind,
            detail: "d".to_string(),
            hint: "h".to_string(),
            key: None,
        }
    }

    fn entry(key: &str, reason: &str) -> AcceptedFindingEntry {
        AcceptedFindingEntry {
            key: key.to_string(),
            kind: None,
            file: None,
            test: None,
            reason: reason.to_string(),
        }
    }

    #[test]
    fn a_stated_field_must_equal_the_finding_exactly() {
        // A title with spaces around it is stored as it is, so it must match as it is.
        let mut f = finding(FindingKind::ZeroAssertions, "t/a.test.ts", " smoke ", 3);
        f.key = Some(finding_key(f.kind.as_str(), &f.file, &f.test_name, 0));
        let key = f.key.clone().unwrap();
        let with_test = |test: &str| {
            let mut e = entry(&key, "smoke test of the runner");
            e.test = Some(test.to_string());
            e
        };
        assert!(entry_accepts(&with_test(" smoke "), &f));
        assert!(!entry_accepts(&with_test("smoke"), &f));
        // A field that is there but blank states a test with no name, which this is not.
        assert!(!entry_accepts(&with_test(""), &f));
        let mut e = entry(&key, "smoke test of the runner");
        e.file = Some("t\\a.test.ts".to_string());
        assert!(
            entry_accepts(&e, &f),
            "only the path separator is normalized"
        );
        e.file = Some(" t/a.test.ts".to_string());
        assert!(!entry_accepts(&e, &f));
    }

    const ALL_KINDS: [FindingKind; 13] = [
        FindingKind::ZeroAssertions,
        FindingKind::WeakAssertionsOnly,
        FindingKind::TautologicalAssertion,
        FindingKind::MockCallOnly,
        FindingKind::SelfMock,
        FindingKind::SwallowedError,
        FindingKind::TestSkipped,
        FindingKind::TestDeleted,
        FindingKind::AssertionRemoved,
        FindingKind::SuppressionAdded,
        FindingKind::SuppressionPresent,
        FindingKind::ConfigWeakened,
        FindingKind::HarnessTampering,
    ];

    #[test]
    fn only_the_six_static_kinds_are_acceptable_and_keyed() {
        let acceptable: Vec<&str> = ALL_KINDS
            .iter()
            .filter(|k| k.is_acceptable())
            .map(|k| k.as_str())
            .collect();
        assert_eq!(
            acceptable,
            [
                "zero-assertions",
                "weak-assertions-only",
                "tautological-assertion",
                "mock-call-only",
                "self-mock",
                "swallowed-error"
            ]
        );
        let mut fs: Vec<HollowFinding> = ALL_KINDS
            .iter()
            .map(|&k| finding(k, "t.py", "test_a", 1))
            .collect();
        assign_finding_keys(&mut fs);
        for f in &fs {
            assert_eq!(f.key.is_some(), f.kind.is_acceptable(), "{:?}", f.kind);
        }
    }

    #[test]
    fn an_unacceptable_kind_is_never_accepted_even_with_a_matching_key() {
        for kind in ALL_KINDS.into_iter().filter(|k| !k.is_acceptable()) {
            let mut f = finding(kind, "t.py", "test_a", 1);
            f.key = Some("1a2b3c4d".to_string());
            let e = entry("1a2b3c4d", "fine");
            assert!(!entry_accepts(&e, &f), "{kind:?}");
            let r = apply_finding_accepts(vec![f], &[e]);
            assert_eq!(r.kept.len(), 1);
            assert!(r.accepted.is_empty());
            assert_eq!(r.unused.len(), 1);
        }
    }

    #[test]
    fn keys_follow_kind_file_test_and_occurrence_but_not_line() {
        let mut fs = vec![
            finding(FindingKind::ZeroAssertions, "pkg\\t.py", "test_a", 30),
            finding(FindingKind::ZeroAssertions, "pkg/t.py", "test_a", 10),
        ];
        assign_finding_keys(&mut fs);
        // The earlier line is occurrence 0, the backslash path keys like the slash one.
        assert_eq!(
            fs[1].key.as_deref(),
            Some(finding_key("zero-assertions", "pkg/t.py", "test_a", 0).as_str())
        );
        assert_eq!(
            fs[0].key.as_deref(),
            Some(finding_key("zero-assertions", "pkg/t.py", "test_a", 1).as_str())
        );
        let mut moved = vec![finding(
            FindingKind::ZeroAssertions,
            "pkg/t.py",
            "test_a",
            99,
        )];
        assign_finding_keys(&mut moved);
        assert_eq!(moved[0].key, fs[1].key);
        assert_eq!(moved[0].key.as_ref().unwrap().len(), 8);
        let other = [
            finding_key("self-mock", "pkg/t.py", "test_a", 0),
            finding_key("zero-assertions", "pkg/u.py", "test_a", 0),
            finding_key("zero-assertions", "pkg/t.py", "test_b", 0),
        ];
        for k in other {
            assert_ne!(Some(k.as_str()), fs[1].key.as_deref());
        }
        // Field boundaries are separated, so moving a character between fields changes the key.
        assert_ne!(
            finding_key("zero-assertions", "a", "bc", 0),
            finding_key("zero-assertions", "ab", "c", 0)
        );
        assert_ne!(
            finding_key("zero-assertionsa", "b", "c", 0),
            finding_key("zero-assertions", "ab", "c", 0)
        );
        assert_ne!(
            finding_key("zero-assertions", "a", "t", 11),
            finding_key("zero-assertions", "a", "t1", 1)
        );
    }

    #[test]
    fn two_same_named_findings_with_one_entry_leave_exactly_one() {
        let mut fs = vec![
            finding(FindingKind::ZeroAssertions, "t.py", "test_a", 5),
            finding(FindingKind::ZeroAssertions, "t.py", "test_a", 9),
        ];
        assign_finding_keys(&mut fs);
        let k0 = fs[0].key.clone().unwrap();
        let r = apply_finding_accepts(fs, &[entry(&k0, "fine")]);
        assert_eq!(r.kept.len(), 1);
        assert_eq!(r.kept[0].line, 9);
        assert_eq!(r.accepted.len(), 1);
        assert_eq!(r.accepted[0].reason, "fine");
        assert!(r.unused.is_empty());
    }

    #[test]
    fn an_entry_applies_only_with_a_reason_and_agreeing_fields() {
        let mut fs = vec![finding(FindingKind::MockCallOnly, "a/t.ts", "calls", 3)];
        assign_finding_keys(&mut fs);
        let f = &fs[0];
        let k = f.key.clone().unwrap();
        let full = |kind: &str, file: &str, test: &str| AcceptedFindingEntry {
            key: k.to_uppercase(),
            kind: Some(kind.to_string()),
            file: Some(file.to_string()),
            test: Some(test.to_string()),
            reason: "fine".to_string(),
        };
        assert!(entry_accepts(&full("mock-call-only", "a/t.ts", "calls"), f));
        assert!(entry_accepts(
            &full("mock-call-only", "a\\t.ts", "calls"),
            f
        ));
        assert!(entry_accepts(&entry(&k, "fine"), f));
        assert!(!entry_accepts(&entry(&k, ""), f));
        assert!(!entry_accepts(&entry(&k, "  "), f));
        assert!(!entry_accepts(&full("self-mock", "a/t.ts", "calls"), f));
        assert!(!entry_accepts(
            &full("mock-call-only", "b/t.ts", "calls"),
            f
        ));
        assert!(!entry_accepts(
            &full("mock-call-only", "a/t.ts", "other"),
            f
        ));
        assert!(!entry_accepts(&entry("00000000", "fine"), f));
        let mut keyless = f.clone();
        keyless.key = None;
        assert!(!entry_accepts(&entry(&k, "fine"), &keyless));
    }
}
