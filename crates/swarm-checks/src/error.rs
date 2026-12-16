//! Error type for every `swarm-checks` operation.

/// Failure while loading check configuration or preparing/running a check.
///
/// A check that ran and failed is not an error: it is a [`swarm_core::ports::CheckOutcome`].
#[derive(Debug, thiserror::Error)]
pub enum CheckError {
    /// Config merge or domain validation failed (e.g. an untrusted repo `.swarm.toml` setting).
    #[error(transparent)]
    Config(#[from] swarm_core::error::CoreError),
    /// A git query against the immutable base commit failed.
    #[error(transparent)]
    Git(#[from] swarm_git::GitError),
    /// Sandbox construction or process spawning failed.
    #[error(transparent)]
    Sandbox(#[from] swarm_sandbox::SandboxError),
    /// A TOML config layer did not parse.
    #[error(transparent)]
    Toml(#[from] toml::de::Error),
    /// A JSON document did not parse or serialize.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    /// The caller passed malformed input (unknown check id, empty command, escaping path, ...).
    #[error("invalid input: {0}")]
    InvalidInput(String),
    /// Filesystem I/O failure.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
