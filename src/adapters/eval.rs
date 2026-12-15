//! Read-only longitudinal telemetry scanner over `<repo>/.swarm/runs/*/run.db`
//! and optional `<repo>/.swarm/advisor.db`.
//!
//! Strictly read-only (`SQLITE_OPEN_READ_ONLY` / immutable URI when no `-wal` exists):
//! never creates databases, never runs schema migrations, and gracefully tolerates
//! pre-v0.2 databases lacking newer tables or columns.

use std::path::Path;

use thiserror::Error;

use crate::core::error::CoreError;
use crate::core::eval::RunEvalSnapshot;

#[derive(Debug, Error)]
pub enum EvalError {
    #[error("invalid target path: {0}")]
    InvalidTarget(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("domain error: {0}")]
    Core(#[from] CoreError),
}

/// Scans every `<repo_root>/.swarm/runs/*/run.db` strictly read-only and optionally left-joins
/// `<repo_root>/.swarm/advisor.db` (`run_records`, `swarm_escalations`, `pr_babysit_state`).
pub fn scan_repo_eval_snapshots(repo_root: &Path) -> Result<Vec<RunEvalSnapshot>, EvalError> {
    scan_repo_eval_snapshots_with_warnings(repo_root).map(|(snaps, _)| snaps)
}

/// Same as [`scan_repo_eval_snapshots`], also returning non-fatal diagnostic warnings
/// (for example, corrupt or unreadable `run.db` files skipped so healthy runs still roll up).
pub fn scan_repo_eval_snapshots_with_warnings(
    _repo_root: &Path,
) -> Result<(Vec<RunEvalSnapshot>, Vec<String>), EvalError> {
    Err(EvalError::Core(CoreError::InvalidConfig(
        "scan_repo_eval_snapshots_with_warnings outline pending implementation".to_owned(),
    )))
}
