use super::{CommitSha, Path, RepoId, RunId, RunWorkspaces, Shared};

/// Best-effort removal of a launch that failed after its run root was created.
pub(super) async fn discard_run(
    shared: &Shared,
    repo: &Path,
    repo_id: &RepoId,
    run_id: &RunId,
    base_sha: &CommitSha,
) {
    let layout = shared.opts.workspace_root.clone();
    let removed =
        match RunWorkspaces::open_existing(layout, repo, repo_id, run_id, base_sha.clone()).await {
            Ok(ws) => ws.remove_run_workspaces().await,
            Err(err) => Err(err),
        };
    if let Err(err) = removed {
        tracing::warn!(run = %run_id, %err, "cannot remove the failed launch's workspaces");
    }
    if let Err(err) = tokio::fs::remove_dir_all(shared.run_db_dir(run_id)).await
        && err.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(run = %run_id, %err, "cannot remove the failed launch's run.db");
    }
}
