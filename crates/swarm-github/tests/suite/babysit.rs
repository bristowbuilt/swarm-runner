//! `PrBabysitterService` against a real repo and bare `origin`, a mock GitHub and mock agent.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use swarm_core::ports::DriverKind;
use swarm_core::types::{SandboxMode, UsageMetrics};
use swarm_drivers::MockDriverExecutor;
use swarm_git::WorkspaceRoot;
use swarm_github::{
    MergeableState, MockGithubClient, PrAction, PrBabysitterService, PrState, RemediationAgent,
};
use swarm_store::PrBabysitterState;

use crate::common::{
    Fixture, Res, TestResult, check, commit_all, green, pr, sh_git, thread, write,
};

/// An agent that overwrites `src/lib.rs` with `body` (or changes nothing for `None`).
pub(crate) fn agent_writing(body: Option<&'static str>) -> Arc<MockDriverExecutor> {
    Arc::new(MockDriverExecutor::with_handler(move |req| {
        if let Some(body) = body {
            std::fs::write(Path::new(&req.workspace_path).join("src/lib.rs"), body)?;
        }
        Ok(MockDriverExecutor::completed(
            "s",
            "done",
            UsageMetrics::default(),
        ))
    }))
}

/// A babysitter with no post-push grace (each test drives GitHub's state explicitly).
pub(crate) fn service(
    fx: &Fixture,
    mock: &Arc<MockGithubClient>,
    exec: &Arc<MockDriverExecutor>,
) -> PrBabysitterService {
    let agent = RemediationAgent {
        driver: DriverKind::ClaudeCli,
        provider: "anthropic".to_owned(),
        model: "test-model".to_owned(),
        command: None,
        env: BTreeMap::new(),
        writable_session_dirs: Vec::new(),
        turn_timeout: Duration::from_secs(60),
        inactivity_timeout: None,
        sandbox_mode: SandboxMode::Enforced,
        hub_home: fx.tmp.path().to_path_buf(),
        shutdown: tokio::sync::watch::channel(false).1,
    };
    let ws = WorkspaceRoot::from_path(fx.tmp.path().join("ws"));
    PrBabysitterService::new(
        fx.hub.clone(),
        Arc::clone(mock) as _,
        Arc::clone(exec) as _,
        ws,
        agent,
    )
    .with_post_push_grace(Duration::ZERO)
}

/// The owner's checkout stayed on a clean `main`.
pub(crate) fn assert_owner_untouched(fx: &Fixture) -> TestResult {
    assert_eq!(
        sh_git(&fx.repo, &["symbolic-ref", "--short", "HEAD"])?,
        "main"
    );
    assert_eq!(sh_git(&fx.repo, &["status", "--porcelain"])?, "");
    Ok(())
}

