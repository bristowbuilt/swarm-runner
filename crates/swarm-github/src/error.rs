//! Error type for every `swarm-github` operation.

/// Failure of a `gh`/`git` command, a store write, an agent turn, or a watcher invariant.
#[derive(Debug, thiserror::Error)]
pub enum GithubError {
    /// The `gh` CLI is not installed or not on the login-shell `PATH`.
    #[error("the GitHub CLI (`gh`) was not found; install it from https://cli.github.com")]
    GhNotFound,
    /// `gh` is installed but not signed in (or its token was rejected).
    #[error("GitHub CLI is not authenticated (run `gh auth login`): {0}")]
    NotAuthenticated(String),
    /// `gh` exited unsuccessfully, or timed out when `status` is `None`.
    #[error("gh {} failed (status {status:?}): {stderr}", args.join(" "))]
    CommandFailed {
        args: Vec<String>,
        status: Option<i32>,
        stderr: String,
    },
    #[error(transparent)]
    Git(#[from] swarm_git::GitError),
    #[error(transparent)]
    Store(#[from] swarm_store::StoreError),
    #[error(transparent)]
    Driver(#[from] swarm_drivers::DriverError),
    #[error(transparent)]
    Sandbox(#[from] swarm_sandbox::SandboxError),
    /// A record, PR or workspace is not in the state the operation requires.
    #[error("invalid state: {0}")]
    InvalidState(String),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
