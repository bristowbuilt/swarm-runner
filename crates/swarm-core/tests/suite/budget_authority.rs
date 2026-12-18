//! Scheduler-level budget ceiling & unified actor-authority tests:
//! - Hard 3x turn-cap ceiling on agent approvals (cannot ratchet, independent of cost reporting,
//!   becomes owner-only at the ceiling).
//! - Cost cap crossed while paused on a non-budget reason opens an owner cost-cap card before
//!   any further turn is dispatched; retagged dual-cause cards update title/body and require
//!   lifting both tripped caps; unreported-cost turns are counted and disclosed honestly.
//! - Every mutating control event (`OwnerPaused`, `OwnerResumed`, `OwnerCancelled`,
//!   `TicketRetried`, `TicketCancelled`, `RunSteered`) enforces actor authority inside `advance`.

use swarm_core::controls::Actor;
use swarm_core::gates::{BUDGET_COST_CAP_GATE_ID, BUDGET_TURN_CAP_GATE_ID, DecisionStatus};
use swarm_core::ports::CheckStatus;
use swarm_core::scheduler::{
    PauseReason, RunSnapshot, RunState, SchedulerAction, SchedulerEvent, budget_status_note,
    is_agent_resolvable_card,
};
use swarm_core::types::{BudgetConfig, Rigour, UsageMetrics};

use crate::support::{
    R, adv, commit, fast_check, launch, member, opened_card, sha, snapshot, ticket, tid,
    two_families,
};

fn resolve_budget(
    snap: &mut RunSnapshot,
    card_id: &swarm_core::ids::DecisionCardId,
    status: DecisionStatus,
    new_max_cost_usd: Option<f64>,
    new_max_turns_per_worker: Option<u32>,
    actor: &str,
) -> Result<Vec<SchedulerAction>, swarm_core::error::CoreError> {
    adv(
        snap,
        SchedulerEvent::DecisionResolved {
            card_id: card_id.clone(),
            status,
            choice: None,
            note: None,
            new_max_cost_usd,
            new_max_turns_per_worker,
            reassignment: None,
            drop_judge: None,
            actor: if actor == "owner" {
                Actor::Owner
            } else {
                Actor::Agent
            },
        },
    )
}

