//! Declared-environment, dirty-checkout `doctor --baseline`, manual `land_pr` head-check, and
//! per-repo `auto_land_pr` / `auto_babysit_pr` drills through `AppService` and `PrLandingService`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use swarm_app::{
    AppService, DEFAULT_AUTO_BABYSIT_FIX_ROUNDS, LaunchRunRequest, PrLandRequest,
    RegisterRepoRequest, StartBabysitterRequest, UpdateRepoRequest,
};
use swarm_checks::ProjectCheckRegistry;
use swarm_core::controls::Actor;
use swarm_core::ids::{RepoId, RunId};
use swarm_core::ports::{DriverKind, TurnOutcome, TurnRequest};
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, RoleId, UsageMetrics};
use swarm_drivers::{BoxFuture, DriverError, MockDriverExecutor};
use swarm_github::{
    CiCheckSummary, CreatePrRequest, GithubClient, GithubError, MergeableState, MockGithubClient,
    PrDetails, PrState, PullRequestInfo,
};
use swarm_store::PrBabysitterState;

use crate::common::{
    Res, WAIT, base_engine_opts, git, init_git_repo, register_and_launch, wait_snapshot, write,
};

fn respond(req: &TurnRequest) -> Result<TurnOutcome, DriverError> {
    if req.member.as_str() == "pr-babysitter" {
        write(Path::new(&req.workspace_path), "repaired.txt", "fixed\n")
            .map_err(|e| DriverError::Protocol(e.to_string()))?;
        return Ok(MockDriverExecutor::completed(
            "sess-repair",
            "fixed",
            UsageMetrics::default(),
        ));
    }
    if req.role == RoleId::Builder {
        write(Path::new(&req.workspace_path), "src/t1.txt", "built\n")
            .map_err(|e| DriverError::Protocol(e.to_string()))?;
        return Ok(MockDriverExecutor::completed(
            "sess-build",
            r#"{"summary":"built"}"#,
            UsageMetrics::default(),
        ));
    }
    Ok(MockDriverExecutor::completed(
        "sess-other",
        r#"{"approved":true,"summary":"ok","findings":[],"reviewed_files":["src/t1.txt"]}"#,
        UsageMetrics::default(),
    ))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn doctor_baseline_on_dirty_checkout_checks_committed_head_and_never_poisons_cache() -> Res<()>
{
    let tmp = tempfile::tempdir()?;
    let (repo, home) = (tmp.path().join("repo"), tmp.path().join("hub"));
    init_git_repo(&repo, None)?;
    write(&repo, ".swarm.toml", "[project]\njigs = [\"sh\"]\n")?;
    write(
        &repo,
        ".swarm/jigs/sh/check",
        "#!/bin/sh\n[ -f fixed.txt ] && exit 0\necho 'committed HEAD is broken'\nexit 1\n",
    )?;
    write(&repo, "src/lib.txt", "base\n")?;
    git(&repo, &["add", "-A"])?;
    git(&repo, &["commit", "-q", "-m", "broken head"])?;
    write(&repo, "fixed.txt", "uncommitted fix\n")?;

    write(&home, "owner-config.toml", "[sandbox]\nmode = \"off\"\n")?;
    let opts = base_engine_opts(&home, vec![DriverKind::ClaudeCli, DriverKind::CodexCli]);
    let service = AppService::open(
        opts,
        Arc::new(MockDriverExecutor::with_handler(respond)),
        ProjectCheckRegistry::new(),
        Arc::new(MockGithubClient::new()),
    )
    .await?;
    let entry = service
        .register_repo(
            RegisterRepoRequest {
                path: repo.to_string_lossy().into_owned(),
                name: None,
            },
            Actor::Owner,
        )
        .await?;
    let base = service
        .doctor(Some(&entry.id), true)
        .await?
        .baseline
        .ok_or("missing baseline report")?;
    assert_eq!(base.verdict, "red_on_base");
    let run = register_and_launch(&service, &repo, false, "dirty-doctor", Rigour::Tweak, None)
        .await?
        .run_id;
    let snap = wait_snapshot(&service, &run, |s| {
        s.state == RunState::Paused || s.state.is_terminal()
    })
    .await?
    .snapshot;
    assert_eq!(snap.state, RunState::Paused);
    service.shutdown().await;
    Ok(())
}

async fn open_with_github(
    tmp: &Path,
) -> Res<(
    PathBuf,
    PathBuf,
    Arc<MockDriverExecutor>,
    Arc<MockGithubClient>,
    AppService,
    RepoId,
)> {
    let custom_bin = tmp.join("custom-bin");
    std::fs::create_dir_all(&custom_bin)?;
    let custom_bin_toml = serde_json::to_string(&custom_bin.to_string_lossy())?;
    let cfg = format!(
        "[sandbox]\nmode = \"off\"\n\n[env]\npath = [{custom_bin_toml}]\npassthrough = [\"CARGO_MANIFEST_DIR\"]\n"
    );
    let (repo, mock, inner, _, service, id) = open_svc(tmp, &cfg, false, false).await?;
    Ok((repo, custom_bin, mock, inner, service, id))
}

async fn open_svc(
    tmp: &Path,
    cfg: &str,
    auto_land_pr: bool,
    auto_babysit_pr: bool,
) -> Res<(
    PathBuf,
    Arc<MockDriverExecutor>,
    Arc<MockGithubClient>,
    Arc<HeadShaGithub>,
    AppService,
    RepoId,
)> {
    let (repo, origin, home) = (tmp.join("repo"), tmp.join("origin.git"), tmp.join("hub"));
    init_git_repo(&repo, Some(&origin))?;
    write(&repo, ".swarm.toml", "[project]\njigs = [\"sh\"]\n")?;
    write(&repo, ".swarm/jigs/sh/check", "#!/bin/sh\nexit 0\n")?;
    write(&repo, "src/base.txt", "base\n")?;
    git(&repo, &["add", "-A"])?;
    git(&repo, &["commit", "-q", "-m", "initial"])?;
    git(&repo, &["push", "-q", "-u", "origin", "main"])?;
    write(&home, "owner-config.toml", cfg)?;
    let opts = base_engine_opts(&home, vec![DriverKind::ClaudeCli, DriverKind::CodexCli]);
    let mock = Arc::new(MockDriverExecutor::with_handler(respond));
    let inner = Arc::new(MockGithubClient::new());
    let gh = Arc::new(HeadShaGithub {
        inner: Arc::clone(&inner),
        fail_get_pr: AtomicBool::new(false),
    });
    let svc = AppService::open(
        opts,
        Arc::clone(&mock) as _,
        ProjectCheckRegistry::new(),
        Arc::clone(&gh) as _,
    )
    .await?;
    let path = repo.to_string_lossy().into_owned();
    let entry = svc
        .register_repo(RegisterRepoRequest { path, name: None }, Actor::Owner)
        .await?;
    let req = UpdateRepoRequest {
        github_enabled: Some(true),
        auto_land_pr: Some(auto_land_pr),
        auto_babysit_pr: Some(auto_babysit_pr),
        default_base_branch: None,
    };
    svc.update_repo(&entry.id, req, Actor::Owner).await?;
    Ok((repo, mock, inner, gh, svc, entry.id))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn manual_land_pr_refuses_moved_run_branch_tip() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, _, _, _, service, _) = open_with_github(tmp.path()).await?;
    let run = register_and_launch(&service, &repo, true, "land-head", Rigour::Tweak, None)
        .await?
        .run_id;
    assert_eq!(
        service.engine().wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    let run_wt = PathBuf::from(service.engine().get_run(&run).await?.run_root_path);
    write(&run_wt, "unreviewed.txt", "sneaked in\n")?;
    git(&run_wt, &["add", "-A"])?;
    git(&run_wt, &["commit", "-q", "-m", "unreviewed"])?;
    let err = service
        .land_pr(&run, PrLandRequest { draft: false }, Actor::Owner)
        .await
        .err()
        .ok_or("manual land_pr must refuse moved branch tip")?;
    assert!(err.to_string().contains("completed at"), "{err}");
    service.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pr_babysit_remediation_turn_receives_declared_env() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, custom_bin, mock, github, service, repo_id) = open_with_github(tmp.path()).await?;
    let pr_head = git(&repo, &["rev-parse", "main"])?;
    git(&repo, &["push", "-q", "origin", "main:refs/heads/fix-pr"])?;
    github.set_pr_state(PrDetails {
        info: PullRequestInfo {
            number: 99,
            url: "https://github.com/o/r/pull/99".to_owned(),
            title: "PR".to_owned(),
            state: PrState::Open,
            head_ref: "fix-pr".to_owned(),
            base_ref: "main".to_owned(),
            head_sha: pr_head,
            mergeable: MergeableState::Mergeable,
            is_draft: false,
        },
        checks: vec![CiCheckSummary {
            name: "ci/test".to_owned(),
            status: "completed".to_owned(),
            conclusion: Some("failure".to_owned()),
            details_url: None,
        }],
        review_threads: Vec::new(),
        reviews_approved_count: 0,
        reviews_changes_requested_count: 0,
    });
    let sitter = service
        .start_pr_babysitter(
            StartBabysitterRequest {
                repo_id,
                pr_number: 99,
                run_id: None,
                max_fix_rounds: 1,
            },
            Actor::Owner,
        )
        .await?;
    service.step_pr_babysitter(&sitter.id, Actor::Owner).await?;
    let req = mock
        .requests()
        .into_iter()
        .find(|r| r.member.as_str() == "pr-babysitter")
        .ok_or("expected pr-babysitter turn")?;
    assert!(
        req.env
            .get("PATH")
            .is_some_and(|p| p.contains(&custom_bin.display().to_string()))
    );
    assert_eq!(
        req.env.get("CARGO_MANIFEST_DIR").map(String::as_str),
        Some(std::env::var("CARGO_MANIFEST_DIR")?.as_str())
    );
    service.shutdown().await;
    Ok(())
}

