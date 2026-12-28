//! Recover pre-fix unittest counts only by reproducing the same failing
//! tests at the original, locked spec revision under the normal sandbox.

use super::{
    CommitSha, EngineError, RunCtx, RunSnapshot, SchedulerEvent, in_check_worktree,
    locked_hashes_at,
};

pub(super) async fn recheck(
    ctx: &RunCtx,
    snap: &RunSnapshot,
    head: &CommitSha,
) -> Result<bool, EngineError> {
    let mut recounted = false;
    for spec in &snap.specs {
        let Some(proof) = snap.legacy_unittest_proof(spec) else {
            continue;
        };
        let Some(old) = &spec.red_test else { continue };
        let commit = &spec.commit_sha;
        let refused = || {
            EngineError::Conflict(format!(
                "could not reproduce the original unittest counts on locked spec {}",
                spec.id
            ))
        };
        if snap.run_root_head.as_ref() != Some(head)
            || ctx.shared.opts.spec_test_command.is_some()
            || !crate::gitx::is_ancestor(ctx.repo_path(), commit, head).await?
        {
            return Err(refused());
        }
        for revision in [commit, head] {
            let hashes = locked_hashes_at(ctx.repo_path(), snap, revision).await?;
            if spec.verify_locked_hashes(&hashes).is_err() {
                return Err(refused());
            }
        }
        let evidence = in_check_worktree(ctx, "recount", commit, |path| async move {
            let check = ctx.check_ctx(&path, commit).await?;
            let commands = ctx.spec_test_commands(&path, &spec.test_paths)?;
            let [cmd] = commands.as_slice() else {
                return Err(refused());
            };
            if check.code_tree_oid != proof.code_tree_oid {
                return Err(refused());
            }
            ctx.checks
                .recount_unittest(&check, spec, cmd)
                .await?
                .ok_or_else(refused)
        })
        .await?;
        ctx.submit(SchedulerEvent::UnittestRecounted {
            head: head.clone(),
            spec_id: spec.id.clone(),
            commit_sha: commit.clone(),
            code_tree_oid: proof.code_tree_oid.clone(),
            failure_events: old.failed_tests,
            evidence,
        })
        .await?;
        recounted = true;
    }
    Ok(recounted)
}
