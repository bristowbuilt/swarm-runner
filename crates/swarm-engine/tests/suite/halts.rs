//! Nothing hangs silently: one engine per Hub home, a failed task or a coordinator escalation
//! pauses the run with a board message, and a run that cannot come back to life can still be
//! cancelled.

use std::sync::Arc;
use swarm_core::controls::Actor::{InRunCoordinator, Owner};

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
    let s = spec(&h.repo_entry.id, "refuse", goal, Rigour::Fast, None);
    let run = h.engine.launch_run(s, Owner).await?;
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
    assert!(h.engine.resume_run(&run, Owner).await.is_err());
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

    let approve = DecisionResolution {
        approved: true,
        ..DecisionResolution::default()
    };
    h.engine
        .resolve_decision(&run, &card.id, approve, Owner)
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
    h.engine.cancel_run(&run, Owner).await?;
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
    engine.pause_run(&run, Owner).await?;
    assert_eq!(engine.get_run(&run).await?.state, RunState::Paused);
    engine.cancel_run(&run, Owner).await?;
    assert_eq!(engine.get_run(&run).await?.state, RunState::Cancelled);
    assert_eq!(engine.snapshot(&run).await?.state, RunState::Cancelled);
    assert!(
        engine.cancel_run(&run, Owner).await.is_err(),
        "already cancelled"
    );
    engine.shutdown().await;
    Ok(())
}

/// A halt arriving while the owner has paused the run opens a halt card without losing
/// `PauseReason::OwnerRequested`; approving the halt card keeps the run owner-paused across
/// a Hub restart, and only explicit `resume_run` re-drives pending work.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn halt_during_owner_pause_preserves_owner_pause_and_resumes_after_restart() -> Res<()> {
    let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let coord_attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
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
            // Hold the 2nd (final) kickoff attempt so releasing it after OwnerPaused triggers
            // the runtime halt (`Msg::Failed`) directly while `PauseReason::OwnerRequested` is active.
            if req.role == RoleId::Coordinator
                && c_cl.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1
            {
                e_cl.store(true, std::sync::atomic::Ordering::SeqCst);
                while !r_cl.load(std::sync::atomic::Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
            crate::common::respond(req, &script)
        },
        |_| {},
    )
    .await?;
    let s = spec(
        &h.repo_entry.id,
        "halt-owner-pause",
        "kickoff: refuse\ntickets: h1",
        Rigour::Fast,
        None,
    );
    let run = h.engine.launch_run(s, Owner).await?;
    let deadline = std::time::Instant::now() + WAIT;
    while !entered.load(std::sync::atomic::Ordering::SeqCst) {
        assert!(
            std::time::Instant::now() < deadline,
            "coordinator never started"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    // Owner explicitly pauses the run while kickoff is in flight.
    h.engine.pause_run(&run, Owner).await?;
    assert_eq!(
        h.engine.snapshot(&run).await?.pause_reason,
        Some(PauseReason::OwnerRequested)
    );
    // Let the in-flight kickoff turn fail and trigger a runtime halt during the owner pause.
    release.store(true, std::sync::atomic::Ordering::SeqCst);
    let snap = h.wait_until(&run, |s| s.pending_card().is_some()).await?;
    let halt_card = snap.pending_card().ok_or("missing halt card")?.clone();
    assert_eq!(halt_card.kind, DecisionKind::EnvironmentFault);
    assert_eq!(halt_card.reruns, Vec::new());
    assert_eq!(
        snap.pause_reason,
        Some(PauseReason::OwnerRequested),
        "halt during owner pause must preserve OwnerRequested"
    );

    // Approving the halt card keeps the run owner-paused (does not start re-driving yet).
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

    // Restart Hub: run stays owner-paused until owner explicitly resumes, then re-drives.
    h.engine.shutdown().await;
    let config = h.home.join("owner-config.toml");
    let reopened = open_engine(&h.home, &config, Arc::clone(&h.mock)).await?;
    assert_eq!(
        reopened.snapshot(&run).await?.pause_reason,
        Some(PauseReason::OwnerRequested)
    );
    reopened.resume_run(&run, Owner).await?;
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        if reopened.snapshot(&run).await?.pending_card().is_some() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "did not re-drive after resume"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    reopened.cancel_run(&run, Owner).await?;
    reopened.shutdown().await;
    Ok(())
}

struct ReleaseOnDrop(Arc<std::sync::atomic::AtomicBool>);
impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

async fn wait_rerun_ok(
    engine: &EngineManager,
    run: &swarm_core::ids::RunId,
    step: &str,
) -> Res<()> {
    for _ in 0..50 {
        match engine.rerun_step(run, step, Owner).await {
            Ok(()) => return Ok(()),
            Err(e) if e.to_string().contains("in flight") => {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            Err(e) => return Err(e.into()),
        }
    }
    Err("rerun_step remained blocked as in flight while builder retry was parked as held".into())
}

/// Real-engine drill (live-run defect 2): when a builder turn finishes with a path-fence
/// violation while the run is owner-paused, its retry continuation parks durably in
/// `RunSnapshot::held` instead of sitting idle in `inflight`, allowing `rerun_step` while
/// paused and running the retry cleanly on resume.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn builder_path_fence_retry_parks_as_held_during_owner_pause_and_allows_rerun() -> Res<()> {
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;
    use swarm_core::scheduler::SchedulerAction;

    let entered = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let _rel = ReleaseOnDrop(Arc::clone(&release));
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
                let n = b_cl.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    e_cl.store(true, Ordering::SeqCst);
                    tokio::task::block_in_place(|| {
                        while !r_cl.load(Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(15));
                        }
                    });
                    // Write outside `src/b1.*` to trigger a path-fence violation.
                    let bad = Path::new(&req.workspace_path).join("src/outside.txt");
                    std::fs::write(&bad, "oops\n")
                        .map_err(|e| swarm_drivers::DriverError::Protocol(e.to_string()))?;
                    return Ok(swarm_drivers::MockDriverExecutor::completed(
                        "sess-b1",
                        r#"{"summary":"touched outside path"}"#,
                        swarm_core::types::UsageMetrics::default(),
                    ));
                }
                let _ =
                    std::fs::remove_file(Path::new(&req.workspace_path).join("src/outside.txt"));
            }
            crate::common::respond(req, &script)
        },
        |_| {},
    )
    .await?;
    let s = spec(
        &h.repo_entry.id,
        "fence-pause-held",
        "tickets: b1",
        Rigour::Fast,
        None,
    );
    let run = h.engine.launch_run(s, Owner).await?;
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
    // The parked task must NOT be reported as in flight: owner `rerun_step` succeeds while paused.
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

