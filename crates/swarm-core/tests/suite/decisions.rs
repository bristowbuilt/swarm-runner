use std::collections::BTreeMap;

use proptest::prelude::*;
use swarm_core::council::FindingSeverity;
use swarm_core::error::CoreError;
use swarm_core::gates::{DecisionKind, DecisionStatus, ProofKind, evaluate_completion_gate};
use swarm_core::ports::CheckStatus;
use swarm_core::scheduler::{PauseReason, RunSnapshot, RunState, SchedulerAction, SchedulerEvent};
use swarm_core::spec::SpecState;
use swarm_core::ticket::TicketState;
use swarm_core::types::{ModelFamily, Rigour};

use crate::support::{
    R, adv, commit, fast_check, final_check, finding, judge, launch, lock_spec, member, merge_with,
    opened_card, pass_final_checks, resolve, sha, signoff, snapshot, test_path, ticket, tid,
    two_families, usage,
};

/// Formal run whose merge reports a tampered spec file and an unreviewed commit; the
/// passing blind council on the final tree covers the unreviewed commit, so only the
/// tampered spec is left to waive.
fn run_with_two_waivable_blockers() -> R<(RunSnapshot, Vec<SchedulerAction>)> {
    let mut snap = snapshot(Rigour::Formal, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    lock_spec(&mut snap, "t1", "spec-1")?;
    commit(&mut snap, "t1", '1')?;
    fast_check(&mut snap, "t1", '1', CheckStatus::Passed)?;
    signoff(&mut snap, "t1", '1', true)?;
    let tampered = BTreeMap::from([(test_path("t1"), "e".repeat(40))]);
    merge_with(&mut snap, "t1", '1', 1, &tampered)?;
    pass_final_checks(&mut snap)?;
    judge(&mut snap, 0, vec![])?;
    let actions = judge(&mut snap, 1, vec![])?;
    Ok((snap, actions))
}

#[test]
fn approving_the_gate_card_completes_once_council_covers_unreviewed_commits() -> R {
    let (mut snap, actions) = run_with_two_waivable_blockers()?;
    let first = opened_card(&actions)?;
    assert_eq!(snap.state, RunState::Paused);
    assert_eq!(snap.paused_from, Some(RunState::BlindCouncil));
    let card = snap.decisions.last().ok_or("no card")?;
    assert_eq!(card.gate_id.as_deref(), Some("locked_spec_tests"));
    assert_eq!(card.kind, DecisionKind::GateOverride);

    let done = resolve(&mut snap, &first, DecisionStatus::Approved, None)?;
    assert_eq!(
        done,
        vec![SchedulerAction::CompleteRun {
            waived_gates: vec!["locked_spec_tests".to_owned()]
        }]
    );
    assert!(matches!(
        resolve(&mut snap, &first, DecisionStatus::Approved, None),
        Err(CoreError::InvalidTransition { .. })
    ));
    assert_eq!(snap.state, RunState::Completed);
    let gate = evaluate_completion_gate(&snap.gate_input());
    assert!(gate.passed);
    assert_eq!(gate.approved_overrides.len(), 1);
    Ok(())
}

#[test]
fn rejecting_a_decision_card_cancels_the_run() -> R {
    let (mut snap, actions) = run_with_two_waivable_blockers()?;
    let card = opened_card(&actions)?;
    let cancelled = resolve(&mut snap, &card, DecisionStatus::Rejected, None)?;
    assert_eq!(cancelled, vec![SchedulerAction::CancelRun]);
    assert_eq!(snap.state, RunState::Cancelled);
    assert!(adv(&mut snap, SchedulerEvent::OwnerResumed).is_err());
    Ok(())
}

#[test]
fn budget_pause_resumes_only_through_its_card_with_a_valid_cap() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    snap.budget.max_cost_usd = Some(1.0);
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    let paused = adv(
        &mut snap,
        SchedulerEvent::TurnUsageRecorded {
            member: member("builder-1")?,
            usage: usage(1.5),
            member_turns: 1,
        },
    )?;
    let card = opened_card(&paused)?;
    assert_eq!(snap.pause_reason, Some(PauseReason::BudgetExceeded));
    assert!(matches!(
        adv(&mut snap, SchedulerEvent::OwnerResumed),
        Err(CoreError::InvalidTransition { .. })
    ));
    assert!(matches!(
        resolve(&mut snap, &card, DecisionStatus::Approved, Some(-1.0)),
        Err(CoreError::InvalidConfig(_))
    ));
    assert_eq!(snap.decisions[0].status, DecisionStatus::Pending);
    // An approval that does not lift the tripped cap above the $1.50 spent is refused.
    for cap in [None, Some(1.5), Some(1.2)] {
        assert!(matches!(
            resolve(&mut snap, &card, DecisionStatus::Approved, cap),
            Err(CoreError::InvalidTransition { .. })
        ));
    }
    assert_eq!(snap.decisions[0].status, DecisionStatus::Pending);

    let resumed = resolve(&mut snap, &card, DecisionStatus::Approved, Some(3.0))?;
    assert_eq!(resumed, vec![SchedulerAction::ResumeRun]);
    assert_eq!(snap.state, RunState::Running);
    assert_eq!(snap.budget.max_cost_usd, Some(3.0));
    assert_eq!(snap.pause_reason, None);

    let quiet = adv(
        &mut snap,
        SchedulerEvent::TurnUsageRecorded {
            member: member("builder-1")?,
            usage: usage(0.5),
            member_turns: 2,
        },
    )?;
    assert_eq!(quiet, Vec::new());
    Ok(())
}

