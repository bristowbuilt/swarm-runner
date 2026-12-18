//! Declared-environment, dirty-checkout `doctor --baseline`, and manual `land_pr` head-check
//! drills through the real `AppService`, `CheckCache`, and `PrLandingService`.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use swarm_core::controls::Actor;

use swarm_app::{
    AppQueryResult, AppService, LaunchRunRequest, PrLandRequest, RegisterRepoRequest,
    StartBabysitterRequest, UpdateRepoRequest,
};
use swarm_checks::ProjectCheckRegistry;
use swarm_core::ports::{AppQuery, DriverKind, TurnOutcome, TurnRequest};
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, RoleId, UsageMetrics};
use swarm_drivers::recovery::RecoveryPolicy;
use swarm_drivers::{DriverError, MockDriverExecutor};
use swarm_engine::EngineOptions;
use swarm_github::{
    CiCheckSummary, MergeableState, MockGithubClient, PrDetails, PrState, PullRequestInfo,
};

use crate::common::{Res, WAIT, git, write};

fn respond(req: &TurnRequest) -> Result<TurnOutcome, DriverError> {
    if req.member.as_str() == "pr-babysitter" {
        std::fs::write(
            Path::new(&req.workspace_path).join("repaired.txt"),
            "fixed\n",
        )
        .map_err(|e| DriverError::Protocol(e.to_string()))?;
        return Ok(MockDriverExecutor::completed(
            "sess-repair",
            "fixed",
            UsageMetrics::default(),
        ));
    }
    if req.role == RoleId::Builder {
        let dir = Path::new(&req.workspace_path).join("src");
        std::fs::create_dir_all(&dir).map_err(|e| DriverError::Protocol(e.to_string()))?;
        std::fs::write(dir.join("t1.txt"), "built\n")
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

fn init_git_repo(repo: &Path) -> Res<()> {
    std::fs::create_dir_all(repo)?;
    git(repo, &["init", "-q", "-b", "main"])?;
    for (k, v) in [
        ("user.name", "Owner"),
        ("user.email", "owner@example.com"),
        ("commit.gpgsign", "false"),
    ] {
        git(repo, &["config", k, v])?;
    }
    Ok(())
}

/// `doctor --baseline` on a dirty checkout checks committed `HEAD` in a clean detached worktree
/// and never caches the dirty working tree's passing result under `HEAD`'s tree OID.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn doctor_baseline_on_dirty_checkout_checks_committed_head_and_never_poisons_cache() -> Res<()>
{
    let tmp = tempfile::tempdir()?;
    let (repo, home) = (tmp.path().join("repo"), tmp.path().join("hub"));
    init_git_repo(&repo)?;
    write(&repo, ".swarm.toml", "[project]\njigs = [\"sh\"]\n")?;
    write(
        &repo,
        ".swarm/jigs/sh/check",
        "#!/bin/sh\n[ -f fixed.txt ] && exit 0\necho 'committed HEAD is broken'\nexit 1\n",
    )?;
    write(&repo, "src/lib.txt", "base\n")?;
    git(&repo, &["add", "-A"])?;
    git(&repo, &["commit", "-q", "-m", "broken head"])?;

    // Uncommitted fix in the live working tree would pass, while committed HEAD is still broken.
    write(&repo, "fixed.txt", "uncommitted fix\n")?;

    write(&home, "owner-config.toml", "[sandbox]\nmode = \"off\"\n")?;
    let mut opts = EngineOptions::new(&home);
    opts.global_config_path = Some(home.join("owner-config.toml"));
    opts.available_drivers = Some(vec![DriverKind::ClaudeCli, DriverKind::CodexCli]);
    opts.check_timeout = Duration::from_secs(60);
    opts.mcp_bridge_command = Some(vec!["/bin/false".to_owned()]);
    let mock = Arc::new(MockDriverExecutor::with_handler(respond));
    let service = AppService::open(
        opts,
        mock,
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
    let AppQueryResult::Doctor(doc) = service
        .query(AppQuery::Doctor {
            repo_id: Some(entry.id.clone()),
            baseline: true,
        })
        .await?
    else {
        return Err("expected Doctor".into());
    };
    let base = doc.baseline.ok_or("missing baseline report")?;
    assert_eq!(
        base.verdict, "red_on_base",
        "doctor --baseline must check committed HEAD, not the dirty working tree: {base:?}"
    );
    let run = service
        .launch_run(
            LaunchRunRequest {
                repo_id: entry.id,
                title: "dirty-doctor".to_owned(),
                goal: "build t1".to_owned(),
                rigour: Rigour::Tweak,
                max_cost_usd: None,
                opt_in_flags: BTreeSet::new(),
            },
            Actor::Owner,
        )
        .await?
        .run_id;
    let start = Instant::now();
    loop {
        let state = service.run_snapshot(&run).await?.snapshot.state;
        if state == RunState::Paused {
            break;
        }
        if start.elapsed() > WAIT || state.is_terminal() {
            return Err(format!("expected paused on red baseline, got {state:?}").into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    service.shutdown().await;
    Ok(())
}

async fn open_with_github(
    tmp: &Path,
) -> Res<(
    std::path::PathBuf,
    std::path::PathBuf,
    Arc<MockDriverExecutor>,
    Arc<MockGithubClient>,
    AppService,
    swarm_core::ids::RepoId,
)> {
    let (repo, origin, home, custom_bin) = (
        tmp.join("repo"),
        tmp.join("origin.git"),
        tmp.join("hub"),
        tmp.join("custom-bin"),
    );
    std::fs::create_dir_all(&custom_bin)?;
    std::fs::create_dir_all(&origin)?;
    git(&origin, &["init", "--bare", "-q", "-b", "main"])?;
    init_git_repo(&repo)?;
    git(
        &repo,
        &["remote", "add", "origin", origin.to_str().ok_or("utf8")?],
    )?;
    write(&repo, ".swarm.toml", "[project]\njigs = [\"sh\"]\n")?;
    write(&repo, ".swarm/jigs/sh/check", "#!/bin/sh\nexit 0\n")?;
    write(&repo, "src/base.txt", "base\n")?;
    git(&repo, &["add", "-A"])?;
    git(&repo, &["commit", "-q", "-m", "initial"])?;
    git(&repo, &["push", "-q", "-u", "origin", "main"])?;

    write(
        &home,
        "owner-config.toml",
        &format!(
            "[sandbox]\nmode = \"off\"\n\n[env]\npath = [\"{}\"]\npassthrough = [\"CARGO_MANIFEST_DIR\"]\n",
            custom_bin.display()
        ),
    )?;
    let mut opts = EngineOptions::new(&home);
    opts.global_config_path = Some(home.join("owner-config.toml"));
    opts.available_drivers = Some(vec![DriverKind::ClaudeCli, DriverKind::CodexCli]);
    opts.check_timeout = Duration::from_secs(60);
    opts.recovery = RecoveryPolicy {
        retry_backoff: Duration::from_millis(5),
        rate_limit_backoff: Duration::from_millis(5),
        max_rate_limit_retries: 1,
    };
    opts.mcp_bridge_command = Some(vec!["/bin/false".to_owned()]);
    let mock = Arc::new(MockDriverExecutor::with_handler(respond));
    let github = Arc::new(MockGithubClient::new());
    let service = AppService::open(
        opts,
        Arc::clone(&mock) as _,
        ProjectCheckRegistry::new(),
        Arc::clone(&github) as _,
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
    Ok((repo, custom_bin, mock, github, service, entry.id))
}

/// Manual `land_pr` refuses to push when the run branch moved past the completed head.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn manual_land_pr_refuses_moved_run_branch_tip() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (_, _, _, _, service, repo_id) = open_with_github(tmp.path()).await?;
    let run = service
        .launch_run(
            LaunchRunRequest {
                repo_id: repo_id.clone(),
                title: "land-head".to_owned(),
                goal: "build t1".to_owned(),
                rigour: Rigour::Tweak,
                max_cost_usd: None,
                opt_in_flags: BTreeSet::new(),
            },
            Actor::Owner,
        )
        .await?
        .run_id;
    assert_eq!(
        service.engine().wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    service
        .update_repo(
            &repo_id,
            UpdateRepoRequest {
                github_enabled: Some(true),
                default_base_branch: None,
            },
            Actor::Owner,
        )
        .await?;
    let run_wt = std::path::PathBuf::from(service.engine().get_run(&run).await?.run_root_path);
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

/// `AppService::open` passes owner `[env].path` / `[env].passthrough` to `pr-babysit` repairs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pr_babysit_remediation_turn_receives_declared_env() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, custom_bin, mock, github, service, repo_id) = open_with_github(tmp.path()).await?;
    service
        .update_repo(
            &repo_id,
            UpdateRepoRequest {
                github_enabled: Some(true),
                default_base_branch: None,
            },
            Actor::Owner,
        )
        .await?;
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
    let repair_req = mock
        .requests()
        .into_iter()
        .find(|r| r.member.as_str() == "pr-babysitter")
        .ok_or("expected pr-babysitter turn")?;
    assert!(
        repair_req
            .env
            .get("PATH")
            .is_some_and(|p| p.contains(&custom_bin.display().to_string())),
        "remediation turn must receive [env].path: {:?}",
        repair_req.env
    );
    assert_eq!(
        repair_req.env.get("CARGO_MANIFEST_DIR").map(String::as_str),
        Some(std::env::var("CARGO_MANIFEST_DIR")?.as_str())
    );
    service.shutdown().await;
    Ok(())
}
