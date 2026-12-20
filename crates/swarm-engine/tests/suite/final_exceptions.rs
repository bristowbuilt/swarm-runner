//! Two final checks would fail on the same cause: the pass stops at the first, one
//! `@coordinator` exception appends one fix ticket, and the pass after it finds both fixed.

use std::sync::Arc;
use swarm_core::controls::Actor;

use swarm_checks::{
    BoxFuture, CheckContext, CheckError, FormalCheck, ProjectCheck, ProjectCheckRegistry,
};
use swarm_core::gates::ProofKind;
use swarm_core::ports::{CheckOutcome, CheckStatus, ProjectCheckSpec, ProjectCheckTrigger};
use swarm_core::scheduler::{PauseReason, RunState};
use swarm_core::types::{Rigour, RoleId, UsageMetrics};
use swarm_drivers::MockDriverExecutor;
use swarm_engine::{DecisionResolution, EngineManager};

use crate::common::{Harness, Res, Script, WAIT, commit_all, engine_options, respond, spec, write};

#[path = "mixed_fault_drills.rs"]
mod mixed_fault_drills;

fn init_custom_jig_repo(
    tmp: &std::path::Path,
    jig: &str,
) -> Res<(std::path::PathBuf, std::path::PathBuf, std::path::PathBuf)> {
    let repo = tmp.join("repo");
    let home = tmp.join("hub");
    std::fs::create_dir_all(&repo)?;
    crate::common::git(&repo, &["init", "-q", "-b", "main"])?;
    for (k, v) in [
        ("user.name", "Owner"),
        ("user.email", "owner@example.com"),
        ("commit.gpgsign", "false"),
    ] {
        crate::common::git(&repo, &["config", k, v])?;
    }
    write(&repo, ".swarm.toml", "[project]\njigs = [\"sh\"]\n")?;
    write(&repo, ".swarm/jigs/sh/check", jig)?;
    write(&repo, ".swarm/formal/check", "#!/bin/sh\nexit 0\n")?;
    write(&repo, "src/base.txt", "base\n")?;
    commit_all(&repo, "initial")?;
    let cfg = home.join("owner-config.toml");
    write(
        &home,
        "owner-config.toml",
        "[sandbox]\nmode = \"off\"\n\n\
         [models.default]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"claude-sonnet\"\n\n\
         [models.roles.verifier]\ndriver = \"acp\"\nprovider = \"antigravity\"\nmodel = \"gemini-pro\"\n",
    )?;
    Ok((repo, home, cfg))
}

