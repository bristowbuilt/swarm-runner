//! Per-run isolated worktrees: `run-root` on `swarm/<run-id>`, detached ticket builders, and the
//! per-run merge lock that serializes the merge train of one run only.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use swarm_core::ids::{CommitSha, RepoId, RunId, TicketId};
use tokio::sync::Mutex;

use crate::cache::warm_check_worktree_caches;
use crate::cmd::{SWARM_IDENTITY, git, remove_path, utf8};
use crate::error::GitError;
use crate::layout::{BUILDERS_DIR, MERGE_TMP_DIR, RUN_ROOT_DIR, WorkspaceRoot, run_branch_name};
use crate::tree::{is_ancestor, is_work_tree, rev_parse};
use crate::trusted::WorktreeGit;
use crate::workspace_cleanup::{
    BUILD_DIR_EXCLUDES, remove_sibling_caches, remove_sibling_caches_blocking,
    swift_scratch_dir_for_check_worktree,
};

/// The workspaces of one run on one repository.
///
/// Keep exactly one instance per run (share it behind an `Arc`): the merge lock lives here, not
/// in a global, so concurrent runs on the same repository never wait on each other.
#[derive(Debug)]
pub struct RunWorkspaces {
    pub(crate) repo_path: PathBuf,
    pub(crate) run_dir: PathBuf,
    pub(crate) run_root: PathBuf,
    pub(crate) blind_root: PathBuf,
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
        let _serialized = WORKTREE_ADD.lock().await;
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
        // Through the registered admin dir only: `run-root/.git` itself is never trusted.
        let wt = WorktreeGit::resolve(&ws.repo_path, &ws.run_root).await?;
        let branch = wt
            .run(&["symbolic-ref", "--quiet", "--short", "HEAD"], &[])
            .await;
        if !branch.is_ok_and(|b| b.trim() == ws.run_branch) {
            return Err(GitError::InvalidRef(format!(
                "{} is not on {}",
                ws.run_root.display(),
                ws.run_branch
            )));
        }
        let head = ws.run_head().await?;
        if !is_ancestor(&ws.repo_path, &ws.base_sha, &head).await? {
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
            blind_root: layout.blind_export_dir(repo_id, run_id),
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

    /// `<workspaces root>/blind-exports/<repo-id>/<run-id>`, outside [`Self::run_dir`].
    pub fn blind_export_root(&self) -> PathBuf {
        self.blind_root.clone()
    }

    /// The `swarm/<run-id>` tip, read from the owner's repository (not from `run-root`).
    pub(crate) async fn run_head(&self) -> Result<CommitSha, GitError> {
        rev_parse(&self.repo_path, &format!("refs/heads/{}", self.run_branch)).await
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

    /// Removes `builders/<ticket-id>` and its sibling `.target` / `.swift-build` caches
    /// (uncommitted work in it is discarded).
    pub async fn remove_ticket_worktree(&self, ticket_id: &TicketId) -> Result<(), GitError> {
        let path = self.builders_dir().join(ticket_id.as_str());
        let removed = remove_worktree(&self.repo_path, &path).await;
        remove_sibling_caches(&path).await?;
        removed
    }

    /// Stages and commits everything in the builder worktree `worktree_path` from the hub, via
    /// the trusted admin dir (agents keep `<worktree>/.git` and the index read-only). Author is
    /// `author_name <author_email>`, committer is `swarm-runner`; hooks and signing are off. A
    /// merge left by [`Self::retarget_ticket_worktree`] is concluded as a merge commit. Fails
    /// with [`GitError::InvalidRef`] when there is nothing to commit.
    pub async fn commit_worktree(
        &self,
        worktree_path: &Path,
        author_name: &str,
        author_email: &str,
        message: &str,
    ) -> Result<CommitSha, GitError> {
        let wt = self.builder_git(worktree_path).await?;
        let mut add = vec!["add", "-A", "--", "."];
        add.extend(BUILD_DIR_EXCLUDES);
        wt.run(&add, &[]).await?;
        let staged = wt
            .output(&["diff", "--cached", "--quiet", "--no-ext-diff"], &[])
            .await?;
        let merging = wt
            .output(&["rev-parse", "--verify", "--quiet", "MERGE_HEAD"], &[])
            .await?
            .status
            .success();
        if staged.status.success() && !merging {
            return Err(GitError::InvalidRef(format!(
                "nothing to commit in {}",
                worktree_path.display()
            )));
        }
        let mut env: Vec<(&str, &str)> = vec![
            ("GIT_AUTHOR_NAME", author_name),
            ("GIT_AUTHOR_EMAIL", author_email),
        ];
        env.extend(
            SWARM_IDENTITY
                .iter()
                .filter(|(k, _)| k.starts_with("GIT_COMMITTER")),
        );
        let args = [
            "commit",
            "--quiet",
            "--no-verify",
            "--no-gpg-sign",
            "--no-edit",
            "-m",
            message,
        ];
        wt.run(&args, &env).await?;
        wt.head().await
    }

    /// Conflict recovery: merges `new_base_sha` (usually the current `run-root` head) into the
    /// clean ticket worktree without committing. A clean merge is staged; a conflict leaves
    /// markers for the builder to resolve. Either way the next [`Self::commit_worktree`] records
    /// the merge commit, so the ticket head then descends from `new_base_sha`.
    pub async fn retarget_ticket_worktree(
        &self,
        ticket_id: &TicketId,
        new_base_sha: &CommitSha,
    ) -> Result<PathBuf, GitError> {
        let path = self.builders_dir().join(ticket_id.as_str());
        let wt = self.builder_git(&path).await?;
        let base = rev_parse(&self.repo_path, new_base_sha.as_str()).await?;
        if wt.dirty().await? {
            return Err(GitError::DirtyWorktree(format!(
                "commit or discard changes in {} before retargeting",
                path.display()
            )));
        }
        let args = [
            "-c",
            "merge.autoStash=false",
            "merge",
            "--no-ff",
            "--no-commit",
            "--no-edit",
            base.as_str(),
        ];
        let out = wt.output(&args, SWARM_IDENTITY).await?;
        match out.status.code() {
            Some(0 | 1) => Ok(path),
            _ => Err(crate::cmd::failure(&args, &out)),
        }
    }

    /// The trusted git handle of a worktree directly under this run's `builders/`.
    async fn builder_git(&self, worktree_path: &Path) -> Result<WorktreeGit, GitError> {
        let wt = WorktreeGit::resolve(&self.repo_path, worktree_path).await?;
        let builders = tokio::fs::canonicalize(self.builders_dir())
            .await
            .map(swarm_sandbox::win::strip_verbatim_prefix)?;
        if wt.path().parent() != Some(builders.as_path()) {
            return Err(GitError::InvalidPath(format!(
                "{} is not a builder worktree of {}",
                worktree_path.display(),
                self.run_branch
            )));
        }
        Ok(wt)
    }

    /// Prepares a fresh isolated `CARGO_TARGET_DIR` owned exclusively by `worktree`
    /// (`<worktree>.target`), so concurrent or sequential checks never share Cargo build output.
    pub async fn prepare_check_target_dir(&self, worktree: &Path) -> Result<PathBuf, GitError> {
        let target_dir = target_dir_for_check_worktree(worktree);
        let seed = self.run_dir.join(CHECK_DEP_SEED_DIR);
        let _ = crate::cache::warm_check_target_dir(&self.repo_path, &target_dir, &seed).await;
        tokio::fs::create_dir_all(&target_dir).await?;
        Ok(target_dir)
    }

    /// Creates a throwaway detached worktree at `commit` under `<run_dir>/checks/` so checks
    /// never leave untracked files, lock files or caches in `run-root` or `builders/<ticket>`.
    pub async fn create_check_worktree(
        &self,
        tag: &str,
        commit: &CommitSha,
    ) -> Result<CheckWorktree, GitError> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let safe_tag: String = tag
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let checks_dir = self.run_dir.join("checks");
        tokio::fs::create_dir_all(&checks_dir).await?;
        let path = checks_dir.join(format!(
            "{safe_tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        add_detached_worktree(&self.repo_path, &path, commit).await?;
        let _ = warm_check_worktree_caches(&self.repo_path, &path).await;
        let target_dir = target_dir_for_check_worktree(&path);
        let swift_scratch_dir = swift_scratch_dir_for_check_worktree(&path);
        Ok(CheckWorktree {
            repo_path: self.repo_path.clone(),
            path,
            target_dir,
            swift_scratch_dir,
            seed_dir: self.run_dir.join(CHECK_DEP_SEED_DIR),
            armed: true,
        })
    }

    /// Removes every throwaway check worktree under `<run_dir>/checks`, any leftover
    /// `merge-tmp.target` directory, and prunes stale git worktree registrations. Call only once
    /// no check task of this run is still running.
    pub async fn cleanup_check_worktrees(&self) -> Result<(), GitError> {
        remove_path(&self.run_dir.join("checks")).await?;
        remove_path(&self.run_dir.join(CHECK_DEP_SEED_DIR)).await?;
        remove_path(&target_dir_for_check_worktree(
            &self.run_dir.join(MERGE_TMP_DIR),
        ))
        .await?;
        remove_path(&swift_scratch_dir_for_check_worktree(
            &self.run_dir.join(MERGE_TMP_DIR),
        ))
        .await?;
        prune_worktrees(&self.repo_path).await
    }

    /// Prunes git worktree registrations whose throwaway check directories are already gone
    /// (safe alongside other still-running checks).
    pub async fn prune_check_worktrees(&self) -> Result<(), GitError> {
        prune_worktrees(&self.repo_path).await
    }

    /// Removes every workspace of the run, the `swarm/<run-id>` branch and the run directory.
    pub async fn remove_run_workspaces(self) -> Result<(), GitError> {
        let _guard = self.merge_lock.lock().await;
        remove_path(&self.blind_root).await?;
        remove_path(&self.run_dir).await?;
        prune_worktrees(&self.repo_path).await?;
        delete_branch_if_exists(&self.repo_path, &self.run_branch).await?;
        Ok(())
    }
}

const CHECK_DEP_SEED_DIR: &str = "check-dep-seed";

/// Sibling `CARGO_TARGET_DIR` path for one isolated check worktree (`<worktree>.target`).
pub fn target_dir_for_check_worktree(worktree: &Path) -> PathBuf {
    let mut os = worktree.as_os_str().to_os_string();
    os.push(".target");
    PathBuf::from(os)
}

/// A throwaway detached worktree created for one check pass; removed (along with its isolated
/// Cargo target dir) on [`Self::cleanup`] or drop so check side effects never leak across checks
/// or touch `run-root` or builder worktrees.
#[derive(Debug)]
pub struct CheckWorktree {
    repo_path: PathBuf,
    path: PathBuf,
    target_dir: PathBuf,
    swift_scratch_dir: PathBuf,
    seed_dir: PathBuf,
    armed: bool,
}

impl CheckWorktree {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn target_dir(&self) -> &Path {
        &self.target_dir
    }

    pub fn swift_scratch_dir(&self) -> &Path {
        &self.swift_scratch_dir
    }

    /// Removes the isolated target and `SwiftPM` scratch directories, the worktree directory, and its git registration.
    pub async fn cleanup(mut self) -> Result<(), GitError> {
        self.armed = false;
        let promoted =
            crate::cache::promote_check_dep_seed(&self.repo_path, &self.target_dir, &self.seed_dir)
                .await
                .unwrap_or(false);
        if !promoted {
            remove_path(&self.target_dir).await?;
        }
        remove_path(&self.swift_scratch_dir).await?;
        remove_worktree(&self.repo_path, &self.path).await
    }
}

impl Drop for CheckWorktree {
    fn drop(&mut self) {
        if self.armed {
            remove_sibling_caches_blocking(&self.path);
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

/// `git worktree add` and `git worktree prune` race on `.git/worktrees` when run concurrently
/// (two adds of same-named dirs, or a prune while an add is registering). Serialize both
/// process-wide.
// ponytail: one global lock; key it by repo if worktree creation ever becomes a bottleneck.
static WORKTREE_ADD: Mutex<()> = Mutex::const_new(());

/// Serializes `.git/worktrees` mutations and listings (`add`, `remove`, `prune`, `list`).
pub(crate) async fn lock_worktrees() -> tokio::sync::MutexGuard<'static, ()> {
    WORKTREE_ADD.lock().await
}

/// `git worktree add --detach <path> <commit>`.
pub(crate) async fn add_detached_worktree(
    repo: &Path,
    path: &Path,
    commit: &CommitSha,
) -> Result<(), GitError> {
    let args = ["worktree", "add", "--detach", utf8(path)?, commit.as_str()];
    let _serialized = WORKTREE_ADD.lock().await;
    git(repo, &args).await.map(drop)
}

/// Deletes a worktree's directory, then drops its stale registration.
pub(crate) async fn remove_worktree(repo: &Path, path: &Path) -> Result<(), GitError> {
    remove_path(path).await?;
    prune_worktrees(repo).await
}

/// `git worktree prune`: forgets registrations whose directory is gone. Serialized with
/// `git worktree add` so prune and add never race on `.git/worktrees`.
pub(crate) async fn prune_worktrees(repo: &Path) -> Result<(), GitError> {
    let _serialized = WORKTREE_ADD.lock().await;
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
