//! Real-path drills proving check worktrees never share Cargo build state across commits
//! (concurrent checks AND post-seed checks whose source mtime is older than the seed's build).

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use swarm_checks::{
    BuildJobLimiter, CheckCache, CheckContext, CheckContextSpec, CheckRunner, JigRegistry,
    ProjectCheckRegistry, build_check_context,
};
use swarm_core::config::EffectiveConfig;
use swarm_core::ids::{CommitSha, RepoId, RunId};
use swarm_core::ports::CheckStatus;
use swarm_core::types::{Rigour, SandboxPolicy};
use swarm_git::{RunWorkspaces, WorkspaceRoot};

use crate::common::{Res, commit_all, git, write};

async fn isolated_ctx(
    ws: &RunWorkspaces,
    repo: &Path,
    wt: &Path,
    base: &CommitSha,
    commit: &CommitSha,
) -> Res<CheckContext> {
    let target_dir = ws.prepare_check_target_dir(wt).await?;
    let mut ctx = build_check_context(CheckContextSpec {
        repo_path: repo.to_path_buf(),
        worktree_path: wt.to_path_buf(),
        base_sha: base.clone(),
        head_sha: commit.clone(),
        rigour: Rigour::Standard,
        effective_config: EffectiveConfig::default(),
        opt_in_flags: BTreeSet::new(),
        sandbox: SandboxPolicy::off(wt.to_string_lossy()),
        timeout: Duration::from_secs(120),
    })
    .await?;
    ctx.env.insert(
        "CARGO_TARGET_DIR".to_owned(),
        target_dir.to_string_lossy().into_owned(),
    );
    Ok(ctx)
}

/// Two check worktrees checked out at the same time `T` for different commits (one valid, one
/// with a compile error) run concurrently AND after dependency-seed promotion through the real
/// `RunWorkspaces` + `CheckRunner`; the broken commit must always fail and never reuse the good
/// commit's build output.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_check_worktrees_never_reuse_another_commits_build_output() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo)?;
    git(&repo, &["init", "-q", "-b", "main"])?;
    for (k, v) in [
        ("user.name", "Owner"),
        ("user.email", "owner@example.com"),
        ("commit.gpgsign", "false"),
    ] {
        git(&repo, &["config", k, v])?;
    }
    write(&repo, ".gitignore", "target/\nCargo.lock\n")?;
    write(
        &repo,
        "Cargo.toml",
        "[package]\nname = \"iso_race\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )?;
    write(
        &repo,
        "src/lib.rs",
        "pub fn val() -> i32 {\n    1\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn ok() {\n        assert_eq!(super::val(), 1);\n    }\n}\n",
    )?;
    commit_all(&repo, "good commit")?;
    let good_sha = CommitSha::parse(git(&repo, &["rev-parse", "HEAD"])?.trim())?;

    write(
        &repo,
        "src/lib.rs",
        "pub fn val() -> i32 {\n    compile_error!(\"broken commit must fail\")\n}\n",
    )?;
    commit_all(&repo, "broken commit")?;
    let bad_sha = CommitSha::parse(git(&repo, &["rev-parse", "HEAD"])?.trim())?;

    let ws = RunWorkspaces::init_run_root(
        WorkspaceRoot::from_path(tmp.path().join("ws")),
        &repo,
        &RepoId::parse("iso-race")?,
        &RunId::parse("run-race")?,
        good_sha.as_str(),
    )
    .await?;
    let jigs = JigRegistry::load_at_base(&repo, &good_sha, &["rust".to_owned()]).await?;
    let runner = CheckRunner::new(
        jigs,
        ProjectCheckRegistry::new(),
        BuildJobLimiter::new(4)?,
        Arc::new(CheckCache::new()),
    );

    // Check out all three worktrees at time T before any build runs (reproduces the mtime race).
    let wt_good = ws.create_check_worktree("good", &good_sha).await?;
    let wt_bad_concurrent = ws.create_check_worktree("bad-conc", &bad_sha).await?;
    let wt_bad_after_seed = ws.create_check_worktree("bad-seed", &bad_sha).await?;

    let (ctx_good, ctx_bad_conc) = tokio::try_join!(
        isolated_ctx(&ws, &repo, wt_good.path(), &good_sha, &good_sha),
        isolated_ctx(&ws, &repo, wt_bad_concurrent.path(), &good_sha, &bad_sha),
    )?;
    assert_ne!(
        ctx_good.env.get("CARGO_TARGET_DIR"),
        ctx_bad_conc.env.get("CARGO_TARGET_DIR"),
        "concurrent check worktrees must never share CARGO_TARGET_DIR"
    );

    let (out_good, out_bad_conc) = tokio::try_join!(
        runner.run_full_check(&ctx_good),
        runner.run_full_check(&ctx_bad_conc),
    )?;
    assert_eq!(out_good.status, CheckStatus::Passed, "{out_good:?}");
    assert_eq!(out_bad_conc.status, CheckStatus::Failed, "{out_bad_conc:?}");
    assert!(
        out_bad_conc
            .output_excerpt
            .as_deref()
            .unwrap_or("")
            .contains("broken commit must fail"),
        "{out_bad_conc:?}"
    );

    // Promote `<run_dir>/check-target` seed via cleanup, then check `wt_bad_after_seed` whose
    // source mtime T is strictly older than the seed's build outputs.
    wt_good.cleanup().await?;
    wt_bad_concurrent.cleanup().await?;
    let ctx_bad_seed =
        isolated_ctx(&ws, &repo, wt_bad_after_seed.path(), &good_sha, &bad_sha).await?;
    let out_bad_seed = runner.run_full_check(&ctx_bad_seed).await?;
    assert_eq!(out_bad_seed.status, CheckStatus::Failed, "{out_bad_seed:?}");
    assert!(
        out_bad_seed
            .output_excerpt
            .as_deref()
            .unwrap_or("")
            .contains("broken commit must fail"),
        "{out_bad_seed:?}"
    );
    wt_bad_after_seed.cleanup().await?;
    assert_eq!(std::fs::read_dir(ws.run_dir().join("checks"))?.count(), 0);
    let merge_target = ws
        .prepare_check_target_dir(&ws.run_dir().join("merge-tmp"))
        .await?;
    assert!(merge_target.exists());
    ws.cleanup_check_worktrees().await?;
    assert!(!merge_target.exists() && !ws.run_dir().join("checks").exists());
    Ok(())
}

