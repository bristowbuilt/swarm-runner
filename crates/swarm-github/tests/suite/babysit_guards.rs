//! Babysitter guards: serialized steps, post-push grace, the `Ready` state, owner stop and
//! restart, protected paths and the repair sandbox.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use swarm_core::types::UsageMetrics;
use swarm_drivers::MockDriverExecutor;
use swarm_github::{MergeableState, MockGithubClient, PrAction};
use swarm_store::PrBabysitterState;

use crate::babysit::{agent_writing, assert_owner_untouched, service};
use crate::common::{Fixture, TestResult, check, green, pr};

const GRACE: Duration = Duration::from_secs(60);

#[tokio::test]
async fn concurrent_steps_run_one_repair_then_wait_out_the_grace_until_ready() -> TestResult {
    let fx = Fixture::new().await?;
    let head = fx.push_branch("feature", "src/lib.rs", "pub fn a() { broken }\n")?;
    let mock = Arc::new(MockGithubClient::new());
    let mut failing = pr(20, "feature", head.as_str());
    failing.checks = vec![check("ci/test", "completed", Some("failure"))];
    mock.set_pr_state(failing);
    let exec = agent_writing(Some("pub fn a() {}\n"));
    let svc = service(&fx, &mock, &exec).with_post_push_grace(GRACE);
    let id = svc.start_watching(&fx.repo_id, None, 20, 3).await?.id;

    let (a, b) = tokio::join!(svc.step_once(&id), svc.step_once(&id));
    let mut actions = [a?, b?];
    actions.sort_by_key(PrAction::is_fix);
    assert_eq!(actions[0], PrAction::Wait, "{actions:?}");
    assert!(actions[1].is_fix(), "{actions:?}");
    assert_eq!(exec.requests().len(), 1, "exactly one repair turn");
    let rec = fx.hub.get_pr_babysitter(&id).await?.ok_or("missing")?;
    assert_eq!(rec.fix_rounds_used, 1);
    let pushed = fx.origin_head("feature").ok_or("not pushed")?;
    assert_eq!(rec.head_sha.as_str(), pushed);

    // GitHub still shows the old (failing) head: no round is burnt on it.
    assert_eq!(svc.step_once(&id).await?, PrAction::Wait);
    // The push is visible but CI has not registered yet.
    mock.set_pr_state(pr(20, "feature", &pushed));
    assert_eq!(svc.step_once(&id).await?, PrAction::Wait);
    // Mergeability is still being computed.
    let mut unknown = green(20, "feature", &pushed);
    unknown.info.mergeable = MergeableState::Unknown;
    mock.set_pr_state(unknown);
    assert_eq!(svc.step_once(&id).await?, PrAction::Wait);
    let rec = fx.hub.get_pr_babysitter(&id).await?.ok_or("missing")?;
    assert_eq!(
        (rec.state, rec.fix_rounds_used),
        (PrBabysitterState::Watching, 1)
    );

    mock.set_pr_state(green(20, "feature", &pushed));
    assert_eq!(svc.step_once(&id).await?, PrAction::ReadyToMerge);
    let rec = fx.hub.get_pr_babysitter(&id).await?.ok_or("missing")?;
    assert_eq!(rec.state, PrBabysitterState::Ready);
    let calls = mock.calls().len();
    assert_eq!(svc.step_once(&id).await?, PrAction::ReadyToMerge);
    assert_eq!(mock.calls().len(), calls, "a ready watcher does not poll");

    let rec = svc.restart_watching(&id).await?;
    assert_eq!(
        (rec.state, rec.fix_rounds_used),
        (PrBabysitterState::Watching, 0)
    );
    let rec = svc.stop_watching(&id).await?;
    assert_eq!(rec.state, PrBabysitterState::Failed);
    assert!(matches!(svc.step_once(&id).await?, PrAction::Escalate(_)));
    assert_owner_untouched(&fx)
}

#[tokio::test]
async fn repair_touching_ci_config_is_refused_and_secrets_are_unreadable() -> TestResult {
    let fx = Fixture::new().await?;
    let head = fx.push_branch("feature", "src/lib.rs", "pub fn a() { x }\n")?;
    let mock = Arc::new(MockGithubClient::new());
    let mut failing = pr(21, "feature", head.as_str());
    failing.checks = vec![check("ci/test", "completed", Some("failure"))];
    mock.set_pr_state(failing);
    let exec = Arc::new(MockDriverExecutor::with_handler(|req| {
        let wf = Path::new(&req.workspace_path).join(".github/workflows");
        std::fs::create_dir_all(&wf)?;
        std::fs::write(wf.join("ci.yml"), "on: push\njobs: {}\n")?;
        std::fs::write(
            Path::new(&req.workspace_path).join("src/lib.rs"),
            "pub fn a() {}\n",
        )?;
        Ok(MockDriverExecutor::completed(
            "s",
            "done",
            UsageMetrics::default(),
        ))
    }));
    let svc = service(&fx, &mock, &exec);
    let id = svc.start_watching(&fx.repo_id, None, 21, 2).await?.id;
    let sibling = fx
        .tmp
        .path()
        .join("ws")
        .join("pr-babysit")
        .join("other-pr-1");
    std::fs::create_dir_all(&sibling)?;

    assert!(svc.step_once(&id).await?.is_fix());
    let rec = fx.hub.get_pr_babysitter(&id).await?.ok_or("missing")?;
    let err = rec.last_error.unwrap_or_default();
    assert!(
        err.contains("protected") && err.contains(".github/workflows/ci.yml"),
        "{err}"
    );
    assert_eq!(fx.origin_head("feature"), Some(head.to_string()), "no push");
    assert_eq!(mock.comments().len(), 0);

    let req = exec.requests().pop().ok_or("no repair turn")?;
    let denied = &req.sandbox.denied_read_paths;
    let has = |p: &Path| denied.iter().any(|d| Path::new(d) == p);
    let wt = Path::new(&req.workspace_path);
    assert!(has(&wt.join(".git")), "{denied:?}");
    assert!(
        has(&sibling),
        "sibling repair worktree readable: {denied:?}"
    );
    assert!(!denied.iter().any(|d| wt.starts_with(d)), "{denied:?}");
    for secret in ["runs", "mcp", "hub.db"] {
        assert!(has(&fx.tmp.path().join(secret)), "{secret}: {denied:?}");
    }
    if let Some(home) = swarm_sandbox::platform::user_home_dir() {
        assert!(has(&home.join(".ssh")) && has(&home.join(".config/gh")));
    }
    assert_owner_untouched(&fx)
}
