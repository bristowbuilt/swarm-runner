//! Scheduler-level budget ceiling & unified actor-authority tests:
//! - Hard 3x turn-cap ceiling on agent approvals (no ratcheting, works without cost, owner-only
//!   at ceiling & on legacy snapshots without `initial_max_turns_per_worker` or `gate_id`).
//! - Cost cap / turn cap crossed while paused (env fault, owner pause, agent pause, backfill)
//!   blocks dispatch; retagged dual-cause cards require lifting both caps; budget card approval
//!   refuses reassignment payloads; agent can never reject a card.
//! - Unified actor authority on pause/resume/cancel/ticket-ops/steer + `InRunCoordinator` ops.

use swarm_core::controls::Actor::{self, Agent, InRunCoordinator, Owner};
use swarm_core::controls::{ModelReassignment, ModelTarget};
use swarm_core::error::CoreError;
use swarm_core::gates::{BUDGET_COST_CAP_GATE_ID, BUDGET_TURN_CAP_GATE_ID, DecisionStatus};
use swarm_core::ids::{DecisionCardId, RepoId, RunId};
use swarm_core::ports::{CheckStatus, DriverKind, TurnStatus};
use swarm_core::scheduler::{
    PauseReason, RunSnapshot, RunState, SchedulerAction, SchedulerEvent, budget_status_note,
    is_agent_resolvable_card,
};
use swarm_core::types::{BudgetConfig, ModelFamily, Rigour, RoleId, UsageMetrics};

use crate::support::{
    Actions, R, adv, commit, fast_check, launch, member, opened_card, owner_paused, owner_resumed,
    resolve, sha, snapshot, ticket, tid, tree, two_families,
};

fn resolve_b(
    snap: &mut RunSnapshot,
    id: &DecisionCardId,
    st: DecisionStatus,
    cost: Option<f64>,
    turns: Option<u32>,
    actor: Actor,
) -> Result<Actions, CoreError> {
    adv(
        snap,
        SchedulerEvent::DecisionResolved {
            card_id: id.clone(),
            status: st,
            choice: None,
            note: None,
            new_max_cost_usd: cost,
            new_max_turns_per_worker: turns,
            reassignment: None,
            drop_judge: None,
            actor,
        },
    )
}

fn turn_ev(m: &str, cost_usd: Option<f64>, member_turns: u32) -> R<SchedulerEvent> {
    Ok(SchedulerEvent::TurnUsageRecorded {
        member: member(m)?,
        usage: UsageMetrics {
            input_tokens: 100,
            output_tokens: 20,
            cost_usd,
            ..UsageMetrics::default()
        },
        member_turns,
    })
}

fn with_budget(turns: u32, cost: Option<f64>, tids: &[&str]) -> R<RunSnapshot> {
    let mut snap = RunSnapshot::new(
        RepoId::parse("repo-1")?,
        RunId::parse("run-1")?,
        Rigour::Fast,
        sha('0')?,
        tree('0')?,
        two_families(),
        Vec::new(),
        BudgetConfig {
            max_cost_usd: cost,
            max_turns_per_worker: turns,
            ..BudgetConfig::default()
        },
    )?;
    let list = tids
        .iter()
        .map(|id| ticket(id, &[&format!("src/{id}.rs")], &[]))
        .collect::<Result<Vec<_>, CoreError>>()?;
    launch(&mut snap, list)?;
    Ok(snap)
}

fn assert_agent_refused(snap: &mut RunSnapshot, id: &DecisionCardId, turns: Option<u32>) {
    for st in [DecisionStatus::Approved, DecisionStatus::Rejected] {
        assert!(
            resolve_b(snap, id, st, None, turns, Agent)
                .is_err_and(|e| e.to_string().contains("owner-only"))
        );
    }
}

