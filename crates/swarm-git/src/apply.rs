//! Landing a finished run: `swarm/<run-id>` onto the owner's checked-out branch.

use std::path::Path;

use serde::{Deserialize, Serialize};
use swarm_core::ids::CommitSha;

use crate::cmd::{failure, git, git_output};
use crate::error::GitError;
use crate::merge::{TreeMerge, merge_commit};
use crate::tree::{is_ancestor, rev_parse, rev_parse_head, status_paths};

/// How [`apply_run_branch`] moved the target branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ApplyOutcome {
    /// The target was an ancestor of the run branch (or already contained it).
    FastForwarded {
        target_branch: String,
        head_sha: CommitSha,
    },
    /// A merge commit (first parent: the old target head) was created.
    Merged {
        target_branch: String,
        head_sha: CommitSha,
    },
}

/// Git state files whose presence means an operation is half done in the checkout.
const IN_PROGRESS: &[&str] = &[
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "rebase-merge",
    "rebase-apply",
    "BISECT_LOG",
];

/// Lands `run_branch` onto the branch checked out at `repo_path`.
///
/// `target_branch`, when given, must be that checked-out branch (this never switches the
/// owner's branch). `expected_head`, when given, must still be the checkout's `HEAD`. Refuses
/// with [`GitError::DirtyWorktree`] when the checkout has modified, staged or untracked files,
/// or an operation in progress. A fast-forward moves the checkout with `merge --ff-only`;
/// otherwise the merge is computed without touching the checkout and a conflict fails with
/// [`GitError::Conflict`] leaving everything as it was. Owner hooks run. Nothing is ever reset:
/// if `HEAD` moves before or during the apply, it fails with [`GitError::InvalidRef`] and the
/// owner's commits stay where they are. The returned `head_sha` is the real post-apply `HEAD`.
pub async fn apply_run_branch(
    repo_path: &Path,
    run_branch: &str,
    target_branch: Option<&str>,
    expected_head: Option<&CommitSha>,
) -> Result<ApplyOutcome, GitError> {
    apply_pinned_run(repo_path, run_branch, target_branch, expected_head, None).await
}

/// Check both tips before any checkout operation. Use the resolved object
/// throughout so later edits of the run branch cannot substitute other code.
pub async fn apply_pinned_run(
    repo_path: &Path,
    run_branch: &str,
    target_branch: Option<&str>,
    expected_head: Option<&CommitSha>,
    reviewed: Option<&CommitSha>,
) -> Result<ApplyOutcome, GitError> {
    let run_sha = rev_parse(repo_path, &format!("refs/heads/{run_branch}")).await?;
    if reviewed.is_some_and(|tested| tested != &run_sha) {
        return Err(GitError::InvalidRef(
            "run branch moved after verification".to_owned(),
        ));
    }
    let current = git(repo_path, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .await
        .map_err(|_detached| GitError::InvalidRef("checkout is on a detached HEAD".to_owned()))?
        .trim()
        .to_owned();
    if let Some(target) = target_branch.filter(|t| *t != current) {
        return Err(GitError::InvalidRef(format!(
            "target branch {target} is not checked out (on {current}); switch to it first"
        )));
    }
    refuse_unclean(repo_path).await?;

    let head = rev_parse_head(repo_path).await?;
    if let Some(expected) = expected_head.filter(|e| **e != head) {
        return Err(GitError::InvalidRef(format!(
            "{current} moved from {expected} to {head}; review the new state before applying"
        )));
    }
    if reviewed.is_some() && !is_ancestor(repo_path, &head, &run_sha).await? {
        return Err(GitError::InvalidRef(
            "applying reviewed code would produce an untested merge".into(),
        ));
    }
    if is_ancestor(repo_path, &run_sha, &head).await? {
        return Ok(ApplyOutcome::FastForwarded {
            target_branch: current,
            head_sha: head,
        });
    }
    let (target, merged) = if is_ancestor(repo_path, &head, &run_sha).await? {
        (run_sha.clone(), false)
    } else {
        let msg = format!("Merge {run_branch} into {current}");
        match merge_commit(repo_path, &head, &run_sha, &msg, false).await? {
            TreeMerge::Clean(sha) => (sha, true),
            TreeMerge::Conflict(detail) => return Err(GitError::Conflict(detail)),
        }
    };
    let moved = |now: &CommitSha| {
        GitError::InvalidRef(format!(
            "{current} moved to {now} during the apply; nothing was rewound"
        ))
    };
    let now = rev_parse_head(repo_path).await?;
    if now != head {
        return Err(moved(&now));
    }
    // `target` always has `head` as an ancestor, so moving the checkout is a fast-forward:
    // git refuses (changing nothing) rather than overwrite an ignored or untracked file.
    let args = [
        "-c",
        "merge.autoStash=false",
        "merge",
        "--ff-only",
        "--no-autostash",
        "--no-overwrite-ignore",
        "--no-squash",
        "--no-stat",
        target.as_str(),
    ];
    let out = git_output(repo_path, &args, &[], true).await?;
    let new_head = rev_parse_head(repo_path).await?;
    if new_head == head {
        return Err(GitError::Conflict(failure(&args, &out).to_string()));
    }
    if new_head != target {
        return Err(moved(&new_head));
    }
    Ok(if merged {
        ApplyOutcome::Merged {
            target_branch: current,
            head_sha: new_head,
        }
    } else {
        ApplyOutcome::FastForwarded {
            target_branch: current,
            head_sha: new_head,
        }
    })
}

async fn refuse_unclean(repo: &Path) -> Result<(), GitError> {
    let mut args = vec!["rev-parse"];
    for f in IN_PROGRESS {
        args.extend(["--git-path", f]);
    }
    for rel in git(repo, &args).await?.lines() {
        if repo.join(rel.trim()).exists() {
            return Err(GitError::DirtyWorktree(format!(
                "an operation is in progress ({rel}); finish or abort it first"
            )));
        }
    }
    let dirty = status_paths(repo).await?;
    if !dirty.is_empty() {
        let shown: Vec<&str> = dirty.iter().take(10).map(String::as_str).collect();
        return Err(GitError::DirtyWorktree(format!(
            "{} uncommitted or untracked path(s): {}",
            dirty.len(),
            shown.join(", ")
        )));
    }
    Ok(())
}