fn turn_event(m: &str, cost_usd: Option<f64>, member_turns: u32) -> R<SchedulerEvent> {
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

#[test]
fn agent_turn_cap_ceiling_is_3x_initial_cannot_ratchet_and_works_without_cost() -> R {
    let mut snap = RunSnapshot::new(
        swarm_core::ids::RepoId::parse("repo-1")?,
        swarm_core::ids::RunId::parse("run-1")?,
        Rigour::Fast,
        sha('0')?,
        crate::support::tree('0')?,
        two_families(),
        Vec::new(),
        BudgetConfig {
            max_cost_usd: None,
            max_turns_per_worker: 3,
            ..BudgetConfig::default()
        },
    )?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;

    // Unreported-cost turn (ACP/Codex subscription) reaches turn 3/3 -> agent can raise up to 9.
    adv(&mut snap, turn_event("build-t1", None, 3)?)?;
    assert_eq!(snap.unreported_cost_turns, 1);
    assert!(budget_status_note(&snap).contains("no cost ceiling"));
    assert!(budget_status_note(&snap).contains("1 turn(s) reported no dollar cost"));

    let card1 = snap.pending_card().ok_or("no card1")?.clone();
    assert_eq!(card1.gate_id.as_deref(), Some(BUDGET_TURN_CAP_GATE_ID));
    assert!(is_agent_resolvable_card(&snap, &card1));

    // Unbounded raise (3 -> 30) refused for agent even with no cost cap.
    let err = resolve_budget(
        &mut snap,
        &card1.id,
        DecisionStatus::Approved,
        None,
        Some(30),
        "agent",
    )
    .err()
    .ok_or("expected refusal above 3x ceiling")?;
    assert!(err.to_string().contains("owner-only"), "{err}");

    // Bounded raise 3 -> 6 allowed; initial base stays 3.
    resolve_budget(
        &mut snap,
        &card1.id,
        DecisionStatus::Approved,
        None,
        Some(6),
        "agent",
    )?;
    assert_eq!(snap.budget.max_turns_per_worker, 6);
    assert_eq!(snap.initial_max_turns_per_worker, Some(3));

    // Turn 6/6: agent cannot ratchet 6 -> 12 (ceiling is still 9 = 3x initial 3), can raise to 9.
    adv(&mut snap, turn_event("build-t1", None, 6)?)?;
    let card2 = snap.pending_card().ok_or("no card2")?.clone();
    assert!(is_agent_resolvable_card(&snap, &card2));
    assert!(
        resolve_budget(
            &mut snap,
            &card2.id,
            DecisionStatus::Approved,
            None,
            Some(12),
            "agent"
        )
        .is_err()
    );
    resolve_budget(
        &mut snap,
        &card2.id,
        DecisionStatus::Approved,
        None,
        Some(9),
        "agent",
    )?;
    assert_eq!(snap.budget.max_turns_per_worker, 9);

    // Turn 9/9: ceiling reached -> card becomes owner-only in both directions.
    adv(&mut snap, turn_event("build-t1", None, 9)?)?;
    let card3 = snap.pending_card().ok_or("no card3")?.clone();
    assert!(!is_agent_resolvable_card(&snap, &card3));
    assert!(
        card3.title.contains("owner approval required"),
        "{}",
        card3.title
    );
    assert!(
        card3.body.contains("3x the run's initial cap of 3"),
        "{}",
        card3.body
    );
    for status in [DecisionStatus::Approved, DecisionStatus::Rejected] {
        let err = resolve_budget(&mut snap, &card3.id, status, None, Some(10), "agent")
            .err()
            .ok_or("expected owner-only refusal at ceiling")?;
        assert!(err.to_string().contains("owner-only"), "{err}");
    }

    // Owner can raise past ceiling (9 -> 15); next trip at 15 stays owner-only.
    resolve_budget(
        &mut snap,
        &card3.id,
        DecisionStatus::Approved,
        None,
        Some(15),
        "owner",
    )?;
    assert_eq!(snap.budget.max_turns_per_worker, 15);
    adv(&mut snap, turn_event("build-t1", None, 15)?)?;
    let card4 = snap.pending_card().ok_or("no card4")?.clone();
    assert!(!is_agent_resolvable_card(&snap, &card4));
    Ok(())
}

#[test]
fn cost_crossed_while_paused_opens_owner_card_before_dispatch() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    snap.budget.max_cost_usd = Some(5.0);
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    commit(&mut snap, "t1", '1')?;
    let env_card = opened_card(&fast_check(&mut snap, "t1", '1', CheckStatus::MissingTool)?)?;
    assert_eq!(snap.state, RunState::Paused);
    assert_eq!(snap.pause_reason, Some(PauseReason::EnvironmentFault));

    // One unreported-cost turn + one turn crossing $5.00 while paused on env fault.
    adv(&mut snap, turn_event("rev-t1", None, 1)?)?;
    let cost_actions = adv(&mut snap, turn_event("build-t1", Some(6.0), 1)?)?;
    let cost_card_id = opened_card(&cost_actions)?;
    let cost_card = snap
        .decisions
        .iter()
        .find(|c| c.id == cost_card_id)
        .ok_or("missing cost card")?;
    assert_eq!(cost_card.gate_id.as_deref(), Some(BUDGET_COST_CAP_GATE_ID));
    assert!(
        cost_card
            .body
            .contains("1 turn(s) so far reported no dollar cost"),
        "{}",
        cost_card.body
    );

    // Approving env-fault card MUST NOT dispatch RunFastCheck while cost-cap card is pending.
    let after_env = resolve_budget(
        &mut snap,
        &env_card,
        DecisionStatus::Approved,
        None,
        None,
        "owner",
    )?;
    assert_eq!(snap.state, RunState::Paused);
    assert_eq!(snap.pause_reason, Some(PauseReason::BudgetExceeded));
    assert!(
        !after_env
            .iter()
            .any(|a| matches!(a, SchedulerAction::RunFastCheck { .. })),
        "must hold re-run while over budget: {after_env:?}"
    );
    assert!(
        snap.held
            .iter()
            .any(|a| matches!(a, SchedulerAction::RunFastCheck { .. }))
    );

    // Approving cost-cap card lifts pause and releases held fast check.
    let resumed = resolve_budget(
        &mut snap,
        &cost_card_id,
        DecisionStatus::Approved,
        Some(20.0),
        None,
        "owner",
    )?;
    assert_eq!(snap.state, RunState::Running);
    assert!(resumed.contains(&SchedulerAction::ResumeRun));
    assert!(
        resumed
            .iter()
            .any(|a| matches!(a, SchedulerAction::RunFastCheck { .. }))
    );
    Ok(())
}