#[test]
fn agent_turn_cap_ceiling_is_3x_initial_cannot_ratchet_and_legacy_fails_closed() -> R {
    let mut snap = with_budget(3, None, &["t1"])?;
    adv(&mut snap, turn_ev("build-t1", None, 3)?)?;
    assert_eq!(snap.unreported_cost_turns, 1);
    let note = budget_status_note(&snap);
    assert!(note.contains("no cost ceiling") && note.contains("1 turn(s) reported no dollar cost"));
    let card1 = snap.pending_card().ok_or("no card1")?.clone();
    assert_eq!(card1.gate_id.as_deref(), Some(BUDGET_TURN_CAP_GATE_ID));
    assert!(is_agent_resolvable_card(&snap, &card1));

    // Legacy untagged BudgetPause (gate_id: None) fails closed for agent approve & reject.
    let mut untagged = snap.clone();
    untagged.decisions.last_mut().ok_or("card")?.gate_id = None;
    assert_agent_refused(&mut untagged, &card1.id, Some(6));

    // 3 -> 30 refused; 3 -> 6 allowed; 6 -> 12 refused (still 9 ceiling); 6 -> 9 allowed.
    let ok = DecisionStatus::Approved;
    assert!(resolve_b(&mut snap, &card1.id, ok, None, Some(30), Agent).is_err());
    resolve_b(&mut snap, &card1.id, ok, None, Some(6), Agent)?;
    assert_eq!(snap.budget.max_turns_per_worker, 6);
    assert_eq!(snap.initial_max_turns_per_worker, Some(3));

    adv(&mut snap, turn_ev("build-t1", None, 6)?)?;
    let c2 = snap.pending_card().ok_or("c2")?.id.clone();
    assert!(resolve_b(&mut snap, &c2, ok, None, Some(12), Agent).is_err());
    resolve_b(&mut snap, &c2, ok, None, Some(9), Agent)?;

    // Turn 9/9: ceiling reached -> owner-only; owner raise stays owner-only.
    adv(&mut snap, turn_ev("build-t1", None, 9)?)?;
    let c3 = snap.pending_card().ok_or("c3")?.clone();
    assert!(!is_agent_resolvable_card(&snap, &c3));
    assert!(c3.title.contains("budget decision required"));
    assert!(c3.body.contains("3x the run's initial cap of 3"));
    assert_agent_refused(&mut snap, &c3.id, Some(10));
    resolve_b(&mut snap, &c3.id, ok, None, Some(15), Owner)?;
    adv(&mut snap, turn_ev("build-t1", None, 15)?)?;
    assert!(!is_agent_resolvable_card(
        &snap,
        snap.pending_card().ok_or("c4")?
    ));

    // Legacy snapshot with initial_max_turns_per_worker = None fails closed to owner-only.
    let mut legacy = with_budget(3, None, &["t1"])?;
    legacy.budget.max_turns_per_worker = 300;
    legacy.initial_max_turns_per_worker = None;
    let cid = opened_card(&adv(&mut legacy, turn_ev("build-t1", None, 300)?)?)?;
    assert!(!is_agent_resolvable_card(
        &legacy,
        legacy.pending_card().ok_or("c")?
    ));
    assert_agent_refused(&mut legacy, &cid, Some(900));
    resolve_b(&mut legacy, &cid, ok, None, Some(350), Owner)?;
    assert_eq!(legacy.initial_max_turns_per_worker, None);
    Ok(())
}

#[test]
fn cost_crossed_while_paused_and_retagged_dual_cause_card_enforce_both_caps() -> R {
    let ok = DecisionStatus::Approved;
    let mut snap = with_budget(10, Some(5.0), &["t1"])?;
    commit(&mut snap, "t1", '1')?;
    let env_card = opened_card(&fast_check(&mut snap, "t1", '1', CheckStatus::MissingTool)?)?;
    adv(&mut snap, turn_ev("rev-t1", None, 1)?)?;
    let cost_id = opened_card(&adv(&mut snap, turn_ev("build-t1", Some(6.0), 1)?)?)?;
    let cost_card = snap.decisions.iter().find(|c| c.id == cost_id).ok_or("c")?;
    assert_eq!(cost_card.gate_id.as_deref(), Some(BUDGET_COST_CAP_GATE_ID));
    assert!(
        cost_card
            .body
            .contains("1 turn(s) so far reported no dollar cost")
    );

    let after_env = resolve_b(&mut snap, &env_card, ok, None, None, Owner)?;
    assert_eq!(snap.pause_reason, Some(PauseReason::BudgetExceeded));
    assert!(
        !after_env
            .iter()
            .any(|a| matches!(a, SchedulerAction::RunFastCheck { .. }))
    );
    assert!(
        snap.held
            .iter()
            .any(|a| matches!(a, SchedulerAction::RunFastCheck { .. }))
    );

    let resumed = resolve_b(&mut snap, &cost_id, ok, Some(20.0), None, Owner)?;
    assert_eq!(snap.state, RunState::Running);
    assert!(
        resumed
            .iter()
            .any(|a| matches!(a, SchedulerAction::RunFastCheck { .. }))
    );

    // Retagged dual-cause card: turn cap tripped first, then cost cap -> owner-only, both caps required.
    let mut dual = with_budget(2, Some(5.0), &["t1"])?;
    adv(&mut dual, turn_ev("build-t1", Some(2.0), 2)?)?;
    let cid = dual.pending_card().ok_or("turn card")?.id.clone();
    adv(&mut dual, turn_ev("rev-t1", None, 1)?)?;
    adv(&mut dual, turn_ev("build-t2", Some(4.0), 1)?)?;
    let up = dual.pending_card().ok_or("upgraded")?;
    assert_eq!(up.gate_id.as_deref(), Some(BUDGET_COST_CAP_GATE_ID));
    assert!(up.title.contains("$6.00 / $5.00") && up.title.contains("turn limit"));
    assert_agent_refused(&mut dual, &cid, Some(5));
    assert!(
        resolve_b(&mut dual, &cid, ok, Some(20.0), None, Owner)
            .is_err_and(|e| e.to_string().contains("new_max_turns_per_worker"))
    );
    assert!(
        resolve_b(&mut dual, &cid, ok, None, Some(5), Owner)
            .is_err_and(|e| e.to_string().contains("new_max_cost_usd"))
    );
    resolve_b(&mut dual, &cid, ok, Some(20.0), Some(5), Owner)?;
    assert_eq!(dual.state, RunState::Running);
    assert_eq!(dual.budget.max_cost_usd, Some(20.0));
    assert_eq!(dual.budget.max_turns_per_worker, 5);
    Ok(())
}

