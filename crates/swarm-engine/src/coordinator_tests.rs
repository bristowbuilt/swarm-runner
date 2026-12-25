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

#[test]
fn exception_guidance_lists_immutable_paths_and_state_specific_replies() -> R {
    use crate::plan_gate::exception_guidance;
    use crate::prompts::ExceptionReply;
    use swarm_core::config::PlanningConfig;
    use swarm_core::scheduler::RunState;

    let planning = PlanningConfig {
        frozen_paths: vec!["legacy/**".into()],
        ..PlanningConfig::default()
    };
    for (state, fence, action) in [
        (RunState::Running, false, "retry_ticket"),
        (RunState::Running, true, "expand_ticket_fence"),
        (RunState::FinalVerification, false, "request_gate_override"),
        (RunState::BlindCouncil, false, "request_gate_override"),
    ] {
        let (brief, contract) =
            exception_guidance(&planning, &["scripts/check.sh".into()], state, fence);
        assert!(brief.contains("`legacy/**`"));
        assert!(brief.contains("`scripts/check.sh`"));
        assert_eq!(
            contract.contains("request_gate_override"),
            state != RunState::Running
        );
        for gate in [
            "full_check_on_head",
            "locked_spec_tests",
            "project_check:<id>",
            "blind_council_passed",
        ] {
            assert!(contract.contains(gate), "missing {gate}");
        }
        let mut examples = contract.lines().filter(|line| line.starts_with('{'));
        let first = examples.next().ok_or("missing action example")?;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(first)?["action"],
            action
        );
        serde_json::from_str::<ExceptionReply>(first)?;
        let append = examples.next().ok_or("missing append example")?;
        let ExceptionReply::AppendTickets { tickets } = serde_json::from_str(append)? else {
            return Err("expected append_tickets".into());
        };
        let ticket = tickets.first().ok_or("missing ticket")?;
        assert_eq!(ticket.owned_paths, ["src/export.rs", "tests/export.rs"]);
        assert!((3..=6).contains(&ticket.acceptance_scenarios.len()));
        assert!(append.contains("\"depends_on\""));
    }
    Ok(())
}
