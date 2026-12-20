//! Real-runtime drill for lifting a pause strictly between `Msg::ParkIfPaused` replying and
//! the parked task sending `Msg::Done`.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use swarm_core::controls::Actor;

use swarm_checks::ProjectCheckRegistry;
use swarm_core::ids::{CommitSha, MemberName, TicketId};
use swarm_core::ports::{DriverKind, TurnOutcome, TurnRequest, TurnStatus};
use swarm_core::scheduler::{RunState, SchedulerAction, SchedulerEvent};
use swarm_core::types::{Rigour, RoleId, UsageMetrics, VerifierLens};
use swarm_drivers::{BoxFuture, DriverError, DriverExecutor, MockDriverExecutor};
use tokio::sync::{Notify, watch};

use crate::{EngineManager, EngineOptions, LaunchSpec};

type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const WAIT: Duration = Duration::from_secs(60);

fn git(dir: &Path, args: &[&str]) -> Res<()> {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()?;
    if !out.status.success() {
        return Err(format!("git {args:?}: {}", String::from_utf8_lossy(&out.stderr)).into());
    }
    Ok(())
}

struct ParkRaceDriver {
    builder_calls: AtomicUsize,
    first_entered: AtomicBool,
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

impl DriverExecutor for ParkRaceDriver {
    fn execute_turn<'a>(
        &'a self,
        req: &'a TurnRequest,
        _timeout: Duration,
        _cancel: watch::Receiver<bool>,
    ) -> BoxFuture<'a, Result<TurnOutcome, DriverError>> {
        Box::pin(async move {
            let ws = Path::new(&req.workspace_path);
            match (req.role, req.lens) {
                (RoleId::Coordinator, _) => Ok(MockDriverExecutor::completed(
                    "sess-coord",
                    r#"{"tickets":[{"id":"t1","title":"T1","goal":"build t1","owned_paths":["src/**"]}]}"#,
                    UsageMetrics::default(),
                )),
                (RoleId::Builder, _) => {
                    let n = self.builder_calls.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        self.first_entered.store(true, Ordering::SeqCst);
                        self.entered.notify_waiters();
                        self.release.notified().await;
                        // Abort this task cleanly so it exits `run_turn` with `Ok(None)` and
                        // sends `Msg::Done` AFTER `OwnerResumed` has already released `held`.
                        return Ok(TurnOutcome {
                            session_id: None,
                            final_text: String::new(),
                            status: TurnStatus::Cancelled,
                            usage: UsageMetrics::default(),
                            error: Some("simulated parked exit".to_owned()),
                        });
                    }
                    std::fs::create_dir_all(ws.join("src"))
                        .map_err(|e| DriverError::Protocol(e.to_string()))?;
                    std::fs::write(ws.join("src/t1.txt"), "built\n")
                        .map_err(|e| DriverError::Protocol(e.to_string()))?;
                    Ok(MockDriverExecutor::completed(
                        "sess-build",
                        r#"{"summary":"built t1"}"#,
                        UsageMetrics::default(),
                    ))
                }
                (RoleId::Verifier, Some(VerifierLens::DiffReview)) => {
                    Ok(MockDriverExecutor::completed(
                        "sess-diff",
                        r#"{"approved":true,"summary":"ok","reviewed_files":["src/t1.txt"]}"#,
                        UsageMetrics::default(),
                    ))
                }
                _ => Ok(MockDriverExecutor::completed(
                    "sess-other",
                    "{}",
                    UsageMetrics::default(),
                )),
            }
        })
    }
}

fn init_fixture(root: &Path) -> Res<(std::path::PathBuf, std::path::PathBuf, std::path::PathBuf)> {
    let (repo, home) = (root.join("repo"), root.join("hub"));
    std::fs::create_dir_all(repo.join(".swarm/jigs/sh"))?;
    std::fs::create_dir_all(repo.join("src"))?;
    std::fs::create_dir_all(&home)?;
    git(&repo, &["init", "-q", "-b", "main"])?;
    for (k, v) in [
        ("user.name", "Owner"),
        ("user.email", "owner@example.com"),
        ("commit.gpgsign", "false"),
    ] {
        git(&repo, &["config", k, v])?;
    }
    std::fs::write(repo.join(".swarm.toml"), "[project]\njigs = [\"sh\"]\n")?;
    std::fs::write(repo.join(".swarm/jigs/sh/check"), "#!/bin/sh\nexit 0\n")?;
    std::fs::write(repo.join("src/base.txt"), "base\n")?;
    git(&repo, &["add", "-A"])?;
    git(&repo, &["commit", "-q", "-m", "initial"])?;
    let cfg = home.join("owner-config.toml");
    std::fs::write(
        &cfg,
        "[sandbox]\nmode = \"off\"\n\n\
         [models.default]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"claude-sonnet\"\n\n\
         [models.roles.verifier]\ndriver = \"acp\"\nprovider = \"antigravity\"\nmodel = \"gemini-pro\"\n",
    )?;
    Ok((repo, home, cfg))
}

