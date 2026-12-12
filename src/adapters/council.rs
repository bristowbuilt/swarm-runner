//! Council runtime adapters: detached `.swarm/`-free blind snapshot materialization and
//! rubric resolution helpers.

use std::path::{Path, PathBuf};

use thiserror::Error;

/// Errors raised while preparing blind council snapshots or running council adapter steps.
#[derive(Debug, Error)]
pub enum CouncilAdapterError {
    #[error("I/O error in council adapter: {0}")]
    Io(#[from] std::io::Error),
    #[error("git error in council adapter: {0}")]
    Git(String),
    #[error("council adapter operation not implemented: {0}")]
    Unimplemented(&'static str),
}

/// Detached read-only snapshot of `commit_ref` with `.swarm/` physically excluded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlindSnapshot {
    pub root: PathBuf,
    pub commit_sha: String,
}

/// Materializes a clean detached snapshot of `commit_ref` into `dest_dir` with `.swarm/`
/// physically excluded/removed so blind judges cannot access `run.db`, `plan.json`,
/// `notes/*.md`, `.swarm/advisor.md`, or board chatter.
pub fn materialize_blind_snapshot(
    repo_root: &Path,
    commit_ref: &str,
    dest_dir: &Path,
) -> Result<BlindSnapshot, CouncilAdapterError> {
    let _ = (repo_root, commit_ref, dest_dir);
    Err(CouncilAdapterError::Unimplemented(
        "materialize_blind_snapshot",
    ))
}
