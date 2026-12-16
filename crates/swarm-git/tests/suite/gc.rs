//! Workspace GC: active runs survive, dry runs change nothing, real runs clean up.

use std::collections::BTreeSet;

use swarm_core::ids::RepoId;
use swarm_git::{RunWorkspaces, prune_workspaces, repo_id_from_path, scan_workspaces};

use crate::common::{Fixture, Res, TestResult, head, rid, sh_git, tid};

async fn run_for(fx: &Fixture, repo_id: &RepoId, run: &str) -> Res<RunWorkspaces> {
    Ok(RunWorkspaces::init_run_root(fx.layout(), &fx.repo, repo_id, &rid(run)?, "main").await?)
}

#[tokio::test]
async fn prune_preserves_active_runs_and_honours_dry_run() -> TestResult {
    let fx = Fixture::new()?;
    let repo_id = repo_id_from_path(&fx.repo)?;
    let base = head(&fx.repo)?;
    let keep = run_for(&fx, &repo_id, "keep").await?;
    let old = run_for(&fx, &repo_id, "old").await?;
    old.create_ticket_worktree(&tid("t1")?, &base, false)
        .await?;
    std::fs::create_dir_all(fx.ws_root.join("not a valid id"))?;

    let entries = scan_workspaces(&fx.layout()).await?;
    assert_eq!(entries.len(), 2);
    let active: BTreeSet<_> = [rid("keep")?].into();
    let repos = vec![fx.repo.clone()];

    let dry = prune_workspaces(&fx.layout(), &active, &repos, None, true).await?;
    assert_eq!(dry.scanned_runs, 2);
    assert_eq!(dry.removed_dirs, [old.run_dir().to_path_buf()]);
    assert_eq!(dry.deleted_branches, ["swarm/old"]);
    assert_eq!(dry.pruned_worktrees.len(), 2, "{:?}", dry.pruned_worktrees);
    assert!(old.run_root_path().is_dir(), "dry run changes nothing");
    sh_git(&fx.repo, &["show-ref", "--verify", "refs/heads/swarm/old"])?;

    let young = prune_workspaces(&fx.layout(), &active, &repos, Some(1), false).await?;
    assert!(young.removed_dirs.is_empty(), "nothing is a day old yet");

    let real = prune_workspaces(&fx.layout(), &active, &repos, None, false).await?;
    assert_eq!(real.removed_dirs, dry.removed_dirs);
    assert_eq!(real.deleted_branches, dry.deleted_branches);
    assert_eq!(real.pruned_worktrees.len(), 2);
    assert!(!old.run_dir().exists());
    assert!(sh_git(&fx.repo, &["show-ref", "--verify", "refs/heads/swarm/old"]).is_err());

    assert!(keep.run_root_path().is_dir());
    sh_git(&fx.repo, &["show-ref", "--verify", "refs/heads/swarm/keep"])?;
    let listing = sh_git(&fx.repo, &["worktree", "list", "--porcelain"])?;
    assert_eq!(
        listing.matches("worktree ").count(),
        2,
        "owner + keep: {listing}"
    );
    Ok(())
}