/// Forces the exact race ordering:
///   1. Builder task 1 is in `inflight["build:t1"]` and `last_rejection` is set (so the stall
///      check cannot mask a skipped spawn).
///   2. Run is paused, and `Msg::ParkIfPaused` parks `DispatchBuilder(t1)` and replies `true`.
///   3. `OwnerResumed` is processed BEFORE task 1 sends `Msg::Done`.
///   4. Task 1 then sends its stale `Msg::Done`.
///
/// Parking and leaving `inflight` must be one atomic step in `run_loop`, and task 1's stale
/// `Msg::Done` must not evict the freshly spawned task 2.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lifting_pause_before_parked_task_done_does_not_skip_or_stall() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, home, cfg) = init_fixture(tmp.path())?;

    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let driver = Arc::new(ParkRaceDriver {
        builder_calls: AtomicUsize::new(0),
        first_entered: AtomicBool::new(false),
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    });

    let mut opts = EngineOptions::new(&home);
    opts.global_config_path = Some(cfg);
    opts.available_drivers = Some(vec![DriverKind::ClaudeCli, DriverKind::Acp]);
    opts.mcp_bridge_command = Some(vec!["/bin/false".to_owned()]);
    let engine = EngineManager::open(
        opts,
        Arc::clone(&driver) as Arc<dyn DriverExecutor>,
        ProjectCheckRegistry::new(),
    )
    .await?;
    let repo_entry = engine.register_repo(&repo, None).await?;
    let spec = LaunchSpec {
        repo_id: repo_entry.id.clone(),
        title: "park-race".to_owned(),
        goal: "t1".to_owned(),
        rigour: Rigour::Fast,
        max_cost_usd: None,
        opt_in_flags: BTreeSet::new(),
        models: None,
    };
    let run = engine.launch_run(spec, Actor::Owner).await?;

    if !driver.first_entered.load(Ordering::SeqCst) {
        tokio::time::timeout(WAIT, entered.notified()).await?;
    }

    let ctx = engine.live(&run).await?;
    // Seed `lp.last_rejection` via an unacked stale event so `check_stall` would halt instead
    // of silently re-deriving if `OwnerResumed` skipped the released action.
    ctx.send(SchedulerEvent::BuilderCommitted {
        ticket_id: TicketId::parse("missing-ticket")?,
        builder: MemberName::parse("build-missing")?,
        commit_sha: CommitSha::parse("0123456789abcdef0123456789abcdef01234567")?,
        handoff_summary: None,
    });
    engine.pause_run(&run, Actor::Owner).await?;

    let action = SchedulerAction::DispatchBuilder {
        ticket_id: TicketId::parse("t1")?,
    };
    assert!(
        ctx.park_if_paused(&action).await,
        "park_if_paused must succeed while paused"
    );
    assert!(
        engine.snapshot(&run).await?.held.contains(&action),
        "parked action must be in snapshot.held"
    );

    // Lift the pause BEFORE task 1 exits and sends `Msg::Done`.
    engine.resume_run(&run, Actor::Owner).await?;

    // Now let task 1 finish and deliver its stale `Msg::Done`.
    release.notify_waiters();

    let state = engine.wait_for_run(&run, WAIT).await?;
    if state != RunState::Completed {
        let snap = engine.snapshot(&run).await?;
        return Err(format!(
            "expected Completed after pause-lift race, got {state:?}; decisions={:?}",
            snap.decisions
        )
        .into());
    }
    assert_eq!(
        driver.builder_calls.load(Ordering::SeqCst),
        2,
        "released builder task must have been spawned and run"
    );
    let done_snap = engine.snapshot(&run).await?;
    assert!(
        done_snap.decisions.is_empty(),
        "must complete without any stall/halt decision card"
    );
    assert_eq!(
        done_snap.tickets[0].handoff_summary.as_deref(),
        Some("built t1")
    );
    engine.shutdown().await;
    Ok(())
}
