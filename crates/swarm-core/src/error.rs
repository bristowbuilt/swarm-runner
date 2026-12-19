use thiserror::Error;

/// Pure domain and state-machine errors emitted by `swarm-core`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CoreError {
    #[error("invalid {kind} '{value}': {reason}")]
    InvalidIdentifier {
        kind: &'static str,
        value: String,
        reason: &'static str,
    },

    #[error("invalid configuration: {0}")]
    InvalidConfig(String),

    #[error("cyclic ticket dependency involving: {}", .tickets.join(", "))]
    CyclicDependency { tickets: Vec<String> },

    #[error("unknown ticket dependency: '{0}'")]
    UnknownTicket(String),

    #[error(
        "parallel tickets '{left}' and '{right}' have overlapping owned_paths ('{path_a}' vs '{path_b}')"
    )]
    PathOverlap {
        left: String,
        right: String,
        path_a: String,
        path_b: String,
    },

    #[error("owned path violation for '{path}': {reason}")]
    OwnedPathViolation { path: String, reason: String },

    #[error(
        "separation-of-duties conflict for '{member}': {existing} cannot also act as {attempted}"
    )]
    RoleConflict {
        member: String,
        existing: String,
        attempted: String,
    },

    #[error("invalid transition from '{from}' on '{event}': {reason}")]
    InvalidTransition {
        from: String,
        event: String,
        reason: String,
    },

    #[error("spec '{0}' cannot be locked or used: missing passing evidence")]
    SpecNotLocked(String),

    #[error("corrupt persisted state: {0}")]
    CorruptState(String),
}

impl CoreError {
    pub fn invalid_transition(
        from: impl Into<String>,
        event: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        Self::InvalidTransition {
            from: from.into(),
            event: event.into(),
            reason: reason.into(),
        }
    }
}