/// Real-path engine drill: an in-flight `@coordinator` exception turn returning `retry_ticket`
/// while the run is owner-paused is kept (its `DispatchBuilder` is held) and never halts the run,
/// while external callers cannot spoof the internal `"coordinator"` actor.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn in_flight_coordinator_retry_during_owner_pause_holds_without_halting() -> Res<()> {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use swarm_core::ids::TicketId;
    use swarm_core::ports::{TurnOutcome, TurnStatus};
    use swarm_core::scheduler::SchedulerAction;
    use swarm_core::types::UsageMetrics;

    let entered_exc = Arc::new(AtomicBool::new(false));
    let release_exc = Arc::new(AtomicBool::new(false));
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
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
                return Ok(TurnOutcome {
                    session_id: Some("sess-coord".to_owned()),
                    final_text: r#"{"action":"retry_ticket","ticket_id":"b1"}"#.to_owned(),
                    status: TurnStatus::Completed,
                    usage: UsageMetrics::default(),
                    error: None,
                });
            }
            crate::common::respond(req, &script)
        },
        |_| {},
    )
    .await?;
    let s = spec(
        &h.repo_entry.id,
        "coord-pause",
        "tickets: b1",
        Rigour::Fast,
        None,
    );
    let run = h.engine.launch_run(s, Owner).await?;
    h.wait_until(&run, |_| entered_exc.load(Ordering::SeqCst))
        .await?;
    h.engine.pause_run(&run, Owner).await?;
    // External caller attempting to pass "coordinator" is normalized to "agent" and refused.
    let spoof = h
        .engine
        .retry_ticket(&run, &TicketId::parse("b1")?, InRunCoordinator)
        .await;
    assert!(spoof.is_err(), "external coordinator actor must be refused");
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
    assert!(
        snap.decisions.is_empty(),
        "must never halt: {:?}",
        snap.decisions
    );

    h.engine.resume_run(&run, Owner).await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    h.engine.shutdown().await;
    Ok(())
}
