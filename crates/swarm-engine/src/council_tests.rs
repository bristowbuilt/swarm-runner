use std::collections::{BTreeMap, BTreeSet};

use swarm_core::council::{AuditVerdict, CouncilFinding, FindingSeverity};
use swarm_core::ids::MemberName;
use swarm_core::types::ModelFamily;

use super::{AuditItem, describe, resolve_audit_verdicts};

fn item(id: u64, verdict: AuditVerdict, dup: Option<u64>, note: Option<&str>) -> AuditItem {
    AuditItem {
        finding_id: id,
        verdict,
        note: note.map(ToOwned::to_owned),
        duplicate_of: dup,
    }
}

fn map(items: impl IntoIterator<Item = AuditItem>) -> BTreeMap<u64, AuditItem> {
    items.into_iter().map(|i| (i.finding_id, i)).collect()
}

#[test]
fn deduplicates_valid_and_chained_duplicates_preserving_notes() {
    let (c, fp, oos) = (
        AuditVerdict::Confirmed,
        AuditVerdict::FalsePositive,
        AuditVerdict::OutOfScope,
    );
    let verdicts = map([
        item(1, c, None, Some("root cause")),
        item(2, c, Some(1), Some("same branch")),
        item(3, c, Some(2), None),
        item(4, c, Some(1), Some("   ")),
        item(6, c, Some(5), None),
        item(7, c, Some(10), Some("prior round")),
        item(8, oos, Some(1), Some("pre-existing")),
        item(9, fp, Some(1), Some("not a bug")),
    ]);
    let prior = BTreeSet::from([10]);
    let res = resolve_audit_verdicts(&[1, 2, 3, 4, 5, 6, 7, 8, 9], &prior, &verdicts);
    let got: Vec<_> = res
        .iter()
        .map(|(id, v, n)| (*id, *v, n.as_deref()))
        .collect();
    assert_eq!(
        got,
        vec![
            (1, c, Some("root cause")),
            (2, fp, Some("duplicate of finding #1; same branch")),
            (3, fp, Some("duplicate of finding #1")),
            (4, fp, Some("duplicate of finding #1")),
            (5, c, None),
            (6, fp, Some("duplicate of finding #5")),
            (7, fp, Some("duplicate of finding #10; prior round")),
            (8, oos, Some("pre-existing")),
            (9, fp, Some("not a bug")),
        ]
    );
}

#[test]
fn cycles_missing_and_non_confirmed_targets_never_drop_findings() {
    let (c, fp, oos) = (
        AuditVerdict::Confirmed,
        AuditVerdict::FalsePositive,
        AuditVerdict::OutOfScope,
    );
    let verdicts = map([
        item(1, c, Some(1), Some("self")),
        item(2, c, Some(3), Some("a")),
        item(3, c, Some(2), Some("b")),
        item(4, c, Some(2), None),
        item(5, c, Some(99), Some("missing")),
        item(6, fp, None, Some("fp")),
        item(7, c, Some(6), Some("targets fp")),
        item(8, oos, None, Some("oos")),
        item(9, c, Some(8), Some("targets oos")),
    ]);
    let ids = [1, 2, 3, 4, 5, 6, 7, 8, 9];
    for (id, verdict, note) in resolve_audit_verdicts(&ids, &BTreeSet::new(), &verdicts) {
        assert!(
            note.as_deref().is_none_or(|n| !n.starts_with("duplicate")),
            "finding {id} rewritten as duplicate: {note:?}"
        );
        if matches!(id, 1..=5 | 7 | 9) {
            assert_eq!(verdict, c, "finding {id} dropped");
        }
    }
}

#[test]
fn describe_includes_only_non_empty_audit_notes() -> Result<(), Box<dyn std::error::Error>> {
    let mk = |id, note: Option<&str>| -> Result<CouncilFinding, Box<dyn std::error::Error>> {
        Ok(CouncilFinding {
            id,
            judge_member: MemberName::parse("judge-1-1")?,
            judge_family: ModelFamily::Claude,
            severity: FindingSeverity::P1,
            file_path: "src/a.rs".to_owned(),
            summary: "bad state".to_owned(),
            auditor: None,
            audit_verdict: Some(AuditVerdict::Confirmed),
            audit_note: note.map(ToOwned::to_owned),
        })
    };
    let f1 = mk(1, Some("  line 42  "))?;
    let f2 = mk(2, Some("   "))?;
    let f3 = mk(3, None)?;
    let text = describe(&[&f1, &f2, &f3]);
    assert!(text.contains("- finding 1 [P1] `src/a.rs`: bad state (audit note: line 42)\n"));
    assert!(text.contains("- finding 2 [P1] `src/a.rs`: bad state\n"));
    assert!(text.contains("- finding 3 [P1] `src/a.rs`: bad state\n"));
    assert_eq!(text.matches("audit note:").count(), 1);
    Ok(())
}
