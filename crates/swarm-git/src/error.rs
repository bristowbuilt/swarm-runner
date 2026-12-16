//! Error type for every `swarm-git` operation.

use std::path::PathBuf;

/// Failure of a git command or a workspace invariant.
#[derive(Debug, thiserror::Error)]
pub enum GitError {
    /// `git` exited unsuccessfully (or was killed by a signal when `status` is `None`).
    #[error("git {} failed (status {status:?}): {stderr}", args.join(" "))]
    CommandFailed {
        args: Vec<String>,
        status: Option<i32>,
        stderr: String,
    },
    /// The path is not inside a git work tree.
    #[error("not a git repository: {}", .0.display())]
    NotARepo(PathBuf),
    /// The owner's checkout has uncommitted, untracked or in-progress changes.
    #[error("dirty worktree: {0}")]
    DirtyWorktree(String),
    /// A merge could not be completed cleanly; nothing was changed.
    #[error("merge conflict: {0}")]
    Conflict(String),
    /// A revision or branch name is missing, malformed or in an unexpected state.
    #[error("invalid ref: {0}")]
    InvalidRef(String),
    /// A path or identifier is malformed, non-UTF-8, or in an unexpected state.
    #[error("invalid path: {0}")]
    InvalidPath(String),
    /// Process lookup or management failed.
    #[error(transparent)]
    Sandbox(#[from] swarm_sandbox::SandboxError),
    /// Filesystem or process I/O failure.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