#[expect(clippy::too_many_lines, reason = "integrated turn-cap pause matrix")]
#[test]
fn turn_cap_crossed_during_pauses_or_backfill_blocks_dispatch_and_refuses_reject_and_reassign() -> R
{
    let ok = DecisionStatus::Approved;
    let mut snap = with_budget(3, None, &["t1"])?;
    for turn in 1..=3 {
        adv(&mut snap, SchedulerEvent::OwnerPaused { actor: Agent })?;
        adv(&mut snap, turn_ev("build-t1", None, turn)?)?;
        let action = SchedulerAction::DispatchBuilder {
            ticket_id: tid("t1")?,
        };
        adv(&mut snap, SchedulerEvent::ActionParked { action })?;
        let res = adv(&mut snap, SchedulerEvent::OwnerResumed { actor: Agent });
        if turn < 3 {
            res?;
        } else {
            assert!(res.is_err());
        }
    }
    assert_eq!(snap.pause_reason, Some(PauseReason::BudgetExceeded));
    let card = snap.pending_card().ok_or("card")?.clone();
    assert!(
        resolve_b(
            &mut snap.clone(),
            &card.id,
            DecisionStatus::Rejected,
            None,
            None,
            Agent
        )
        .is_err_and(|e| e.to_string().contains("owner-only"))
    );
    adv(&mut snap, turn_ev("build-t2", None, 1)?)?;
    assert!(snap.pending_card().ok_or("c")?.title.contains("@build-t1"));

    let reassign = ModelReassignment {
        target: ModelTarget::Role(RoleId::Builder),
        driver: DriverKind::ClaudeCli,
        provider: "p".to_owned(),
        model: "m".to_owned(),
        family: ModelFamily::Gemini,
        family_rule_override: None,
        actor: Owner,
        reason: None,
        created_at_utc: "2026-12-17T00:00:00Z".to_owned(),
    };
    let bad = SchedulerEvent::DecisionResolved {
        card_id: card.id,
        status: ok,
        choice: None,
        note: None,
        new_max_cost_usd: None,
        new_max_turns_per_worker: Some(5),
        reassignment: Some(reassign),
        drop_judge: None,
        actor: Owner,
    };
    assert!(adv(&mut snap.clone(), bad).is_err_and(|e| e.to_string().contains("reassignment")));

    for owner_pause in [false, true] {
        let mut s = with_budget(3, None, &["t1", "t2"])?;
        if owner_pause {
            adv(&mut s, owner_paused())?;
        } else {
            commit(&mut s, "t2", 'b')?;
            fast_check(&mut s, "t2", 'b', CheckStatus::MissingTool)?;
        }
        adv(&mut s, turn_ev("build-t1", None, 3)?)?;
        let bcard = s
            .decisions
            .iter()
            .find(|c| c.gate_id.as_deref() == Some(BUDGET_TURN_CAP_GATE_ID))
            .ok_or("turn card")?
            .id
            .clone();
        let lifted = if owner_pause {
            adv(&mut s, owner_resumed())?
        } else {
            let env_id = s.decisions[0].id.clone();
            resolve(&mut s, &env_id, ok, None)?
        };
        assert_eq!(
            lifted,
            vec![SchedulerAction::PauseRun {
                reason: PauseReason::BudgetExceeded
            }]
        );
        let resumed = resolve_b(&mut s, &bcard, ok, None, Some(6), Agent)?;
        assert_eq!(s.state, RunState::Running);
        assert!(resumed.contains(&SchedulerAction::ResumeRun));
    }

    let mut backfilled = with_budget(3, None, &["t1"])?;
    adv(&mut backfilled, owner_paused())?;
    let action = SchedulerAction::DispatchBuilder {
        ticket_id: tid("t1")?,
    };
    adv(&mut backfilled, SchedulerEvent::ActionParked { action })?;
    backfilled.peak_member_turns = 3;
    let out = adv(&mut backfilled, owner_resumed())?;
    assert_eq!(backfilled.pause_reason, Some(PauseReason::BudgetExceeded));
    assert_eq!(backfilled.held.len(), 1);
    assert!(
        out.iter()
            .any(|a| matches!(a, SchedulerAction::OpenDecisionCard { .. }))
    );
    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "unified actor authority & parked action matrix"
)]
#[test]
fn unified_actor_authority_parked_actions_and_in_run_coordinator_ops() -> R {
    let ok = DecisionStatus::Approved;
    let steer = |actor: Actor, msg: &str| SchedulerEvent::RunSteered {
        channel: "all".to_owned(),
        message: msg.to_owned(),
        actor,
    };

    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    adv(&mut snap, SchedulerEvent::OwnerPaused { actor: Agent })?;
    assert_eq!(snap.pause_reason, Some(PauseReason::AgentRequested));
    adv(&mut snap, steer(Agent, "note"))?;
    adv(&mut snap, SchedulerEvent::OwnerResumed { actor: Agent })?;
    adv(&mut snap, SchedulerEvent::OwnerPaused { actor: Agent })?;
    adv(&mut snap, owner_resumed())?;
    assert_eq!(snap.state, RunState::Running);

    commit(&mut snap, "t1", '1')?;
    let card = opened_card(&fast_check(&mut snap, "t1", '1', CheckStatus::MissingTool)?)?;
    for ev in [
        SchedulerEvent::OwnerPaused { actor: Agent },
        SchedulerEvent::OwnerResumed { actor: Agent },
        SchedulerEvent::OwnerCancelled { actor: Agent },
        SchedulerEvent::TicketRetried {
            ticket_id: tid("t1")?,
            actor: Agent,
        },
        SchedulerEvent::TicketCancelled {
            ticket_id: tid("t1")?,
            actor: Agent,
        },
        steer(Agent, "sneak"),
    ] {
        assert!(adv(&mut snap, ev).is_err());
    }
    adv(&mut snap, steer(Owner, "owner note"))?;
    adv(&mut snap, owner_paused())?;
    resolve_b(&mut snap, &card, ok, None, None, Owner)?;
    assert_eq!(snap.pause_reason, Some(PauseReason::OwnerRequested));
    assert!(
        adv(&mut snap, SchedulerEvent::OwnerResumed { actor: Agent })
            .is_err_and(|e| e.to_string().contains("owner-only"))
    );

    let mut psnap = with_budget(10, Some(1.0), &["t1"])?;
    adv(&mut psnap, SchedulerEvent::OwnerPaused { actor: Agent })?;
    let parked = SchedulerAction::DispatchBuilder {
        ticket_id: tid("t1")?,
    };
    let out = adv(
        &mut psnap,
        SchedulerEvent::ActionParked {
            action: parked.clone(),
        },
    )?;
    assert_eq!(
        (out.len(), psnap.peak_member_turns, psnap.usage.cost_usd),
        (0, 0, None)
    );
    let cost_act = adv(&mut psnap, turn_ev("build-t1", Some(1.5), 1)?)?;
    assert!(cost_act.contains(&SchedulerAction::PauseRun {
        reason: PauseReason::BudgetExceeded
    }));
    let cost_id = psnap.pending_card().ok_or("c")?.id.clone();
    assert!(adv(&mut psnap, SchedulerEvent::OwnerResumed { actor: Agent }).is_err());
    assert!(resolve_b(&mut psnap, &cost_id, ok, Some(5.0), None, Owner)?.contains(&parked));

    adv(&mut psnap, SchedulerEvent::OwnerPaused { actor: Agent })?;
    let fault = adv(
        &mut psnap,
        SchedulerEvent::TurnFailed {
            member: member("build-t1")?,
            step: "turn-9".to_owned(),
            model: "a/b".to_owned(),
            status: TurnStatus::TimedOut,
            error: "timeout".to_owned(),
            rerun: parked,
        },
    )?;
    assert_eq!(psnap.pause_reason, Some(PauseReason::EnvironmentFault));
    assert!(fault.contains(&SchedulerAction::PauseRun {
        reason: PauseReason::EnvironmentFault
    }));

    for mode in ["env_fault", "owner_pause", "turn_cap", "agent_pause"] {
        let mut s = with_budget(3, None, &["t1", "t2"])?;
        commit(&mut s, "t1", 'a')?;
        match mode {
            "env_fault" => {
                commit(&mut s, "t2", 'b')?;
                fast_check(&mut s, "t2", 'b', CheckStatus::MissingTool)?;
            }
            "owner_pause" => {
                adv(&mut s, owner_paused())?;
            }
            "turn_cap" => {
                adv(&mut s, turn_ev("build-t2", None, 3)?)?;
            }
            _ => {
                adv(&mut s, SchedulerEvent::OwnerPaused { actor: Agent })?;
            }
        }
        let mut r = s.clone();
        let ret = SchedulerEvent::TicketRetried {
            ticket_id: tid("t1")?,
            actor: InRunCoordinator,
        };
        assert_eq!(adv(&mut r, ret)?, Vec::new());
        assert!(r.held.contains(&SchedulerAction::DispatchBuilder {
            ticket_id: tid("t1")?
        }));
        let can = SchedulerEvent::TicketCancelled {
            ticket_id: tid("t1")?,
            actor: InRunCoordinator,
        };
        assert_eq!(adv(&mut s.clone(), can)?, Vec::new());
        if mode != "agent_pause" {
            let er = SchedulerEvent::TicketRetried {
                ticket_id: tid("t1")?,
                actor: Agent,
            };
            let cr = SchedulerEvent::OwnerResumed {
                actor: InRunCoordinator,
            };
            let cc = SchedulerEvent::OwnerCancelled {
                actor: InRunCoordinator,
            };
            assert!(adv(&mut s.clone(), er).is_err());
            assert!(adv(&mut s.clone(), cr).is_err());
            assert!(adv(&mut s.clone(), cc).is_err());
        }
    }
    Ok(())
}

