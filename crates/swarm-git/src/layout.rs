//! On-disk layout: `<root>/<repo-id>/<run-id>/{run-root, builders/<ticket>, merge-tmp}`, blind
//! exports under `<root>/blind-exports/<repo-id>/<run-id>/<id>` (outside the run dir, so denying
//! a blind judge reads of the run dir never hides its own export), and the `swarm/<run-id>`
//! branch name.

use std::path::{Path, PathBuf};

use swarm_core::ids::{RepoId, RunId};

use crate::error::GitError;

/// The run's integration worktree (branch `swarm/<run-id>`).
pub const RUN_ROOT_DIR: &str = "run-root";
/// Parent of per-ticket builder worktrees.
pub const BUILDERS_DIR: &str = "builders";
/// Top-level folder (beside the repo folders) holding every `.git`-free blind export.
pub const BLIND_EXPORTS_DIR: &str = "blind-exports";
/// `<root>/pr-babysit/<watcher-id>`: PR repair worktrees (never a repo dir, never GC'd).
pub const PR_BABYSIT_DIR: &str = "pr-babysit";
/// The detached worktree holding a speculative merge candidate.
pub const MERGE_TMP_DIR: &str = "merge-tmp";

/// Root folder holding every repo's run workspaces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceRoot {
    root: PathBuf,
}

impl WorkspaceRoot {
    /// `~/.swarm-runner/workspaces`.
    pub fn default_root() -> Result<Self, GitError> {
        let home = swarm_sandbox::platform::user_home_dir()
            .ok_or_else(|| GitError::InvalidPath("cannot resolve home directory".to_owned()))?;
        Ok(Self::from_path(
            home.join(".swarm-runner").join("workspaces"),
        ))
    }

    /// An explicit root (tests, custom Hub homes).
    pub fn from_path(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn path(&self) -> &Path {
        &self.root
    }

    /// `<root>/<repo-id>/`.
    pub fn repo_dir(&self, repo_id: &RepoId) -> PathBuf {
        self.root.join(repo_id.as_str())
    }

    /// `<root>/<repo-id>/<run-id>/`.
    pub fn run_dir(&self, repo_id: &RepoId, run_id: &RunId) -> PathBuf {
        self.repo_dir(repo_id).join(run_id.as_str())
    }

    /// `<root>/blind-exports/<repo-id>/<run-id>/`.
    pub fn blind_export_dir(&self, repo_id: &RepoId, run_id: &RunId) -> PathBuf {
        self.root
            .join(BLIND_EXPORTS_DIR)
            .join(repo_id.as_str())
            .join(run_id.as_str())
    }
}

/// `swarm/<run-id>`.
pub fn run_branch_name(run_id: &RunId) -> String {
    format!("swarm/{run_id}")
}

/// A stable [`RepoId`] for a checkout: its slugged folder name plus a 64-bit FNV-1a hash of the
/// canonical path, so two clones named alike never share workspaces.
pub fn repo_id_from_path(path: &Path) -> Result<RepoId, GitError> {
    let canonical = std::fs::canonicalize(path)?;
    let name = canonical
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let mut slug = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c);
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.truncate(40);
    let slug = slug.trim_end_matches('-');
    let slug = if slug.is_empty() { "repo" } else { slug };
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in canonical.to_string_lossy().bytes() {
        hash = (hash ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    RepoId::parse(&format!("{slug}-{hash:016x}"))
        .map_err(|e| GitError::InvalidPath(format!("{}: {e}", path.display())))
}
