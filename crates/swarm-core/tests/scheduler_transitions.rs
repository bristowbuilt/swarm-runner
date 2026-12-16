use std::collections::BTreeMap;

use swarm_core::council::{AuditVerdict, FindingSeverity};
use swarm_core::error::CoreError;
use swarm_core::gates::ProofKind;
use swarm_core::ids::{CommitSha, MemberName, RunId, SpecId, TicketId, TreeOid};
use swarm_core::scheduler::{
    RunSnapshot, RunState, SchedulerAction, SchedulerEvent, WorkflowScheduler,
};
use swarm_core::spec::{CriterionVerdict, RedTestEvidence, SpecVerdict};
use swarm_core::ticket::{Ticket, TicketState};
use swarm_core::types::{BudgetConfig, ModelFamily, Rigour};

fn make_ticket(id: &str, owned: &[&str], deps: &[&str]) -> Result<Ticket, CoreError> {
    Ok(Ticket {
        id: TicketId::parse(id)?,
        title: format!("Ticket {id}"),
        goal: format!("Implement slice {id}"),
        state: TicketState::WaitingDeps,
        owned_paths: owned.iter().map(|s| (*s).to_owned()).collect(),
        depends_on: deps
            .iter()
            .map(|s| TicketId::parse(s))
            .collect::<Result<Vec<_>, _>>()?,
        base_sha: None,
        head_sha: None,
        merged_sha: None,
        revision_count: 0,
    })
}

fn sha(ch: char) -> Result<CommitSha, CoreError> {
    CommitSha::parse(&std::iter::repeat_n(ch, 7).collect::<String>())
}

fn tree(ch: char) -> Result<TreeOid, CoreError> {
    TreeOid::parse(&std::iter::repeat_n(ch, 7).collect::<String>())
}

fn assert_no_coord_wake(actions: &[SchedulerAction]) -> Result<(), String> {
    for action in actions {
        if matches!(
            action,
            SchedulerAction::WakeCoordinatorKickoff | SchedulerAction::WakeCoordinatorException(_)
        ) {
            return Err(format!("unexpected coordinator wakeup: {action:?}"));
        }
    }
    Ok(())
}

fn run_standard_ticket(
    snap: &mut RunSnapshot,
    ticket: &str,
    spec: &str,
    seed: char,
) -> Result<(), CoreError> {
    let tid = TicketId::parse(ticket)?;
    let sid = SpecId::parse(spec)?;
    let test_path = format!("tests/{ticket}_spec.rs");
    let c_spec = sha(seed)?;
    let c_build = sha(seed)?;
    let c_tree = tree(seed)?;

    WorkflowScheduler::advance(
        snap,
        SchedulerEvent::SpecSubmitted {
            ticket_id: tid.clone(),
            spec_id: sid.clone(),
            author: MemberName::parse("spec-author-1")?,
            commit_sha: c_spec,
            test_paths: vec![test_path.clone()],
            non_goals: vec![],
        },
    )?;
    WorkflowScheduler::advance(
        snap,
        SchedulerEvent::RedTestEvaluated {
            ticket_id: tid.clone(),
            spec_id: sid.clone(),
            evidence: RedTestEvidence {
                compiled: true,
                total_tests: 2,
                failed_tests: 2,
                non_hollow: true,
                detail: "red ok".to_owned(),
            },
        },
    )?;
    let mut hashes = BTreeMap::new();
    hashes.insert(test_path, "deadbeef".to_owned());
    WorkflowScheduler::advance(
        snap,
        SchedulerEvent::SpecVerdictSubmitted {
            ticket_id: tid.clone(),
            spec_id: sid,
            verdict: SpecVerdict {
                correctness: CriterionVerdict::Pass,
                simplicity: CriterionVerdict::Pass,
                scope_fit: CriterionVerdict::Pass,
                reviewer: MemberName::parse("spec-rev-1")?,
                reviewed_at_utc: "2026-12-15T00:00:00Z".to_owned(),
            },
            file_hashes: hashes,
        },
    )?;
    WorkflowScheduler::advance(
        snap,
        SchedulerEvent::BuilderCommitted {
            ticket_id: tid.clone(),
            commit_sha: c_build.clone(),
        },
    )?;
    WorkflowScheduler::advance(
        snap,
        SchedulerEvent::FastCheckCompleted {
            ticket_id: tid.clone(),
            commit_sha: c_build.clone(),
            code_tree_oid: c_tree.clone(),
            actor: MemberName::parse("builder-1")?,
            passed: true,
            summary: "ok".to_owned(),
            timestamp_utc: "2026-12-15T00:05:00Z".to_owned(),
        },
    )?;
    WorkflowScheduler::advance(
        snap,
        SchedulerEvent::DiffSignoffSubmitted {
            ticket_id: tid.clone(),
            reviewer: MemberName::parse("diff-rev-1")?,
            builder: MemberName::parse("builder-1")?,
            commit_sha: c_build.clone(),
            code_tree_oid: c_tree.clone(),
            approved: true,
            summary: "lgtm".to_owned(),
            timestamp_utc: "2026-12-15T00:06:00Z".to_owned(),
        },
    )?;
    WorkflowScheduler::advance(
        snap,
        SchedulerEvent::MergeCompleted {
            ticket_id: tid,
            merged_sha: c_build.clone(),
            new_run_root_head: c_build,
            new_code_tree_oid: c_tree,
        },
    )?;
    Ok(())
}

