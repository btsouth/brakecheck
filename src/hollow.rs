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

pub(crate) fn finding_key(finding: &HollowFinding, declaration: &[&str]) -> String {
    let mut h = Sha256::new();
    for field in [finding.kind.as_str(), &finding.test_name, &finding.detail]
        .into_iter()
        .chain(declaration.iter().copied())
    {
        for line in field.lines() {
            h.update(line.as_bytes());
            h.update(b"\n");
        }
        h.update([0u8]);
    }
    let digest = h.finalize();
    digest[..4].iter().map(|b| format!("{b:02x}")).collect()
}

/// Incorporate the file only at the report boundary. Diff audits can then compare a renamed
/// test using its declaration identity while an acceptance stays scoped to its reviewed path.
pub(crate) fn scope_finding_keys(findings: &mut [HollowFinding]) {
    for finding in findings.iter_mut() {
        if let Some(key) = &mut finding.key {
            let mut hash = Sha256::new();
            hash.update(finding.file.replace('\\', "/").as_bytes());
            hash.update([0u8]);
            hash.update(key.as_bytes());
            *key = hash.finalize()[..4]
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
        }
    }
    clear_ambiguous_finding_keys(findings);
}

/// When two declarations cannot be distinguished, neither can be accepted by key.
pub(crate) fn clear_ambiguous_finding_keys(findings: &mut [HollowFinding]) {
    let mut counts = BTreeMap::new();
    for key in findings.iter().filter_map(|f| f.key.as_deref()) {
        *counts.entry(key.to_owned()).or_insert(0usize) += 1;
    }
    for f in findings {
        if f.key.as_deref().is_some_and(|key| counts[key] > 1) {
            f.key = None;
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
        f.key = Some(finding_key(&f, &["test body"]));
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
        for f in &mut fs {
            f.key = f
                .kind
                .is_acceptable()
                .then(|| finding_key(f, &["test body"]));
        }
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
    fn finding_keys_follow_declarations_across_line_and_line_ending_changes() {
        let original = finding(FindingKind::ZeroAssertions, "pkg\\t.py", "test_a", 30);
        let moved = finding(FindingKind::ZeroAssertions, "pkg/t.py", "test_a", 99);
        let key = finding_key(&original, &["ClassA", "body\r\n"]);
        assert_eq!(key, finding_key(&moved, &["ClassA", "body\n"]));
        assert_ne!(key, finding_key(&moved, &["ClassB", "body\n"]));
        assert_ne!(key, finding_key(&moved, &["ClassA", "edited body\n"]));
        assert_ne!(
            finding_key(&moved, &["ClassA", "BC"]),
            finding_key(&moved, &["ClassAB", "C"])
        );
        let mut original = original;
        let mut moved = moved;
        original.key = Some(key.clone());
        moved.key = Some(key.clone());
        scope_finding_keys(std::slice::from_mut(&mut original));
        scope_finding_keys(std::slice::from_mut(&mut moved));
        assert_eq!(original.key, moved.key);
        moved.file = "pkg/renamed.py".into();
        moved.key = Some(key);
        scope_finding_keys(std::slice::from_mut(&mut moved));
        assert_ne!(original.key, moved.key);
    }

    #[test]
    fn indistinguishable_findings_cannot_be_accepted() {
        let mut a = finding(FindingKind::ZeroAssertions, "t.py", "test_a", 5);
        let key = finding_key(&a, &["same body"]);
        a.key = Some(key.clone());
        let mut b = a.clone();
        b.line = 9;
        let mut fs = vec![a, b];
        clear_ambiguous_finding_keys(&mut fs);
        let result = apply_finding_accepts(fs, &[entry(&key, "fine")]);
        assert_eq!(result.kept.len(), 2);
        assert!(result.accepted.is_empty());
        assert_eq!(result.unused.len(), 1);
    }

    #[test]
    fn two_same_named_findings_with_one_entry_leave_exactly_one() {
        let mut fs = vec![
            finding(FindingKind::ZeroAssertions, "t.py", "test_a", 5),
            finding(FindingKind::ZeroAssertions, "t.py", "test_a", 9),
        ];
        fs[0].key = Some(finding_key(&fs[0], &["ClassA"]));
        fs[1].key = Some(finding_key(&fs[1], &["ClassB"]));
        clear_ambiguous_finding_keys(&mut fs);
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
        let mut finding = finding(FindingKind::MockCallOnly, "a/t.ts", "calls", 3);
        finding.key = Some(finding_key(&finding, &["test body"]));
        let f = &finding;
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
