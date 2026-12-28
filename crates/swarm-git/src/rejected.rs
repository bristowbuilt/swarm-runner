//! Refs that keep rejected council repairs recoverable after their worktree is removed.

use std::path::Path;

use swarm_core::ids::{CommitSha, RunId};

use crate::cmd::git;
use crate::error::GitError;

/// Points `refs/swarm/rejected/<run>/<round>/<commit>` at `head` and returns that name. The
/// name holds the commit, so repeating the call is harmless and no commit replaces another.
/// It lies outside `refs/heads/`: removing the run's branch or workspace leaves it alone.
/// ponytail: nothing deletes these refs; add an age limit to `gc` if they pile up.
pub async fn keep_rejected(
    repo: &Path,
    run_id: &RunId,
    round_id: &str,
    head: &CommitSha,
) -> Result<String, GitError> {
    let name = format!("refs/swarm/rejected/{run_id}/{round_id}/{head}");
    git(repo, &["update-ref", &name, head.as_str()]).await?;
    Ok(name)
}
