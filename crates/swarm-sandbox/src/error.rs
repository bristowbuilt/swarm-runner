//! Error type for sandbox construction and process management.

/// Failure while resolving, sandboxing, spawning or terminating a subprocess.
#[derive(Debug, thiserror::Error)]
pub enum SandboxError {
    /// The program could not be found on the login-shell `PATH` or at the given path.
    #[error("executable not found: {0}")]
    ExecutableNotFound(String),
    /// The policy, program name or working directory is malformed or unsafe to render.
    #[error("invalid sandbox policy: {0}")]
    InvalidPolicy(String),
    /// `Enforced` was requested but no native sandbox backend exists on this host.
    #[error("sandbox unavailable: {0}")]
    SandboxUnavailable(String),
    /// The OS refused to start or attach the child process.
    #[error("spawn failed: {0}")]
    SpawnFailed(String),
    /// Filesystem or process I/O failure.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
