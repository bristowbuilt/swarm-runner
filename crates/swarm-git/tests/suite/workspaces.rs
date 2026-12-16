//! Run-root isolation: concurrent runs on one repo never touch each other or the owner.

use swarm_git::{RunWorkspaces, run_branch_name};

use crate::common::{Fixture, TestResult, head, repo_id, rid, sh_git, ticket_commit, tid};

#[tokio::test]
async fn concurrent_runs_are_isolated_from_each_other_and_the_owner() -> TestResult {
    let fx = Fixture::new()?;
    let base = head(&fx.repo)?;
    let owner_status = sh_git(&fx.repo, &["status", "--porcelain"])?;

    let (a, b) = tokio::try_join!(fx.run("run-a"), fx.run("run-b"))?;
    assert_ne!(a.run_root_path(), b.run_root_path());
    assert_eq!(a.run_branch(), "swarm/run-a");
    assert_eq!(a.base_sha(), &base);

    let (ta, tb) = tokio::try_join!(
        ticket_commit(&a, "t1", &base, "src/a.rs", "a\n"),
        ticket_commit(&b, "t1", &base, "src/b.rs", "b\n"),
    )?;
    let (ma, mb) = tokio::try_join!(
        a.prepare_speculative_merge(&ta),
        b.prepare_speculative_merge(&tb)
    )?;
    let (swarm_git::MergePrep::Ready(ma), swarm_git::MergePrep::Ready(mb)) = (ma, mb) else {
        return Err("unexpected conflict".into());
    };
    let none: [swarm_core::ids::CommitSha; 0] = [];
    tokio::try_join!(ma.commit(&none, &[]), mb.commit(&none, &[]))?;

    assert!(a.run_root_path().join("src/a.rs").is_file());
    assert!(!a.run_root_path().join("src/b.rs").exists());
    assert!(b.run_root_path().join("src/b.rs").is_file());
    assert!(!b.run_root_path().join("src/a.rs").exists());

    // The owner's checkout, branch and HEAD are untouched.
    assert_eq!(head(&fx.repo)?, base);
    assert_eq!(sh_git(&fx.repo, &["status", "--porcelain"])?, owner_status);
    assert_eq!(sh_git(&fx.repo, &["branch", "--show-current"])?, "main");
    assert!(!fx.repo.join("src/a.rs").exists());
    Ok(())
}

#[tokio::test]
async fn open_existing_reattaches_and_remove_cleans_everything() -> TestResult {
    let fx = Fixture::new()?;
    let base = head(&fx.repo)?;
    let ws = fx.run("run-x").await?;
    let builder = ws.create_ticket_worktree(&tid("t9")?, &base, true).await?;
    assert!(builder.join("src/lib.rs").is_file());
    assert!(
        builder.join(".git").is_file(),
        "builder is a linked worktree"
    );
    assert!(
        RunWorkspaces::init_run_root(fx.layout(), &fx.repo, &repo_id()?, &rid("run-x")?, "main")
            .await
            .is_err(),
        "init refuses an existing run"
    );

    let reopened =
        RunWorkspaces::open_existing(fx.layout(), &fx.repo, &repo_id()?, &rid("run-x")?, base)
            .await?;
    assert_eq!(reopened.run_root_path(), ws.run_root_path());

    ws.remove_ticket_worktree(&tid("t9")?).await?;
    assert!(!builder.exists());
    let run_dir = ws.run_dir().to_path_buf();
    ws.remove_run_workspaces().await?;
    assert!(!run_dir.exists());
    let branch = format!("refs/heads/{}", run_branch_name(&rid("run-x")?));
    assert!(sh_git(&fx.repo, &["show-ref", "--verify", &branch]).is_err());
    let listing = sh_git(&fx.repo, &["worktree", "list", "--porcelain"])?;
    assert_eq!(listing.matches("worktree ").count(), 1, "{listing}");
    Ok(())
}

#[tokio::test]
async fn rejects_non_repo_and_bad_revs() -> TestResult {
    let fx = Fixture::new()?;
    let not_repo = fx.ws_root.join("plain");
    std::fs::create_dir_all(&not_repo)?;
    let err =
        RunWorkspaces::init_run_root(fx.layout(), &not_repo, &repo_id()?, &rid("r")?, "main").await;
    assert!(matches!(err, Err(swarm_git::GitError::NotARepo(_))));
    for bad in ["--output=x", "nope", ""] {
        let err =
            RunWorkspaces::init_run_root(fx.layout(), &fx.repo, &repo_id()?, &rid("r")?, bad).await;
        assert!(
            matches!(err, Err(swarm_git::GitError::InvalidRef(_))),
            "{bad}"
        );
    }
    Ok(())
}

#[test]
fn repo_id_from_path_is_stable_and_distinct() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let (x, y) = (tmp.path().join("a/My Repo"), tmp.path().join("b/My Repo"));
    std::fs::create_dir_all(&x)?;
    std::fs::create_dir_all(&y)?;
    let id = swarm_git::repo_id_from_path(&x)?;
    assert!(id.as_str().starts_with("my-repo-"), "{id}");
    assert_eq!(id, swarm_git::repo_id_from_path(&x)?);
    assert_ne!(id, swarm_git::repo_id_from_path(&y)?);
    Ok(())
}

#[tokio::test]
async fn warm_cache_clones_only_ignored_build_dirs() -> TestResult {
    let fx = Fixture::new()?;
    let base = head(&fx.repo)?;
    crate::common::write(&fx.repo, "target/debug/app", "bin")?;
    crate::common::write(&fx.repo, "target/debug/incremental/s", "stale")?;
    crate::common::write(&fx.repo, "node_modules/x/index.js", "not ignored")?;
    let ws = fx.run("run-w").await?;
    let wt = ws.create_ticket_worktree(&tid("t1")?, &base, true).await?;
    let cloned = wt.join("target/debug/app").is_file();
    assert_eq!(cloned, cfg!(target_os = "macos"));
    assert!(!wt.join("target/debug/incremental").exists());
    assert!(
        !wt.join("node_modules").exists(),
        "only git-ignored dirs are warmed"
    );
    assert!(
        fx.repo.join("target/debug/incremental/s").is_file(),
        "source untouched"
    );
    Ok(())
}