/// Wraps [`MockGithubClient`] so created PRs carry the real branch tip SHA (required by
/// `PrBabysitterService::start_watching`) and can optionally fail `get_pr`.
pub(crate) struct HeadShaGithub {
    inner: Arc<MockGithubClient>,
    fail_get_pr: AtomicBool,
}

impl GithubClient for HeadShaGithub {
    fn check_auth<'a>(&'a self, r: &'a Path) -> BoxFuture<'a, Result<(), GithubError>> {
        self.inner.check_auth(r)
    }
    fn find_open_pr<'a>(
        &'a self,
        r: &'a Path,
        head: &'a str,
    ) -> BoxFuture<'a, Result<Option<PullRequestInfo>, GithubError>> {
        self.inner.find_open_pr(r, head)
    }
    fn create_pr<'a>(
        &'a self,
        r: &'a Path,
        req: &'a CreatePrRequest,
    ) -> BoxFuture<'a, Result<PullRequestInfo, GithubError>> {
        Box::pin(async move {
            let mut info = self.inner.create_pr(r, req).await?;
            info.head_sha = git(
                r,
                &["rev-parse", &format!("refs/heads/{}", req.head_branch)],
            )
            .map_err(|e| GithubError::InvalidState(e.to_string()))?;
            self.inner.set_pr_state(PrDetails {
                info: info.clone(),
                checks: Vec::new(),
                review_threads: Vec::new(),
                reviews_approved_count: 0,
                reviews_changes_requested_count: 0,
            });
            Ok(info)
        })
    }
    fn update_pr_body<'a>(
        &'a self,
        r: &'a Path,
        n: u64,
        t: &'a str,
        b: &'a str,
    ) -> BoxFuture<'a, Result<(), GithubError>> {
        self.inner.update_pr_body(r, n, t, b)
    }
    fn get_pr<'a>(&'a self, r: &'a Path, n: u64) -> BoxFuture<'a, Result<PrDetails, GithubError>> {
        if self.fail_get_pr.load(Ordering::SeqCst) {
            return Box::pin(async {
                Err(GithubError::InvalidState("simulated get_pr failure".into()))
            });
        }
        self.inner.get_pr(r, n)
    }
    fn fetch_failing_check_logs<'a>(
        &'a self,
        r: &'a Path,
        n: u64,
        c: &'a str,
    ) -> BoxFuture<'a, Result<String, GithubError>> {
        self.inner.fetch_failing_check_logs(r, n, c)
    }
    fn post_pr_comment<'a>(
        &'a self,
        r: &'a Path,
        n: u64,
        b: &'a str,
    ) -> BoxFuture<'a, Result<(), GithubError>> {
        self.inner.post_pr_comment(r, n, b)
    }
}

