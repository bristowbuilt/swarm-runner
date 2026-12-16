//! Per-run isolated worktrees: `run-root` on `swarm/<run-id>`, detached ticket builders, and the
//! per-run merge lock that serializes the merge train of one run only.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use swarm_core::ids::{CommitSha, RepoId, RunId, TicketId};
use tokio::sync::Mutex;

use crate::cmd::{git, remove_path, utf8};
use crate::error::GitError;
use crate::layout::{
    BLIND_EXPORT_DIR, BUILDERS_DIR, MERGE_TMP_DIR, RUN_ROOT_DIR, WorkspaceRoot, run_branch_name,
};
use crate::tree::{is_ancestor, is_work_tree, rev_parse, rev_parse_head};

/// The workspaces of one run on one repository.
///
/// Keep exactly one instance per run (share it behind an `Arc`): the merge lock lives here, not
/// in a global, so concurrent runs on the same repository never wait on each other.
#[derive(Debug)]
pub struct RunWorkspaces {
    pub(crate) repo_path: PathBuf,
    pub(crate) run_dir: PathBuf,
    pub(crate) run_root: PathBuf,
    pub(crate) run_branch: String,
    pub(crate) base_sha: CommitSha,
    pub(crate) merge_lock: Arc<Mutex<()>>,
}

impl RunWorkspaces {
    /// Creates `<run_dir>/run-root` as a worktree on a new `swarm/<run-id>` branch at `base_rev`.
    ///
    /// Fails if the branch or the run directory's `run-root` already exists; the owner's
    /// checkout, index and current branch are never touched.
    pub async fn init_run_root(
        layout: WorkspaceRoot,
        repo_path: &Path,
        repo_id: &RepoId,
        run_id: &RunId,
        base_rev: &str,
    ) -> Result<Self, GitError> {
        if !is_work_tree(repo_path).await? {
            return Err(GitError::NotARepo(repo_path.to_path_buf()));
        }
        let base_sha = rev_parse(repo_path, base_rev).await?;
        let ws = Self::new(&layout, repo_path, repo_id, run_id, base_sha);
        if ws.run_root.exists() {
            return Err(GitError::InvalidPath(format!(
                "run-root already exists: {}",
                ws.run_root.display()
            )));
        }
        tokio::fs::create_dir_all(&ws.run_dir).await?;
        let args = [
            "worktree",
            "add",
            "-b",
            ws.run_branch.as_str(),
            utf8(&ws.run_root)?,
            ws.base_sha.as_str(),
        ];
        git(repo_path, &args).await?;
        Ok(ws)
    }

    /// Re-attaches to a run whose `run-root` already exists (Hub restart).
    ///
    /// Verifies `run-root` is a work tree on `swarm/<run-id>` descending from `base_sha`.
    pub async fn open_existing(
        layout: WorkspaceRoot,
        repo_path: &Path,
        repo_id: &RepoId,
        run_id: &RunId,
        base_sha: CommitSha,
    ) -> Result<Self, GitError> {
        let ws = Self::new(&layout, repo_path, repo_id, run_id, base_sha);
        if !is_work_tree(&ws.run_root).await? {
            return Err(GitError::NotARepo(ws.run_root.clone()));
        }
        let branch = git(
            &ws.run_root,
            &["symbolic-ref", "--quiet", "--short", "HEAD"],
        )
        .await;
        if !branch.is_ok_and(|b| b.trim() == ws.run_branch) {
            return Err(GitError::InvalidRef(format!(
                "{} is not on {}",
                ws.run_root.display(),
                ws.run_branch
            )));
        }
        let head = rev_parse_head(&ws.run_root).await?;
        if !is_ancestor(&ws.run_root, &ws.base_sha, &head).await? {
            return Err(GitError::InvalidRef(format!(
                "base {} is not an ancestor of {}",
                ws.base_sha, ws.run_branch
            )));
        }
        Ok(ws)
    }

