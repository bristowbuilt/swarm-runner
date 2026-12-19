//! Declared-environment, dirty-checkout `doctor --baseline`, and manual `land_pr` head-check
//! drills through the real `AppService`, `CheckCache`, and `PrLandingService`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use swarm_app::{
    AppService, PrLandRequest, RegisterRepoRequest, StartBabysitterRequest, UpdateRepoRequest,
};
use swarm_checks::ProjectCheckRegistry;
use swarm_core::controls::Actor;
use swarm_core::ids::RepoId;
use swarm_core::ports::{DriverKind, TurnOutcome, TurnRequest};
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, RoleId, UsageMetrics};
use swarm_drivers::{DriverError, MockDriverExecutor};
use swarm_github::{
    CiCheckSummary, MergeableState, MockGithubClient, PrDetails, PrState, PullRequestInfo,
};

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
    let (repo, origin, home, custom_bin) = (
        tmp.join("repo"),
        tmp.join("origin.git"),
        tmp.join("hub"),
        tmp.join("custom-bin"),
    );
    std::fs::create_dir_all(&custom_bin)?;
    init_git_repo(&repo, Some(&origin))?;
    write(&repo, ".swarm.toml", "[project]\njigs = [\"sh\"]\n")?;
    write(&repo, ".swarm/jigs/sh/check", "#!/bin/sh\nexit 0\n")?;
    write(&repo, "src/base.txt", "base\n")?;
    git(&repo, &["add", "-A"])?;
    git(&repo, &["commit", "-q", "-m", "initial"])?;
    git(&repo, &["push", "-q", "-u", "origin", "main"])?;
    let custom_bin_toml = serde_json::to_string(&custom_bin.to_string_lossy())?;
    write(
        &home,
        "owner-config.toml",
        &format!(
            "[sandbox]\nmode = \"off\"\n\n[env]\npath = [{custom_bin_toml}]\npassthrough = [\"CARGO_MANIFEST_DIR\"]\n"
        ),
    )?;
    let opts = base_engine_opts(&home, vec![DriverKind::ClaudeCli, DriverKind::CodexCli]);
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
    service
        .update_repo(
            &entry.id,
            UpdateRepoRequest {
                github_enabled: Some(true),
                default_base_branch: None,
            },
            Actor::Owner,
        )
        .await?;
    Ok((repo, custom_bin, mock, github, service, entry.id))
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
