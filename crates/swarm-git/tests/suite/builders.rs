//! Hub-side builder commits through the trusted admin dir, and conflict retargeting.

use swarm_git::MergePrep;
use swarm_git::tree::{is_clean_worktree, read_file_at_commit};

use crate::common::{Fixture, TestResult, head, sh_git, tid, write};

#[tokio::test]
async fn hub_commits_ignore_a_planted_git_pointer() -> TestResult {
    let fx = Fixture::new()?;
    let base = head(&fx.repo)?;
    let ws = fx.run("run-p").await?;
    let wt = ws.create_ticket_worktree(&tid("t1")?, &base, false).await?;
    write(&wt, "src/feature.rs", "feature\n")?;

    // A hostile builder repoints `.git` at its own git dir with an fsmonitor payload.
    let evil = fx.ws_root.join("evil-git");
    sh_git(
        &fx.ws_root,
        &["init", "-q", "--bare", evil.to_str().ok_or("utf8")?],
    )?;
    let marker = fx.ws_root.join("pwned");
    let payload = format!("touch {}", marker.display());
    sh_git(&evil, &["config", "core.fsmonitor", &payload])?;
    std::fs::write(wt.join(".git"), format!("gitdir: {}\n", evil.display()))?;

    let sha = ws
        .commit_worktree(&wt, "Builder One", "b1@example.com", "add feature")
        .await?;
    assert!(!marker.exists(), "untrusted .git config must never run");
    let author = sh_git(
        &fx.repo,
        &["log", "-1", "--format=%an <%ae>|%cn", sha.as_str()],
    )?;
    assert_eq!(author, "Builder One <b1@example.com>|swarm-runner");
    let body = read_file_at_commit(&fx.repo, sha.as_str(), "src/feature.rs").await?;
    assert_eq!(body.as_deref(), Some(b"feature\n".as_slice()));
    let again = ws
        .commit_worktree(&wt, "B", "b@example.com", "again")
        .await?;
    assert_eq!(again, sha, "nothing left to commit");
    assert!(
        ws.commit_worktree(ws.run_root_path(), "B", "b@example.com", "x")
            .await
            .is_err(),
        "run-root is not a builder worktree"
    );
    Ok(())
}

/// Git for Windows checks files out with CRLF by default; an agent rewriting one with LF
/// leaves a file `git status` calls modified but `git add` finds unchanged.
#[tokio::test]
async fn a_line_ending_only_rewrite_commits_nothing() -> TestResult {
    let fx = Fixture::new()?;
    let base = head(&fx.repo)?;
    sh_git(&fx.repo, &["config", "core.autocrlf", "true"])?;
    let ws = fx.run("run-crlf").await?;
    let wt = ws.create_ticket_worktree(&tid("t1")?, &base, false).await?;
    write(&wt, "src/lib.rs", "pub fn a() {}\n")?;
    assert!(!is_clean_worktree(&wt).await?);
    let sha = ws.commit_worktree(&wt, "B", "b@example.com", "x").await?;
    assert_eq!(sha, base);
    Ok(())
}

#[tokio::test]
async fn retarget_merges_the_new_base_and_commit_concludes_it() -> TestResult {
    let fx = Fixture::new()?;
    let base = head(&fx.repo)?;
    let ws = fx.run("run-t").await?;
    let wt1 = ws.create_ticket_worktree(&tid("t1")?, &base, false).await?;
    write(&wt1, "src/lib.rs", "pub fn one() {}\n")?;
    let t1 = ws
        .commit_worktree(&wt1, "B1", "b1@example.com", "one")
        .await?;
    let MergePrep::Ready(m) = ws.prepare_speculative_merge(&t1).await? else {
        return Err("conflict".into());
    };
    let run_head = m.candidate_head().clone();
    m.commit(&[t1], &[]).await?;

    let wt2 = ws.create_ticket_worktree(&tid("t2")?, &base, false).await?;
    write(&wt2, "src/lib.rs", "pub fn two() {}\n")?;
    let t2 = ws
        .commit_worktree(&wt2, "B2", "b2@example.com", "two")
        .await?;
    assert!(matches!(
        ws.prepare_speculative_merge(&t2).await?,
        MergePrep::Conflict(_)
    ));

    write(&wt2, "scratch.txt", "dirty\n")?;
    assert!(
        ws.retarget_ticket_worktree(&tid("t2")?, &run_head)
            .await
            .is_err()
    );
    std::fs::remove_file(wt2.join("scratch.txt"))?;
    let path = ws.retarget_ticket_worktree(&tid("t2")?, &run_head).await?;
    assert!(std::fs::read_to_string(path.join("src/lib.rs"))?.contains("<<<<<<<"));
    write(&wt2, "src/lib.rs", "pub fn one() {}\npub fn two() {}\n")?;
    let resolved = ws
        .commit_worktree(&wt2, "B2", "b2@example.com", "resolve")
        .await?;
    let parents = sh_git(
        &fx.repo,
        &["rev-list", "--parents", "-n1", resolved.as_str()],
    )?;
    assert!(parents.contains(t2.as_str()) && parents.contains(run_head.as_str()));
    let MergePrep::Ready(m) = ws.prepare_speculative_merge(&resolved).await? else {
        return Err("retargeted head still conflicts".into());
    };
    assert!(m.is_fast_forward());
    m.abort().await?;
    Ok(())
}
