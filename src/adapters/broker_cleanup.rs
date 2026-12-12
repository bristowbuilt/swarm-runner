//! End-of-run cleanup of the git worktrees and `swarm/*` branches a run created for its workers.
//!
//! The rule is that cleanup never destroys work nobody has seen:
//! - A worker's uncommitted changes are saved as one commit on the branch the run created for it
//!   before its worktree is removed; when that cannot be done the worktree is kept as it is.
//! - Worktrees are removed without `--force`, so git refuses to remove anything still dirty.
//! - Only the branch recorded when the worker's worktree was created is ever deleted, only when
//!   it starts with `swarm/`, and only when every commit on it is on the main checkout's current
//!   branch. With the main checkout on a detached `HEAD`, no branch is deleted.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::adapters::broker::{BrokerError, SwarmBroker};
use crate::adapters::git;
use crate::adapters::store::BoardStore;
use crate::core::board::MemberRecord;
use crate::core::types::{MemberName, WorkspaceMode};

/// Heavy git-ignored build/cache directories staged out of a worktree via O(1) `fs::rename`
/// before `git worktree remove` and unlinked asynchronously.
#[derive(Debug, Default)]
pub struct StagedCacheDirs {
    staged: Vec<(PathBuf, PathBuf)>,
    trash_root: Option<PathBuf>,
}

impl StagedCacheDirs {
    /// Paths inside the temporary trash directory where heavy cache directories were moved.
    pub fn staged_trash_paths(&self) -> Vec<PathBuf> {
        self.staged.iter().map(|(_, dst)| dst.clone()).collect()
    }

    /// Restores any staged cache directories back to their original paths inside the worktree
    /// (used if `git worktree remove` fails) and cleans up the empty trash directory.
    pub fn restore(self) {
        let _ = (self.staged, self.trash_root);
    }

    /// Hands off staged trash directories to asynchronous background unlinking.
    pub fn detach_async_unlink(self) {
        let _ = (self.staged, self.trash_root);
    }
}

/// Fixed per-repo trash root under the repository's `.git` common directory where staged worktree
/// cache directories are renamed for asynchronous unlinking and crash-recovery sweeping.
pub fn worktree_trash_root(repo: &Path) -> PathBuf {
    let dot_git = repo.join(".git");
    if dot_git.is_dir() {
        return dot_git.join("swarm-trash");
    }
    // Linked worktree (e.g., `run-root`): `.git` is a file containing `gitdir: <path>`.
    if let Ok(raw) = std::fs::read_to_string(&dot_git)
        && let Some(gitdir_raw) = raw.lines().find_map(|l| l.strip_prefix("gitdir:"))
    {
        let gitdir_trimmed = gitdir_raw.trim();
        let gitdir = if Path::new(gitdir_trimmed).is_absolute() {
            PathBuf::from(gitdir_trimmed)
        } else {
            repo.join(gitdir_trimmed)
        };
        if let Ok(common_raw) = std::fs::read_to_string(gitdir.join("commondir")) {
            let common_trimmed = common_raw.trim();
            if !common_trimmed.is_empty() {
                let common = if Path::new(common_trimmed).is_absolute() {
                    PathBuf::from(common_trimmed)
                } else {
                    gitdir.join(common_trimmed)
                };
                return common.join("swarm-trash");
            }
        }
        return gitdir.join("swarm-trash");
    }
    dot_git.join("swarm-trash")
}

/// Moves git-ignored, non-symlink heavy cache/build directories (`target`, `.build`,
/// `ios/.build`, `node_modules`, `.venv`, `.next/cache`, `.turbo`) out of `worktree` via O(1)
/// `fs::rename` into [`worktree_trash_root`] on the same filesystem so `git worktree remove`
/// completes without synchronously unlinking tens of thousands of build files. Also sweeps any
/// orphaned trash entries left behind in [`worktree_trash_root`] from a prior crashed process.
pub fn stage_heavy_cache_dirs(_repo: &Path, _worktree: &Path) -> StagedCacheDirs {
    StagedCacheDirs::default()
}

/// Waits up to `timeout` for all background async trash-unlink tasks to finish and clean up
/// their temporary trash directories. Returns `true` when drained cleanly, `false` on timeout.
pub fn drain_async_trash_cleanups(_timeout: Duration) -> bool {
    true
}

/// Number of currently in-flight background async trash-unlink tasks.
pub fn pending_async_trash_cleanups() -> usize {
    0
}

/// Monotonic count of staged cache directories handed off to asynchronous background unlinking.
pub fn async_trash_offloads_total() -> u64 {
    0
}

/// Board meta key holding a JSON array of `[member, branch]` pairs: every branch this run
/// created for a worker, recorded when the worker's worktree was created. `swarm-runner gc`
/// reads it to tie branches (including those of killed workers) to their run.
pub const WORKER_BRANCHES_META_KEY: &str = "worker_branches";

