//! Shared batched diff-review loop for whole-diff ticket verifiers (`DiffReview` and
//! `SpecReview`): carries covered files on `turn.step` across both initial batches and bounded
//! coverage follow-ups, and records `ReviewCoverage` on each completed turn's step record.

use std::collections::BTreeSet;
use std::sync::Arc;

use serde::de::DeserializeOwned;
use swarm_core::council::ReviewCoverage;
use swarm_core::scheduler::DiffReviewFollowup;

use crate::context::RunCtx;
use crate::error::EngineError;
use crate::review_input::{
    DiffBatch, MAX_REVIEW_BATCH_BYTES, ReviewPacket, initial_batches, record_turn_coverage,
    set_verifier_followup, unreviewed_from,
};
use crate::supervisor::TurnSpec;

/// Outcome of a batched verifier pass after initial batches and bounded coverage follow-ups.
pub(crate) struct BatchReviewOutcome<T> {
    pub last_reply: Option<T>,
    pub unreviewed: Vec<String>,
}

/// Runs initial unclipped diff batches plus up to `max_followups` targeted follow-up rounds
/// for any hand-written files left unreviewed. Stops immediately if a batch rejects/revises
/// (`extract` returns `continue_review = false`). Returns `Ok(None)` if a turn faulted.
#[expect(
    clippy::too_many_arguments,
    reason = "shared batched-review driver for DiffReview and SpecReview"
)]
pub(crate) async fn run_verifier_batches<T, FInit, FFollow, FExtract>(
    ctx: &Arc<RunCtx>,
    turn: &mut TurnSpec,
    packet: &ReviewPacket,
    followup: Option<DiffReviewFollowup>,
    max_followups: usize,
    mut format_initial: FInit,
    mut format_followup: FFollow,
    mut extract: FExtract,
) -> Result<Option<BatchReviewOutcome<T>>, EngineError>
where
    T: DeserializeOwned,
    FInit: FnMut(&DiffBatch, usize, usize) -> String,
    FFollow: FnMut(&DiffBatch, usize, usize, &[String]) -> String,
    FExtract: FnMut(&T) -> (&[String], bool),
{
    let files_to_review = packet.review_paths();
    let generated_files = packet.generated_paths();
    let mut covered: BTreeSet<String> = followup
        .as_ref()
        .map(|f| f.covered_files.iter().cloned().collect())
        .unwrap_or_default();
    let mut delivered: BTreeSet<String> = covered.clone();
    let mut followups = followup.as_ref().map_or(0usize, |f| {
        usize::try_from(f.followup_round)
            .unwrap_or(0)
            .saturating_sub(1)
    });
    let mut last_reply: Option<T> = None;

    if followup.as_ref().is_none_or(|f| f.followup_round == 0) {
        let batches = initial_batches(
            packet,
            &files_to_review,
            &covered,
            followup.is_some(),
            MAX_REVIEW_BATCH_BYTES,
        );
        for (idx, batch) in batches.iter().enumerate() {
            if idx > 0 || followup.is_some() {
                set_verifier_followup(&mut turn.step, &covered, 0);
            }
            delivered.extend(batch.completed_paths());
            turn.brief = format_initial(batch, idx + 1, batches.len());
            let Some((reply, cont)) = run_one_batch(
                ctx,
                turn,
                &files_to_review,
                &delivered,
                &generated_files,
                &mut covered,
                &mut extract,
            )
            .await?
            else {
                return Ok(None);
            };
            last_reply = Some(reply);
            if !cont {
                let unreviewed = unreviewed_from(&files_to_review, &covered);
                return Ok(Some(BatchReviewOutcome {
                    last_reply,
                    unreviewed,
                }));
            }
        }
    }

    loop {
        let missing = unreviewed_from(&files_to_review, &covered);
        if missing.is_empty() || followups >= max_followups {
            return Ok(Some(BatchReviewOutcome {
                last_reply,
                unreviewed: missing,
            }));
        }
        followups += 1;
        let follow_batches = packet.batches_for_paths(&missing, MAX_REVIEW_BATCH_BYTES);
        for (idx, batch) in follow_batches.iter().enumerate() {
            set_verifier_followup(&mut turn.step, &covered, followups);
            delivered.extend(batch.completed_paths());
            turn.brief = format_followup(batch, idx + 1, follow_batches.len(), &missing);
            let Some((reply, cont)) = run_one_batch(
                ctx,
                turn,
                &files_to_review,
                &delivered,
                &generated_files,
                &mut covered,
                &mut extract,
            )
            .await?
            else {
                return Ok(None);
            };
            last_reply = Some(reply);
            if !cont {
                let unreviewed = unreviewed_from(&files_to_review, &covered);
                return Ok(Some(BatchReviewOutcome {
                    last_reply,
                    unreviewed,
                }));
            }
        }
    }
}

async fn run_one_batch<T, FExtract>(
    ctx: &Arc<RunCtx>,
    turn: &TurnSpec,
    files_to_review: &[String],
    delivered: &BTreeSet<String>,
    generated_files: &[String],
    covered: &mut BTreeSet<String>,
    extract: &mut FExtract,
) -> Result<Option<(T, bool)>, EngineError>
where
    T: DeserializeOwned,
    FExtract: FnMut(&T) -> (&[String], bool),
{
    let Some(parsed) = ctx.run_turn_parsed_reply::<T>(turn).await? else {
        return Ok(None);
    };
    let (claimed, cont) = extract(&parsed.value);
    let delivered_list: Vec<String> = delivered.iter().cloned().collect();
    let cov = ReviewCoverage::from_delivered_submission(
        files_to_review.to_vec(),
        &delivered_list,
        generated_files.to_vec(),
        claimed,
    );
    record_turn_coverage(ctx, &parsed.step, &cov).await?;
    covered.extend(cov.reviewed_files);
    Ok(Some((parsed.value, cont)))
}
