//! Workspace GC: active runs survive, dry runs change nothing, real runs clean up.

use std::collections::BTreeSet;

use swarm_core::ids::{CommitSha, RepoId};
use swarm_git::{
    RunWorkspaces, keep_rejected, prune_workspaces, repo_id_from_path, scan_workspaces,
};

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
    // A PR babysitter repair worktree looks like `<repo-id>/<run-id>` but is never a run.
    let babysit = fx.ws_root.join(swarm_git::PR_BABYSIT_DIR).join("r1-pr-7");
    std::fs::create_dir_all(&babysit)?;

    let entries = scan_workspaces(&fx.layout()).await?;
    assert_eq!(entries.len(), 2);
    let active: BTreeSet<_> = [rid("keep")?].into();
    let cancelled: BTreeSet<_> = [rid("old")?].into();
    let repos = vec![fx.repo.clone()];

    let dry = prune_workspaces(&fx.layout(), &active, &cancelled, &repos, None, true).await?;
    assert_eq!(dry.scanned_runs, 2);
    assert_eq!(dry.removed_dirs, [old.run_dir().to_path_buf()]);
    assert_eq!(dry.deleted_branches, ["swarm/old"]);
    assert_eq!(dry.pruned_worktrees.len(), 2, "{:?}", dry.pruned_worktrees);
    assert!(old.run_root_path().is_dir(), "dry run changes nothing");
    sh_git(&fx.repo, &["show-ref", "--verify", "refs/heads/swarm/old"])?;

    let young = prune_workspaces(&fx.layout(), &active, &cancelled, &repos, Some(1), false).await?;
    assert!(young.removed_dirs.is_empty(), "nothing is a day old yet");

    let real = prune_workspaces(&fx.layout(), &active, &cancelled, &repos, None, false).await?;
    assert_eq!(real.removed_dirs, dry.removed_dirs);
    assert_eq!(real.deleted_branches, dry.deleted_branches);
    assert_eq!(real.pruned_worktrees.len(), 2);
    assert!(!old.run_dir().exists());
    assert!(sh_git(&fx.repo, &["show-ref", "--verify", "refs/heads/swarm/old"]).is_err());

    assert!(keep.run_root_path().is_dir());
    assert!(babysit.is_dir(), "pr-babysit worktrees are never GC'd");
    sh_git(&fx.repo, &["show-ref", "--verify", "refs/heads/swarm/keep"])?;
    let listing = sh_git(&fx.repo, &["worktree", "list", "--porcelain"])?;
    assert_eq!(
        listing.matches("worktree ").count(),
        2,
        "owner + keep: {listing}"
    );
    Ok(())
}

#[tokio::test]
async fn unapplied_finished_run_branch_survives_unless_merged_or_cancelled() -> TestResult {
    let fx = Fixture::new()?;
    let repo_id = repo_id_from_path(&fx.repo)?;
    let base = head(&fx.repo)?;
    let done = run_for(&fx, &repo_id, "done").await?;
    let wt = done
        .create_ticket_worktree(&tid("t1")?, &base, false)
        .await?;
    std::fs::write(wt.join("feature.txt"), "work\n")?;
    let tip = done
        .commit_worktree(&wt, "Builder", "b@example.com", "feature")
        .await?;
    let swarm_git::MergePrep::Ready(m) = done.prepare_speculative_merge(&tip).await? else {
        return Err("conflict".into());
    };
    m.commit(&[tip], &[]).await?;
    let merged = run_for(&fx, &repo_id, "merged").await?;
    let (none, repos) = (BTreeSet::new(), vec![fx.repo.clone()]);

    let report = prune_workspaces(&fx.layout(), &none, &none, &repos, None, false).await?;
    assert!(!done.run_dir().exists() && !merged.run_dir().exists());
    assert_eq!(report.kept_branches, ["swarm/done"]);
    assert_eq!(
        report.deleted_branches,
        ["swarm/merged"],
        "already an ancestor of HEAD"
    );
    sh_git(&fx.repo, &["show-ref", "--verify", "refs/heads/swarm/done"])?;

    // Workspaces are gone; an explicit cancellation finally lets the branch go.
    std::fs::create_dir_all(fx.layout().run_dir(&repo_id, &rid("done")?))?;
    let cancelled: BTreeSet<_> = [rid("done")?].into();
    let report = prune_workspaces(&fx.layout(), &none, &cancelled, &repos, None, false).await?;
    assert_eq!(report.deleted_branches, ["swarm/done"]);
    assert!(sh_git(&fx.repo, &["show-ref", "--verify", "refs/heads/swarm/done"]).is_err());
    Ok(())
}

#[tokio::test]
async fn a_kept_rejected_commit_survives_the_worktree_the_run_and_git_gc() -> TestResult {
    let fx = Fixture::new()?;
    let repo_id = repo_id_from_path(&fx.repo)?;
    let base = head(&fx.repo)?;
    let run = run_for(&fx, &repo_id, "old").await?;
    let wt = run
        .create_ticket_worktree(&tid("fix")?, &base, false)
        .await?;
    crate::common::write(&wt, "src/repair.rs", "repair\n")?;
    let sha = run
        .commit_worktree(&wt, "B", "b@example.com", "repair")
        .await?;
    let kept = keep_rejected(&fx.repo, &rid("old")?, "council-1", &sha).await?;
    let again = keep_rejected(&fx.repo, &rid("old")?, "council-1", &sha).await?;
    assert_eq!(kept, again);
    assert_eq!(kept, format!("refs/swarm/rejected/old/council-1/{sha}"));

    run.remove_ticket_worktree(&tid("fix")?).await?;
    let cancelled: BTreeSet<_> = [rid("old")?].into();
    let repos = vec![fx.repo.clone()];
    prune_workspaces(
        &fx.layout(),
        &BTreeSet::new(),
        &cancelled,
        &repos,
        None,
        false,
    )
    .await?;
    assert!(!run.run_dir().exists());
    sh_git(&fx.repo, &["reflog", "expire", "--expire=now", "--all"])?;
    sh_git(&fx.repo, &["gc", "-q", "--prune=now"])?;
    let body = sh_git(&fx.repo, &["show", &format!("{kept}:src/repair.rs")])?;
    assert_eq!(body.trim(), "repair");

    let missing = CommitSha::parse(&"f".repeat(40))?;
    assert!(
        keep_rejected(&fx.repo, &rid("old")?, "council-1", &missing)
            .await
            .is_err()
    );
    Ok(())
}
