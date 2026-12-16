//! `EngineError`: every failure surfaced by the engine control surface and run runtime.

/// Failure of an engine operation.
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error(transparent)]
    Core(#[from] swarm_core::error::CoreError),
    #[error(transparent)]
    Store(#[from] swarm_store::StoreError),
    #[error(transparent)]
    Git(#[from] swarm_git::GitError),
    #[error(transparent)]
    Sandbox(#[from] swarm_sandbox::SandboxError),
    #[error(transparent)]
    Driver(#[from] swarm_drivers::DriverError),
    #[error(transparent)]
    Check(#[from] swarm_checks::CheckError),
    /// A launch precondition does not hold (git too old, no jig, no model family, ...).
    #[error("preflight failed: {0}")]
    Preflight(String),
    /// The request conflicts with current state (already applied, not finished, ...).
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("timed out")]
    Timeout,
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl EngineError {
    /// A run whose loop has stopped (finished, stopped or shut down).
    pub(crate) fn run_closed(run: &impl std::fmt::Display) -> Self {
        Self::Conflict(format!("run '{run}' is not active"))
    }
}
