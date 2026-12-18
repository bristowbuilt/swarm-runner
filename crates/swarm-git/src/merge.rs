//! The per-run merge train: a ticket head is merged speculatively into a detached `merge-tmp`
//! worktree while the run's merge lock is held; only [`SpeculativeMerge::commit`] advances
//! `run-root`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use swarm_core::ids::{CommitSha, TreeOid};
use swarm_core::ports::{MergeOutcome, RunRootState};
use tokio::sync::OwnedMutexGuard;

use crate::cmd::{SWARM_IDENTITY, git, git_env, git_output, remove_path};
use crate::error::GitError;
use crate::tree::{
    changed_files_between, compute_code_tree_oid, hash_spec_files, is_ancestor, rev_parse,
};
use crate::trusted::WorktreeGit;
use crate::workspaces::{
    RunWorkspaces, add_detached_worktree, remove_worktree, target_dir_for_check_worktree,
};

/// Result of [`RunWorkspaces::prepare_speculative_merge`].
#[derive(Debug)]
pub enum MergePrep {
    /// A candidate is checked out in `merge-tmp`; the run's merge lock is held until it is
    /// committed, aborted or dropped.
    Ready(Box<SpeculativeMerge>),
    /// The 3-way merge conflicts (git's report); nothing was changed and the lock is released.
    Conflict(String),
}

/// Outcome of a 3-way merge done without any work tree.
pub(crate) enum TreeMerge {
    Clean(CommitSha),
    Conflict(String),
}