/// `.swift-build` scratch dirs of check worktrees and `merge-tmp` are removed by cleanup.
#[tokio::test]
async fn swift_scratch_dirs_are_removed_with_check_worktrees() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo)?;
    git(&repo, &["init", "-q", "-b", "main"])?;
    for (k, v) in [
        ("user.name", "Owner"),
        ("user.email", "owner@example.com"),
        ("commit.gpgsign", "false"),
    ] {
        git(&repo, &["config", k, v])?;
    }
    write(&repo, "Package.swift", "// swift-tools-version:5.9\n")?;
    commit_all(&repo, "init")?;
    let sha = CommitSha::parse(git(&repo, &["rev-parse", "HEAD"])?.trim())?;
    let ws = RunWorkspaces::init_run_root(
        WorkspaceRoot::from_path(tmp.path().join("ws")),
        &repo,
        &RepoId::parse("swift-iso")?,
        &RunId::parse("run-swift")?,
        sha.as_str(),
    )
    .await?;
    let check = ws.create_check_worktree("s", &sha).await?;
    let scratch = ws.prepare_check_swift_scratch_dir(check.path()).await?;
    assert!(scratch.to_string_lossy().ends_with(".swift-build") && scratch.is_dir());
    check.cleanup().await?;
    assert!(!scratch.exists());
    let merge_scratch = ws
        .prepare_check_swift_scratch_dir(&ws.run_dir().join("merge-tmp"))
        .await?;
    ws.cleanup_check_worktrees().await?;
    assert!(!merge_scratch.exists());
    Ok(())
}

#[tokio::test]
async fn engine_manager_honors_global_max_concurrent_build_jobs() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home)?;
    let cfg = home.join("config.toml");
    std::fs::write(&cfg, "[budget]\nmax_concurrent_build_jobs = 2\n")?;
    let mut opts = swarm_engine::EngineOptions::new(&home);
    opts.global_config_path = Some(cfg);
    opts.resume_runs = false;
    let driver: Arc<dyn swarm_drivers::DriverExecutor> = Arc::new(
        swarm_drivers::mock::MockDriverExecutor::with_handler(|_| {
            Err(swarm_drivers::DriverError::Protocol("unused".to_owned()))
        }),
    );
    let engine =
        swarm_engine::EngineManager::open(opts, driver, ProjectCheckRegistry::new()).await?;
    assert_eq!(engine.build_jobs().max_permits(), 2);
    engine.shutdown().await;
    Ok(())
}
