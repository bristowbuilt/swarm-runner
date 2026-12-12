//! End-of-run cleanup of the git worktrees and `swarm/*` branches a run created for its workers.
//!
//! The rule is that cleanup never destroys work nobody has seen:
//! - A worker's uncommitted changes are saved as one commit on the branch the run created for it
//!   before its worktree is removed; when that cannot be done the worktree is kept as it is.
//! - Worktrees are removed without `--force`, so git refuses to remove anything still dirty.
//! - Only the branch recorded when the worker's worktree was created is ever deleted, only when
//!   it starts with `swarm/`, and only when every commit on it is on the main checkout's current
//!   branch. With the main checkout on a detached `HEAD`, no branch is deleted.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::adapters::broker::{BrokerError, SwarmBroker};
use crate::adapters::git;
use crate::adapters::platform::{background_std_command, canonicalize};
use crate::adapters::store::BoardStore;
use crate::adapters::worktree_cache;
use crate::core::board::MemberRecord;
use crate::core::types::{MemberName, WorkspaceMode};

static ASYNC_TRASH_OFFLOADS: AtomicU64 = AtomicU64::new(0);
static TRASH_BATCH_SEQ: AtomicU64 = AtomicU64::new(0);
static ASYNC_TRASH_TRACKER: OnceLock<AsyncTrashTracker> = OnceLock::new();

#[derive(Default)]
struct TrashTrackerState {
    pending: usize,
    active_batches: HashSet<PathBuf>,
}

#[derive(Default)]
struct AsyncTrashTracker {
    state: Mutex<TrashTrackerState>,
    drained: Condvar,
}

fn trash_tracker() -> &'static AsyncTrashTracker {
    ASYNC_TRASH_TRACKER.get_or_init(AsyncTrashTracker::default)
}

