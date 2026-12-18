//! Phase-D2 scheduler events: diff-triggered required checks, coordinator gate-override
//! requests, and a failed red test retiring its draft.

use swarm_core::gates::{DecisionKind, ProofKind};
use swarm_core::ids::SpecId;
use swarm_core::ports::CheckStatus;
use swarm_core::scheduler::{PauseReason, RunState, SchedulerAction, SchedulerEvent};
use swarm_core::spec::{RedTestEvidence, SpecState};
use swarm_core::types::Rigour;

use crate::support::{
    R, adv, final_check, finish_ticket, launch, member, opened_card, sha, snapshot, test_path,
    ticket, tid, two_families,
};

#[test]
fn required_checks_update_dedups_and_gates_completion() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &["verify"])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    let update = SchedulerEvent::RequiredChecksUpdated {
        check_ids: vec!["verify".to_owned(), "benchmark".to_owned()],
    };
    assert_eq!(adv(&mut snap, update.clone())?, Vec::new());
    assert_eq!(snap.required_project_checks, ["verify", "benchmark"]);

    finish_ticket(&mut snap, "t1", "unused", '1')?;
    assert_eq!(snap.state, RunState::FinalVerification);
    adv(&mut snap, update)?;
    assert_eq!(snap.required_project_checks.len(), 2, "no duplicates");
    final_check(&mut snap, ProofKind::FullCheck, CheckStatus::Passed)?;
    let verify = ProofKind::ProjectCheck("verify".to_owned());
    assert_eq!(
        final_check(&mut snap, verify, CheckStatus::Passed)?,
        Vec::new()
    );
    assert_eq!(snap.state, RunState::FinalVerification, "benchmark pending");
    let bench = ProofKind::ProjectCheck("benchmark".to_owned());
    let done = final_check(&mut snap, bench, CheckStatus::Passed)?;
    assert!(matches!(
        done.as_slice(),
        [SchedulerAction::CompleteRun { .. }]
    ));
    Ok(())
}

#[test]
fn required_checks_update_is_rejected_outside_running_and_final_verification() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    let update = SchedulerEvent::RequiredChecksUpdated {
        check_ids: vec!["benchmark".to_owned()],
    };
    assert!(adv(&mut snap, update).is_err(), "planning");
    assert_eq!(snap.required_project_checks, Vec::<String>::new());
    Ok(())
}

#[test]
fn gate_override_request_opens_an_owner_card_only_in_final_verification() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    let request = SchedulerEvent::GateOverrideRequested {
        gate_id: "full_check".to_owned(),
        reason: "flaky host tool".to_owned(),
    };
    assert!(adv(&mut snap, request.clone()).is_err(), "running");
    finish_ticket(&mut snap, "t1", "unused", '1')?;
    let opened = adv(&mut snap, request)?;
    let card_id = opened_card(&opened)?;
    assert_eq!(snap.state, RunState::Paused);
    assert_eq!(snap.paused_from, Some(RunState::FinalVerification));
    assert_eq!(snap.pause_reason, Some(PauseReason::GateOverridePending));
    let card = snap
        .decisions
        .iter()
        .find(|c| c.id == card_id)
        .ok_or("no card")?;
    assert_eq!(card.kind, DecisionKind::GateOverride);
    assert_eq!(card.gate_id.as_deref(), Some("full_check"));
    assert_eq!(card.body, "flaky host tool");
    Ok(())
}