#[test]
fn tweak_happy_path_completes_without_coordinator_turns() -> Result<(), Box<dyn std::error::Error>>
{
    let mut tweak = RunSnapshot::new(
        RunId::parse("run-tweak")?,
        Rigour::Tweak,
        vec![ModelFamily::Claude],
        vec![],
        BudgetConfig::default(),
    );
    let actions = WorkflowScheduler::advance(
        &mut tweak,
        SchedulerEvent::RunLaunched {
            pre_split_tickets: Some(vec![make_ticket("t1", &["src/a.rs"], &[])?]),
        },
    )?;
    assert_no_coord_wake(&actions)?;
    assert_eq!(
        actions,
        vec![SchedulerAction::DispatchBuilder {
            ticket_id: TicketId::parse("t1")?,
        }]
    );

    WorkflowScheduler::advance(
        &mut tweak,
        SchedulerEvent::BuilderCommitted {
            ticket_id: TicketId::parse("t1")?,
            commit_sha: sha('a')?,
        },
    )?;
    let queued = WorkflowScheduler::advance(
        &mut tweak,
        SchedulerEvent::FastCheckCompleted {
            ticket_id: TicketId::parse("t1")?,
            commit_sha: sha('a')?,
            code_tree_oid: tree('1')?,
            actor: MemberName::parse("builder-1")?,
            passed: true,
            summary: "ok".to_owned(),
            timestamp_utc: "2026-12-15T00:01:00Z".to_owned(),
        },
    )?;
    assert_eq!(
        queued,
        vec![SchedulerAction::EnqueueMerge {
            ticket_id: TicketId::parse("t1")?,
            commit_sha: sha('a')?,
        }]
    );
    WorkflowScheduler::advance(
        &mut tweak,
        SchedulerEvent::MergeCompleted {
            ticket_id: TicketId::parse("t1")?,
            merged_sha: sha('b')?,
            new_run_root_head: sha('b')?,
            new_code_tree_oid: tree('2')?,
        },
    )?;
    let done = WorkflowScheduler::advance(
        &mut tweak,
        SchedulerEvent::FinalCheckCompleted {
            kind: ProofKind::FullCheck,
            commit_sha: sha('b')?,
            code_tree_oid: tree('2')?,
            actor: MemberName::parse("broker")?,
            passed: true,
            summary: "full ok".to_owned(),
            timestamp_utc: "2026-12-15T00:02:00Z".to_owned(),
        },
    )?;
    assert_eq!(tweak.state, RunState::Completed);
    assert_eq!(done, vec![SchedulerAction::CompleteRun]);
    Ok(())
}

#[test]
fn fast_happy_path_completes_without_coordinator_turns() -> Result<(), Box<dyn std::error::Error>> {
    let mut fast = RunSnapshot::new(
        RunId::parse("run-fast")?,
        Rigour::Fast,
        vec![ModelFamily::Claude, ModelFamily::Gemini],
        vec![],
        BudgetConfig::default(),
    );
    let launched = WorkflowScheduler::advance(
        &mut fast,
        SchedulerEvent::RunLaunched {
            pre_split_tickets: Some(vec![make_ticket("t1", &["src/b.rs"], &[])?]),
        },
    )?;
    assert_no_coord_wake(&launched)?;
    WorkflowScheduler::advance(
        &mut fast,
        SchedulerEvent::BuilderCommitted {
            ticket_id: TicketId::parse("t1")?,
            commit_sha: sha('c')?,
        },
    )?;
    WorkflowScheduler::advance(
        &mut fast,
        SchedulerEvent::FastCheckCompleted {
            ticket_id: TicketId::parse("t1")?,
            commit_sha: sha('c')?,
            code_tree_oid: tree('3')?,
            actor: MemberName::parse("builder-1")?,
            passed: true,
            summary: "fast ok".to_owned(),
            timestamp_utc: "2026-12-15T00:03:00Z".to_owned(),
        },
    )?;
    assert_eq!(fast.tickets[0].state, TicketState::DiffReview);
    WorkflowScheduler::advance(
        &mut fast,
        SchedulerEvent::DiffSignoffSubmitted {
            ticket_id: TicketId::parse("t1")?,
            reviewer: MemberName::parse("reviewer-1")?,
            builder: MemberName::parse("builder-1")?,
            commit_sha: sha('c')?,
            code_tree_oid: tree('3')?,
            approved: true,
            summary: "clean".to_owned(),
            timestamp_utc: "2026-12-15T00:04:00Z".to_owned(),
        },
    )?;
    WorkflowScheduler::advance(
        &mut fast,
        SchedulerEvent::MergeCompleted {
            ticket_id: TicketId::parse("t1")?,
            merged_sha: sha('d')?,
            new_run_root_head: sha('d')?,
            new_code_tree_oid: tree('4')?,
        },
    )?;
    WorkflowScheduler::advance(
        &mut fast,
        SchedulerEvent::FinalCheckCompleted {
            kind: ProofKind::FullCheck,
            commit_sha: sha('d')?,
            code_tree_oid: tree('4')?,
            actor: MemberName::parse("broker")?,
            passed: true,
            summary: "full ok".to_owned(),
            timestamp_utc: "2026-12-15T00:05:00Z".to_owned(),
        },
    )?;
    assert_eq!(fast.state, RunState::Completed);
    Ok(())
}

