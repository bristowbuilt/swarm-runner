//! Nothing hangs silently: one engine per Hub home, a failed task or a coordinator escalation
//! pauses the run with a board message, and a run that cannot come back to life can still be
//! cancelled.

use std::sync::Arc;

use swarm_checks::ProjectCheckRegistry;
use swarm_core::gates::DecisionKind;
use swarm_core::ports::DomainEvent;
use swarm_core::scheduler::{PauseReason, RunState};
use swarm_core::ticket::TicketState;
use swarm_core::types::{Rigour, RoleId};
use swarm_engine::{DecisionResolution, EngineManager};

use crate::common::{Harness, Res, Script, WAIT, engine_options, open_engine, spec};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_engine_per_hub_home_until_shutdown_or_drop() -> Res<()> {
    let h = Harness::new(true, Script::default()).await?;
    let config = h.home.join("owner-config.toml");
    let second = open_engine(&h.home, &config, Arc::clone(&h.mock)).await;
    let err = second.err().ok_or("a second engine opened the same home")?;
    assert!(
        err.to_string().contains("another swarm-runner engine"),
        "{err}"
    );

    h.engine.shutdown().await;
    let reopened = open_engine(&h.home, &config, Arc::clone(&h.mock)).await?;
    assert!(
        open_engine(&h.home, &config, Arc::clone(&h.mock))
            .await
            .is_err()
    );
    drop(reopened);
    assert!(!h.home.join("hub.lock").exists(), "drop releases the lock");
    let again = open_engine(&h.home, &config, Arc::clone(&h.mock)).await?;
    again.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_kickoff_pauses_and_resume_redrives_it() -> Res<()> {
    let h = Harness::new(true, Script::default()).await?;
    let goal = "kickoff: refuse\ntickets: k1";
    let run = h
        .engine
        .launch_run(spec(&h.repo_entry.id, "refuse", goal, Rigour::Fast, None))
        .await?;
    assert_eq!(h.engine.wait_for_run(&run, WAIT).await?, RunState::Paused);
    let snap = h.engine.snapshot(&run).await?;
    assert_eq!(snap.pause_reason, Some(PauseReason::EnvironmentFault));
    assert_eq!(snap.paused_from, Some(RunState::Planning));
    let card = snap
        .pending_card()
        .ok_or("halt must open a decision card")?;
    assert_eq!(card.kind, DecisionKind::EnvironmentFault);
    assert!(
        card.body.contains("no valid plan"),
        "halt card must explain what happened: {}",
        card.body
    );
    // Distinguishable from an owner pause: bare resume_run is refused until the card is resolved.
    assert!(h.engine.resume_run(&run).await.is_err());
    let board = h.engine.list_messages(&run, Some("owner"), None).await?;
    assert!(
        board.iter().any(|m| m.body.contains("no valid plan")),
        "{board:?}"
    );
    let events = h.engine.list_events(&run, None).await?;
    assert!(
        events
            .iter()
            .any(|e| matches!(e.event, DomainEvent::RunError { .. }))
    );
    assert_eq!(
        h.requests_of(RoleId::Coordinator).len(),
        2,
        "plan + one retry"
    );

    h.engine
        .resolve_decision(
            &run,
            &card.id,
            DecisionResolution {
                approved: true,
                ..DecisionResolution::default()
            },
        )
        .await?;
    let snap = h
        .wait_until(&run, |s| {
            s.state == RunState::Paused
                && s.pending_card().is_some()
                && h.requests_of(RoleId::Coordinator).len() == 4
        })
        .await?;
    assert_eq!(
        snap.paused_from,
        Some(RunState::Planning),
        "re-driven, paused again with a fresh halt card"
    );
    assert_eq!(snap.pause_reason, Some(PauseReason::EnvironmentFault));
    h.engine.cancel_run(&run).await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Cancelled
    );
    h.engine.shutdown().await;
    Ok(())
}

/// The builder deletes its locked spec test (invisible in `base..head`: the spec commit is
/// after the base), the fence catches it every round, @coordinator escalates, the run pauses.
/// After a restart without drivers the run is not live, yet `cancel_run` still cancels it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleted_spec_escalates_pauses_and_a_dead_run_still_cancels() -> Res<()> {
    let h = Harness::new(true, Script::default()).await?;
    let run = h
        .engine
        .launch_run(spec(
            &h.repo_entry.id,
            "delspec",
            "tickets: d1:delspec",
            Rigour::Formal,
            None,
        ))
        .await?;
    assert_eq!(h.engine.wait_for_run(&run, WAIT).await?, RunState::Paused);
    let snap = h.engine.snapshot(&run).await?;
    assert_eq!(snap.pause_reason, Some(PauseReason::EnvironmentFault));
    let card = snap
        .pending_card()
        .ok_or("coordinator escalation must open a decision card")?;
    assert!(
        card.body.contains("escalated"),
        "escalation card must quote coordinator reason: {}",
        card.body
    );
    assert_ne!(snap.tickets[0].state, TicketState::Merged);
    let fence = h.engine.list_messages(&run, Some("build-d1"), None).await?;
    assert!(
        fence
            .iter()
            .any(|m| m.body.contains("locked spec file tests/d1.sh")),
        "{fence:?}"
    );
    let owner = h.engine.list_messages(&run, Some("owner"), None).await?;
    assert!(
        owner.iter().any(|m| m.body.contains("escalated")),
        "{owner:?}"
    );
    h.engine.shutdown().await;

    let config = h.home.join("owner-config.toml");
    let mut opts = engine_options(&h.home, &config);
    opts.available_drivers = Some(Vec::new());
    let engine =
        EngineManager::open(opts, Arc::clone(&h.mock) as _, ProjectCheckRegistry::new()).await?;
    // Not live here: the pause lands in the stores, and is a no-op on a paused run.
    engine.pause_run(&run).await?;
    assert_eq!(engine.get_run(&run).await?.state, RunState::Paused);
    engine.cancel_run(&run).await?;
    assert_eq!(engine.get_run(&run).await?.state, RunState::Cancelled);
    assert_eq!(engine.snapshot(&run).await?.state, RunState::Cancelled);
    assert!(engine.cancel_run(&run).await.is_err(), "already cancelled");
    engine.shutdown().await;
    Ok(())
}