/// Fails until `src/fix.txt` exists.
pub(crate) struct NeedsFix(pub &'static str);

impl ProjectCheck for NeedsFix {
    fn id(&self) -> &str {
        self.0
    }

    fn spec(&self) -> ProjectCheckSpec {
        ProjectCheckSpec {
            id: self.0.to_owned(),
            description: "needs src/fix.txt".to_owned(),
            trigger: ProjectCheckTrigger::Always,
        }
    }

    fn run<'a>(&'a self, ctx: &'a CheckContext) -> BoxFuture<'a, Result<CheckOutcome, CheckError>> {
        let fixed = ctx.worktree_path.join("src/fix.txt").exists();
        let status = if fixed {
            CheckStatus::Passed
        } else {
            CheckStatus::Failed
        };
        let kind = ProofKind::ProjectCheck(self.0.to_owned());
        let outcome = ctx.outcome(kind, status, self.0.to_owned(), None, 0);
        Box::pin(async move { Ok(outcome) })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_final_check_failures_wake_coordinator_once() -> Res<()> {
    let mut checks = ProjectCheckRegistry::new();
    checks.register(Arc::new(NeedsFix("gate-a")))?;
    checks.register(Arc::new(NeedsFix("gate-b")))?;
    let script = Script {
        final_fix: Some("fix"),
        ..Script::default()
    };
    let h = Harness::with_checks(true, script, checks).await?;
    let launch = spec(&h.repo_entry.id, "stale", "tickets: t1", Rigour::Fast, None);
    let run = h.engine.launch_run(launch, Actor::Owner).await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );

    let snap = h.engine.snapshot(&run).await?;
    for (id, want) in [("gate-a", vec![false, true]), ("gate-b", vec![false, true])] {
        let kind = ProofKind::ProjectCheck(id.to_owned());
        let runs: Vec<bool> = snap
            .proofs
            .iter()
            .filter(|p| p.kind == kind)
            .map(|p| p.passed)
            .collect();
        assert_eq!(runs, want, "{id}: one pass runs every required check");
    }
    let exceptions: Vec<_> = h
        .requests_of(RoleId::Coordinator)
        .into_iter()
        .filter(|r| r.prompt.contains("final_check_failed"))
        .collect();
    assert_eq!(exceptions.len(), 1, "one batch, one coordinator exception");
    assert!(
        exceptions[0].prompt.contains("gate-a") && exceptions[0].prompt.contains("gate-b"),
        "coordinator sees both failing checks at once: {}",
        exceptions[0].prompt
    );
    let fix = snap.tickets.iter().find(|t| t.id.as_str() == "fix");
    assert!(fix.is_some(), "the first exception appended the fix ticket");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fast_check_missing_tool_pauses_and_reruns_the_check_on_approval() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let marker = tmp.path().join("fast-check-once");
    let marker_s = marker.to_string_lossy().replace('\\', "/");
    let jig = format!(
        "#!/bin/sh\n\
         if [ \"$SWARM_CHECK_MODE\" = \"fast\" ] && [ ! -f '{marker_s}' ]; then\n\
           touch '{marker_s}'\n\
           echo 'missing tool xyz'\n\
           exit 2\n\
         fi\n\
         exit 0\n"
    );
    let (repo, home, cfg) = init_custom_jig_repo(tmp.path(), &jig)?;
    let script = Script::default();
    let mock = Arc::new(MockDriverExecutor::with_handler(move |req| {
        respond(req, &script)
    }));
    let engine = EngineManager::open(
        engine_options(&home, &cfg),
        Arc::clone(&mock) as _,
        ProjectCheckRegistry::new(),
    )
    .await?;
    let repo_entry = engine.register_repo(&repo, None).await?;
    let run = engine
        .launch_run(
            spec(
                &repo_entry.id,
                "missing-tool",
                "tickets: t1",
                Rigour::Fast,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(engine.wait_for_run(&run, WAIT).await?, RunState::Paused);
    let paused = engine.snapshot(&run).await?;
    assert_eq!(paused.pause_reason, Some(PauseReason::EnvironmentFault));
    let card = paused.decisions.last().ok_or("no environment card")?;
    assert!(card.title.contains("fast_check:t1"), "{}", card.title);
    assert!(card.body.contains("missing tool xyz"), "{}", card.body);
    assert_eq!(
        paused.tickets[0].revision_count, 0,
        "no fix round was spent"
    );

    engine
        .resolve_decision(
            &run,
            &card.id,
            DecisionResolution {
                approved: true,
                choice: Some("Approve & Re-run".to_owned()),
                ..DecisionResolution::default()
            },
            Actor::Owner,
        )
        .await?;
    assert_eq!(engine.wait_for_run(&run, WAIT).await?, RunState::Completed);
    let coordinator_exceptions = mock
        .requests()
        .into_iter()
        .filter(|r| r.role == RoleId::Coordinator && r.prompt.contains("# Exception"))
        .count();
    assert_eq!(coordinator_exceptions, 0, "the coordinator was never woken");
    engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_check_failure_runs_all_final_checks_then_gate_override_starts_council() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let full_log = tmp.path().join("full-runs.log");
    let spec_log = tmp.path().join("spec-runs.log");
    // Green on untouched base; fails in full mode once builder writes `src/t1.txt`.
    let jig = format!(
        "#!/bin/sh\n\
         if [ \"$SWARM_CHECK_MODE\" = \"full\" ] && [ -f src/t1.txt ]; then\n\
           echo run >> '{}'\n\
           echo 'flaky full check'\n\
           exit 1\n\
         fi\n\
         exit 0\n",
        full_log.to_string_lossy().replace('\\', "/")
    );
    let (repo, home, cfg) = init_custom_jig_repo(tmp.path(), &jig)?;
    let script = Script::default();
    let mock = Arc::new(MockDriverExecutor::with_handler(move |req| {
        if req.role == RoleId::Coordinator && req.prompt.contains("final_check_failed") {
            let text = r#"{"action":"request_gate_override","gate_id":"full_check_on_head","reason":"flaky full check"}"#;
            return Ok(MockDriverExecutor::completed(
                "sess-coordinator",
                text,
                UsageMetrics::default(),
            ));
        }
        respond(req, &script)
    }));
    let mut opts = engine_options(&home, &cfg);
    let test_cmd = format!(
        "echo run >> '{}'; n=0; for f in tests/*.sh; do [ -f \"$f\" ] && n=$((n+1)); done; \
         echo \"1..$n\"; i=0; rc=0; for f in tests/*.sh; do [ -f \"$f\" ] || continue; i=$((i+1)); \
         if sh \"$f\" >/dev/null 2>&1; then echo \"ok $i\"; else echo \"not ok $i\"; rc=1; fi; done; exit $rc",
        spec_log.to_string_lossy().replace('\\', "/")
    );
    opts.spec_test_command = Some(vec!["sh".to_owned(), "-c".to_owned(), test_cmd]);
    let mut checks = ProjectCheckRegistry::new();
    checks.register(Arc::new(FormalCheck::default()))?;
    let engine = EngineManager::open(opts, Arc::clone(&mock) as _, checks).await?;
    let repo_entry = engine.register_repo(&repo, None).await?;
    let run = engine
        .launch_run(
            spec(
                &repo_entry.id,
                "skip-spec-on-full-fail",
                "tickets: t1",
                Rigour::Formal,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(engine.wait_for_run(&run, WAIT).await?, RunState::Paused);

    let count_lines = |p: &std::path::Path| -> usize {
        std::fs::read_to_string(p).map_or(0, |s| s.lines().count())
    };
    let paused_snap = engine.snapshot(&run).await?;
    assert_eq!(
        paused_snap.pause_reason,
        Some(PauseReason::GateOverridePending)
    );
    assert_eq!(count_lines(&full_log), 1, "full_check ran once and failed");
    assert_eq!(
        count_lines(&spec_log),
        2,
        "red test plus final spec_tests both ran in one final-checks pass"
    );
    assert!(
        paused_snap
            .proofs
            .iter()
            .any(|p| p.kind == ProofKind::SpecTests && p.passed)
    );
    let card = paused_snap.decisions.last().ok_or("no override card")?;
    assert_eq!(card.gate_id.as_deref(), Some("full_check_on_head"));

    engine
        .resolve_decision(
            &run,
            &card.id,
            DecisionResolution {
                approved: true,
                choice: Some("Approve & Resume".to_owned()),
                ..DecisionResolution::default()
            },
            Actor::Owner,
        )
        .await?;
    assert_eq!(engine.wait_for_run(&run, WAIT).await?, RunState::Completed);

    assert_eq!(
        count_lines(&full_log),
        1,
        "full_check was not re-run once waived on the current tree"
    );
    assert_eq!(
        count_lines(&spec_log),
        2,
        "already-passing spec_tests was not wasted on a re-run"
    );
    let final_snap = engine.snapshot(&run).await?;
    assert!(
        final_snap
            .proofs
            .iter()
            .any(|p| p.kind == ProofKind::SpecTests && p.passed)
    );
    assert!(final_snap.council.is_some(), "blind council ran and passed");
    engine.shutdown().await;
    Ok(())
}

/// Returns `MissingTool` until `marker` exists on disk, then passes.
struct MissingToolUntil {
    id: &'static str,
    marker: std::path::PathBuf,
}

impl ProjectCheck for MissingToolUntil {
    fn id(&self) -> &str {
        self.id
    }

    fn spec(&self) -> ProjectCheckSpec {
        ProjectCheckSpec {
            id: self.id.to_owned(),
            description: "missing tool until marker exists".to_owned(),
            trigger: ProjectCheckTrigger::Always,
        }
    }

    fn run<'a>(&'a self, ctx: &'a CheckContext) -> BoxFuture<'a, Result<CheckOutcome, CheckError>> {
        let ready = self.marker.exists();
        let status = if ready {
            CheckStatus::Passed
        } else {
            CheckStatus::MissingTool
        };
        let summary = if ready {
            format!("{}: ok", self.id)
        } else {
            format!("{}: required tool not installed", self.id)
        };
        let kind = ProofKind::ProjectCheck(self.id.to_owned());
        let outcome = ctx.outcome(kind, status, summary, None, 0);
        Box::pin(async move { Ok(outcome) })
    }
}

/// An environment fault anywhere in a batched final-checks pass makes the whole pass an
/// environment fault (pauses on an `EnvironmentFault` card instead of waking `@coordinator`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn final_pass_with_env_fault_anywhere_pauses_as_environment_fault() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let marker = tmp.path().join("tool-ready");
    let mut checks = ProjectCheckRegistry::new();
    checks.register(Arc::new(NeedsFix("gate-fail")))?;
    checks.register(Arc::new(MissingToolUntil {
        id: "gate-missing",
        marker: marker.clone(),
    }))?;
    let script = Script {
        final_fix: Some("fix"),
        ..Script::default()
    };
    let h = Harness::with_checks(true, script, checks).await?;
    let launch = spec(
        &h.repo_entry.id,
        "env-batch",
        "tickets: t1",
        Rigour::Fast,
        None,
    );
    let run = h.engine.launch_run(launch, Actor::Owner).await?;
    assert_eq!(h.engine.wait_for_run(&run, WAIT).await?, RunState::Paused);

    let paused = h.engine.snapshot(&run).await?;
    assert_eq!(paused.pause_reason, Some(PauseReason::EnvironmentFault));
    assert!(
        h.requests_of(RoleId::Coordinator)
            .into_iter()
            .all(|r| !r.prompt.contains("final_check_failed")),
        "an env fault in the batch must pause, not wake @coordinator for a fix ticket"
    );
    assert!(
        paused
            .proofs
            .iter()
            .any(|p| p.kind == ProofKind::ProjectCheck("gate-fail".to_owned()))
            && paused
                .proofs
                .iter()
                .any(|p| p.kind == ProofKind::ProjectCheck("gate-missing".to_owned())),
        "both checks ran in the batch before routing the env fault"
    );
    let card = paused.decisions.last().ok_or("missing env fault card")?;
    std::fs::write(&marker, "ok")?;
    h.engine
        .resolve_decision(
            &run,
            &card.id,
            DecisionResolution {
                approved: true,
                choice: Some("Approve & Re-run".to_owned()),
                ..DecisionResolution::default()
            },
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    Ok(())
}
