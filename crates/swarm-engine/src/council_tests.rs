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
            (9, fp, Some("duplicate of finding #1; not a bug")),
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

#[test]
fn trace_audit_brief_includes_anonymized_scenarios_invariants_non_goals_and_baseline()
-> Result<(), Box<dyn std::error::Error>> {
    use swarm_core::baseline::{BaselineFailure, BaselineState, FailureSignature};
    use swarm_core::gates::ProofKind;
    use swarm_core::ids::{CommitSha, RepoId, RunId, TicketId, TreeOid};
    use swarm_core::scheduler::RunSnapshot;
    use swarm_core::spec_brief::{RunSpecBrief, SpecInvariant};
    use swarm_core::ticket::{Ticket, TicketState};
    use swarm_core::types::{BudgetConfig, Rigour};

    let mut snap = RunSnapshot::new(
        RepoId::parse("repo-1")?,
        RunId::parse("run-audit-1")?,
        Rigour::Standard,
        CommitSha::parse(&"a".repeat(40))?,
        TreeOid::parse(&"b".repeat(40))?,
        vec![ModelFamily::Claude],
        vec![],
        BudgetConfig::default(),
    )?;
    snap.tickets.push(Ticket {
        id: TicketId::parse("fix-secret-bug")?,
        title: "Secret Fix Ticket Title".to_owned(),
        goal: "internal".to_owned(),
        state: TicketState::Merged,
        owned_paths: vec!["src/a.rs".to_owned()],
        depends_on: vec![],
        acceptance_scenarios: vec!["POST /x returns X-Command-Id".to_owned()],
        covers_requirements: vec![],
        must_haves: vec![],
        reference_files: vec![],
        wiring: vec![],
        handoff_summary: None,
        base_sha: None,
        head_sha: None,
        merged_sha: None,
        revision_count: 0,
    });
    snap.spec_brief = Some(RunSpecBrief {
        requirements: vec![],
        invariants: vec![SpecInvariant {
            id: "INV-1".to_owned(),
            rule: "Never skip receipt idempotency".to_owned(),
            source: "docs/CONTRACT.md".to_owned(),
        }],
        existing_patterns: vec![],
        non_goals: vec!["No /metrics histogram".to_owned()],
    });
    snap.baseline = BaselineState::Proceeded {
        failures: vec![BaselineFailure {
            step: "proof-1".to_owned(),
            signature: FailureSignature {
                kind: ProofKind::FullCheck,
                failed_commands: vec!["swift".to_owned()],
                failed_stages: vec![],
                failed_tests: vec!["swift_jig".to_owned()],
                output_lines: vec![],
                truncated: false,
                unparsed: false,
            },
            summary: "swift_jig timed out on base".to_owned(),
            output_excerpt: None,
        }],
    };
    let text = crate::council_audit_brief::format_trace_audit_brief(
        "Ship receipts",
        &snap,
        "base1",
        "head1",
        "manifest",
        "",
        "diff",
        "findings",
    );
    assert!(text.contains("- POST /x returns X-Command-Id"));
    assert!(!text.contains("fix-secret-bug"));
    assert!(!text.contains("Secret Fix Ticket Title"));
    assert!(text.contains("[INV-1] Never skip receipt idempotency"));
    assert!(text.contains("- No /metrics histogram"));
    assert!(text.contains("- swift_jig timed out on base"));
    Ok(())
}

#[test]
fn pending_audit_and_blocking_confirmed_helpers_filter_accurately()
-> Result<(), Box<dyn std::error::Error>> {
    use swarm_core::council::CouncilRound;
    use swarm_core::ids::{CommitSha, TreeOid};

    let judge = MemberName::parse("judge-1-1")?;
    let mk = |id, severity, verdict| CouncilFinding {
        id,
        judge_member: judge.clone(),
        judge_family: ModelFamily::Claude,
        severity,
        file_path: "src/a.rs".to_owned(),
        summary: format!("f{id}"),
        auditor: None,
        audit_verdict: verdict,
        audit_note: None,
    };
    let f1 = mk(1, FindingSeverity::P1, Some(AuditVerdict::Confirmed));
    let f2 = mk(2, FindingSeverity::P2, Some(AuditVerdict::Confirmed));
    let f3 = mk(3, FindingSeverity::P0, None);
    let pending =
        crate::council_audit_brief::pending_audit_findings(&[&f1, &f2, &f3], &BTreeSet::from([1]));
    assert_eq!(pending.iter().map(|f| f.id).collect::<Vec<_>>(), vec![2, 3]);

    let mut round = CouncilRound::new(
        "council-1".to_owned(),
        CommitSha::parse(&"a".repeat(40))?,
        TreeOid::parse(&"b".repeat(40))?,
        0,
        1,
        vec![(judge, ModelFamily::Claude)],
        true,
    )?;
    round.findings = vec![f1, f2, f3];
    let blocking = crate::council_audit_brief::blocking_confirmed_ids(&round);
    assert_eq!(blocking, BTreeSet::from([1]));
    Ok(())
}
