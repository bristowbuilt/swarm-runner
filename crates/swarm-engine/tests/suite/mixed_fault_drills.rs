//! Engine end-to-end drills for mixed `EnvironmentFailure` + code `Failed` routing (`DF-16`).

use std::sync::Arc;
use std::time::Duration;

use swarm_checks::{
    BoxFuture, CheckContext, CheckError, FormalCheck, ProjectCheck, ProjectCheckRegistry,
};
use swarm_core::controls::Actor;
use swarm_core::gates::ProofKind;
use swarm_core::ports::{CheckOutcome, CheckStatus, ProjectCheckSpec, ProjectCheckTrigger};
use swarm_core::scheduler::{PauseReason, RunState};
use swarm_core::types::{Rigour, RoleId};
use swarm_drivers::MockDriverExecutor;
use swarm_engine::EngineManager;

use super::{NeedsFix, init_custom_jig_repo};
use crate::common::{Harness, Res, Script, WAIT, commit_all, engine_options, respond, spec, write};

/// Returns `EnvironmentFailure` until `src/fix.txt` exists, then passes.
struct EnvFailureUntilFixed(&'static str);

impl ProjectCheck for EnvFailureUntilFixed {
    fn id(&self) -> &str {
        self.0
    }

    fn spec(&self) -> ProjectCheckSpec {
        ProjectCheckSpec {
            id: self.0.to_owned(),
            description: "env failure until src/fix.txt exists".to_owned(),
            trigger: ProjectCheckTrigger::Always,
        }
    }

    fn run<'a>(&'a self, ctx: &'a CheckContext) -> BoxFuture<'a, Result<CheckOutcome, CheckError>> {
        let fixed = ctx.worktree_path.join("src/fix.txt").exists();
        let (status, summary) = if fixed {
            (CheckStatus::Passed, format!("{}: ok", self.0))
        } else {
            (
                CheckStatus::EnvironmentFailure,
                format!("{}: timed out and killed", self.0),
            )
        };
        let outcome = ctx.outcome(
            ProofKind::ProjectCheck(self.0.to_owned()),
            status,
            summary,
            None,
            0,
        );
        Box::pin(async move { Ok(outcome) })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn council_fix_mixed_timeout_and_compile_failure_bounces_back_to_fix_builder() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let marker = tmp.path().join("fix-fail-once");
    let marker_s = marker.to_string_lossy().replace('\\', "/");
    // Hanging jig simulates a timed-out `rust` jig (EnvironmentFailure) during council fix.
    let jig = format!(
        "#!/bin/sh\n\
         if [ \"$SWARM_CHECK_MODE\" = \"fast\" ] && [ -f src/fix.txt ] && [ ! -f '{marker_s}' ]; then\n\
           sleep 15\n\
         fi\n\
         exit 0\n"
    );
    let (repo, home, cfg) = init_custom_jig_repo(tmp.path(), &jig)?;
    // Explicitly allow a 2nd fix attempt so this drill stays independent of Rigour::Standard's
    // default `max_council_fix_rounds = 1`.
    let mut owner_cfg = std::fs::read_to_string(&cfg)?;
    owner_cfg.push_str("\n[budget]\nmax_council_fix_rounds = 2\n");
    std::fs::write(&cfg, owner_cfg)?;
    let fast_cmd = format!(
        "if [ -f src/fix.txt ] && [ ! -f '{marker_s}' ]; then \
           touch '{marker_s}'; \
           echo \"error: type 'OfflineWorkoutStore' has no member 'loadCachedRoster'\"; \
           exit 1; \
         fi; exit 0"
    );
    let fast_cmd_toml = serde_json::to_string(&fast_cmd)?;
    write(
        &repo,
        ".swarm.toml",
        &format!(
            "[project]\njigs = [\"sh\"]\n\n[checks]\nfast = [[\"sh\", \"-c\", {fast_cmd_toml}]]\n"
        ),
    )?;
    commit_all(&repo, "configure mixed fast check")?;

    let script = Script {
        p1_in_first_council: true,
        ..Script::default()
    };
    let mock = Arc::new(MockDriverExecutor::with_handler(move |req| {
        respond(req, &script)
    }));
    let mut opts = engine_options(&home, &cfg);
    opts.check_timeout = Duration::from_secs(2);
    let mut checks = ProjectCheckRegistry::new();
    checks.register(Arc::new(FormalCheck::default()))?;
    let engine = EngineManager::open(opts, Arc::clone(&mock) as _, checks).await?;
    let repo_entry = engine.register_repo(&repo, None).await?;
    let run = engine
        .launch_run(
            spec(
                &repo_entry.id,
                "mixed-council-fix",
                "tickets: t1",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;

    assert_eq!(engine.wait_for_run(&run, WAIT).await?, RunState::Completed);
    let snap = engine.snapshot(&run).await?;
    assert!(
        snap.decisions
            .iter()
            .all(|d| d.kind != swarm_core::gates::DecisionKind::EnvironmentFault),
        "mixed timeout + compile failure must not open an EnvironmentFault card: {:?}",
        snap.decisions
    );
    let mixed_proof = snap
        .proofs
        .iter()
        .find(|p| p.kind == ProofKind::FastCheck && p.status == CheckStatus::Failed)
        .ok_or("expected mixed FastCheck proof classified as Failed")?;
    assert!(
        mixed_proof.summary.contains("environment failure")
            && mixed_proof.summary.contains("failed (exit 1)"),
        "summary should mention both timeout and code failure: {}",
        mixed_proof.summary
    );
    let out = mixed_proof.output.as_deref().unwrap_or_default();
    assert!(
        out.ends_with("error: type 'OfflineWorkoutStore' has no member 'loadCachedRoster'"),
        "real code error must sit at the tail of output: {out:?}"
    );
    let fix_turns: Vec<_> = mock
        .requests()
        .into_iter()
        .filter(|r| r.member.as_str().starts_with("fix-"))
        .collect();
    assert!(
        fix_turns.len() >= 2,
        "fix-council builder should automatically bounce and retry (got {} turn(s))",
        fix_turns.len()
    );
    assert!(
        fix_turns[1].prompt.contains("OfflineWorkoutStore")
            && fix_turns[1].prompt.contains("loadCachedRoster"),
        "attempt 2 must receive the compile error in bounce_feedback: {}",
        fix_turns[1].prompt
    );
    engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn final_pass_mixed_env_failure_and_code_failed_wakes_coordinator_to_fix() -> Res<()> {
    let mut checks = ProjectCheckRegistry::new();
    checks.register(Arc::new(EnvFailureUntilFixed("env-timeout")))?;
    checks.register(Arc::new(NeedsFix("contract_and_ios_acceptance")))?;
    let script = Script {
        final_fix: Some("fix"),
        ..Script::default()
    };
    let h = Harness::with_checks(true, script, checks).await?;
    let launch = spec(
        &h.repo_entry.id,
        "mixed-final-batch",
        "tickets: t1",
        Rigour::Fast,
        None,
    );
    let run = h.engine.launch_run(launch, Actor::Owner).await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );

    let snap = h.engine.snapshot(&run).await?;
    assert_ne!(snap.pause_reason, Some(PauseReason::EnvironmentFault));
    assert!(
        snap.decisions
            .iter()
            .all(|d| d.kind != swarm_core::gates::DecisionKind::EnvironmentFault),
        "no EnvironmentFault card should have been opened: {:?}",
        snap.decisions
    );
    let exceptions: Vec<_> = h
        .requests_of(RoleId::Coordinator)
        .into_iter()
        .filter(|r| r.prompt.contains("final_check_failed"))
        .collect();
    assert_eq!(exceptions.len(), 1, "one batch, one coordinator exception");
    assert!(
        exceptions[0].prompt.contains("contract_and_ios_acceptance")
            && exceptions[0].prompt.contains("env-timeout"),
        "{}",
        exceptions[0].prompt
    );
    assert!(snap.tickets.iter().any(|t| t.id.as_str() == "fix"));
    h.engine.shutdown().await;
    Ok(())
}
