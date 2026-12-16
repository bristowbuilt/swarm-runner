//! Error type for agent turn execution.

/// Failure that prevented a turn from producing a [`swarm_core::ports::TurnOutcome`].
#[derive(Debug, thiserror::Error)]
pub enum DriverError {
    /// The agent process could not be started.
    #[error("spawn failed: {0}")]
    SpawnFailed(String),
    /// The turn exceeded its deadline.
    #[error("turn timed out after {duration_ms} ms")]
    Timeout { duration_ms: u64 },
    /// The turn was cancelled by the caller.
    #[error("turn cancelled")]
    Cancelled,
    /// The agent broke its wire protocol (closed early, malformed or missing replies).
    #[error("protocol error: {0}")]
    Protocol(String),
    /// Sandbox construction or process management failed.
    #[error(transparent)]
    Sandbox(#[from] swarm_sandbox::SandboxError),
    /// The requested driver cannot run here.
    #[error("unsupported driver: {0}")]
    UnsupportedDriver(String),
    /// Pipe or process I/O failure.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
