//! Merge train: fast-forward, 3-way merge, conflict, abort and drop.

use std::collections::BTreeSet;

use swarm_core::ports::MergeOutcome;
use swarm_git::MergePrep;
use swarm_git::tree::{compute_code_tree_oid, rev_parse_head};

use crate::common::{Fixture, Res, TestResult, head, ticket_commit};

fn ready(prep: MergePrep) -> Res<swarm_git::SpeculativeMerge> {
    match prep {
        MergePrep::Ready(m) => Ok(m),
        MergePrep::Conflict(d) => Err(format!("unexpected conflict: {d}").into()),
    }
}

#[tokio::test]
async fn fast_forward_then_three_way_merge() -> TestResult {
    let fx = Fixture::new()?;
    let base = head(&fx.repo)?;
    let ws = fx.run("run-m").await?;
    let t1 = ticket_commit(&ws, "t1", &base, "src/one.rs", "1\n").await?;
    let t2 = ticket_commit(&ws, "t2", &base, "src/two.rs", "2\n").await?;
    let specs = vec!["src/one.rs".to_owned(), "src/gone.rs".to_owned()];

    let m1 = ready(ws.prepare_speculative_merge(&t1).await?)?;
    assert!(m1.is_fast_forward());
    assert_eq!(m1.candidate_head(), &t1);
    assert!(m1.worktree_path().join("src/one.rs").is_file());
    let reviewed: BTreeSet<_> = [t1.clone()].into();
    let MergeOutcome::FastForwarded(s1) = m1.commit(&reviewed, &specs).await? else {
        return Err("expected fast-forward".into());
    };
    assert_eq!(s1.run_root_head, t1);
    assert_eq!(s1.unreviewed_commits, 0);
    assert_eq!(s1.changed_file_count, 1);
    assert_eq!(
        s1.spec_file_hashes.len(),
        1,
        "deleted/missing paths are omitted"
    );
    assert!(s1.spec_file_hashes.contains_key("src/one.rs"));
    assert!(!ws.run_dir().join("merge-tmp").exists());

    let m2 = ready(ws.prepare_speculative_merge(&t2).await?)?;
    assert!(!m2.is_fast_forward());
    let candidate = m2.candidate_head().clone();
    let tree = m2.candidate_code_tree_oid().clone();
    let MergeOutcome::Merged(s2) = m2.commit(&reviewed, &specs).await? else {
        return Err("expected merge".into());
    };
    assert_eq!(s2.run_root_head, candidate);
    assert_eq!(rev_parse_head(ws.run_root_path()).await?, candidate);
    assert_eq!(s2.code_tree_oid, tree);
    assert_eq!(
        s2.code_tree_oid,
        compute_code_tree_oid(ws.run_root_path(), "HEAD").await?
    );
    // t2 is unreviewed; the mechanical merge commit is not counted.
    assert_eq!(s2.unreviewed_commits, 1);
    assert_eq!(s2.changed_file_count, 2);
    assert!(ws.run_root_path().join("src/two.rs").is_file());
    assert_eq!(head(&fx.repo)?, base, "owner HEAD never moves");
    Ok(())
}

#[tokio::test]
async fn conflict_leaves_run_root_untouched() -> TestResult {
    let fx = Fixture::new()?;
    let base = head(&fx.repo)?;
    let ws = fx.run("run-c").await?;
    let t1 = ticket_commit(&ws, "t1", &base, "src/lib.rs", "pub fn one() {}\n").await?;
    let t2 = ticket_commit(&ws, "t2", &base, "src/lib.rs", "pub fn two() {}\n").await?;
    ready(ws.prepare_speculative_merge(&t1).await?)?
        .commit(&BTreeSet::new(), &[])
        .await?;

    let MergePrep::Conflict(detail) = ws.prepare_speculative_merge(&t2).await? else {
        return Err("expected conflict".into());
    };
    assert!(detail.contains("src/lib.rs"), "{detail}");
    assert_eq!(rev_parse_head(ws.run_root_path()).await?, t1);
    assert!(!ws.run_dir().join("merge-tmp").exists());

    // The lock was released: a later merge proceeds.
    let t3 = ticket_commit(&ws, "t3", &t1, "src/three.rs", "3\n").await?;
    ready(ws.prepare_speculative_merge(&t3).await?)?
        .abort()
        .await?;
    Ok(())
}

#[tokio::test]
async fn dropped_or_aborted_candidate_never_advances_run_root() -> TestResult {
    let fx = Fixture::new()?;
    let base = head(&fx.repo)?;
    let ws = fx.run("run-d").await?;
    let t1 = ticket_commit(&ws, "t1", &base, "src/one.rs", "1\n").await?;

    let m = ready(ws.prepare_speculative_merge(&t1).await?)?;
    let tmp = m.worktree_path().to_path_buf();
    assert!(tmp.is_dir());
    drop(m);
    assert!(!tmp.exists());
    assert_eq!(rev_parse_head(ws.run_root_path()).await?, base);

    // The lock is free again and the stale registration does not block the next candidate.
    let m = ready(ws.prepare_speculative_merge(&t1).await?)?;
    assert!(tmp.is_dir());
    m.abort().await?;
    assert!(!tmp.exists());
    assert_eq!(rev_parse_head(ws.run_root_path()).await?, base);
    assert!(!ws.run_root_path().join("src/one.rs").exists());
    Ok(())
}

#[tokio::test]
async fn merge_lock_serializes_one_run() -> TestResult {
    let fx = Fixture::new()?;
    let base = head(&fx.repo)?;
    let ws = fx.run("run-l").await?;
    let t1 = ticket_commit(&ws, "t1", &base, "src/one.rs", "1\n").await?;
    let held = ready(ws.prepare_speculative_merge(&t1).await?)?;
    let second = tokio::time::timeout(
        std::time::Duration::from_millis(300),
        ws.prepare_speculative_merge(&t1),
    )
    .await;
    assert!(second.is_err(), "second merge must wait for the lock");
    held.abort().await?;
    Ok(())
}
