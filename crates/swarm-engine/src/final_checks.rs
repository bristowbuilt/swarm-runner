//! `RunFinalChecks`: full check, locked spec tests and required project checks on the
//! `run-root` head, each reported as its own `FinalCheckCompleted`. Checks the run's whole
//! diff triggers (say a `.swarm/bench/**` change) become required first.

use std::collections::BTreeMap;
use std::sync::Arc;

use swarm_core::ids::{CommitSha, TreeOid};
use swarm_core::ports::CheckOutcome;
use swarm_core::scheduler::SchedulerEvent;
use swarm_core::spec::{SpecRecord, SpecState};
use swarm_git::tree::hash_spec_files;

use crate::context::{RunCtx, hub_actor};
use crate::error::EngineError;
use crate::merge::locked_spec_paths;
use crate::time::now_utc;

pub(crate) async fn run(
    ctx: &Arc<RunCtx>,
    head: &CommitSha,
    tree: &TreeOid,
    required_project_checks: &[String],
) -> Result<(), EngineError> {
    let worktree = ctx.workspaces.run_root_path().to_path_buf();
    let check = ctx.check_ctx(&worktree, head).await?;
    if &check.code_tree_oid != tree {
        tracing::debug!(run = %ctx.run_id, "run-root moved; a newer final check pass follows");
        return Ok(());
    }
    // `check.changed_files` is the run's whole diff (`base..head`).
    let triggered = ctx.shared.project_checks.triggered_checks(&check).await?;
    let added: Vec<String> = triggered
        .into_iter()
        .filter(|id| !required_project_checks.contains(id))
        .collect();
    if !added.is_empty() {
        // Applied before any result below (same channel), so completion waits for them.
        ctx.send(SchedulerEvent::RequiredChecksUpdated {
            check_ids: added.clone(),
        });
    }
    report(ctx, ctx.checks.run_full_check(&check).await?)?;
    let snap = ctx.snap();
    if snap.rigour.requires_spec() {
        let specs: Vec<SpecRecord> = snap
            .specs
            .iter()
            .filter(|s| s.state == SpecState::Locked)
            .cloned()
            .collect();
        let paths = locked_spec_paths(&snap);
        let hashes: BTreeMap<String, String> =
            hash_spec_files(ctx.repo_path(), head.as_str(), &paths)
                .await?
                .into_iter()
                .map(|(path, oid)| (path, String::from(oid)))
                .collect();
        // Each red test ran the whole suite of its ticket, so the largest is a safe floor.
        let min_tests = specs
            .iter()
            .filter_map(|s| s.red_test.as_ref().map(|r| r.total_tests))
            .max()
            .unwrap_or(0);
        let outcome = ctx
            .checks
            .run_spec_tests(
                &check,
                &specs,
                &hashes,
                ctx.spec_test_command()?,
                usize::try_from(min_tests).unwrap_or(usize::MAX),
            )
            .await?;
        report(ctx, outcome)?;
    }
    for id in required_project_checks.iter().chain(&added) {
        report(ctx, ctx.checks.run_project_check(&check, id).await?)?;
    }
    Ok(())
}

fn report(ctx: &RunCtx, outcome: CheckOutcome) -> Result<(), EngineError> {
    ctx.send(SchedulerEvent::FinalCheckCompleted {
        kind: outcome.kind,
        commit_sha: outcome.commit_sha,
        new_run_root_head: outcome.artifact_commit,
        code_tree_oid: outcome.code_tree_oid,
        actor: hub_actor()?,
        status: outcome.status,
        summary: outcome.summary,
        timestamp_utc: now_utc(),
    });
    Ok(())
}