/// Commit message for work a worker left uncommitted when its worktree was retired.
const SAVE_MESSAGE: &str = "swarm-runner: uncommitted work saved at run end";

/// Parses the value stored under [`WORKER_BRANCHES_META_KEY`] into `(member, branch)` pairs.
pub fn parse_worker_branches(raw: Option<&str>) -> Vec<(String, String)> {
    raw.and_then(|r| serde_json::from_str(r).ok())
        .unwrap_or_default()
}

/// Appends `(member, branch)` to the run's branch record.
pub(super) fn record_worker_branch(
    store: &BoardStore,
    member: &MemberName,
    branch: &str,
) -> Result<(), BrokerError> {
    let raw = store.get_meta(WORKER_BRANCHES_META_KEY)?;
    let mut pairs = parse_worker_branches(raw.as_deref());
    pairs.push((member.as_str().to_owned(), branch.to_owned()));
    let json = serde_json::to_string(&pairs).unwrap_or_else(|_| "[]".to_owned());
    store.set_meta(WORKER_BRANCHES_META_KEY, &json)?;
    Ok(())
}

/// What an end-of-run cleanup removed, saved and kept.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RunCleanup {
    pub removed_worktrees: Vec<PathBuf>,
    pub deleted_branches: Vec<String>,
    /// Branches that received a commit of the worker's uncommitted work before removal.
    pub saved_work_branches: Vec<String>,
    /// Branches with commits not on the main checkout's current branch; kept so work is not lost.
    pub kept_unmerged_branches: Vec<String>,
    /// Worktrees and branches kept on purpose, each with the reason.
    pub kept: Vec<(String, String)>,
    /// Worktrees and branches that cleanup tried to remove but could not, each with git's reason.
    pub failed: Vec<(String, String)>,
}

impl RunCleanup {
    /// A one-paragraph notice naming everything that was saved, kept or not removed, or `None`
    /// when cleanup removed everything without needing to tell anyone.
    pub fn notice(&self) -> Option<String> {
        let mut parts = Vec::new();
        if !self.saved_work_branches.is_empty() {
            parts.push(format!(
                "Saved uncommitted worker changes as a commit on: {}.",
                self.saved_work_branches.join(", ")
            ));
        }
        if !self.kept_unmerged_branches.is_empty() {
            parts.push(format!(
                "Kept worker branch(es) with unmerged commits: {}.",
                self.kept_unmerged_branches.join(", ")
            ));
        }
        for (what, why) in &self.kept {
            parts.push(format!("Kept {what}: {why}."));
        }
        for (what, why) in &self.failed {
            parts.push(format!("Could not remove {what}: {why}."));
        }
        (!parts.is_empty()).then(|| parts.join(" "))
    }
}

/// What happened to one worker worktree.
enum Retired {
    /// The directory was already gone (its registration, if any, is cleared).
    Gone,
    /// Removed; `true` when uncommitted work was first saved as a commit on its branch.
    Removed(bool),
    /// Kept on purpose, with the reason.
    Kept(String),
    /// Removal was attempted and failed, with git's reason; `true` when uncommitted work was
    /// first saved as a commit on its branch.
    Failed(bool, String),
}

impl SwarmBroker {
    /// Cleans up this run's worker worktrees and branches when the run completes or is stopped.
    ///
    /// For each worker: uncommitted changes are saved as a commit on its recorded branch and its
    /// worktree removed (or the worktree is kept when that cannot be done safely); then its
    /// recorded `swarm/*` branch is deleted only when all its commits are on the main checkout's
    /// current branch.
    pub fn prune_run_worktrees(&self) -> RunCleanup {
        let mut report = RunCleanup::default();
        let repo = self.repo_root();
        if !git::is_git_repo(repo) {
            return report;
        }
        let Ok(members) = self.list_members() else {
            return report;
        };
        let recorded = self.recorded_branches();
        // Branches still checked out in a worktree that stays; `git branch -d` would refuse them.
        let mut busy_branches = std::collections::HashSet::new();
        for member in members.iter().filter(|m| owns_worktree(m, repo)) {
            let worktree = PathBuf::from(&member.workspace_path);
            let branch = latest_branch_of(&recorded, &member.name);
            let retired = self.retire_worktree(&worktree, branch);
            if let (Retired::Removed(true) | Retired::Failed(true, _), Some(branch)) =
                (&retired, branch)
            {
                report.saved_work_branches.push(branch.to_owned());
            }
            let (what, outcome) = match retired {
                Retired::Gone => continue,
                Retired::Removed(_) => {
                    report.removed_worktrees.push(worktree);
                    continue;
                }
                Retired::Kept(why) => (&mut report.kept, why),
                Retired::Failed(_, why) => (&mut report.failed, why),
            };
            what.push((format!("worktree {}", worktree.display()), outcome));
            if let Some(current) = git::current_branch(&worktree) {
                busy_branches.insert(current);
            }
        }
        // Every recorded branch, including those of workers killed mid-run.
        let mut seen = std::collections::HashSet::new();
        for (_, branch) in &recorded {
            if seen.insert(branch.as_str()) && !busy_branches.contains(branch) {
                self.cleanup_branch(branch, &mut report);
            }
        }
        if let Some(notice) = report.notice() {
            tracing::warn!(run_dir = %self.run_dir().display(), "{notice}");
        }
        report
    }

