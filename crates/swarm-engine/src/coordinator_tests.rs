//! What `@coordinator` is told about a ticket that ran out of revisions.

use swarm_core::gates::{ProofKind, ProofRecord};
use swarm_core::ids::{CommitSha, MemberName, RepoId, RunId, SpecId, TicketId, TreeOid};
use swarm_core::ports::CheckStatus;
use swarm_core::scheduler::RunSnapshot;
use swarm_core::spec::{CriterionVerdict, SpecRecord, SpecState, SpecVerdict};
use swarm_core::types::{BudgetConfig, Rigour};

use crate::coordinator::rejection_evidence;

type R<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn proof(ticket: &str, status: CheckStatus, summary: &str) -> R<ProofRecord> {
    Ok(ProofRecord {
        ticket_id: Some(TicketId::parse(ticket)?),
        kind: ProofKind::FastCheck,
        commit_sha: CommitSha::parse(&"a".repeat(40))?,
        code_tree_oid: TreeOid::parse(&"b".repeat(40))?,
        actor: MemberName::parse("hub")?,
        passed: status == CheckStatus::Passed,
        status,
        summary: summary.to_owned(),
        output: Some(format!("{summary} output")),
        duration_ms: 0,
        env_keys: Vec::new(),
        inherited_from_baseline: false,
        created_at_utc: String::new(),
    })
}

#[test]
fn rejection_evidence_quotes_only_the_reason_the_ticket_came_back() -> R {
    let mut snap = RunSnapshot::new(
        RepoId::parse("repo-1")?,
        RunId::parse("run-1")?,
        Rigour::Fast,
        CommitSha::parse(&"0".repeat(40))?,
        TreeOid::parse(&"0".repeat(40))?,
        Vec::new(),
        Vec::new(),
        BudgetConfig::default(),
    )?;
    let t1 = TicketId::parse("t1")?;
    let mut spec = SpecRecord::new_draft(
        SpecId::parse("spec-1")?,
        t1.clone(),
        1,
        MemberName::parse("spec-t1")?,
        CommitSha::parse(&"a".repeat(40))?,
        &["tests/t1.py".to_owned()],
        Vec::new(),
    )?;
    spec.verdict = Some(SpecVerdict {
        correctness: CriterionVerdict::Revise("too loose".to_owned()),
        simplicity: CriterionVerdict::Pass,
        scope_fit: CriterionVerdict::Pass,
        reviewer: MemberName::parse("specrev-t1")?,
        reviewed_at_utc: String::new(),
    });
    snap.specs.push(spec);
    snap.proofs.push(proof("t1", CheckStatus::Failed, "ruff")?);
    snap.proofs.push(proof("t2", CheckStatus::Failed, "other")?);

    snap.specs[0].state = SpecState::Reviewing;
    let review = rejection_evidence(&snap, &t1);
    assert!(review.contains("too loose") && !review.contains("ruff"));
    assert!(!review.contains("Locked spec tests"));

    snap.specs[0].state = SpecState::Locked;
    let check = rejection_evidence(&snap, &t1);
    assert!(check.contains("ruff output") && !check.contains("too loose"));
    assert!(check.contains("tests/t1.py") && !check.contains("other"));

    snap.proofs.push(proof("t1", CheckStatus::Passed, "clean")?);
    let passed = rejection_evidence(&snap, &t1);
    assert!(!passed.contains("Last rejection"), "{passed}");
    Ok(())
}
