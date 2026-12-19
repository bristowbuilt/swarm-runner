//! Merged and terminal-run builder worktrees are swept (with their sibling caches) while
//! `run-root` stays intact.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use swarm_checks::ProjectCheckRegistry;
use swarm_core::controls::Actor;
use swarm_core::ids::TicketId;
use swarm_core::ports::{TurnOutcome, TurnRequest, TurnStatus};
use swarm_core::scheduler::RunState;
use swarm_core::ticket::TicketState;
use swarm_core::types::{Rigour, RoleId, UsageMetrics};
use swarm_drivers::{DriverError, DriverExecutor, MockDriverExecutor};
use swarm_engine::EngineManager;
use tokio::sync::watch;

use crate::common::{Res, Script, WAIT, engine_options, respond, spec};
use crate::support::init_fixture;

struct HoldW2Builder {
    inner: Arc<MockDriverExecutor>,
    entered: Arc<AtomicBool>,
    w2_ws: Arc<Mutex<Option<PathBuf>>>,
}

impl DriverExecutor for HoldW2Builder {
    fn execute_turn<'a>(
        &'a self,
        request: &'a TurnRequest,
        timeout: Duration,
        mut cancel: watch::Receiver<bool>,
    ) -> swarm_drivers::BoxFuture<'a, Result<TurnOutcome, DriverError>> {
        Box::pin(async move {
            if request.role == RoleId::Builder && request.member.as_str() == "build-w2" {
                *self.w2_ws.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some(PathBuf::from(&request.workspace_path));
                self.entered.store(true, Ordering::SeqCst);
                let _ = cancel.wait_for(|c| *c).await;
                return Ok(TurnOutcome {
                    session_id: None,
                    final_text: String::new(),
                    status: TurnStatus::Cancelled,
                    usage: UsageMetrics::default(),
                    error: Some("cancelled for cleanup test".to_owned()),
                });
            }
            self.inner.execute_turn(request, timeout, cancel).await
        })
    }
}

async fn wait_for_w1_merged_and_w2_live(
    engine: &EngineManager,
    run: &swarm_core::ids::RunId,
    w1: &TicketId,
    entered: &AtomicBool,
) -> Res<()> {
    let deadline = Instant::now() + WAIT;
    loop {
        let snap = engine.snapshot(run).await?;
        let w1_merged = snap
            .tickets
            .iter()
            .any(|t| t.id == *w1 && t.state == TicketState::Merged);
        if w1_merged && entered.load(Ordering::SeqCst) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!("timed out; state {:?}", snap.state).into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn merged_builder_worktree_is_removed_and_cancelled_run_sweeps_builders() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, home, cfg) = init_fixture(tmp.path(), None)?;
    let script = Script::default();
    let mock = Arc::new(MockDriverExecutor::with_handler(move |req| {
        respond(req, &script)
    }));
    let entered = Arc::new(AtomicBool::new(false));
    let w2_ws = Arc::new(Mutex::new(None));
    let driver = Arc::new(HoldW2Builder {
        inner: Arc::clone(&mock),
        entered: Arc::clone(&entered),
        w2_ws: Arc::clone(&w2_ws),
    });
    let engine = EngineManager::open(
        engine_options(&home, &cfg),
        driver,
        ProjectCheckRegistry::new(),
    )
    .await?;
    let repo_entry = engine.register_repo(&repo, None).await?;
    let run = engine
        .launch_run(
            spec(
                &repo_entry.id,
                "cleanup",
                "tickets: w1 w2",
                Rigour::Fast,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    let w1 = TicketId::parse("w1")?;
    wait_for_w1_merged_and_w2_live(&engine, &run, &w1, &entered).await?;

    let wt_w1 = mock
        .requests()
        .into_iter()
        .find(|r| r.role == RoleId::Builder && r.member.as_str() == "build-w1")
        .map(|r| PathBuf::from(r.workspace_path))
        .ok_or("no build-w1 turn")?;
    let wt_w2 = w2_ws
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .ok_or("no build-w2 worktree")?;
    let run_dir = wt_w1
        .parent()
        .and_then(Path::parent)
        .ok_or("no run dir")?
        .to_path_buf();
    let mut gone = false;
    for _ in 0..50 {
        gone = !wt_w1.exists();
        if gone {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        gone,
        "merged builder worktree {} must be removed",
        wt_w1.display()
    );
    assert!(wt_w2.is_dir(), "live builder worktree exists before cancel");
    assert!(run_dir.join("run-root/src/w1.txt").is_file());

    engine.cancel_run(&run, Actor::Owner).await?;
    assert_eq!(engine.wait_for_run(&run, WAIT).await?, RunState::Cancelled);
    engine.shutdown().await;
    let leftovers = std::fs::read_dir(run_dir.join("builders")).map_or(0, Iterator::count);
    assert_eq!(leftovers, 0, "terminal run sweeps builders/*");
    assert!(run_dir.join("run-root").is_dir());
    Ok(())
}