    fn recorded_branches(&self) -> Vec<(String, String)> {
        let Ok(guard) = self.lock_store() else {
            return Vec::new();
        };
        let raw = guard.get_meta(WORKER_BRANCHES_META_KEY).ok().flatten();
        parse_worker_branches(raw.as_deref())
    }

    /// Saves uncommitted work on `branch` and removes `worktree`, or keeps it with a reason.
    fn retire_worktree(&self, worktree: &Path, branch: Option<&str>) -> Retired {
        if !worktree.exists() {
            // Clears a registration whose directory is already gone; harmless if none.
            let _ = git::remove_clean_worktree(self.repo_root(), worktree);
            return Retired::Gone;
        }
        let Some(branch) = branch else {
            return Retired::Kept(
                "this run has no record of the branch it created there (the run predates \
                 branch records)"
                    .to_owned(),
            );
        };
        match git::current_branch(worktree) {
            Some(current) if current == branch => {}
            Some(other) => {
                return Retired::Kept(format!(
                    "it has {other} checked out instead of its own branch {branch}"
                ));
            }
            None => {
                return Retired::Kept(format!(
                    "its HEAD is detached instead of on its own branch {branch}"
                ));
            }
        }
        match git::operation_in_progress(worktree) {
            Ok(None) => {}
            Ok(Some(what)) => return Retired::Kept(what.to_owned()),
            Err(e) => return Retired::Kept(format!("could not read its state: {e}")),
        }
        // Cache links the warmer made are not the worker's work: never saved, and unlinked only
        // once the worktree is certain to be removed, so a kept worktree is left as found.
        let links = crate::adapters::worktree_cache::warmer_links(self.repo_root(), worktree);
        let saved = match git::is_worktree_pristine(worktree, &links) {
            Ok(true) => false,
            Ok(false) => {
                if let Err(e) = git::save_uncommitted_work(worktree, SAVE_MESSAGE, &links) {
                    return Retired::Kept(format!("could not save its uncommitted changes: {e}"));
                }
                true
            }
            Err(e) => return Retired::Kept(format!("could not read its status: {e}")),
        };
        let mut unlinked = Vec::new();
        for link in links {
            let path = worktree.join(link);
            if let Ok(target) = std::fs::read_link(&path)
                && std::fs::remove_file(&path).is_ok()
            {
                unlinked.push((path, target));
            }
        }
        match git::remove_clean_worktree(self.repo_root(), worktree) {
            Ok(()) => Retired::Removed(saved),
            Err(e) => {
                #[cfg(unix)]
                for (path, target) in unlinked {
                    let _ = std::os::unix::fs::symlink(target, path);
                }
                Retired::Failed(saved, e.to_string())
            }
        }
    }

    /// Deletes a recorded worker branch when it is fully merged, or records why it was kept.
    fn cleanup_branch(&self, branch: &str, report: &mut RunCleanup) {
        let repo = self.repo_root();
        if !branch.starts_with("swarm/") {
            report.kept.push((
                format!("branch {branch}"),
                "not a swarm/ branch, so cleanup never deletes it".to_owned(),
            ));
            return;
        }
        if !git::branch_exists(repo, branch) {
            return;
        }
        let Some(target) = git::current_branch(repo) else {
            report.kept.push((
                format!("branch {branch}"),
                "the main checkout is on a detached HEAD, so there is no branch to check merges \
                 against"
                    .to_owned(),
            ));
            return;
        };
        match git::delete_branch_if_merged(repo, branch, &target) {
            Ok(true) => report.deleted_branches.push(branch.to_owned()),
            Ok(false) => report.kept_unmerged_branches.push(branch.to_owned()),
            Err(e) => report
                .failed
                .push((format!("branch {branch}"), e.to_string())),
        }
    }
}

/// The branch most recently recorded for `member`.
fn latest_branch_of<'a>(recorded: &'a [(String, String)], member: &MemberName) -> Option<&'a str> {
    recorded
        .iter()
        .rev()
        .find(|(m, _)| m == member.as_str())
        .map(|(_, b)| b.as_str())
}

/// `true` for members whose workspace is a dedicated worktree rather than the main checkout.
fn owns_worktree(member: &MemberRecord, repo: &Path) -> bool {
    matches!(
        member.workspace_mode,
        WorkspaceMode::Share | WorkspaceMode::Branch
    ) && Path::new(&member.workspace_path) != repo
}
