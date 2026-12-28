//! `MergeCoordinator`: the per-run merge train. A candidate is merged speculatively into
//! `merge-tmp` and fast-checked there (a step record like any check); only a passing
//! candidate advances `run-root`. A conflict or failing candidate leaves `run-root` untouched
//! and retargets the builder's worktree onto the current `run-root` head; a check that could
//! not run touches nothing (the scheduler pauses on it and lands the same head again).

use std::sync::Arc;

use swarm_core::gates::{ProofKind, ProofRecord};
use swarm_core::ids::{CommitSha, TicketId};
use swarm_core::ports::{CheckStatus, Fault, MergeOutcome, RunRootState};
use swarm_core::scheduler::{RunSnapshot, SchedulerEvent};
use swarm_core::spec::SpecState;
use swarm_git::MergePrep;

use crate::context::{RunCtx, lock, proof_record};
use crate::error::EngineError;
use crate::flow_build::builder_name;

/// Result of trying to land one head on `run-root`, with the speculative fast check's step
/// record when it ran.
#[derive(Debug)]
pub(crate) enum Landing {
    Landed(RunRootState, Option<ProofRecord>),
    Bounced(String, Option<ProofRecord>),
}

/// `EnqueueMerge`: `MergeCompleted`, or `MergeConflict` after retargeting the builder.
pub(crate) async fn enqueue(
    ctx: &Arc<RunCtx>,
    ticket_id: &TicketId,
    commit: &CommitSha,
) -> Result<(), EngineError> {
    match land(ctx, commit, Some(ticket_id)).await? {
        Landing::Landed(run_root, check) => {
            // Best effort; run-root (which apply/pr-land read) is untouched.
            ctx.workspaces
                .remove_ticket_worktree_best_effort(ticket_id)
                .await;
            ctx.send(SchedulerEvent::MergeCompleted {
                ticket_id: ticket_id.clone(),
                merged_sha: run_root.run_root_head.clone(),
                run_root,
                check,
            });
        }
        Landing::Bounced(detail, check)
            if check
                .as_ref()
                .is_some_and(|c| c.status.fault() == Some(Fault::Environment)) =>
        {
            ctx.send(SchedulerEvent::MergeConflict {
                ticket_id: ticket_id.clone(),
                detail,
                check,
            });
        }
        Landing::Bounced(detail, check) => {
            // The real branch tip: what the next speculative merge will merge against.
            let run_ref = format!("refs/heads/{}", ctx.workspaces.run_branch());
            let head = swarm_git::tree::rev_parse(ctx.repo_path(), &run_ref).await?;
            if let Err(err) = ctx
                .workspaces
                .retarget_ticket_worktree(ticket_id, &head)
                .await
            {
                tracing::warn!(%err, ticket = %ticket_id, "cannot retarget builder worktree");
            }
            let body = format!(
                "merge bounced; your worktree now merges the current run-root (resolve any \
                 conflict markers): {detail}"
            );
            ctx.feedback(builder_name(ticket_id)?.as_str(), &body).await;
            ctx.send(SchedulerEvent::MergeConflict {
                ticket_id: ticket_id.clone(),
                detail,
                check,
            });
        }
    }
    Ok(())
}

/// Speculative merge + fast check, then commit with every reviewed head and locked spec path.
/// The check's record belongs to `ticket` (none for a council fix).
pub(crate) async fn land(
    ctx: &RunCtx,
    head: &CommitSha,
    ticket: Option<&TicketId>,
) -> Result<Landing, EngineError> {
    let speculative = match ctx.workspaces.prepare_speculative_merge(head).await? {
        MergePrep::Conflict(detail) => {
            return Ok(Landing::Bounced(
                format!("conflicts with run-root: {detail}"),
                None,
            ));
        }
        MergePrep::Ready(speculative) => speculative,
    };
    // Cumulative from the approved base, so tickets and council fixes meet one rule.
    let outside = crate::approved_design::files_outside(
        &ctx.snap(),
        ctx.repo_path(),
        &ctx.base_sha,
        speculative.candidate_head(),
    )
    .await?;
    if !outside.is_empty() {
        speculative.abort().await?;
        return Ok(Landing::Bounced(outside.join("; "), None));
    }
    let check = ctx
        .check_ctx(speculative.worktree_path(), speculative.candidate_head())
        .await?;
    let outcome = ctx.checks.run_fast_check(&check).await?;
    let proof = proof_record(&outcome, ticket.cloned())?;
    if outcome.status != CheckStatus::Passed {
        speculative.abort().await?;
        let what = if outcome.status.fault() == Some(Fault::Environment) {
            "could not run"
        } else {
            "failed"
        };
        let detail = outcome.output_excerpt.unwrap_or_default();
        return Ok(Landing::Bounced(
            format!(
                "speculative fast check {what} on the merged candidate: {}\n{detail}",
                outcome.summary
            ),
            Some(proof),
        ));
    }
    let snap = ctx.snap();
    let reviewed = reviewed_heads(ctx, &snap);
    let locked = locked_spec_paths(&snap);
    Ok(match speculative.commit(&reviewed, &locked).await? {
        MergeOutcome::FastForwarded(state) | MergeOutcome::Merged(state) => {
            Landing::Landed(state, Some(proof))
        }
        MergeOutcome::Conflict(detail) => Landing::Bounced(detail, Some(proof)),
    })
}

/// Approved `DiffSignoff` heads plus council fix heads.
fn reviewed_heads(ctx: &RunCtx, snap: &RunSnapshot) -> Vec<CommitSha> {
    let mut heads: Vec<CommitSha> = snap
        .proofs
        .iter()
        .filter(|p| p.kind == ProofKind::DiffSignoff && p.passed)
        .map(|p| p.commit_sha.clone())
        .collect();
    heads.extend(lock(&ctx.fix_heads).iter().cloned());
    heads.sort();
    heads.dedup();
    heads
}

/// Every locked spec test path across the run (not just the merging ticket's).
pub(crate) fn locked_spec_paths(snap: &RunSnapshot) -> Vec<String> {
    let mut paths: Vec<String> = snap
        .specs
        .iter()
        .filter(|s| s.state == SpecState::Locked)
        .flat_map(|s| s.test_paths.iter().cloned())
        .collect();
    paths.sort();
    paths.dedup();
    paths
}
