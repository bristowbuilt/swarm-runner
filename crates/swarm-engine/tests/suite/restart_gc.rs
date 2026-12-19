//! Restart: `run.db` is the truth and `hub.db` is reconciled to it; a paused run resumes
//! after the restart with the work it held. GC never deletes a finished run that has not been applied.

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use swarm_core::controls::Actor;

use swarm_checks::{BoxFuture, CheckContext, CheckError, ProjectCheck, ProjectCheckRegistry};
use swarm_core::gates::ProofKind;
use swarm_core::ids::MemberName;
use swarm_core::ports::{CheckOutcome, CheckStatus, ProjectCheckSpec, ProjectCheckTrigger};
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, RoleId, SandboxMode};
use swarm_drivers::{DriverExecutor, MockDriverExecutor};
use swarm_engine::{DecisionResolution, EngineManager};
use swarm_store::HubStore;

use crate::common::{
    Harness, Res, Script, WAIT, commit_all, engine_options, git, open_engine, respond, spec, write,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restart_reconciles_and_gc_protects_unapplied_runs() -> Res<()> {
    let script = Script {
        cost_per_turn: 1.0,
        ..Script::default()
    };
    let h = Harness::new(true, script).await?;
    let id = &h.repo_entry.id;
    let done_spec = spec(id, "done", "tickets: r1", Rigour::Fast, None);
    let done = h.engine.launch_run(done_spec, Actor::Owner).await?;
    assert_eq!(
        h.engine.wait_for_run(&done, WAIT).await?,
        RunState::Completed
    );
    let paused_spec = spec(id, "paused", "tickets: r2", Rigour::Fast, Some(1.5));
    let paused = h.engine.launch_run(paused_spec, Actor::Owner).await?;
    assert_eq!(
        h.engine.wait_for_run(&paused, WAIT).await?,
        RunState::Paused
    );
    let cancelled = h
        .engine
        .launch_run(
            spec(id, "gone", "tickets: r3", Rigour::Fast, None),
            Actor::Owner,
        )
        .await?;
    h.engine.cancel_run(&cancelled, Actor::Owner).await?;
    assert_eq!(
        h.engine.wait_for_run(&cancelled, WAIT).await?,
        RunState::Cancelled
    );
    h.engine.shutdown().await;
    let turns_before = h.mock.requests().len();

    // A crash left hub.db stale: it still shows the finished run as running.
    {
        let hub = HubStore::open(h.home.join("hub.db")).await?;
        hub.update_run_state(&done, RunState::Running, "2026-01-01T00:00:00Z")
            .await?;
    }
    let config = h.home.join("owner-config.toml");
    let engine = open_engine(&h.home, &config, Arc::clone(&h.mock)).await?;
    let entry = engine.get_run(&done).await?;
    assert_eq!(
        entry.state,
        RunState::Completed,
        "hub.db reconciled from run.db"
    );
    assert!(entry.finished_at_utc.is_some());
    assert_eq!(engine.get_run(&paused).await?.state, RunState::Paused);
    assert_eq!(engine.get_run(&cancelled).await?.state, RunState::Cancelled);
    assert_eq!(
        h.mock.requests().len(),
        turns_before,
        "restart re-ran nothing"
    );

    // The paused run is live again and resumes warm.
    let card = engine
        .list_decisions(Some(&paused))
        .await?
        .pop()
        .ok_or("no card")?
        .card;
    let raise = DecisionResolution {
        approved: true,
        new_max_cost_usd: Some(100.0),
        ..DecisionResolution::default()
    };
    engine
        .resolve_decision(&paused, &card.id, raise, Actor::Owner)
        .await?;
    assert_eq!(
        engine.wait_for_run(&paused, WAIT).await?,
        RunState::Completed
    );
    // The turn that crossed the cap was kept; its held follow-up survived the restart.
    let builder = MemberName::parse("build-r2")?;
    let builds = h
        .requests_of(RoleId::Builder)
        .into_iter()
        .filter(|r| r.member == builder)
        .count();
    assert_eq!(builds, 1, "the kept turn was not re-run");

    // GC: completed-but-unapplied runs keep their workspaces; the cancelled one goes.
    let dir_of = |run_root: &str| Path::new(run_root).parent().map(Path::to_path_buf);
    let done_dir = dir_of(&engine.get_run(&done).await?.run_root_path).ok_or("dir")?;
    let paused_dir = dir_of(&engine.get_run(&paused).await?.run_root_path).ok_or("dir")?;
    let gone_dir = dir_of(&engine.get_run(&cancelled).await?.run_root_path).ok_or("dir")?;
    let report = engine.gc_workspaces(None, None, false).await?;
    assert!(done_dir.exists() && paused_dir.exists());
    assert!(!gone_dir.exists());
    assert!(report.removed_dirs.contains(&gone_dir));

    // Once applied, a finished run is no longer protected.
    engine.apply_run(&done).await?;
    let report = engine.gc_workspaces(None, None, false).await?;
    assert!(!done_dir.exists());
    assert!(report.removed_dirs.contains(&done_dir));
    assert!(paused_dir.exists());
    engine.shutdown().await;
    Ok(())
}

struct VerifySandboxProbe {
    observed: Arc<Mutex<Vec<(SandboxMode, SandboxMode)>>>,
}

impl ProjectCheck for VerifySandboxProbe {
    fn id(&self) -> &'static str {
        "verify_sandbox_probe"
    }

    fn spec(&self) -> ProjectCheckSpec {
        ProjectCheckSpec {
            id: self.id().to_owned(),
            description: "probe verify sandbox".to_owned(),
            trigger: ProjectCheckTrigger::Always,
        }
    }

    fn is_triggered<'a>(
        &'a self,
        ctx: &'a CheckContext,
    ) -> BoxFuture<'a, Result<bool, CheckError>> {
        self.observed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((ctx.sandbox.mode, ctx.effective_config.verify_sandbox_mode));
        Box::pin(async move { Ok(true) })
    }

    fn run<'a>(&'a self, ctx: &'a CheckContext) -> BoxFuture<'a, Result<CheckOutcome, CheckError>> {
        self.observed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((ctx.sandbox.mode, ctx.effective_config.verify_sandbox_mode));
        Box::pin(async move {
            Ok(ctx.outcome(
                ProofKind::ProjectCheck(self.id().to_owned()),
                CheckStatus::Passed,
                "probed verify sandbox".to_owned(),
                None,
                0,
            ))
        })
    }
}

