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
    assert!(
        adv(
            &mut snap,
            SchedulerEvent::OwnerResumed {
                actor: "owner".to_owned()
            }
        )
        .is_err()
    );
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
        adv(
            &mut snap,
            SchedulerEvent::OwnerResumed {
                actor: "owner".to_owned()
            }
        ),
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
    adv(
        &mut snap,
        SchedulerEvent::OwnerPaused {
            actor: "owner".to_owned(),
        },
    )?;
    assert_eq!(snap.paused_from, Some(RunState::Planning));
    assert_eq!(
        adv(
            &mut snap,
            SchedulerEvent::OwnerPaused {
                actor: "owner".to_owned()
            }
        )?,
        Vec::new()
    );
    adv(
        &mut snap,
        SchedulerEvent::OwnerResumed {
            actor: "owner".to_owned(),
        },
    )?;
    assert_eq!(snap.state, RunState::Planning);
    assert!(
        adv(
            &mut snap,
            SchedulerEvent::OwnerResumed {
                actor: "owner".to_owned()
            }
        )
        .is_err()
    );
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
        SchedulerEvent::OwnerPaused {
            actor: "owner".to_owned(),
        },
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
            actor: "owner".to_owned(),
        },
        SchedulerEvent::FinalChecksCompleted {
            results: vec![swarm_core::scheduler::FinalCheckOutcome {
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
                failure_signature: None,
                timestamp_utc: crate::support::TS.to_owned(),
            }],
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
            4 => adv(
                &mut snap,
                SchedulerEvent::OwnerPaused {
                    actor: "owner".to_owned(),
                },
            ),
            5 => adv(
                &mut snap,
                SchedulerEvent::OwnerResumed {
                    actor: "owner".to_owned(),
                },
            ),
            _ => adv(
                &mut snap,
                SchedulerEvent::TicketRetried {
                    ticket_id: tid("t1")?,
                    actor: "owner".to_owned(),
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

fn final_res(
    snap: &RunSnapshot,
    kind: ProofKind,
    status: CheckStatus,
    summary: &str,
) -> R<swarm_core::scheduler::FinalCheckOutcome> {
    Ok(swarm_core::scheduler::FinalCheckOutcome {
        kind,
        commit_sha: snap.run_root_head.clone().ok_or("no head")?,
        new_run_root_head: None,
        code_tree_oid: snap.code_tree_oid.clone().ok_or("no tree")?,
        actor: member("hub")?,
        status,
        summary: summary.to_owned(),
        output: Some(format!("{summary} detail")),
        failure_signature: None,
        duration_ms: 1,
        env_keys: vec!["PATH".to_owned()],
        timestamp_utc: "2026-12-17T00:00:01Z".to_owned(),
    })
}

fn reach_final(required: &[&str]) -> R<RunSnapshot> {
    let mut snap = snapshot(Rigour::Standard, &two_families(), required)?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    commit(&mut snap, "t1", '1')?;
    fast_check(&mut snap, "t1", '1', CheckStatus::Passed)?;
    merge_with(&mut snap, "t1", '2', 0, &BTreeMap::new())?;
    Ok(snap)
}

fn resolve_choice(
    snap: &mut RunSnapshot,
    card_id: &swarm_core::ids::DecisionCardId,
    choice: &str,
) -> R<Vec<SchedulerAction>> {
    Ok(adv(
        snap,
        SchedulerEvent::DecisionResolved {
            card_id: card_id.clone(),
            status: DecisionStatus::Approved,
            choice: Some(choice.to_owned()),
            note: None,
            new_max_cost_usd: None,
            new_max_turns_per_worker: None,
            reassignment: None,
            drop_judge: None,
            actor: "owner".to_owned(),
        },
    )?)
}

#[test]
fn two_env_faulted_final_checks_share_one_card_and_waive_together() -> R {
    let mut snap = reach_final(&["visual"])?;
    let r1 = final_res(
        &snap,
        ProofKind::FullCheck,
        CheckStatus::MissingTool,
        "cargo missing",
    )?;
    let r2 = final_res(
        &snap,
        ProofKind::ProjectCheck("visual".to_owned()),
        CheckStatus::MissingTool,
        "node missing",
    )?;
    adv(
        &mut snap,
        SchedulerEvent::FinalChecksCompleted {
            results: vec![r1, r2],
        },
    )?;
    let card = snap.pending_card().ok_or("no env card")?.clone();
    assert_eq!(
        card.reruns.len(),
        2,
        "both distinct checks must be on card.reruns"
    );
    let actions = resolve_choice(&mut snap, &card.id, "waive")?;
    assert!(snap.pending_card().is_none(), "must not open a second card");
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, SchedulerAction::StartBlindCouncil { .. }))
    );
    let waived: Vec<_> = snap
        .waived_checks()
        .into_iter()
        .map(|w| w.gate_id)
        .collect();
    assert!(waived.contains(&"full_check_on_head".to_owned()));
    assert!(waived.contains(&"project_check:visual".to_owned()));
    Ok(())
}