#[tokio::test]
async fn failing_ci_is_repaired_in_isolation_then_ready_without_merging() -> TestResult {
    let fx = Fixture::new().await?;
    let head = fx.push_branch("feature", "src/lib.rs", "pub fn a() { broken }\n")?;
    let mock = Arc::new(MockGithubClient::new());
    let mut failing = pr(7, "feature", head.as_str());
    failing.checks = vec![
        check("ci/test", "completed", Some("failure")),
        check("ci/lint", "completed", Some("success")),
    ];
    mock.set_pr_state(failing);
    mock.set_check_logs("ci/test", "error: expected expression");
    let exec = agent_writing(Some("pub fn a() {}\n"));
    let svc = service(&fx, &mock, &exec);

    let rec = svc.start_watching(&fx.repo_id, None, 7, 3).await?;
    assert_eq!(rec.id, "repo-1-pr-7");
    assert_eq!(
        (rec.state, &rec.head_sha),
        (PrBabysitterState::Watching, &head)
    );

    let action = svc.step_once(&rec.id).await?;
    assert_eq!(
        action,
        PrAction::FixCi {
            checks: vec!["ci/test".to_owned()]
        }
    );
    let pushed = fx
        .origin_head("feature")
        .ok_or("feature missing on origin")?;
    assert_eq!(
        sh_git(&fx.origin, &["rev-parse", &format!("{pushed}^")])?,
        head.as_str()
    );
    assert_eq!(
        sh_git(&fx.origin, &["show", &format!("{pushed}:src/lib.rs")])?,
        "pub fn a() {}"
    );
    assert_eq!(
        sh_git(&fx.origin, &["log", "-1", "--format=%an", &pushed])?,
        "swarm-runner"
    );

    let rec = fx
        .hub
        .get_pr_babysitter(&rec.id)
        .await?
        .ok_or("record missing")?;
    assert_eq!(
        (rec.state, rec.fix_rounds_used),
        (PrBabysitterState::Watching, 1)
    );
    assert_eq!(
        (rec.head_sha.as_str(), rec.last_error),
        (pushed.as_str(), None)
    );
    assert!(!svc.worktree_dir(&rec.id).exists());
    assert_owner_untouched(&fx)?;
    assert_eq!(
        sh_git(&fx.repo, &["rev-parse", "refs/heads/feature"])?,
        head.as_str()
    );

    let requests = exec.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].sandbox.mode, SandboxMode::Enforced);
    assert!(
        std::path::Path::new(&requests[0].workspace_path)
            .ends_with(std::path::Path::new("pr-babysit").join("repo-1-pr-7"))
    );
    assert_eq!(
        requests[0].sandbox.writable_worktree,
        requests[0].workspace_path
    );
    assert!(requests[0].prompt.contains("error: expected expression"));
    let comments = mock.comments();
    assert_eq!(comments.len(), 1);
    assert!(comments[0].1.contains(&pushed) && comments[0].1.contains("will not merge"));

    mock.set_pr_state(green(7, "feature", &pushed));
    let action = svc
        .run_until_settled(&rec.id, Duration::from_millis(1), 5)
        .await?;
    assert_eq!(action, PrAction::ReadyToMerge);
    let rec = fx
        .hub
        .get_pr_babysitter(&rec.id)
        .await?
        .ok_or("record missing")?;
    assert_eq!(
        (rec.state, rec.fix_rounds_used),
        (PrBabysitterState::Ready, 1)
    );
    assert_eq!(exec.requests().len(), 1);
    assert!(mock.calls().iter().all(|c| !c.contains("merge")));
    Ok(())
}

#[tokio::test]
async fn actionable_review_thread_is_addressed_then_ready() -> TestResult {
    let fx = Fixture::new().await?;
    let head = fx.push_branch("feature", "src/lib.rs", "pub fn a() { 1 }\n")?;
    let mock = Arc::new(MockGithubClient::new());
    let mut reviewed = green(8, "feature", head.as_str());
    reviewed.review_threads = vec![
        thread("t-resolved", true, false),
        thread("t-outdated", false, true),
        thread("t-live", false, false),
    ];
    mock.set_pr_state(reviewed);
    let exec = agent_writing(Some("pub fn a() { 2 }\n"));
    let svc = service(&fx, &mock, &exec);
    let id = svc.start_watching(&fx.repo_id, None, 8, 2).await?.id;

    let action = svc.step_once(&id).await?;
    let threads = vec![thread("t-live", false, false)];
    assert_eq!(action, PrAction::AddressReview { threads });
    let prompt = &exec.requests()[0].prompt;
    assert!(prompt.contains("please change t-live"));
    assert!(!prompt.contains("t-resolved") && !prompt.contains("t-outdated"));
    let pushed = fx
        .origin_head("feature")
        .ok_or("feature missing on origin")?;
    assert_eq!(
        sh_git(&fx.origin, &["show", &format!("{pushed}:src/lib.rs")])?,
        "pub fn a() { 2 }"
    );

    let mut resolved = green(8, "feature", &pushed);
    resolved.review_threads = vec![thread("t-live", true, false)];
    mock.set_pr_state(resolved);
    assert_eq!(svc.step_once(&id).await?, PrAction::ReadyToMerge);
    let rec = fx
        .hub
        .get_pr_babysitter(&id)
        .await?
        .ok_or("record missing")?;
    assert_eq!(
        (rec.fix_rounds_used, rec.state),
        (1, PrBabysitterState::Ready)
    );
    assert_owner_untouched(&fx)
}

