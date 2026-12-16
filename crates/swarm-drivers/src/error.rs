//! Error type for agent turn execution.

/// Failure that prevented a turn from producing a [`swarm_core::ports::TurnOutcome`].
///
/// Timeouts and cancellations are not errors: they end as `Ok(TurnOutcome)` with
/// `TurnStatus::TimedOut` / `TurnStatus::Cancelled`.
#[derive(Debug, thiserror::Error)]
pub enum DriverError {
    /// The agent process could not be started.
    #[error("spawn failed: {0}")]
    SpawnFailed(String),
    /// The agent broke its wire protocol (closed early, malformed or missing replies).
    #[error("protocol error: {0}")]
    Protocol(String),
    /// Sandbox construction or process management failed.
    #[error(transparent)]
    Sandbox(#[from] swarm_sandbox::SandboxError),
    /// Pipe or process I/O failure.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