#[test]
fn retagged_budget_card_updates_copy_and_requires_both_caps() -> R {
    let mut dual = RunSnapshot::new(
        swarm_core::ids::RepoId::parse("repo-1")?,
        swarm_core::ids::RunId::parse("run-2")?,
        Rigour::Fast,
        sha('0')?,
        crate::support::tree('0')?,
        two_families(),
        Vec::new(),
        BudgetConfig {
            max_cost_usd: Some(5.0),
            max_turns_per_worker: 2,
            ..BudgetConfig::default()
        },
    )?;
    launch(&mut dual, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    adv(&mut dual, turn_event("build-t1", Some(2.0), 2)?)?;
    let card_id = dual.pending_card().ok_or("no turn card")?.id.clone();
    adv(&mut dual, turn_event("rev-t1", None, 1)?)?;
    adv(&mut dual, turn_event("build-t2", Some(4.0), 1)?)?;

    let upgraded = dual.pending_card().ok_or("no upgraded card")?;
    assert_eq!(upgraded.gate_id.as_deref(), Some(BUDGET_COST_CAP_GATE_ID));
    assert!(
        upgraded.title.contains("$6.00 / $5.00") && upgraded.title.contains("turn limit"),
        "retagged title must name both limits: {}",
        upgraded.title
    );
    assert!(
        upgraded
            .body
            .contains("1 turn(s) so far reported no dollar cost"),
        "{}",
        upgraded.body
    );

    let only_cost = resolve_budget(
        &mut dual,
        &card_id,
        DecisionStatus::Approved,
        Some(20.0),
        None,
        "owner",
    )
    .err()
    .ok_or("raising only cost on dual-cause card must be refused")?;
    assert!(
        only_cost.to_string().contains("new_max_turns_per_worker"),
        "{only_cost}"
    );

    let only_turns = resolve_budget(
        &mut dual,
        &card_id,
        DecisionStatus::Approved,
        None,
        Some(5),
        "owner",
    )
    .err()
    .ok_or("raising only turns on dual-cause card must be refused")?;
    assert!(
        only_turns.to_string().contains("new_max_cost_usd"),
        "{only_turns}"
    );

    resolve_budget(
        &mut dual,
        &card_id,
        DecisionStatus::Approved,
        Some(20.0),
        Some(5),
        "owner",
    )?;
    assert_eq!(dual.state, RunState::Running);
    assert_eq!(dual.budget.max_cost_usd, Some(20.0));
    assert_eq!(dual.budget.max_turns_per_worker, 5);
    Ok(())
}

fn actor_of(actor: &str) -> swarm_core::controls::Actor {
    if actor == "owner" {
        Actor::Owner
    } else {
        Actor::Agent
    }
}

fn pause_ev(actor: &str) -> SchedulerEvent {
    SchedulerEvent::OwnerPaused {
        actor: actor_of(actor),
    }
}

fn resume_ev(actor: &str) -> SchedulerEvent {
    SchedulerEvent::OwnerResumed {
        actor: actor_of(actor),
    }
}

fn steer_ev(actor: &str, msg: &str) -> SchedulerEvent {
    SchedulerEvent::RunSteered {
        channel: "all".to_owned(),
        message: msg.to_owned(),
        actor: actor_of(actor),
    }
}

#[test]
fn scheduler_enforces_actor_on_pause_resume_cancel_ticket_ops_and_steer() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;

    // 1. Agent pauses unpaused run -> AgentRequested (never OwnerRequested); agent can steer & lift.
    adv(&mut snap, pause_ev("agent"))?;
    assert_eq!(snap.state, RunState::Paused);
    assert_eq!(snap.pause_reason, Some(PauseReason::AgentRequested));
    adv(&mut snap, steer_ev("agent", "agent note"))?;
    adv(&mut snap, resume_ev("agent"))?;
    assert_eq!(snap.state, RunState::Running);

    // Owner can also lift an AgentRequested pause.
    adv(&mut snap, pause_ev("agent"))?;
    adv(&mut snap, resume_ev("owner"))?;
    assert_eq!(snap.state, RunState::Running);

    // 2. While an EnvironmentFault card is open: agent cannot pause, resume, steer, retry,
    //    cancel ticket (so it cannot auto-resolve the card), or cancel run.
    commit(&mut snap, "t1", '1')?;
    let card = opened_card(&fast_check(&mut snap, "t1", '1', CheckStatus::MissingTool)?)?;
    for ev in [
        pause_ev("agent"),
        resume_ev("agent"),
        SchedulerEvent::OwnerCancelled {
            actor: Actor::Agent,
        },
        SchedulerEvent::TicketRetried {
            ticket_id: tid("t1")?,
            actor: Actor::Agent,
        },
        SchedulerEvent::TicketCancelled {
            ticket_id: tid("t1")?,
            actor: Actor::Agent,
        },
        steer_ev("agent", "sneak"),
    ] {
        assert!(adv(&mut snap, ev).is_err());
    }
    assert_eq!(snap.pause_reason, Some(PauseReason::EnvironmentFault));
    assert_eq!(snap.pending_card().map(|c| &c.id), Some(&card));
    adv(&mut snap, steer_ev("owner", "owner note"))?;

    // 3. Owner pause (with card resolved) blocks every agent control including resume_run.
    adv(&mut snap, pause_ev("owner"))?;
    assert_eq!(snap.pause_reason, Some(PauseReason::OwnerRequested));
    resolve_budget(
        &mut snap,
        &card,
        DecisionStatus::Approved,
        None,
        None,
        "owner",
    )?;
    assert_eq!(snap.pause_reason, Some(PauseReason::OwnerRequested));
    let res = adv(&mut snap, resume_ev("agent"));
    assert!(res.is_err_and(|e| e.to_string().contains("owner-only")));
    Ok(())
}