#[test]
fn owner_pause_restores_the_exact_prior_state() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    adv(&mut snap, SchedulerEvent::OwnerPaused)?;
    assert_eq!(snap.paused_from, Some(RunState::Planning));
    assert_eq!(adv(&mut snap, SchedulerEvent::OwnerPaused)?, Vec::new());
    adv(&mut snap, SchedulerEvent::OwnerResumed)?;
    assert_eq!(snap.state, RunState::Planning);
    assert!(adv(&mut snap, SchedulerEvent::OwnerResumed).is_err());
    Ok(())
}

#[test]
fn populated_snapshot_and_events_round_trip_through_json() -> R {
    let (snap, _) = run_with_two_waivable_blockers()?;
    assert!(!snap.ticket_builders.is_empty() && !snap.decisions.is_empty());
    assert!(snap.specs.iter().any(|s| s.state == SpecState::Locked));
    let json = serde_json::to_string(&snap)?;
    let back: RunSnapshot = serde_json::from_str(&json)?;
    assert_eq!(back, snap);

    let events = vec![
        SchedulerEvent::OwnerPaused,
        SchedulerEvent::TicketsAppended {
            tickets: vec![ticket("t9", &["src/z.rs"], &[])?],
        },
        SchedulerEvent::CouncilJudgeSubmitted {
            round_id: "council-1".to_owned(),
            judge: member("judge-1-1")?,
            judge_family: ModelFamily::Other("mistral".to_owned()),
            findings: vec![finding(FindingSeverity::P0, "src/a.rs")],
            coverage: None,
        },
        SchedulerEvent::DecisionResolved {
            card_id: snap.decisions[0].id.clone(),
            status: DecisionStatus::Approved,
            choice: Some("Approve".to_owned()),
            note: None,
            new_max_cost_usd: Some(2.5),
            new_max_turns_per_worker: Some(50),
            reassignment: None,
            drop_judge: None,
        },
        SchedulerEvent::FinalCheckCompleted {
            kind: ProofKind::ProjectCheck("bench".to_owned()),
            commit_sha: sha('a')?,
            new_run_root_head: Some(sha('c')?),
            code_tree_oid: crate::support::tree('b')?,
            actor: member("broker")?,
            status: CheckStatus::EnvironmentFailure,
            summary: "no gpu".to_owned(),
            output: None,
            duration_ms: 0,
            env_keys: Vec::new(),
            timestamp_utc: crate::support::TS.to_owned(),
        },
    ];
    let json = serde_json::to_string(&events)?;
    let back: Vec<SchedulerEvent> = serde_json::from_str(&json)?;
    assert_eq!(back, events);
    Ok(())
}

fn run_random_ops(ops: Vec<u8>) -> R {
    let mut snap = snapshot(Rigour::Tweak, &[ModelFamily::Claude], &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    for op in ops {
        let _ = match op {
            0 => commit(&mut snap, "t1", 'a'),
            1 => fast_check(&mut snap, "t1", 'a', CheckStatus::Passed),
            2 => merge_with(&mut snap, "t1", 'a', 0, &BTreeMap::new()),
            3 => final_check(&mut snap, ProofKind::FullCheck, CheckStatus::Passed)
                .map_err(|e| CoreError::CorruptState(e.to_string())),
            4 => adv(&mut snap, SchedulerEvent::OwnerPaused),
            5 => adv(&mut snap, SchedulerEvent::OwnerResumed),
            _ => adv(
                &mut snap,
                SchedulerEvent::TicketRetried {
                    ticket_id: tid("t1")?,
                },
            ),
        };
        if snap.state == RunState::Completed {
            if !evaluate_completion_gate(&snap.gate_input()).passed {
                return Err("completed run fails its gate".into());
            }
            if snap.tickets.iter().any(|t| t.state != TicketState::Merged) {
                return Err("completed run has unmerged tickets".into());
            }
        }
    }
    Ok(())
}

proptest! {
    #[test]
    fn completed_runs_always_satisfy_the_completion_gate(ops in proptest::collection::vec(0u8..7, 1..24)) {
        let result = run_random_ops(ops);
        prop_assert!(result.is_ok(), "{:?}", result.err().map(|e| e.to_string()));
    }
}