pub(crate) async fn open_with_toggles(
    tmp: &Path,
    auto_land_pr: bool,
    auto_babysit_pr: bool,
) -> Res<(
    PathBuf,
    Arc<MockGithubClient>,
    Arc<HeadShaGithub>,
    AppService,
    RepoId,
)> {
    let (repo, _, inner, gh, svc, id) = open_svc(
        tmp,
        "[sandbox]\nmode = \"off\"\n",
        auto_land_pr,
        auto_babysit_pr,
    )
    .await?;
    Ok((repo, inner, gh, svc, id))
}

async fn launch_completed(svc: &AppService, repo_id: &RepoId, title: &str) -> Res<RunId> {
    let req = LaunchRunRequest {
        repo_id: repo_id.clone(),
        title: title.to_owned(),
        goal: title.to_owned(),
        rigour: Rigour::Tweak,
        max_cost_usd: None,
        opt_in_flags: BTreeSet::new(),
        models: None,
    };
    let run = svc.launch_run(req, Actor::Owner).await?.run_id;
    assert_eq!(
        svc.engine().wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    Ok(run)
}

async fn wait_until(desc: &str, mut pred: impl FnMut() -> bool) -> Res<()> {
    let start = Instant::now();
    while !pred() {
        if start.elapsed() > Duration::from_secs(10) {
            return Err(format!("timed out waiting for {desc}").into());
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    Ok(())
}

async fn wait_for_babysitter(
    svc: &AppService,
    repo_id: &RepoId,
    run_id: &RunId,
) -> Res<swarm_store::PrBabysitterRecord> {
    let start = Instant::now();
    loop {
        let list = svc.list_pr_babysitters(Some(repo_id)).await?.babysitters;
        if let Some(rec) = list.into_iter().find(|b| b.run_id.as_ref() == Some(run_id)) {
            return Ok(rec);
        }
        if start.elapsed() > Duration::from_secs(10) {
            return Err(format!("timed out waiting for babysitter of {run_id}").into());
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn run_completed_auto_land_false_skips_auto_pr_but_manual_land_opens_one() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (_, inner, _, svc, repo_id) = open_with_toggles(tmp.path(), false, false).await?;
    let run = launch_completed(&svc, &repo_id, "manual-only").await?;
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(inner.pr_count(), 0);
    assert!(!inner.calls().iter().any(|c| c.starts_with("create_pr ")));
    assert_eq!(
        svc.list_pr_babysitters(Some(&repo_id)).await?.babysitters,
        []
    );
    let pr = svc
        .land_pr(&run, PrLandRequest { draft: false }, Actor::Owner)
        .await?;
    assert_eq!((pr.number, inner.pr_count()), (1, 1));
    assert_eq!(
        svc.list_pr_babysitters(Some(&repo_id)).await?.babysitters,
        []
    );
    svc.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn run_completed_auto_land_true_without_babysit_opens_pr_only() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (_, inner, _, svc, repo_id) = open_with_toggles(tmp.path(), true, false).await?;
    let _run = launch_completed(&svc, &repo_id, "auto-land-only").await?;
    wait_until("auto-opened PR", || inner.pr_count() == 1).await?;
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(
        svc.list_pr_babysitters(Some(&repo_id)).await?.babysitters,
        []
    );
    assert!(!inner.calls().iter().any(|c| c.contains("merge")));
    svc.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn run_completed_auto_land_and_babysit_watches_and_survives_error() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, inner, gh, svc, repo_id) = open_with_toggles(tmp.path(), true, true).await?;
    let run1 = launch_completed(&svc, &repo_id, "auto-both-1").await?;
    wait_until("PR #1", || inner.pr_count() == 1).await?;
    let sitter = wait_for_babysitter(&svc, &repo_id, &run1).await?;
    let run1_branch = svc.engine().get_run(&run1).await?.run_branch;
    let run1_sha = git(&repo, &["rev-parse", &format!("refs/heads/{run1_branch}")])?;
    assert_eq!(sitter.state, PrBabysitterState::Watching);
    assert_eq!((sitter.run_id.as_ref(), sitter.pr_number), (Some(&run1), 1));
    assert_eq!(
        (sitter.max_fix_rounds, DEFAULT_AUTO_BABYSIT_FIX_ROUNDS),
        (3, 3)
    );
    assert_eq!(sitter.head_sha.as_str(), run1_sha);
    assert!(!inner.calls().iter().any(|c| c.contains("merge")));

    gh.fail_get_pr.store(true, Ordering::SeqCst);
    let _run2 = launch_completed(&svc, &repo_id, "auto-both-2-err").await?;
    wait_until("PR #2", || inner.pr_count() == 2).await?;
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(
        svc.list_pr_babysitters(Some(&repo_id))
            .await?
            .babysitters
            .len(),
        1
    );

    gh.fail_get_pr.store(false, Ordering::SeqCst);
    let run3 = launch_completed(&svc, &repo_id, "auto-both-3-ok").await?;
    wait_until("PR #3", || inner.pr_count() == 3).await?;
    let sitter3 = wait_for_babysitter(&svc, &repo_id, &run3).await?;
    assert_eq!(sitter3.state, PrBabysitterState::Watching);
    assert_eq!(sitter3.max_fix_rounds, DEFAULT_AUTO_BABYSIT_FIX_ROUNDS);
    assert!(!inner.calls().iter().any(|c| c.contains("merge")));
    svc.shutdown().await;
    Ok(())
}