    fn new(
        layout: &WorkspaceRoot,
        repo_path: &Path,
        repo_id: &RepoId,
        run_id: &RunId,
        base_sha: CommitSha,
    ) -> Self {
        let run_dir = layout.run_dir(repo_id, run_id);
        Self {
            repo_path: repo_path.to_path_buf(),
            run_root: run_dir.join(RUN_ROOT_DIR),
            run_dir,
            run_branch: run_branch_name(run_id),
            base_sha,
            merge_lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn repo_path(&self) -> &Path {
        &self.repo_path
    }

    pub fn run_dir(&self) -> &Path {
        &self.run_dir
    }

    pub fn run_root_path(&self) -> &Path {
        &self.run_root
    }

    pub fn run_branch(&self) -> &str {
        &self.run_branch
    }

    pub fn base_sha(&self) -> &CommitSha {
        &self.base_sha
    }

    pub fn builders_dir(&self) -> PathBuf {
        self.run_dir.join(BUILDERS_DIR)
    }

    pub fn blind_export_root(&self) -> PathBuf {
        self.run_dir.join(BLIND_EXPORT_DIR)
    }

    pub(crate) fn merge_tmp_path(&self) -> PathBuf {
        self.run_dir.join(MERGE_TMP_DIR)
    }

    /// Creates `builders/<ticket-id>` as a detached worktree at `start_commit`.
    ///
    /// Detached, because a `swarm/<run-id>/<ticket>` branch would clash with the `swarm/<run-id>`
    /// ref; the builder's commits stay reachable through the worktree's `HEAD`. With
    /// `warm_cache`, `target/` and `node_modules/` are CoW-cloned from the owner's checkout
    /// (best effort: a failure is logged, never fatal).
    pub async fn create_ticket_worktree(
        &self,
        ticket_id: &TicketId,
        start_commit: &CommitSha,
        warm_cache: bool,
    ) -> Result<PathBuf, GitError> {
        let path = self.builders_dir().join(ticket_id.as_str());
        if path.exists() {
            return Err(GitError::InvalidPath(format!(
                "builder worktree already exists: {}",
                path.display()
            )));
        }
        tokio::fs::create_dir_all(self.builders_dir()).await?;
        add_detached_worktree(&self.repo_path, &path, start_commit).await?;
        if warm_cache
            && let Err(e) = crate::cache::warm_worktree_caches(&self.repo_path, &path).await
        {
            tracing::warn!(error = %e, path = %path.display(), "cache warming failed");
        }
        Ok(path)
    }

    /// Removes `builders/<ticket-id>` (uncommitted work in it is discarded).
    pub async fn remove_ticket_worktree(&self, ticket_id: &TicketId) -> Result<(), GitError> {
        let path = self.builders_dir().join(ticket_id.as_str());
        remove_worktree(&self.repo_path, &path).await
    }

    /// Removes every workspace of the run, the `swarm/<run-id>` branch and the run directory.
    pub async fn remove_run_workspaces(self) -> Result<(), GitError> {
        let _guard = self.merge_lock.lock().await;
        remove_path(&self.run_dir).await?;
        prune_worktrees(&self.repo_path).await?;
        delete_branch_if_exists(&self.repo_path, &self.run_branch).await?;
        Ok(())
    }
}

/// `git worktree add --detach <path> <commit>`.
pub(crate) async fn add_detached_worktree(
    repo: &Path,
    path: &Path,
    commit: &CommitSha,
) -> Result<(), GitError> {
    let args = ["worktree", "add", "--detach", utf8(path)?, commit.as_str()];
    git(repo, &args).await.map(drop)
}

/// Deletes a worktree's directory, then drops its stale registration.
pub(crate) async fn remove_worktree(repo: &Path, path: &Path) -> Result<(), GitError> {
    remove_path(path).await?;
    prune_worktrees(repo).await
}

/// `git worktree prune`: forgets registrations whose directory is gone. Registrations still
/// being created are locked by git and skipped, so this is safe beside concurrent runs.
pub(crate) async fn prune_worktrees(repo: &Path) -> Result<(), GitError> {
    git(repo, &["worktree", "prune"]).await.map(drop)
}

/// Deletes `refs/heads/<branch>` when it exists; returns whether it did.
pub(crate) async fn delete_branch_if_exists(repo: &Path, branch: &str) -> Result<bool, GitError> {
    let full = format!("refs/heads/{branch}");
    let exists =
        crate::cmd::git_bool(repo, &["show-ref", "--verify", "--quiet", full.as_str()]).await?;
    if exists {
        git(repo, &["update-ref", "-d", full.as_str()]).await?;
    }
    Ok(exists)
}