#[test]
fn assigned_peer_may_decide_all_current_cards_but_cannot_override_an_operator_stop() -> R {
    use swarm_core::gates::DecisionKind;
    use swarm_core::scheduler::check_decision_resolution_authority;
    let mut snap = with_budget(3, None, &["t1"])?;
    adv(&mut snap, turn_ev("build-t1", None, 3)?)?;
    for kind in [
        DecisionKind::PlanReview,
        DecisionKind::EnvironmentFault,
        DecisionKind::BudgetPause,
        DecisionKind::CouncilEscalation,
        DecisionKind::GateOverride,
    ] {
        snap.decisions.first_mut().ok_or("card")?.kind = kind;
        snap.pause_reason = Some(PauseReason::for_card(kind));
        let mut card = snap.pending_card().ok_or("no card")?.clone();
        for status in [DecisionStatus::Approved, DecisionStatus::Rejected] {
            let check = |s: &RunSnapshot, c| {
                check_decision_resolution_authority(s, c, status, None, None, Actor::ProjectAgent)
            };
            check(&snap, &card)?;
            let mut stopped = snap.clone();
            stopped.pause_reason = Some(PauseReason::OwnerRequested);
            assert!(check(&stopped, &card).is_err());
            let mut stale = card.clone();
            stale.id = DecisionCardId::parse("dc-99")?;
            assert!(check(&snap, &stale).is_err());
        }
        let mut rejected = snap.clone();
        card.status = DecisionStatus::Rejected;
        adv(
            &mut rejected,
            SchedulerEvent::DecisionResolved {
                card_id: card.id,
                status: card.status,
                choice: None,
                note: Some("obsolete work".into()),
                new_max_cost_usd: None,
                new_max_turns_per_worker: None,
                reassignment: None,
                drop_judge: None,
                actor: Actor::ProjectAgent,
            },
        )?;
        assert_eq!(rejected.state, RunState::Cancelled);
    }
    assert_eq!(Actor::ProjectAgent.external(), Agent);
    Ok(())
}