/// Merges `theirs` into `ours` with `merge-tree --write-tree` and records the result with
/// `commit-tree` (parents `ours`, `theirs`). Touches no work tree, index or ref. `as_swarm`
/// commits under [`SWARM_IDENTITY`] without signing (no pinentry prompt); otherwise the
/// owner's identity and signing settings apply.
/// ponytail: needs git >= 2.38 for `merge-tree --write-tree`.
pub(crate) async fn merge_commit(
    repo: &Path,
    ours: &CommitSha,
    theirs: &CommitSha,
    message: &str,
    as_swarm: bool,
) -> Result<TreeMerge, GitError> {
    let args = ["merge-tree", "--write-tree", ours.as_str(), theirs.as_str()];
    let out = git_output(repo, &args, &[], false).await?;
    match out.status.code() {
        Some(0) => {}
        Some(1) => {
            let detail = String::from_utf8_lossy(&out.stdout);
            // First line is the (conflicted) tree OID; the rest names files and reasons.
            let detail = detail.split_once('\n').map_or("", |(_, rest)| rest).trim();
            return Ok(TreeMerge::Conflict(detail.to_owned()));
        }
        _ => return Err(crate::cmd::failure(&args, &out)),
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let tree = parse_tree(&stdout)?;
    let mut args = vec!["commit-tree"];
    if as_swarm {
        args.push("--no-gpg-sign");
    }
    args.extend([
        tree.as_str(),
        "-p",
        ours.as_str(),
        "-p",
        theirs.as_str(),
        "-m",
        message,
    ]);
    let env = if as_swarm { SWARM_IDENTITY } else { &[] };
    let sha = git_env(repo, &args, env).await?;
    CommitSha::parse(sha.trim())
        .map(TreeMerge::Clean)
        .map_err(|e| GitError::InvalidRef(e.to_string()))
}

fn parse_tree(merge_tree_stdout: &str) -> Result<TreeOid, GitError> {
    let first = merge_tree_stdout.lines().next().unwrap_or_default();
    TreeOid::parse(first.trim()).map_err(|e| GitError::InvalidRef(e.to_string()))
}

/// Commits in `head ^base ^reviewed...` (merges included), minus mechanical two-parent merges
/// whose tree is exactly `merge-tree` of their parents: those introduce nothing to review. A
/// hand-made merge that also changes code is counted, and so is every commit it brings in
/// that no reviewed head covers.
async fn count_unreviewed(
    repo: &Path,
    base: &CommitSha,
    head: &CommitSha,
    reviewed_heads: &[CommitSha],
) -> Result<usize, GitError> {
    let excluded: Vec<String> = std::iter::once(base)
        .chain(reviewed_heads)
        .map(|c| format!("^{c}"))
        .collect();
    let mut args = vec!["rev-list", "--parents", head.as_str()];
    args.extend(excluded.iter().map(String::as_str));
    let listing = git(repo, &args).await?;
    let mut count = 0;
    for line in listing.lines() {
        let shas: Vec<&str> = line.split_whitespace().collect();
        let mechanical = match shas.as_slice() {
            [commit, first, second] => is_mechanical_merge(repo, commit, first, second).await?,
            _ => false,
        };
        if !mechanical {
            count += 1;
        }
    }
    Ok(count)
}

async fn is_mechanical_merge(
    repo: &Path,
    commit: &str,
    first: &str,
    second: &str,
) -> Result<bool, GitError> {
    let out = git_output(
        repo,
        &["merge-tree", "--write-tree", first, second],
        &[],
        false,
    )
    .await?;
    if !out.status.success() {
        return Ok(false);
    }
    let merged = parse_tree(&String::from_utf8_lossy(&out.stdout))?;
    let actual = git(
        repo,
        &["rev-parse", "--verify", &format!("{commit}^{{tree}}")],
    )
    .await?;
    Ok(actual.trim() == merged.as_str())
}

impl RunWorkspaces {
    /// Prepares `ticket_head` for merging onto `run-root` without moving `run-root`.
    ///
    /// Takes the run's merge lock (other runs are unaffected). When `run-root`'s HEAD is an
    /// ancestor of `ticket_head` the candidate is `ticket_head` itself (fast-forward); when
    /// `ticket_head` is already contained, the candidate is the current HEAD (no-op
    /// fast-forward); otherwise a merge commit is built with plumbing, and a conflict returns
    /// [`MergePrep::Conflict`]. The candidate is checked out detached at `merge-tmp` so checks
    /// can run on it.
    pub async fn prepare_speculative_merge(
        &self,
        ticket_head: &CommitSha,
    ) -> Result<MergePrep, GitError> {
        let guard = Arc::clone(&self.merge_lock).lock_owned().await;
        let merge_tmp = self.merge_tmp_path();
        // A previous candidate dropped without cleanup leaves only its directory behind.
        remove_worktree(&self.repo_path, &merge_tmp).await?;
        let ticket_head = rev_parse(&self.repo_path, ticket_head.as_str()).await?;
        let run_head = self.run_head().await?;

        let (candidate, ff) = if is_ancestor(&self.repo_path, &run_head, &ticket_head).await? {
            (ticket_head, true)
        } else if is_ancestor(&self.repo_path, &ticket_head, &run_head).await? {
            (run_head.clone(), true)
        } else {
            let msg = format!("swarm: merge {ticket_head} into {}", self.run_branch);
            match merge_commit(&self.repo_path, &run_head, &ticket_head, &msg, true).await? {
                TreeMerge::Clean(sha) => (sha, false),
                TreeMerge::Conflict(detail) => return Ok(MergePrep::Conflict(detail)),
            }
        };
        let tree = compute_code_tree_oid(&self.repo_path, candidate.as_str()).await?;
        add_detached_worktree(&self.repo_path, &merge_tmp, &candidate).await?;
        Ok(MergePrep::Ready(Box::new(SpeculativeMerge {
            _guard: guard,
            repo_path: self.repo_path.clone(),
            run_root: self.run_root.clone(),
            run_ref: format!("refs/heads/{}", self.run_branch),
            base_sha: self.base_sha.clone(),
            merge_tmp,
            expected_run_head: run_head,
            candidate,
            tree,
            ff,
            armed: true,
        })))
    }
}

/// A merge candidate awaiting checks. Holding it holds the run's merge lock.
///
/// Dropping it without [`commit`](Self::commit) leaves `run-root` untouched and deletes the
/// `merge-tmp` directory (its registration is pruned by the next merge or cleanup).
#[derive(Debug)]
pub struct SpeculativeMerge {
    _guard: OwnedMutexGuard<()>,
    repo_path: PathBuf,
    run_root: PathBuf,
    run_ref: String,
    base_sha: CommitSha,
    merge_tmp: PathBuf,
    expected_run_head: CommitSha,
    candidate: CommitSha,
    tree: TreeOid,
    ff: bool,
    armed: bool,
}

impl SpeculativeMerge {
    /// The detached `merge-tmp` worktree holding the candidate.
    pub fn worktree_path(&self) -> &Path {
        &self.merge_tmp
    }

    pub fn candidate_head(&self) -> &CommitSha {
        &self.candidate
    }

    pub fn candidate_code_tree_oid(&self) -> &TreeOid {
        &self.tree
    }

    pub fn is_fast_forward(&self) -> bool {
        self.ff
    }

    /// Fast-forwards `run-root` (`swarm/<run-id>`) to the candidate and reports its new state.
    ///
    /// `unreviewed_commits` counts the commits of `base_sha..new_head` that are not ancestors
    /// of (or equal to) any of `reviewed_heads` (the approved ticket tips, which cover their
    /// spec and revision commits), merge commits included; only mechanical merges that add
    /// nothing beyond their parents are skipped. `spec_file_hashes` covers every path in
    /// `locked_spec_paths` that exists on the new head.
    pub async fn commit(
        mut self,
        reviewed_heads: &[CommitSha],
        locked_spec_paths: &[String],
    ) -> Result<MergeOutcome, GitError> {
        let head = rev_parse(&self.repo_path, &self.run_ref).await?;
        if head != self.expected_run_head {
            self.cleanup().await?;
            return Err(GitError::InvalidRef(format!(
                "run-root moved from {} to {head} during the merge",
                self.expected_run_head
            )));
        }
        let args = [
            "-c",
            "merge.autoStash=false",
            "merge",
            "--ff-only",
            "--no-stat",
            "--no-squash",
            "--no-edit",
            self.candidate.as_str(),
        ];
        let merged = match WorktreeGit::resolve(&self.repo_path, &self.run_root).await {
            Ok(wt) => wt.run(&args, &[]).await.map(drop),
            Err(err) => Err(err),
        };
        self.cleanup().await?;
        merged?;
        let new_head = rev_parse(&self.repo_path, &self.run_ref).await?;
        if new_head != self.candidate {
            return Err(GitError::InvalidRef(format!(
                "run-root is at {new_head}, expected {}",
                self.candidate
            )));
        }
        let repo = &self.repo_path;
        let unreviewed = count_unreviewed(repo, &self.base_sha, &new_head, reviewed_heads).await?;
        let (base, head) = (self.base_sha.as_str(), new_head.as_str());
        let state = RunRootState {
            unreviewed_commits: u32::try_from(unreviewed).unwrap_or(u32::MAX),
            changed_file_count: changed_files_between(repo, base, head).await?.len(),
            spec_file_hashes: hash_spec_files(repo, head, locked_spec_paths).await?,
            code_tree_oid: self.tree.clone(),
            run_root_head: new_head,
        };
        Ok(if self.ff {
            MergeOutcome::FastForwarded(state)
        } else {
            MergeOutcome::Merged(state)
        })
    }

    /// Discards the candidate; `run-root` is unchanged.
    pub async fn abort(mut self) -> Result<(), GitError> {
        self.cleanup().await
    }

    async fn cleanup(&mut self) -> Result<(), GitError> {
        self.armed = false;
        remove_path(&target_dir_for_check_worktree(&self.merge_tmp)).await?;
        remove_worktree(&self.repo_path, &self.merge_tmp).await
    }
}

impl Drop for SpeculativeMerge {
    fn drop(&mut self) {
        if self.armed {
            let _ignored = std::fs::remove_dir_all(target_dir_for_check_worktree(&self.merge_tmp));
            let _ignored = std::fs::remove_dir_all(&self.merge_tmp);
        }
    }
}