#[tokio::test]
async fn exhausted_budget_escalates_to_failed_and_stays_settled() -> TestResult {
    let fx = Fixture::new().await?;
    let head = fx.push_branch("feature", "src/lib.rs", "pub fn a() { x }\n")?;
    let mock = Arc::new(MockGithubClient::new());
    let mut failing = pr(9, "feature", head.as_str());
    failing.checks = vec![check("ci/test", "completed", Some("failure"))];
    mock.set_pr_state(failing);
    let exec = agent_writing(Some("pub fn a() { y }\n"));
    let svc = service(&fx, &mock, &exec);
    let id = svc.start_watching(&fx.repo_id, None, 9, 1).await?.id;

    let action = svc
        .run_until_settled(&id, Duration::from_millis(1), 10)
        .await?;
    let PrAction::Escalate(why) = action else {
        return Err(format!("expected escalate, got {action:?}").into());
    };
    assert!(why.contains("1/1") && why.contains("ci/test"), "{why}");
    assert_eq!(exec.requests().len(), 1);
    let rec = fx
        .hub
        .get_pr_babysitter(&id)
        .await?
        .ok_or("record missing")?;
    assert_eq!(
        (rec.state, rec.fix_rounds_used),
        (PrBabysitterState::Failed, 1)
    );
    assert_eq!(rec.last_error.as_deref(), Some(why.as_str()));

    let calls = mock.calls().len();
    assert_eq!(svc.step_once(&id).await?, PrAction::Escalate(why));
    assert_eq!(
        mock.calls().len(),
        calls,
        "a failed watcher must not poll GitHub"
    );
    Ok(())
}

#[tokio::test]
async fn failed_repairs_spend_rounds_and_never_push() -> TestResult {
    let fx = Fixture::new().await?;
    let head = fx.push_branch("feature", "src/lib.rs", "pub fn a() { x }\n")?;
    let mock = Arc::new(MockGithubClient::new());
    let mut failing = pr(10, "feature", head.as_str());
    failing.checks = vec![check("ci/test", "completed", Some("timed_out"))];
    mock.set_pr_state(failing.clone());
    let exec = agent_writing(None);
    let svc = service(&fx, &mock, &exec);
    let id = svc.start_watching(&fx.repo_id, None, 10, 3).await?.id;

    assert!(svc.step_once(&id).await?.is_fix());
    let rec = fx
        .hub
        .get_pr_babysitter(&id)
        .await?
        .ok_or("record missing")?;
    assert_eq!(rec.fix_rounds_used, 1);
    assert!(
        rec.last_error
            .as_deref()
            .is_some_and(|e| e.contains("no changes"))
    );

    // GitHub reports a head that is not what `origin` has: never repair a stale head.
    failing.info.head_sha = "f".repeat(40);
    mock.set_pr_state(failing);
    assert!(svc.step_once(&id).await?.is_fix());
    let rec = fx
        .hub
        .get_pr_babysitter(&id)
        .await?
        .ok_or("record missing")?;
    assert_eq!(rec.fix_rounds_used, 2);
    assert!(
        rec.last_error
            .as_deref()
            .is_some_and(|e| e.contains("moved")),
        "{rec:?}"
    );

    assert_eq!(exec.requests().len(), 1);
    assert_eq!(fx.origin_head("feature"), Some(head.to_string()));
    assert_eq!(mock.comments().len(), 0);
    assert!(!svc.worktree_dir(&id).exists());
    assert_owner_untouched(&fx)
}