#[test]
fn failed_red_test_supersedes_the_draft() -> R {
    let mut snap = snapshot(Rigour::Formal, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    let spec_id = SpecId::parse("spec-1")?;
    adv(
        &mut snap,
        SchedulerEvent::SpecSubmitted {
            ticket_id: tid("t1")?,
            spec_id: spec_id.clone(),
            author: member("spec-t1")?,
            commit_sha: sha('5')?,
            test_paths: vec![test_path("t1")],
            non_goals: vec![],
        },
    )?;
    assert_eq!(snap.specs[0].state, SpecState::Draft, "red test pending");
    let hollow = RedTestEvidence {
        compiled: true,
        total_tests: 1,
        failed_tests: 0,
        non_hollow: true,
        detail: "nothing failed".to_owned(),
    };
    let bounced = adv(
        &mut snap,
        SchedulerEvent::RedTestEvaluated {
            ticket_id: tid("t1")?,
            spec_id,
            evidence: hollow,
            check: None,
        },
    )?;
    assert_eq!(snap.specs[0].state, SpecState::Superseded);
    assert_eq!(
        bounced,
        vec![SchedulerAction::DispatchSpecAuthor {
            ticket_id: tid("t1")?
        }]
    );
    Ok(())
}

#[test]
fn final_check_rerun_refuses_coordinator_exception_and_unmerged_tickets() -> R {
    use swarm_core::gates::DecisionStatus;
    use swarm_core::scheduler::CoordinatorException;

    let mut snap = snapshot(Rigour::Standard, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    finish_ticket(&mut snap, "t1", "unused", '1')?;
    assert_eq!(snap.state, RunState::FinalVerification);
    let exc_actions = final_check(&mut snap, ProofKind::FullCheck, CheckStatus::Failed)?;
    assert!(matches!(
        exc_actions.as_slice(),
        [SchedulerAction::WakeCoordinatorException(
            CoordinatorException::FinalCheckFailed { .. }
        )]
    ));
    let step = format!("proof-{}", snap.proofs.len());

    // Final-check re-run while coordinator exception is in flight is refused for both agent and owner.
    for actor in ["agent", "owner"] {
        let err = adv(
            &mut snap.clone(),
            SchedulerEvent::StepRerunRequested {
                step_id: step.clone(),
                actor: actor.to_owned(),
                inflight: exc_actions.clone(),
            },
        )
        .err()
        .ok_or("expected coordinator exception conflict")?;
        assert!(err.to_string().contains("in flight"), "{actor}: {err}");
    }

    // Even if an env-fault card was open on final check and coordinator appends a fix ticket,
    // stage stays Running, moot final-check rerun is pruned, waiver is refused, and fix1 commits.
    let mut wedged = snap.clone();
    final_check(&mut wedged, ProofKind::FullCheck, CheckStatus::MissingTool)?;
    assert!(wedged.pending_card().is_some());
    adv(
        &mut wedged,
        SchedulerEvent::TicketsAppended {
            tickets: vec![ticket("fix1", &["src/fix.rs"], &[])?],
        },
    )?;
    assert_eq!(wedged.stage(), RunState::Running);
    assert!(
        wedged.pending_card().is_none(),
        "moot final-check card pruned on TicketsAppended"
    );
    adv(
        &mut wedged,
        SchedulerEvent::BuilderCommitted {
            ticket_id: tid("fix1")?,
            builder: member("build-fix1")?,
            commit_sha: sha('2')?,
        },
    )?;

    // Also verify waiving a final check card with unmerged tickets is refused and never forces FinalVerification.
    let mut unmerged_card = snap.clone();
    final_check(
        &mut unmerged_card,
        ProofKind::FullCheck,
        CheckStatus::MissingTool,
    )?;
    let card_id = unmerged_card.pending_card().ok_or("card")?.id.clone();
    unmerged_card
        .tickets
        .push(ticket("fix2", &["src/f2.rs"], &[])?);
    let waive_err = adv(
        &mut unmerged_card,
        SchedulerEvent::DecisionResolved {
            card_id,
            status: DecisionStatus::Approved,
            choice: Some("waive".to_owned()),
            note: None,
            new_max_cost_usd: None,
            new_max_turns_per_worker: None,
            reassignment: None,
            drop_judge: None,
            actor: "owner".to_owned(),
        },
    )
    .err()
    .ok_or("expected unmerged waiver refusal")?;
    assert!(waive_err.to_string().contains("unmerged"), "{waive_err}");
    Ok(())
}

#[test]
fn owner_budget_card_approval_refuses_reassignment_payload() -> R {
    use swarm_core::controls::{ModelReassignment, ModelTarget};
    use swarm_core::gates::DecisionStatus;
    use swarm_core::ports::DriverKind;
    use swarm_core::types::{ModelFamily, RoleId, UsageMetrics};

    let mut budget_snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    budget_snap.budget.max_turns_per_worker = 2;
    launch(&mut budget_snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    adv(
        &mut budget_snap,
        SchedulerEvent::TurnUsageRecorded {
            member: member("build-t1")?,
            usage: UsageMetrics::default(),
            member_turns: 2,
        },
    )?;
    let bcard = budget_snap.pending_card().ok_or("budget card")?.id.clone();
    let reassign = ModelReassignment {
        target: ModelTarget::Role(RoleId::Builder),
        driver: DriverKind::ClaudeCli,
        provider: "p".to_owned(),
        model: "m".to_owned(),
        family: ModelFamily::Gemini,
        family_rule_override: None,
        actor: "owner".to_owned(),
        reason: None,
        created_at_utc: "2026-12-17T00:00:00Z".to_owned(),
    };
    let err = adv(
        &mut budget_snap,
        SchedulerEvent::DecisionResolved {
            card_id: bcard,
            status: DecisionStatus::Approved,
            choice: None,
            note: None,
            new_max_cost_usd: None,
            new_max_turns_per_worker: Some(5),
            reassignment: Some(reassign),
            drop_judge: None,
            actor: "owner".to_owned(),
        },
    )
    .err()
    .ok_or("expected budget reassignment refusal")?;
    assert!(err.to_string().contains("reassignment"), "{err}");
    assert_eq!(budget_snap.model_reassignments.len(), 0);
    Ok(())
}

#[test]
fn halt_card_typed_state_pruned_body_rebuild_and_consistent_pause_event() -> R {
    use swarm_core::gates::{DecisionStatus, RUN_HALTED_GATE_ID};
    use swarm_core::ports::TurnStatus;

    // 1. Halt opens first, then in-flight ticket step faults, then ticket is cancelled:
    //    typed `run_halted` card MUST NOT auto-resolve; run stays Paused.
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(
        &mut snap,
        vec![
            ticket("t1", &["src/a.rs"], &[])?,
            ticket("t2", &["src/b.rs"], &[])?,
        ],
    )?;
    let halt_card = opened_card(&adv(
        &mut snap,
        SchedulerEvent::RunHalted {
            reason: "worker task crashed".to_owned(),
        },
    )?)?;
    assert_eq!(
        snap.decisions
            .iter()
            .find(|c| c.id == halt_card)
            .and_then(|c| c.gate_id.as_deref()),
        Some(RUN_HALTED_GATE_ID)
    );
    adv(
        &mut snap,
        SchedulerEvent::TurnFailed {
            member: member("build-t1")?,
            step: "turn-3".to_owned(),
            model: "a/b".to_owned(),
            status: TurnStatus::QuotaExhausted,
            error: "quota".to_owned(),
            rerun: SchedulerAction::DispatchBuilder {
                ticket_id: tid("t1")?,
            },
        },
    )?;
    adv(
        &mut snap,
        SchedulerEvent::TicketCancelled {
            ticket_id: tid("t1")?,
            actor: "owner".to_owned(),
        },
    )?;
    assert_eq!(snap.state, RunState::Paused);
    assert_eq!(
        snap.pending_card().map(|c| (&c.id, c.gate_id.as_deref())),
        Some((&halt_card, Some(RUN_HALTED_GATE_ID)))
    );

    // 2. Multi-step env card rebuilds its title & body when one ticket's step is pruned.
    let mut multi = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(
        &mut multi,
        vec![
            ticket("t1", &["src/a.rs"], &[])?,
            ticket("t2", &["src/b.rs"], &[])?,
        ],
    )?;
    crate::support::commit(&mut multi, "t1", '1')?;
    crate::support::fast_check(&mut multi, "t1", '1', CheckStatus::MissingTool)?;
    crate::support::commit(&mut multi, "t2", '2')?;
    crate::support::fast_check(&mut multi, "t2", '2', CheckStatus::MissingTool)?;
    let card_before = multi.pending_card().ok_or("card")?.clone();
    assert_eq!(card_before.reruns.len(), 2);
    let step_t1 = card_before.reruns[0].step.clone();
    let step_t2 = card_before.reruns[1].step.clone();
    adv(
        &mut multi,
        SchedulerEvent::TicketCancelled {
            ticket_id: tid("t1")?,
            actor: "owner".to_owned(),
        },
    )?;
    let card_after = multi.pending_card().ok_or("card")?.clone();
    assert_eq!(card_after.status, DecisionStatus::Pending);
    assert_eq!(card_after.reruns.len(), 1);
    assert!(
        !card_after.body.contains(&step_t1),
        "pruned step {step_t1} must vanish from card body:\n{}",
        card_after.body
    );
    assert!(
        card_after.body.contains(&step_t2),
        "remaining step {step_t2} must stay in card body:\n{}",
        card_after.body
    );
    Ok(())
}

#[test]
fn fault_card_during_owner_pause_emits_matching_owner_requested_pause_event() -> R {
    use swarm_core::ports::TurnStatus;
    let mut owned = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(&mut owned, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    adv(
        &mut owned,
        SchedulerEvent::OwnerPaused {
            actor: "owner".to_owned(),
        },
    )?;
    let actions = adv(
        &mut owned,
        SchedulerEvent::TurnFailed {
            member: member("build-t1")?,
            step: "turn-5".to_owned(),
            model: "a/b".to_owned(),
            status: TurnStatus::TimedOut,
            error: "timeout".to_owned(),
            rerun: SchedulerAction::DispatchBuilder {
                ticket_id: tid("t1")?,
            },
        },
    )?;
    assert_eq!(owned.pause_reason, Some(PauseReason::OwnerRequested));
    assert!(
        actions.contains(&SchedulerAction::PauseRun {
            reason: PauseReason::OwnerRequested
        }),
        "PauseRun event must agree with snapshot OwnerRequested: {actions:?}"
    );
    Ok(())
}

#[test]
fn step_reruns_never_evicts_a_live_tickets_only_builder_step() -> R {
    let mut snap = snapshot(Rigour::Standard, &two_families(), &[])?;
    let tickets = (0..16)
        .map(|i| ticket(&format!("t{i}"), &[&format!("src/t{i}/*")], &[]))
        .collect::<Result<Vec<_>, _>>()?;
    launch(&mut snap, tickets)?;
    // t0 records one builder step; t1..t15 each record 5 steps (76 total > 64).
    adv(
        &mut snap,
        SchedulerEvent::StepRecorded {
            step: "turn-100".to_owned(),
            action: SchedulerAction::DispatchBuilder {
                ticket_id: tid("t0")?,
            },
        },
    )?;
    let mut seq = 101;
    for i in 1..16 {
        for _ in 0..5 {
            adv(
                &mut snap,
                SchedulerEvent::StepRecorded {
                    step: format!("turn-{seq}"),
                    action: SchedulerAction::DispatchBuilder {
                        ticket_id: tid(&format!("t{i}"))?,
                    },
                },
            )?;
            seq += 1;
        }
    }
    assert!(
        snap.step_reruns.contains_key("turn-100"),
        "t0's only builder step must never be evicted"
    );
    let rerun = adv(
        &mut snap,
        SchedulerEvent::StepRerunRequested {
            step_id: "turn-100".to_owned(),
            actor: "owner".to_owned(),
            inflight: Vec::new(),
        },
    )?;
    assert_eq!(
        rerun,
        vec![SchedulerAction::DispatchBuilder {
            ticket_id: tid("t0")?
        }]
    );
    Ok(())
}
