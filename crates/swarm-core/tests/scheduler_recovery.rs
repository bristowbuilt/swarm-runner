use std::collections::BTreeMap;

use proptest::prelude::*;
use swarm_core::error::CoreError;
use swarm_core::gates::{DecisionStatus, ProofKind, evaluate_completion_gate};
use swarm_core::ids::{CommitSha, MemberName, RunId, SpecId, TicketId, TreeOid};
use swarm_core::scheduler::{
    CoordinatorException, PauseReason, RunSnapshot, RunState, SchedulerAction, SchedulerEvent,
    WorkflowScheduler,
};
use swarm_core::spec::{CriterionVerdict, RedTestEvidence, SpecVerdict};
use swarm_core::ticket::{Ticket, TicketState};
use swarm_core::types::{BudgetConfig, ModelFamily, Rigour, UsageMetrics};

fn make_ticket(id: &str, owned: &[&str]) -> Result<Ticket, CoreError> {
    Ok(Ticket {
        id: TicketId::parse(id)?,
        title: format!("Ticket {id}"),
        goal: format!("Implement slice {id}"),
        state: TicketState::WaitingDeps,
        owned_paths: owned.iter().map(|s| (*s).to_owned()).collect(),
        depends_on: vec![],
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

fn finish_standard_ticket(
    snap: &mut RunSnapshot,
    ticket: &str,
    spec: &str,
    seed: char,
) -> Result<(), CoreError> {
    let tid = TicketId::parse(ticket)?;
    let sid = SpecId::parse(spec)?;
    let test_path = format!("tests/{ticket}_spec.rs");
    let c_sha = sha(seed)?;
    let c_tree = tree(seed)?;

    WorkflowScheduler::advance(
        snap,
        SchedulerEvent::SpecSubmitted {
            ticket_id: tid.clone(),
            spec_id: sid.clone(),
            author: MemberName::parse("spec-author-1")?,
            commit_sha: c_sha.clone(),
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
            commit_sha: c_sha.clone(),
        },
    )?;
    WorkflowScheduler::advance(
        snap,
        SchedulerEvent::FastCheckCompleted {
            ticket_id: tid.clone(),
            commit_sha: c_sha.clone(),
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
            commit_sha: c_sha.clone(),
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
            merged_sha: c_sha.clone(),
            new_run_root_head: c_sha,
            new_code_tree_oid: c_tree,
        },
    )?;
    Ok(())
}

#[test]
fn formal_single_family_degrades_cleanly_and_budget_pauses()
-> Result<(), Box<dyn std::error::Error>> {
    let mut snap = RunSnapshot::new(
        RunId::parse("run-formal")?,
        Rigour::Formal,
        vec![ModelFamily::Gemini],
        vec![],
        BudgetConfig {
            max_cost_usd: Some(5.0),
            max_turns_per_worker: 40,
            max_concurrent_agent_turns: 8,
            max_concurrent_build_jobs: 4,
        },
    );
    WorkflowScheduler::advance(
        &mut snap,
        SchedulerEvent::RunLaunched {
            pre_split_tickets: Some(vec![make_ticket("t1", &["src/lib.rs"])?]),
        },
    )?;
    let paused = WorkflowScheduler::advance(
        &mut snap,
        SchedulerEvent::TurnUsageRecorded {
            member: MemberName::parse("spec-1")?,
            usage: UsageMetrics {
                input_tokens: 1000,
                output_tokens: 500,
                cache_read_tokens: 0,
                cost_usd: Some(5.25),
                duration_ms: 400,
            },
            member_turns: 2,
        },
    )?;
    assert_eq!(snap.state, RunState::Paused);
    assert_eq!(snap.pause_reason, Some(PauseReason::BudgetExceeded));
    let card_id = match paused.first() {
        Some(SchedulerAction::OpenDecisionCard { card_id }) => card_id.clone(),
        other => return Err(format!("expected OpenDecisionCard, got {other:?}").into()),
    };
    snap.budget.max_cost_usd = Some(10.0);
    WorkflowScheduler::advance(
        &mut snap,
        SchedulerEvent::DecisionResolved {
            card_id,
            status: DecisionStatus::Approved,
            choice: Some("Raise cap".to_owned()),
            note: None,
        },
    )?;
    assert_eq!(snap.state, RunState::Running);

    finish_standard_ticket(&mut snap, "t1", "spec-1", '3')?;
    for kind in [
        ProofKind::FullCheck,
        ProofKind::SpecTests,
        ProofKind::ProjectCheck("formal".to_owned()),
    ] {
        let actions = WorkflowScheduler::advance(
            &mut snap,
            SchedulerEvent::FinalCheckCompleted {
                kind,
                commit_sha: sha('3')?,
                code_tree_oid: tree('3')?,
                actor: MemberName::parse("broker")?,
                passed: true,
                summary: "ok".to_owned(),
                timestamp_utc: "2026-12-15T00:12:00Z".to_owned(),
            },
        )?;
        if let Some(SchedulerAction::StartBlindCouncil { plan, .. }) = actions.first() {
            assert!(plan.is_degraded_single_family());
            assert_eq!(plan.judge_count(), 1);
        }
    }
    assert_eq!(snap.state, RunState::BlindCouncil);
    WorkflowScheduler::advance(
        &mut snap,
        SchedulerEvent::CouncilJudgeSubmitted {
            judge: MemberName::parse("judge-1")?,
            judge_family: ModelFamily::Gemini,
            findings: vec![],
        },
    )?;
    assert_eq!(snap.state, RunState::Completed);
    Ok(())
}

#[test]
fn revision_cap_and_merge_conflict_bounce_and_escalate() -> Result<(), Box<dyn std::error::Error>> {
    let mut snap = RunSnapshot::new(
        RunId::parse("run-esc")?,
        Rigour::Fast,
        vec![ModelFamily::Claude, ModelFamily::OpenAi],
        vec![],
        BudgetConfig::default(),
    );
    WorkflowScheduler::advance(
        &mut snap,
        SchedulerEvent::RunLaunched {
            pre_split_tickets: Some(vec![make_ticket("t1", &["src/x.rs"])?]),
        },
    )?;
    let tid = TicketId::parse("t1")?;
    for round in 0..4 {
        WorkflowScheduler::advance(
            &mut snap,
            SchedulerEvent::BuilderCommitted {
                ticket_id: tid.clone(),
                commit_sha: sha('a')?,
            },
        )?;
        WorkflowScheduler::advance(
            &mut snap,
            SchedulerEvent::FastCheckCompleted {
                ticket_id: tid.clone(),
                commit_sha: sha('a')?,
                code_tree_oid: tree('1')?,
                actor: MemberName::parse("builder-1")?,
                passed: true,
                summary: "ok".to_owned(),
                timestamp_utc: "2026-12-15T00:00:00Z".to_owned(),
            },
        )?;
        if round == 0 {
            WorkflowScheduler::advance(
                &mut snap,
                SchedulerEvent::DiffSignoffSubmitted {
                    ticket_id: tid.clone(),
                    reviewer: MemberName::parse("rev-1")?,
                    builder: MemberName::parse("builder-1")?,
                    commit_sha: sha('a')?,
                    code_tree_oid: tree('1')?,
                    approved: true,
                    summary: "ok".to_owned(),
                    timestamp_utc: "2026-12-15T00:00:01Z".to_owned(),
                },
            )?;
            let bounced = WorkflowScheduler::advance(
                &mut snap,
                SchedulerEvent::MergeConflict {
                    ticket_id: tid.clone(),
                    detail: "integration check failed".to_owned(),
                },
            )?;
            assert_eq!(snap.tickets[0].state, TicketState::Building);
            assert_eq!(
                bounced,
                vec![SchedulerAction::DispatchBuilder {
                    ticket_id: tid.clone(),
                }]
            );
            continue;
        }
        let actions = WorkflowScheduler::advance(
            &mut snap,
            SchedulerEvent::DiffSignoffSubmitted {
                ticket_id: tid.clone(),
                reviewer: MemberName::parse("rev-1")?,
                builder: MemberName::parse("builder-1")?,
                commit_sha: sha('a')?,
                code_tree_oid: tree('1')?,
                approved: false,
                summary: "needs work".to_owned(),
                timestamp_utc: "2026-12-15T00:00:01Z".to_owned(),
            },
        )?;
        if round == 3 {
            assert!(matches!(
                actions.first(),
                Some(SchedulerAction::WakeCoordinatorException(
                    CoordinatorException::ReviewRoundsExceeded { .. }
                ))
            ));
        }
    }
    Ok(())
}

proptest! {
    #[test]
    fn completed_state_always_satisfies_completion_gate(ops in proptest::collection::vec(0u8..6, 1..24)) {
        let Ok(run_id) = RunId::parse("prop-run") else {
            return Err(TestCaseError::fail("valid run id"));
        };
        let Ok(t1) = make_ticket("t1", &["src/a.rs"]) else {
            return Err(TestCaseError::fail("valid ticket"));
        };
        let Ok(c1) = sha('a') else {
            return Err(TestCaseError::fail("valid sha"));
        };
        let Ok(tr1) = tree('1') else {
            return Err(TestCaseError::fail("valid tree"));
        };
        let Ok(actor) = MemberName::parse("broker") else {
            return Err(TestCaseError::fail("valid member"));
        };

        let mut snap = RunSnapshot::new(
            run_id,
            Rigour::Tweak,
            vec![ModelFamily::Claude],
            vec![],
            BudgetConfig::default(),
        );
        let _ = WorkflowScheduler::advance(
            &mut snap,
            SchedulerEvent::RunLaunched { pre_split_tickets: Some(vec![t1]) },
        );

        for op in ops {
            let Ok(tid) = TicketId::parse("t1") else {
                return Err(TestCaseError::fail("valid tid"));
            };
            let ev = match op {
                0 => SchedulerEvent::BuilderCommitted { ticket_id: tid, commit_sha: c1.clone() },
                1 => SchedulerEvent::FastCheckCompleted {
                    ticket_id: tid,
                    commit_sha: c1.clone(),
                    code_tree_oid: tr1.clone(),
                    actor: actor.clone(),
                    passed: true,
                    summary: "ok".to_owned(),
                    timestamp_utc: "2026-12-15T00:00:00Z".to_owned(),
                },
                2 => SchedulerEvent::MergeCompleted {
                    ticket_id: tid,
                    merged_sha: c1.clone(),
                    new_run_root_head: c1.clone(),
                    new_code_tree_oid: tr1.clone(),
                },
                3 => SchedulerEvent::FinalCheckCompleted {
                    kind: ProofKind::FullCheck,
                    commit_sha: c1.clone(),
                    code_tree_oid: tr1.clone(),
                    actor: actor.clone(),
                    passed: true,
                    summary: "ok".to_owned(),
                    timestamp_utc: "2026-12-15T00:00:01Z".to_owned(),
                },
                4 => SchedulerEvent::OwnerPaused,
                _ => SchedulerEvent::OwnerResumed,
            };
            let _ = WorkflowScheduler::advance(&mut snap, ev);
            if snap.state == RunState::Completed {
                let gate = evaluate_completion_gate(&snap.gate_input());
                prop_assert!(gate.passed);
                prop_assert!(
                    snap.tickets
                        .iter()
                        .filter(|t| t.state != TicketState::Cancelled)
                        .all(|t| t.state == TicketState::Merged)
                );
            }
        }
    }
}
