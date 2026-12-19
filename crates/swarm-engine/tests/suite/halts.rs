//! Nothing hangs silently: one engine per Hub home, failed tasks / escalations pause with a
//! card, dead runs still cancel, and in-flight work during owner pause parks cleanly in `held`.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use swarm_checks::ProjectCheckRegistry;
use swarm_core::controls::Actor::{InRunCoordinator, Owner};
use swarm_core::gates::DecisionKind;
use swarm_core::ids::TicketId;
use swarm_core::ports::{DomainEvent, TurnOutcome, TurnStatus};
use swarm_core::scheduler::{PauseReason, RunState, SchedulerAction};
use swarm_core::ticket::TicketState;
use swarm_core::types::{Rigour, RoleId, UsageMetrics};
use swarm_drivers::{DriverError, MockDriverExecutor};
use swarm_engine::{DecisionResolution, EngineManager};

use crate::common::{Harness, Res, Script, WAIT, engine_options, open_engine, respond, spec};
use crate::support::{ReleaseOnDrop, approve_card, wait_rerun_ok};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_engine_per_hub_home_until_shutdown_or_drop() -> Res<()> {
    let h = Harness::new(true, Script::default()).await?;
    let config = h.home.join("owner-config.toml");
    let err = open_engine(&h.home, &config, Arc::clone(&h.mock))
        .await
        .err()
        .ok_or("a second engine opened the same home")?;
    assert!(err.to_string().contains("another swarm-runner engine"));

    h.engine.shutdown().await;
    let reopened = open_engine(&h.home, &config, Arc::clone(&h.mock)).await?;
    assert!(
        open_engine(&h.home, &config, Arc::clone(&h.mock))
            .await
            .is_err()
    );
    drop(reopened);
    assert!(!h.home.join("hub.lock").exists());
    open_engine(&h.home, &config, Arc::clone(&h.mock))
        .await?
        .shutdown()
        .await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_kickoff_pauses_and_resume_redrives_it() -> Res<()> {
    let h = Harness::new(true, Script::default()).await?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "refuse",
                "kickoff: refuse\ntickets: k1",
                Rigour::Fast,
                None,
            ),
            Owner,
        )
        .await?;
    assert_eq!(h.engine.wait_for_run(&run, WAIT).await?, RunState::Paused);
    let snap = h.engine.snapshot(&run).await?;
    assert_eq!(snap.pause_reason, Some(PauseReason::EnvironmentFault));
    assert_eq!(snap.paused_from, Some(RunState::Planning));
    let card = snap.pending_card().ok_or("halt must open a card")?;
    assert_eq!(card.kind, DecisionKind::EnvironmentFault);
    assert!(card.body.contains("no valid plan"));
    assert!(h.engine.resume_run(&run, Owner).await.is_err());
    assert!(
        h.engine
            .list_messages(&run, Some("owner"), None)
            .await?
            .iter()
            .any(|m| m.body.contains("no valid plan"))
    );
    assert!(
        h.engine
            .list_events(&run, None)
            .await?
            .iter()
            .any(|e| matches!(e.event, DomainEvent::RunError { .. }))
    );
    assert_eq!(h.requests_of(RoleId::Coordinator).len(), 2);

    approve_card(&h.engine, &run, card, None).await?;
    let snap = h
        .wait_until(&run, |s| {
            s.state == RunState::Paused
                && s.pending_card().is_some()
                && h.requests_of(RoleId::Coordinator).len() == 4
        })
        .await?;
    assert_eq!(snap.paused_from, Some(RunState::Planning));
    h.engine.cancel_run(&run, Owner).await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Cancelled
    );
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleted_spec_escalates_pauses_and_a_dead_run_still_cancels() -> Res<()> {
    let h = Harness::new(true, Script::default()).await?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "delspec",
                "tickets: d1:delspec",
                Rigour::Formal,
                None,
            ),
            Owner,
        )
        .await?;
    assert_eq!(h.engine.wait_for_run(&run, WAIT).await?, RunState::Paused);
    let snap = h.engine.snapshot(&run).await?;
    assert_eq!(snap.pause_reason, Some(PauseReason::EnvironmentFault));
    assert!(
        snap.pending_card()
            .ok_or("no card")?
            .body
            .contains("escalated")
    );
    assert_ne!(snap.tickets[0].state, TicketState::Merged);
    assert!(
        h.engine
            .list_messages(&run, Some("build-d1"), None)
            .await?
            .iter()
            .any(|m| m.body.contains("locked spec file tests/d1.sh"))
    );
    h.engine.shutdown().await;

    let config = h.home.join("owner-config.toml");
    let mut opts = engine_options(&h.home, &config);
    opts.available_drivers = Some(Vec::new());
    let engine =
        EngineManager::open(opts, Arc::clone(&h.mock) as _, ProjectCheckRegistry::new()).await?;
    engine.pause_run(&run, Owner).await?;
    assert_eq!(engine.get_run(&run).await?.state, RunState::Paused);
    engine.cancel_run(&run, Owner).await?;
    assert_eq!(engine.get_run(&run).await?.state, RunState::Cancelled);
    assert_eq!(engine.snapshot(&run).await?.state, RunState::Cancelled);
    assert!(engine.cancel_run(&run, Owner).await.is_err());
    engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn halt_during_owner_pause_preserves_owner_pause_and_resumes_after_restart() -> Res<()> {
    let entered = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let _rel = ReleaseOnDrop::set_true(Arc::clone(&release));
    let coord_attempts = Arc::new(AtomicUsize::new(0));
    let (e_cl, r_cl, c_cl) = (
        Arc::clone(&entered),
        Arc::clone(&release),
        Arc::clone(&coord_attempts),
    );
    let script = Script::default();
    let h = Harness::with_handler(
        true,
        ProjectCheckRegistry::new(),
        move |req| {
            if req.role == RoleId::Coordinator && c_cl.fetch_add(1, Ordering::SeqCst) == 1 {
                e_cl.store(true, Ordering::SeqCst);
                while !r_cl.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            respond(req, &script)
        },
        |_| {},
    )
    .await?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "halt-owner-pause",
                "kickoff: refuse\ntickets: h1",
                Rigour::Fast,
                None,
            ),
            Owner,
        )
        .await?;
    let deadline = Instant::now() + WAIT;
    while !entered.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    h.engine.pause_run(&run, Owner).await?;
    release.store(true, Ordering::SeqCst);
    let snap = h.wait_until(&run, |s| s.pending_card().is_some()).await?;
    let halt_card = snap.pending_card().ok_or("missing halt card")?.clone();
    assert_eq!(halt_card.kind, DecisionKind::EnvironmentFault);
    assert_eq!(halt_card.reruns.len(), 0);
    assert_eq!(snap.pause_reason, Some(PauseReason::OwnerRequested));

    h.engine
        .resolve_decision(
            &run,
            &halt_card.id,
            DecisionResolution {
                approved: true,
                choice: Some("Approve & Resume".to_owned()),
                ..DecisionResolution::default()
            },
            Owner,
        )
        .await?;
    let after = h.engine.snapshot(&run).await?;
    assert_eq!(after.state, RunState::Paused);
    assert_eq!(after.pause_reason, Some(PauseReason::OwnerRequested));
    assert!(after.pending_card().is_none());

    h.engine.shutdown().await;
    let config = h.home.join("owner-config.toml");
    let reopened = open_engine(&h.home, &config, Arc::clone(&h.mock)).await?;
    assert_eq!(
        reopened.snapshot(&run).await?.pause_reason,
        Some(PauseReason::OwnerRequested)
    );
    reopened.resume_run(&run, Owner).await?;
    let deadline = Instant::now() + WAIT;
    while reopened.snapshot(&run).await?.pending_card().is_none() {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    reopened.cancel_run(&run, Owner).await?;
    reopened.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn builder_path_fence_retry_parks_as_held_during_owner_pause_and_allows_rerun() -> Res<()> {
    let entered = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let _rel = ReleaseOnDrop::set_true(Arc::clone(&release));
    let builder_turns = Arc::new(AtomicUsize::new(0));
    let (e_cl, r_cl, b_cl) = (
        Arc::clone(&entered),
        Arc::clone(&release),
        Arc::clone(&builder_turns),
    );
    let script = Script::default();
    let h = Harness::with_handler(
        true,
        ProjectCheckRegistry::new(),
        move |req| {
            if req.role == RoleId::Builder {
                if b_cl.fetch_add(1, Ordering::SeqCst) == 0 {
                    e_cl.store(true, Ordering::SeqCst);
                    tokio::task::block_in_place(|| {
                        while !r_cl.load(Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(15));
                        }
                    });
                    std::fs::write(
                        Path::new(&req.workspace_path).join("src/outside.txt"),
                        "oops\n",
                    )
                    .map_err(|e| DriverError::Protocol(e.to_string()))?;
                    return Ok(MockDriverExecutor::completed(
                        "sess-b1",
                        r#"{"summary":"touched outside path"}"#,
                        UsageMetrics::default(),
                    ));
                }
                let _ =
                    std::fs::remove_file(Path::new(&req.workspace_path).join("src/outside.txt"));
            }
            respond(req, &script)
        },
        |_| {},
    )
    .await?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "fence-pause-held",
                "tickets: b1",
                Rigour::Fast,
                None,
            ),
            Owner,
        )
        .await?;
    h.wait_until(&run, |_| entered.load(Ordering::SeqCst))
        .await?;
    h.engine.pause_run(&run, Owner).await?;
    release.store(true, Ordering::SeqCst);

    let snap = h
        .wait_until(&run, |s| {
            s.state == RunState::Paused
                && s.held
                    .iter()
                    .any(|a| matches!(a, SchedulerAction::DispatchBuilder { .. }))
        })
        .await?;
    assert_eq!(snap.pause_reason, Some(PauseReason::OwnerRequested));
    let turns = h.engine.list_turn_usage(&run, false).await?;
    let builder_step = format!(
        "turn-{}",
        turns
            .iter()
            .find(|t| t.role == Some(RoleId::Builder))
            .ok_or("missing builder turn")?
            .id
    );
    wait_rerun_ok(&h.engine, &run, &builder_step).await?;
    h.engine.resume_run(&run, Owner).await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    assert!(builder_turns.load(Ordering::SeqCst) >= 2);
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn in_flight_coordinator_retry_during_owner_pause_holds_without_halting() -> Res<()> {
    let entered_exc = Arc::new(AtomicBool::new(false));
    let release_exc = Arc::new(AtomicBool::new(false));
    let _rel = ReleaseOnDrop::set_true(Arc::clone(&release_exc));
    let reviews = Arc::new(AtomicUsize::new(0));
    let (e_in, e_rel, rev_n) = (
        Arc::clone(&entered_exc),
        Arc::clone(&release_exc),
        Arc::clone(&reviews),
    );
    let script = Script::default();
    let h = Harness::with_handler(
        true,
        ProjectCheckRegistry::new(),
        move |req| {
            if req.role == RoleId::Verifier && rev_n.fetch_add(1, Ordering::SeqCst) < 4 {
                return Ok(TurnOutcome {
                    session_id: Some("sess-rev".to_owned()),
                    final_text: r#"{"approved":false,"summary":"needs fix","reviewed_files":["src/b1.txt"]}"#.to_owned(),
                    status: TurnStatus::Completed,
                    usage: UsageMetrics::default(),
                    error: None,
                });
            }
            if req.role == RoleId::Coordinator && req.prompt.contains("# Exception") {
                e_in.store(true, Ordering::SeqCst);
                while !e_rel.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(15));
                }
                return Ok(TurnOutcome {
                    session_id: Some("sess-coord".to_owned()),
                    final_text: r#"{"action":"retry_ticket","ticket_id":"b1"}"#.to_owned(),
                    status: TurnStatus::Completed,
                    usage: UsageMetrics::default(),
                    error: None,
                });
            }
            respond(req, &script)
        },
        |_| {},
    )
    .await?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "coord-pause",
                "tickets: b1",
                Rigour::Fast,
                None,
            ),
            Owner,
        )
        .await?;
    h.wait_until(&run, |_| entered_exc.load(Ordering::SeqCst))
        .await?;
    h.engine.pause_run(&run, Owner).await?;
    assert!(
        h.engine
            .retry_ticket(&run, &TicketId::parse("b1")?, InRunCoordinator)
            .await
            .is_err()
    );
    release_exc.store(true, Ordering::SeqCst);

    let snap = h
        .wait_until(&run, |s| {
            s.pending_card().is_some()
                || (s.state == RunState::Paused
                    && s.held
                        .iter()
                        .any(|a| matches!(a, SchedulerAction::DispatchBuilder { .. })))
        })
        .await?;
    assert_eq!(snap.pause_reason, Some(PauseReason::OwnerRequested));
    assert_eq!(snap.decisions.len(), 0);
    h.engine.resume_run(&run, Owner).await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    h.engine.shutdown().await;
    Ok(())
}
