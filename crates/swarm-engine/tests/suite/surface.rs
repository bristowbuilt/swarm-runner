//! Warm members keep their MCP token and sandbox across turns; a prose reply gets one
//! corrective turn; checks never read Hub secrets; a run's diff can make a check required.

use std::sync::{Arc, Mutex, PoisonError};
use swarm_core::controls::Actor;

use swarm_checks::{
    BenchmarkCheck, BoxFuture, CheckContext, CheckError, ProjectCheck, ProjectCheckRegistry,
};
use swarm_core::gates::ProofKind;
use swarm_core::ports::{CheckOutcome, CheckStatus, ProjectCheckSpec, ProjectCheckTrigger};
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, RoleId, VerifierLens};

use crate::common::{Harness, Res, Script, WAIT, spec};

/// Records the sandbox every check run gets.
#[derive(Default)]
struct SpyCheck {
    denied: Arc<Mutex<Vec<Vec<String>>>>,
}

impl ProjectCheck for SpyCheck {
    fn id(&self) -> &'static str {
        "spy"
    }

    fn spec(&self) -> ProjectCheckSpec {
        ProjectCheckSpec {
            id: "spy".to_owned(),
            description: "records the check sandbox".to_owned(),
            trigger: ProjectCheckTrigger::Always,
        }
    }

    fn run<'a>(&'a self, ctx: &'a CheckContext) -> BoxFuture<'a, Result<CheckOutcome, CheckError>> {
        let mut seen = self.denied.lock().unwrap_or_else(PoisonError::into_inner);
        seen.push(ctx.sandbox.denied_read_paths.clone());
        let outcome = ctx.outcome(
            ProofKind::ProjectCheck("spy".to_owned()),
            CheckStatus::Passed,
            "spy: ok".to_owned(),
            None,
            0,
        );
        Box::pin(async move { Ok(outcome) })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn warm_member_keeps_token_and_policy_and_prose_gets_one_retry() -> Res<()> {
    let script = Script {
        garbled_first_review: true,
        ..Script::default()
    };
    let tokens = Arc::clone(&script.tokens);
    let spy = SpyCheck::default();
    let denied = Arc::clone(&spy.denied);
    let mut checks = ProjectCheckRegistry::new();
    checks.register(Arc::new(spy))?;
    let h = Harness::with_checks(true, script, checks).await?;
    // Another repair's worktree: checks and turns of this run must not read it.
    let sibling = h.home.join("workspaces").join("pr-babysit").join("other");
    std::fs::create_dir_all(&sibling)?;
    let hidden = |denied: &[String]| denied.iter().any(|d| sibling.starts_with(d));
    let run = h
        .engine
        .launch_run(
            spec(&h.repo_entry.id, "retry", "tickets: g1", Rigour::Fast, None),
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );

    let reviews: Vec<_> = h
        .requests_of(RoleId::Verifier)
        .into_iter()
        .filter(|r| r.lens == Some(VerifierLens::DiffReview))
        .collect();
    assert_eq!(reviews.len(), 2, "prose, then one corrective turn");
    assert!(reviews[1].prompt.contains("previous reply was rejected"));
    assert_eq!(
        reviews[0].sandbox, reviews[1].sandbox,
        "same policy every turn"
    );
    let mcp = h.home.join("mcp");
    let policy = &reviews[0].sandbox;
    assert!(
        policy
            .denied_read_paths
            .contains(&mcp.to_string_lossy().into_owned())
    );
    // Only the member's own config, inside this run's private MCP dir.
    let own = std::path::Path::new(policy.allowed_read_paths.first().ok_or("none allowed")?);
    assert_eq!(policy.allowed_read_paths.len(), 1);
    assert!(own.ends_with("review-g1.json") && own.starts_with(&mcp));
    let run_dir = own
        .parent()
        .and_then(|d| d.file_name())
        .ok_or("no run dir")?;
    assert!(run_dir.to_string_lossy().starts_with(run.as_str()));

    let seen = tokens
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let review_tokens: Vec<&String> = seen
        .iter()
        .filter(|(m, _)| m == "review-g1")
        .map(|(_, t)| t)
        .collect();
    assert_eq!(review_tokens.len(), 2);
    assert_eq!(
        review_tokens[0], review_tokens[1],
        "token stable across turns"
    );
    let members = h.engine.list_members(&run).await?;
    assert!(members.iter().any(|m| m.name.as_str() == "review-g1"));

    let checked = denied
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let mcp = mcp.to_string_lossy().into_owned();
    assert!(!checked.is_empty() && checked.iter().all(|d| d.contains(&mcp)));
    assert!(checked.iter().all(|d| hidden(d)), "{checked:?}");
    assert!(hidden(&policy.denied_read_paths));
    let own_run = run.as_str();
    assert!(
        checked
            .iter()
            .flatten()
            .all(|d| !d.contains(own_run) || d.contains("mcp")),
        "own run dir denied to checks: {checked:?}"
    );
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_bench_change_makes_the_benchmark_check_required() -> Res<()> {
    let script = Script {
        bench_on_base: true,
        ..Script::default()
    };
    let mut checks = ProjectCheckRegistry::new();
    checks.register(Arc::new(BenchmarkCheck))?;
    let h = Harness::with_checks(true, script, checks).await?;
    let id = &h.repo_entry.id;
    let run = h
        .engine
        .launch_run(
            spec(id, "bench", "tickets: b1:bench", Rigour::Fast, None),
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    let snap = h.engine.snapshot(&run).await?;
    assert_eq!(snap.required_project_checks, vec!["benchmark".to_owned()]);
    let bench = ProofKind::ProjectCheck("benchmark".to_owned());
    assert!(snap.proofs.iter().any(|p| p.kind == bench && p.passed));

    // Without a bench change the check stays out.
    let plain = h
        .engine
        .launch_run(
            spec(id, "plain", "tickets: p1", Rigour::Fast, None),
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&plain, WAIT).await?,
        RunState::Completed
    );
    let snap = h.engine.snapshot(&plain).await?;
    assert_eq!(snap.required_project_checks, Vec::<String>::new());
    h.engine.shutdown().await;
    Ok(())
}