fn batch_key(path: &Path) -> PathBuf {
    if let Ok(canon) = canonicalize(path) {
        return canon;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(canon_parent) = canonicalize(parent)
    {
        return canon_parent.join(name);
    }
    normalize_lexical(path)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn try_remove_empty_trash_root(state: &TrashTrackerState, trash_root: &Path) {
    let root_key = batch_key(trash_root);
    let has_active_under_root = state
        .active_batches
        .iter()
        .any(|p| p.starts_with(&root_key) || p.starts_with(trash_root));
    if !has_active_under_root {
        let _ = std::fs::remove_dir(trash_root);
    }
}

fn remove_trash_path(path: &Path) {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() && !meta.file_type().is_symlink() => {
            let _ = std::fs::remove_dir_all(path);
        }
        Ok(_) => {
            let _ = std::fs::remove_file(path);
        }
        Err(_) => {}
    }
}

fn finish_unlink_paths(entries: &[(PathBuf, PathBuf)], trash_root: &Path) {
    for (path, _) in entries {
        remove_trash_path(path);
    }
    let tracker = trash_tracker();
    if let Ok(mut state) = tracker.state.lock() {
        for (_, key) in entries {
            state.active_batches.remove(key);
        }
        try_remove_empty_trash_root(&state, trash_root);
        state.pending = state.pending.saturating_sub(1);
        if state.pending == 0 {
            tracker.drained.notify_all();
        }
    }
}

fn spawn_async_unlink_paths(entries: Vec<(PathBuf, PathBuf)>, trash_root: PathBuf) {
    let payload = std::sync::Arc::new(Mutex::new(Some((entries, trash_root))));
    let thread_payload = std::sync::Arc::clone(&payload);
    if std::thread::Builder::new()
        .name("swarm-trash-unlink".to_owned())
        .spawn(move || {
            if let Ok(mut guard) = thread_payload.lock()
                && let Some((entries, trash_root)) = guard.take()
            {
                drop(guard);
                finish_unlink_paths(&entries, &trash_root);
            }
        })
        .is_err()
    {
        tracing::warn!("failed to spawn swarm-trash-unlink thread; falling back to inline cleanup");
        if let Ok(mut guard) = payload.lock()
            && let Some((entries, trash_root)) = guard.take()
        {
            drop(guard);
            finish_unlink_paths(&entries, &trash_root);
        }
    }
}

fn sweep_orphaned_trash_entries(trash_root: &Path) {
    if !trash_root.is_dir() {
        return;
    }
    let tracker = trash_tracker();
    let orphans: Vec<(PathBuf, PathBuf)> = {
        let Ok(mut state) = tracker.state.lock() else {
            return;
        };
        let Ok(read_dir) = std::fs::read_dir(trash_root) else {
            return;
        };
        let mut found = Vec::new();
        for entry in read_dir.flatten() {
            let path = entry.path();
            let key = batch_key(&path);
            if !state.active_batches.contains(&key) {
                state.active_batches.insert(key.clone());
                found.push((path, key));
            }
        }
        if found.is_empty() {
            try_remove_empty_trash_root(&state, trash_root);
            return;
        }
        state.pending = state.pending.saturating_add(1);
        found
    };
    spawn_async_unlink_paths(orphans, trash_root.to_path_buf());
}

fn filter_safe_ignored_cache_dirs(
    worktree: &Path,
    candidates: &[&'static str],
) -> Vec<&'static str> {
    let Ok(ignore_out) = background_std_command("git")
        .arg("-C")
        .arg(worktree)
        .args(["check-ignore", "--"])
        .args(candidates)
        .output()
    else {
        return Vec::new();
    };
    // `git check-ignore` exits 0 when at least one path is ignored and 1 when none are ignored;
    // any other exit code indicates a git error, so fail safe and skip staging.
    if !ignore_out.status.success() && ignore_out.status.code() != Some(1) {
        return Vec::new();
    }
    let ignored_set: HashSet<String> = String::from_utf8_lossy(&ignore_out.stdout)
        .lines()
        .map(|s| s.trim().replace('\\', "/").trim_end_matches('/').to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    let ignored: Vec<&'static str> = candidates
        .iter()
        .copied()
        .filter(|&rel| ignored_set.contains(rel))
        .collect();
    if ignored.is_empty() {
        return Vec::new();
    }

    // Never stage any directory containing git-tracked files (e.g., force-added under an ignored dir).
    let tracked_out = match background_std_command("git")
        .arg("-C")
        .arg(worktree)
        .args(["ls-files", "-z", "--"])
        .args(&ignored)
        .output()
    {
        Ok(out) if out.status.success() => out,
        _ => return Vec::new(),
    };
    let tracked_paths: Vec<String> = String::from_utf8_lossy(&tracked_out.stdout)
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(|s| s.replace('\\', "/"))
        .collect();

    ignored
        .into_iter()
        .filter(|&rel| {
            let prefix = format!("{rel}/");
            !tracked_paths
                .iter()
                .any(|p| p == rel || p.starts_with(&prefix))
        })
        .collect()
}

/// Heavy git-ignored build/cache directories staged out of a worktree via O(1) `fs::rename`
/// before `git worktree remove` and unlinked asynchronously.
#[derive(Debug, Default)]
pub struct StagedCacheDirs {
    staged: Vec<(PathBuf, PathBuf)>,
    batch_dir: Option<PathBuf>,
    batch_key: Option<PathBuf>,
    trash_root: Option<PathBuf>,
}

impl StagedCacheDirs {
    /// Paths inside the temporary trash directory where heavy cache directories were moved.
    pub fn staged_trash_paths(&self) -> Vec<PathBuf> {
        self.staged.iter().map(|(_, dst)| dst.clone()).collect()
    }

    fn restore_in_place(&mut self) {
        for (orig, dst) in self.staged.drain(..) {
            if let Some(parent) = orig.parent()
                && !parent.exists()
            {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::rename(&dst, &orig);
        }
        if let Some(batch_dir) = self.batch_dir.take() {
            let _ = std::fs::remove_dir_all(&batch_dir);
        }
        let key = self.batch_key.take();
        let root = self.trash_root.take();
        if key.is_some() || root.is_some() {
            let tracker = trash_tracker();
            if let Ok(mut state) = tracker.state.lock() {
                if let Some(k) = key {
                    state.active_batches.remove(&k);
                }
                if let Some(r) = root {
                    try_remove_empty_trash_root(&state, &r);
                }
            }
        }
    }

    /// Restores any staged cache directories back to their original paths inside the worktree
    /// (used if `git worktree remove` fails) and cleans up the empty trash directory.
    pub fn restore(mut self) {
        self.restore_in_place();
    }

    /// Hands off staged trash directories to asynchronous background unlinking.
    pub fn detach_async_unlink(mut self) {
        let count = self.staged.len() as u64;
        self.staged.clear();
        let (Some(batch_dir), Some(key), Some(trash_root)) = (
            self.batch_dir.take(),
            self.batch_key.take(),
            self.trash_root.take(),
        ) else {
            return;
        };
        if count == 0 {
            let _ = std::fs::remove_dir_all(&batch_dir);
            let tracker = trash_tracker();
            if let Ok(mut state) = tracker.state.lock() {
                state.active_batches.remove(&key);
                try_remove_empty_trash_root(&state, &trash_root);
            }
            return;
        }
        ASYNC_TRASH_OFFLOADS.fetch_add(count, Ordering::SeqCst);
        let tracker = trash_tracker();
        if let Ok(mut state) = tracker.state.lock() {
            state.pending = state.pending.saturating_add(1);
        }
        spawn_async_unlink_paths(vec![(batch_dir, key)], trash_root);
    }
}

impl Drop for StagedCacheDirs {
    fn drop(&mut self) {
        if !self.staged.is_empty() || self.batch_dir.is_some() {
            self.restore_in_place();
        }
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
            normalize_lexical(&repo.join(gitdir_trimmed))
        };
        if let Ok(common_raw) = std::fs::read_to_string(gitdir.join("commondir")) {
            let common_trimmed = common_raw.trim();
            if !common_trimmed.is_empty() {
                let common = if Path::new(common_trimmed).is_absolute() {
                    PathBuf::from(common_trimmed)
                } else {
                    normalize_lexical(&gitdir.join(common_trimmed))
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
pub fn stage_heavy_cache_dirs(repo: &Path, worktree: &Path) -> StagedCacheDirs {
    let trash_root = worktree_trash_root(repo);
    sweep_orphaned_trash_entries(&trash_root);

    let existing: Vec<&'static str> = worktree_cache::WARM_CACHE_PATHS
        .iter()
        .copied()
        .filter(|rel| {
            std::fs::symlink_metadata(worktree.join(rel))
                .is_ok_and(|meta| meta.file_type().is_dir() && !meta.file_type().is_symlink())
        })
        .collect();
    if existing.is_empty() {
        return StagedCacheDirs::default();
    }

    let safe_dirs = filter_safe_ignored_cache_dirs(worktree, &existing);
    if safe_dirs.is_empty() {
        return StagedCacheDirs::default();
    }

    let seq = TRASH_BATCH_SEQ.fetch_add(1, Ordering::Relaxed);
    let batch_dir = trash_root.join(format!("batch-{}-{seq}", std::process::id()));
    let key = {
        let tracker = trash_tracker();
        let Ok(mut state) = tracker.state.lock() else {
            return StagedCacheDirs::default();
        };
        if std::fs::create_dir_all(&batch_dir).is_err() {
            return StagedCacheDirs::default();
        }
        let k = batch_key(&batch_dir);
        state.active_batches.insert(k.clone());
        k
    };

    let mut staged = Vec::with_capacity(safe_dirs.len());
    for rel in safe_dirs {
        let src = worktree.join(rel);
        let dst = batch_dir.join(rel.replace('/', "__"));
        if std::fs::rename(&src, &dst).is_ok() {
            staged.push((src, dst));
        }
    }

    if staged.is_empty() {
        let _ = std::fs::remove_dir_all(&batch_dir);
        let tracker = trash_tracker();
        if let Ok(mut state) = tracker.state.lock() {
            state.active_batches.remove(&key);
            try_remove_empty_trash_root(&state, &trash_root);
        }
        return StagedCacheDirs::default();
    }

    StagedCacheDirs {
        staged,
        batch_dir: Some(batch_dir),
        batch_key: Some(key),
        trash_root: Some(trash_root),
    }
}

/// Waits up to `timeout` for all background async trash-unlink tasks to finish and clean up
/// their temporary trash directories. Returns `true` when drained cleanly, `false` on timeout.
pub fn drain_async_trash_cleanups(timeout: Duration) -> bool {
    let tracker = trash_tracker();
    let Ok(mut state) = tracker.state.lock() else {
        return false;
    };
    let deadline = Instant::now() + timeout;
    while state.pending > 0 {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return false;
        };
        if remaining.is_zero() {
            return false;
        }
        let Ok((guard, wait_res)) = tracker.drained.wait_timeout(state, remaining) else {
            return false;
        };
        state = guard;
        if wait_res.timed_out() && state.pending > 0 {
            return false;
        }
    }
    true
}

/// Number of currently in-flight background async trash-unlink tasks.
pub fn pending_async_trash_cleanups() -> usize {
    trash_tracker()
        .state
        .lock()
        .map_or(0, |state| state.pending)
}

/// Monotonic count of staged cache directories handed off to asynchronous background unlinking.
pub fn async_trash_offloads_total() -> u64 {
    ASYNC_TRASH_OFFLOADS.load(Ordering::SeqCst)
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
        let staged = stage_heavy_cache_dirs(self.repo_root(), worktree);
        match git::remove_clean_worktree(self.repo_root(), worktree) {
            Ok(()) => {
                staged.detach_async_unlink();
                Retired::Removed(saved)
            }
            Err(e) => {
                staged.restore();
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