#[test]
fn waiving_visual_never_waives_verify_and_routes_work_failure_to_coordinator() -> R {
    let mut snap = reach_final(&["verify", "visual"])?;
    let r1 = final_res(&snap, ProofKind::FullCheck, CheckStatus::Passed, "ok")?;
    let r2 = final_res(
        &snap,
        ProofKind::ProjectCheck("verify".to_owned()),
        CheckStatus::Failed,
        "contract violated",
    )?;
    let r3 = final_res(
        &snap,
        ProofKind::ProjectCheck("visual".to_owned()),
        CheckStatus::MissingTool,
        "playwright missing",
    )?;
    adv(
        &mut snap,
        SchedulerEvent::FinalChecksCompleted {
            results: vec![r1, r2, r3],
        },
    )?;
    let card = snap.pending_card().ok_or("no env card")?.clone();
    assert!(card.body.contains("verify") && card.body.contains("contract violated"));
    let actions = resolve_choice(&mut snap, &card.id, "waive")?;
    let waived: Vec<_> = snap
        .waived_checks()
        .into_iter()
        .map(|w| w.gate_id)
        .collect();
    assert_eq!(waived, vec!["project_check:visual".to_owned()]);
    assert!(actions.iter().any(|a| matches!(
        a,
        SchedulerAction::WakeCoordinatorException(
            swarm_core::scheduler::CoordinatorException::FinalCheckFailed { check_id, .. }
        ) if check_id == "verify"
    )));
    Ok(())
}

#[test]
fn incomplete_coverage_card_reruns_without_waiving_and_rejects_cancel_on_approve() -> R {
    let mut snap = reach_final(&[])?;
    let r1 = final_res(&snap, ProofKind::FullCheck, CheckStatus::Passed, "ok")?;
    adv(
        &mut snap,
        SchedulerEvent::FinalChecksCompleted { results: vec![r1] },
    )?;
    let round_id = snap.council.as_ref().ok_or("no council")?.id.clone();
    let files = vec!["src/a.rs".to_owned(), "src/b.rs".to_owned()];
    let complete =
        swarm_core::council::ReviewCoverage::from_submission(files.clone(), Vec::new(), &files);
    let partial = swarm_core::council::ReviewCoverage::from_submission(
        files,
        Vec::new(),
        &["src/a.rs".to_owned()],
    );
    adv(
        &mut snap,
        SchedulerEvent::CouncilJudgeSubmitted {
            round_id: round_id.clone(),
            judge: member("judge-1-1")?,
            judge_family: ModelFamily::Claude,
            findings: Vec::new(),
            coverage: Some(partial),
        },
    )?;
    adv(
        &mut snap,
        SchedulerEvent::CouncilJudgeSubmitted {
            round_id: round_id.clone(),
            judge: member("judge-1-2")?,
            judge_family: ModelFamily::Gemini,
            findings: Vec::new(),
            coverage: Some(complete.clone()),
        },
    )?;
    let card = snap.pending_card().ok_or("no escalation card")?.clone();
    assert_eq!(card.kind, DecisionKind::CouncilEscalation);
    assert!(card.options.iter().any(|o| o == "Re-run Judge"));
    assert!(card.options.iter().any(|o| o == "Reassign & Re-run"));
    assert!(card.options.iter().any(|o| o == "Waive Blind Council"));
    assert!(card.body.contains("Waive Blind Council"));

    assert!(resolve_choice(&mut snap, &card.id, "Cancel Run").is_err());
    assert_eq!(snap.state, RunState::Paused);

    let rerun = resolve_choice(&mut snap, &card.id, "Re-run Judge")?;
    assert!(rerun.iter().any(|a| matches!(
        a,
        SchedulerAction::StartBlindCouncil { judges, followup: None, .. }
            if judges.len() == 1 && judges[0].0.as_str() == "judge-1-1"
    )));
    assert_eq!(
        snap.decisions
            .iter()
            .find(|c| c.id == card.id)
            .ok_or("card")?
            .gate_id,
        None
    );

    let done = adv(
        &mut snap,
        SchedulerEvent::CouncilJudgeSubmitted {
            round_id,
            judge: member("judge-1-1")?,
            judge_family: ModelFamily::Claude,
            findings: Vec::new(),
            coverage: Some(complete),
        },
    )?;
    assert_eq!(
        done,
        vec![SchedulerAction::CompleteRun {
            waived_gates: Vec::new()
        }]
    );
    Ok(())
}