#[tokio::test]
async fn merge_conflict_is_resolved_with_a_merge_commit() -> TestResult {
    let fx = Fixture::new().await?;
    let head = fx.push_branch("feature", "src/lib.rs", "feature version\n")?;
    write(&fx.repo, "src/lib.rs", "main version\n")?;
    let main_tip = commit_all(&fx.repo, "main moves")?;
    sh_git(&fx.repo, &["push", "-q", "origin", "main"])?;
    let mock = Arc::new(MockGithubClient::new());
    let mut conflicted = green(11, "feature", head.as_str());
    conflicted.info.mergeable = MergeableState::Conflicting;
    mock.set_pr_state(conflicted);
    let exec = agent_writing(Some("merged version\n"));
    let svc = service(&fx, &mock, &exec);
    let id = svc.start_watching(&fx.repo_id, None, 11, 2).await?.id;

    assert_eq!(svc.step_once(&id).await?, PrAction::RebaseConflict);
    assert!(exec.requests()[0].prompt.contains("`src/lib.rs`"));
    let pushed = fx
        .origin_head("feature")
        .ok_or("feature missing on origin")?;
    let parents = sh_git(&fx.origin, &["rev-list", "--parents", "-n", "1", &pushed])?;
    let expected = format!("{pushed} {head} {main_tip}");
    assert_eq!(parents, expected);
    assert_eq!(
        sh_git(&fx.origin, &["show", &format!("{pushed}:src/lib.rs")])?,
        "merged version"
    );
    assert_owner_untouched(&fx)
}

#[tokio::test]
async fn merged_and_closed_prs_stop_the_watch() -> TestResult {
    let fx = Fixture::new().await?;
    let head = fx.push_branch("feature", "src/lib.rs", "pub fn b() {}\n")?;
    let mock = Arc::new(MockGithubClient::new());
    mock.set_pr_state(pr(12, "feature", head.as_str()));
    let mut closed = pr(13, "feature", head.as_str());
    closed.info.state = PrState::Closed;
    mock.set_pr_state(closed);
    let exec = agent_writing(None);
    let svc = service(&fx, &mock, &exec);
    let merged_id = svc.start_watching(&fx.repo_id, None, 12, 2).await?.id;
    let closed_id = svc.start_watching(&fx.repo_id, None, 13, 2).await?.id;

    let mut merged = pr(12, "feature", head.as_str());
    merged.info.state = PrState::Merged;
    mock.set_pr_state(merged);
    assert_eq!(svc.step_once(&merged_id).await?, PrAction::StopMerged);
    assert_eq!(svc.step_once(&closed_id).await?, PrAction::StopClosed);
    let states = (
        fx.hub.get_pr_babysitter(&merged_id).await?.map(|r| r.state),
        fx.hub.get_pr_babysitter(&closed_id).await?.map(|r| r.state),
    );
    assert_eq!(
        states,
        (
            Some(PrBabysitterState::Merged),
            Some(PrBabysitterState::Closed)
        )
    );
    assert_eq!(svc.step_once(&merged_id).await?, PrAction::StopMerged);
    assert_eq!(exec.requests().len(), 0);
    Ok(())
}

#[tokio::test]
async fn start_watching_is_idempotent_and_rejects_unknown_ids() -> Res<()> {
    let fx = Fixture::new().await?;
    let head = fx.push_branch("feature", "src/lib.rs", "pub fn b() {}\n")?;
    let mock = Arc::new(MockGithubClient::new());
    mock.set_pr_state(pr(14, "feature", head.as_str()));
    let svc = service(&fx, &mock, &agent_writing(None));
    let first = svc.start_watching(&fx.repo_id, None, 14, 2).await?;
    let second = svc.start_watching(&fx.repo_id, None, 14, 9).await?;
    assert_eq!(first, second);
    assert!(svc.step_once("nope").await.is_err());
    Ok(())
}