#[test]
fn parked_actions_and_agent_pause_faults_hold_across_seams() -> R {
    use swarm_core::ports::TurnStatus;

    // Seam 1 + 3: ActionParked during AgentRequested pause counts 0 turns/cost; a cost-cap
    // card opened while parked blocks agent resume until owner approves; a fault during
    // AgentRequested switches pause_reason and emitted PauseRun to EnvironmentFault.
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    snap.budget.max_cost_usd = Some(1.0);
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    adv(&mut snap, pause_ev("agent"))?;
    assert_eq!(snap.pause_reason, Some(PauseReason::AgentRequested));
    let parked = SchedulerAction::DispatchBuilder {
        ticket_id: tid("t1")?,
    };
    let out = adv(
        &mut snap,
        SchedulerEvent::ActionParked {
            action: parked.clone(),
        },
    )?;
    assert_eq!(out, Vec::<SchedulerAction>::new());
    assert_eq!(snap.held, vec![parked.clone()]);
    assert_eq!(snap.peak_member_turns, 0);
    assert_eq!(snap.usage.cost_usd, None);
    let cost_actions = adv(&mut snap, turn_event("build-t1", Some(1.5), 1)?)?;
    assert!(cost_actions.contains(&SchedulerAction::PauseRun {
        reason: PauseReason::BudgetExceeded
    }));
    assert_eq!(snap.pause_reason, Some(PauseReason::BudgetExceeded));
    let cost_card = snap.pending_card().ok_or("cost card")?.id.clone();
    assert!(adv(&mut snap, resume_ev("agent")).is_err());
    assert!(adv(&mut snap, resume_ev("owner")).is_err());
    let released = resolve_budget(
        &mut snap,
        &cost_card,
        DecisionStatus::Approved,
        Some(5.0),
        None,
        "owner",
    )?;
    assert!(
        released.contains(&parked),
        "held parked action must release"
    );

    adv(&mut snap, pause_ev("agent"))?;
    let fault_actions = adv(
        &mut snap,
        SchedulerEvent::TurnFailed {
            member: member("build-t1")?,
            step: "turn-9".to_owned(),
            model: "a/b".to_owned(),
            status: TurnStatus::TimedOut,
            error: "timeout".to_owned(),
            rerun: parked,
        },
    )?;
    assert_eq!(snap.pause_reason, Some(PauseReason::EnvironmentFault));
    assert!(fault_actions.contains(&SchedulerAction::PauseRun {
        reason: PauseReason::EnvironmentFault
    }));
    assert!(adv(&mut snap, resume_ev("agent")).is_err());
    assert!(adv(&mut snap, resume_ev("owner")).is_err());
    Ok(())
}