#[test]
fn standard_dag_unblocks_deps_on_merge_and_completes_with_council()
-> Result<(), Box<dyn std::error::Error>> {
    let mut snap = RunSnapshot::new(
        RunId::parse("run-std")?,
        Rigour::Standard,
        vec![ModelFamily::Claude, ModelFamily::DeepSeek],
        vec![],
        BudgetConfig::default(),
    );
    let launched = WorkflowScheduler::advance(
        &mut snap,
        SchedulerEvent::RunLaunched {
            pre_split_tickets: None,
        },
    )?;
    assert_eq!(launched, vec![SchedulerAction::WakeCoordinatorKickoff]);

    let t1 = make_ticket("t1", &["src/core.rs"], &[])?;
    let t2 = make_ticket("t2", &["src/core.rs", "src/ext.rs"], &["t1"])?;
    let planned = WorkflowScheduler::advance(
        &mut snap,
        SchedulerEvent::PlanSubmitted {
            tickets: vec![t1, t2],
        },
    )?;
    assert_no_coord_wake(&planned)?;
    assert_eq!(snap.tickets[0].state, TicketState::SpecAuthoring);
    assert_eq!(snap.tickets[1].state, TicketState::WaitingDeps);

    run_standard_ticket(&mut snap, "t1", "spec-1", '1')?;
    assert_eq!(snap.tickets[0].state, TicketState::Merged);
    assert_eq!(snap.tickets[1].state, TicketState::SpecAuthoring);

    run_standard_ticket(&mut snap, "t2", "spec-2", '2')?;
    assert_eq!(snap.state, RunState::FinalVerification);

    WorkflowScheduler::advance(
        &mut snap,
        SchedulerEvent::FinalCheckCompleted {
            kind: ProofKind::FullCheck,
            commit_sha: sha('2')?,
            code_tree_oid: tree('2')?,
            actor: MemberName::parse("broker")?,
            passed: true,
            summary: "ok".to_owned(),
            timestamp_utc: "2026-12-15T00:10:00Z".to_owned(),
        },
    )?;
    let council_actions = WorkflowScheduler::advance(
        &mut snap,
        SchedulerEvent::FinalCheckCompleted {
            kind: ProofKind::SpecTests,
            commit_sha: sha('2')?,
            code_tree_oid: tree('2')?,
            actor: MemberName::parse("broker")?,
            passed: true,
            summary: "ok".to_owned(),
            timestamp_utc: "2026-12-15T00:10:01Z".to_owned(),
        },
    )?;
    assert!(matches!(
        council_actions.first(),
        Some(SchedulerAction::StartBlindCouncil { .. })
    ));

    WorkflowScheduler::advance(
        &mut snap,
        SchedulerEvent::CouncilJudgeSubmitted {
            judge: MemberName::parse("judge-1")?,
            judge_family: ModelFamily::Claude,
            findings: vec![(
                FindingSeverity::P1,
                "src/ext.rs".to_owned(),
                "edge case".to_owned(),
            )],
        },
    )?;
    let audit = WorkflowScheduler::advance(
        &mut snap,
        SchedulerEvent::CouncilJudgeSubmitted {
            judge: MemberName::parse("judge-2")?,
            judge_family: ModelFamily::DeepSeek,
            findings: vec![],
        },
    )?;
    assert!(matches!(
        audit.first(),
        Some(SchedulerAction::StartTraceAudit { .. })
    ));

    let done = WorkflowScheduler::advance(
        &mut snap,
        SchedulerEvent::CouncilAuditSubmitted {
            finding_id: 1,
            auditor: MemberName::parse("auditor-1")?,
            verdict: AuditVerdict::FalsePositive,
            note: Some("guarded by caller".to_owned()),
        },
    )?;
    assert_eq!(done, vec![SchedulerAction::CompleteRun]);
    assert_eq!(snap.state, RunState::Completed);
    Ok(())
}
