//! Landing `swarm/<run-id>` onto the owner's checkout.

use swarm_git::{ApplyOutcome, GitError, MergePrep, apply_run_branch};

use crate::common::{Fixture, Res, TestResult, commit_all, head, sh_git, ticket_commit, write};

/// A run whose branch adds `src/feature.rs` on top of the fixture's base.
async fn finished_run(fx: &Fixture) -> Res<swarm_git::RunWorkspaces> {
    let base = head(&fx.repo)?;
    let ws = fx.run("run-ap").await?;
    let t1 = ticket_commit(&ws, "t1", &base, "src/feature.rs", "feature\n").await?;
    let MergePrep::Ready(m) = ws.prepare_speculative_merge(&t1).await? else {
        return Err("conflict".into());
    };
    m.commit(&[], &[]).await?;
    Ok(ws)
}

#[tokio::test]
async fn refuses_modified_and_untracked_owner_files() -> TestResult {
    let fx = Fixture::new()?;
    let ws = finished_run(&fx).await?;
    let base = head(&fx.repo)?;

    write(&fx.repo, "src/lib.rs", "owner edit\n")?;
    let err = apply_run_branch(&fx.repo, ws.run_branch(), None, None).await;
    assert!(matches!(err, Err(GitError::DirtyWorktree(_))), "{err:?}");
    sh_git(&fx.repo, &["checkout", "--", "src/lib.rs"])?;

    write(&fx.repo, "scratch.txt", "untracked\n")?;
    let err = apply_run_branch(&fx.repo, ws.run_branch(), None, None).await;
    assert!(matches!(err, Err(GitError::DirtyWorktree(_))), "{err:?}");
    assert_eq!(head(&fx.repo)?, base);
    assert_eq!(
        std::fs::read_to_string(fx.repo.join("scratch.txt"))?,
        "untracked\n"
    );

    // Ignored files are not the owner's work-in-progress and do not block.
    std::fs::remove_file(fx.repo.join("scratch.txt"))?;
    write(&fx.repo, "target/debug/out", "x")?;
    let err = apply_run_branch(&fx.repo, ws.run_branch(), Some("other"), None).await;
    assert!(matches!(err, Err(GitError::InvalidRef(_))), "{err:?}");
    apply_run_branch(&fx.repo, ws.run_branch(), Some("main"), None).await?;
    Ok(())
}

#[tokio::test]
async fn clean_fast_forward_apply() -> TestResult {
    let fx = Fixture::new()?;
    let ws = finished_run(&fx).await?;
    let run_head = sh_git(&fx.repo, &["rev-parse", ws.run_branch()])?;

    let out = apply_run_branch(&fx.repo, ws.run_branch(), None, None).await?;
    let ApplyOutcome::FastForwarded {
        target_branch,
        head_sha,
    } = out
    else {
        return Err("expected fast-forward".into());
    };
    assert_eq!(target_branch, "main");
    assert_eq!(head_sha.as_str(), run_head);
    assert_eq!(head(&fx.repo)?.as_str(), run_head);
    assert!(fx.repo.join("src/feature.rs").is_file());
    assert!(swarm_git::tree::is_clean_worktree(&fx.repo).await?);

    // Applying again is a no-op.
    let again = apply_run_branch(&fx.repo, ws.run_branch(), None, None).await?;
    assert_eq!(serde_json::to_value(&again)?["kind"], "fast_forwarded");
    Ok(())
}

#[tokio::test]
async fn diverged_owner_branch_merges_or_rolls_back() -> TestResult {
    let fx = Fixture::new()?;
    let ws = finished_run(&fx).await?;
    write(&fx.repo, "README.md", "owner\n")?;
    let owner = commit_all(&fx.repo, "owner work")?;

    let ApplyOutcome::Merged { head_sha, .. } =
        apply_run_branch(&fx.repo, ws.run_branch(), None, None).await?
    else {
        return Err("expected merge".into());
    };
    assert_eq!(head(&fx.repo)?, head_sha);
    let parents = sh_git(&fx.repo, &["rev-parse", "HEAD^1"])?;
    assert_eq!(parents, owner.as_str());
    assert!(fx.repo.join("src/feature.rs").is_file() && fx.repo.join("README.md").is_file());

    // A conflicting owner change fails closed with the checkout untouched.
    sh_git(&fx.repo, &["reset", "-q", "--hard", owner.as_str()])?;
    write(&fx.repo, "src/feature.rs", "owner version\n")?;
    let conflicted = commit_all(&fx.repo, "owner feature")?;
    let err = apply_run_branch(&fx.repo, ws.run_branch(), None, None).await;
    assert!(matches!(err, Err(GitError::Conflict(_))), "{err:?}");
    assert_eq!(head(&fx.repo)?, conflicted);
    assert!(swarm_git::tree::is_clean_worktree(&fx.repo).await?);
    Ok(())
}

#[tokio::test]
async fn moved_head_fails_without_rewinding_owner_commits() -> TestResult {
    let fx = Fixture::new()?;
    let ws = finished_run(&fx).await?;
    let reviewed = head(&fx.repo)?;
    write(&fx.repo, "README.md", "owner\n")?;
    let owner = commit_all(&fx.repo, "owner after review")?;
    let err = apply_run_branch(&fx.repo, ws.run_branch(), None, Some(&reviewed)).await;
    assert!(matches!(err, Err(GitError::InvalidRef(_))), "{err:?}");
    assert_eq!(head(&fx.repo)?, owner, "owner commit is never reset away");
    let ApplyOutcome::Merged { head_sha, .. } =
        apply_run_branch(&fx.repo, ws.run_branch(), None, Some(&owner)).await?
    else {
        return Err("expected merge".into());
    };
    assert_eq!(head(&fx.repo)?, head_sha, "reported head is the real HEAD");
    Ok(())
}

#[tokio::test]
async fn reviewed_apply_pins_both_heads_without_creating_an_untested_merge() -> TestResult {
    let fx = Fixture::new()?;
    let ws = finished_run(&fx).await?;
    let base = head(&fx.repo)?;
    let tested = swarm_git::tree::rev_parse(&fx.repo, ws.run_branch()).await?;
    for (target, reviewed) in [(&base, &base), (&tested, &tested)] {
        assert!(
            swarm_git::apply_pinned_run(
                &fx.repo,
                ws.run_branch(),
                Some("main"),
                Some(target),
                Some(reviewed)
            )
            .await
            .is_err()
        );
        assert_eq!(head(&fx.repo)?, base);
    }
    swarm_git::apply_pinned_run(
        &fx.repo,
        ws.run_branch(),
        Some("main"),
        Some(&base),
        Some(&tested),
    )
    .await?;
    assert_eq!(head(&fx.repo)?, tested);
    Ok(())
}
