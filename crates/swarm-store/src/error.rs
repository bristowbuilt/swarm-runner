use thiserror::Error;

/// Every failure surfaced by `swarm-store`. Reads never fall back silently:
/// any row that does not decode into its `swarm-core` type is `CorruptRow`.
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("corrupt row in {table}.{column}: {detail}")]
    CorruptRow {
        table: &'static str,
        column: &'static str,
        detail: String,
    },

    #[error("{entity} '{id}' not found")]
    NotFound { entity: &'static str, id: String },

    #[error("constraint violation: {0}")]
    ConstraintViolation(String),

    /// An otherwise valid reservation cannot fit beside existing claims.
    #[error("held: resource busy")]
    ResourceBusy,

    #[error("migration failed: {0}")]
    MigrationFailed(String),

    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),

    #[error(transparent)]
    Io(#[from] std::io::Error),

    #[error("store worker channel closed")]
    ChannelClosed,
}

impl StoreError {
    pub(crate) fn not_found(entity: &'static str, id: impl Into<String>) -> Self {
        Self::NotFound {
            entity,
            id: id.into(),
        }
    }

    /// Maps SQLite constraint failures (FK, UNIQUE, CHECK) to `ConstraintViolation`.
    pub(crate) fn classify(self) -> Self {
        match self {
            Self::Sqlite(err)
                if err.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) =>
            {
                Self::ConstraintViolation(err.to_string())
            }
            other => other,
        }
    }
}