fn kernel_sandbox_usable() -> bool {
    if cfg!(target_os = "macos") {
        return true;
    }
    if cfg!(target_os = "linux") {
        return std::process::Command::new("bwrap")
            .args(["--ro-bind", "/", "/", "/bin/true"])
            .status()
            .is_ok_and(|s| s.success());
    }
    false
}

fn init_unconfigured_verify_repo(
    root: &Path,
) -> Res<(std::path::PathBuf, std::path::PathBuf, std::path::PathBuf)> {
    let repo = root.join("repo");
    let home = root.join("hub");
    std::fs::create_dir_all(&repo)?;
    git(&repo, &["init", "-q", "-b", "main"])?;
    for (k, v) in [
        ("user.name", "Owner"),
        ("user.email", "owner@example.com"),
        ("commit.gpgsign", "false"),
    ] {
        git(&repo, &["config", k, v])?;
    }
    // Repo and owner config leave `sandbox.verify` unset (default `off`).
    write(
        &repo,
        ".swarm.toml",
        "[checks]\nfull = [[\"git\", \"--version\"]]\n",
    )?;
    write(&repo, "src/base.txt", "base\n")?;
    commit_all(&repo, "initial")?;
    let config = home.join("owner-config.toml");
    write(
        &home,
        "owner-config.toml",
        "[sandbox]\nmode = \"off\"\n\n\
         [models.default]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"claude-sonnet\"\n\n\
         [models.roles.verifier]\ndriver = \"acp\"\nprovider = \"antigravity\"\nmodel = \"gemini-pro\"\n",
    )?;
    Ok((repo, home, config))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn verify_sandbox_override_persists_across_pause_and_reopen() -> Res<()> {
    if !kernel_sandbox_usable() {
        return Ok(());
    }
    let tmp = tempfile::tempdir()?;
    let (repo, home, config) = init_unconfigured_verify_repo(tmp.path())?;

    let script = Script {
        cost_per_turn: 1.0,
        ..Script::default()
    };
    let mock = Arc::new(MockDriverExecutor::with_handler(move |req| {
        respond(req, &script)
    }));

    let driver: Arc<dyn DriverExecutor> = mock;
    let mut opts1 = engine_options(&home, &config);
    opts1.verify_sandbox_override = Some(SandboxMode::Enforced);
    let engine1 =
        EngineManager::open(opts1, Arc::clone(&driver), ProjectCheckRegistry::new()).await?;
    let repo_entry = engine1.register_repo(&repo, None).await?;
    let run = engine1
        .launch_run(
            spec(
                &repo_entry.id,
                "sandboxed-verify",
                "tickets: v1",
                Rigour::Fast,
                Some(1.5),
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(engine1.wait_for_run(&run, WAIT).await?, RunState::Paused);
    assert_eq!(
        engine1.snapshot(&run).await?.verify_sandbox_override,
        Some(SandboxMode::Enforced)
    );
    engine1.shutdown().await;

    // Reopen with a fresh EngineManager where `verify_sandbox_override` is `None`.
    let observed = Arc::new(Mutex::new(Vec::new()));
    let mut checks2 = ProjectCheckRegistry::new();
    checks2.register(Arc::new(VerifySandboxProbe {
        observed: Arc::clone(&observed),
    }))?;
    let opts2 = engine_options(&home, &config);
    assert_eq!(opts2.verify_sandbox_override, None);
    let engine2 = EngineManager::open(opts2, Arc::clone(&driver), checks2).await?;
    assert_eq!(
        engine2.snapshot(&run).await?.verify_sandbox_override,
        Some(SandboxMode::Enforced)
    );

    let card = engine2
        .list_decisions(Some(&run))
        .await?
        .pop()
        .ok_or("no budget card")?
        .card;
    engine2
        .resolve_decision(
            &run,
            &card.id,
            DecisionResolution {
                approved: true,
                new_max_cost_usd: Some(100.0),
                ..DecisionResolution::default()
            },
            Actor::Owner,
        )
        .await?;
    let final_state = engine2.wait_for_run(&run, WAIT).await?;
    let seen = observed
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert!(
        !seen.is_empty(),
        "final verification must inspect CheckContext after resume"
    );
    assert!(
        seen.iter()
            .all(|&(sbx, cfg)| sbx == SandboxMode::Enforced && cfg == SandboxMode::Enforced),
        "resumed CheckContext must enforce verify sandbox: {seen:?}"
    );
    assert_eq!(final_state, RunState::Completed);
    engine2.shutdown().await;
    Ok(())
}
