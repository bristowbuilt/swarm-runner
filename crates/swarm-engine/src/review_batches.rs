//! Shared batched diff-review loop for whole-diff ticket verifiers (`DiffReview` and
//! `SpecReview`): carries covered files on `turn.step` across both initial batches and bounded
//! coverage follow-ups, persists post-batch progress before each next batch starts, and records
//! `ReviewCoverage` on each completed turn's step record.

use std::collections::BTreeSet;
use std::sync::Arc;

use serde::de::DeserializeOwned;
use swarm_core::scheduler::{DiffReviewFollowup, SchedulerEvent};

use crate::context::RunCtx;
use crate::error::EngineError;
use crate::review_input::{
    DiffBatch, MAX_REVIEW_BATCH_BYTES, ReviewPacket, batch_coverage, initial_batches,
    record_turn_coverage, set_verifier_followup, unreviewed_from,
};
use crate::supervisor::TurnSpec;

/// Outcome of a batched verifier pass after initial batches and bounded coverage follow-ups.
pub(crate) struct BatchReviewOutcome<T> {
    pub last_reply: Option<T>,
    pub unreviewed: Vec<String>,
}

struct VerifierState {
    files_to_review: Vec<String>,
    generated_files: Vec<String>,
    covered: BTreeSet<String>,
    delivered: BTreeSet<String>,
    shown: BTreeSet<String>,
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
    let covered: BTreeSet<String> = followup
        .as_ref()
        .map(|f| f.covered_files.iter().cloned().collect())
        .unwrap_or_default();
    let mut state = VerifierState {
        files_to_review: packet.review_paths(),
        generated_files: packet.generated_paths(),
        delivered: covered.clone(),
        shown: covered.clone(),
        covered,
    };
    let mut followups = followup.as_ref().map_or(0usize, |f| {
        usize::try_from(f.followup_round)
            .unwrap_or(0)
            .saturating_sub(1)
    });
    let mut last_reply: Option<T> = None;

    if followup.as_ref().is_none_or(|f| f.followup_round == 0) {
        let batches = initial_batches(
            packet,
            &state.files_to_review,
            &state.covered,
            followup.is_some(),
            MAX_REVIEW_BATCH_BYTES,
        );
        let Some(cont) = run_pass(
            ctx,
            turn,
            &mut state,
            &batches,
            (0, max_followups, followup.is_some()),
            &mut last_reply,
            &mut format_initial,
            &mut extract,
        )
        .await?
        else {
            return Ok(None);
        };
        if !cont {
            let unreviewed = unreviewed_from(&state.files_to_review, &state.covered);
            return Ok(Some(BatchReviewOutcome {
                last_reply,
                unreviewed,
            }));
        }
    }

    loop {
        let missing = unreviewed_from(&state.files_to_review, &state.covered);
        if missing.is_empty() || followups >= max_followups {
            return Ok(Some(BatchReviewOutcome {
                last_reply,
                unreviewed: missing,
            }));
        }
        followups += 1;
        let follow_batches = packet.batches_for_paths(&missing, MAX_REVIEW_BATCH_BYTES);
        let Some(cont) = run_pass(
            ctx,
            turn,
            &mut state,
            &follow_batches,
            (followups, max_followups, true),
            &mut last_reply,
            &mut |b, idx, total| format_followup(b, idx, total, &missing),
            &mut extract,
        )
        .await?
        else {
            return Ok(None);
        };
        if !cont {
            let unreviewed = unreviewed_from(&state.files_to_review, &state.covered);
            return Ok(Some(BatchReviewOutcome {
                last_reply,
                unreviewed,
            }));
        }
    }
}

/// Executes one ordered slice of batches, persisting post-batch coverage on each completed
/// step before the next batch starts. Returns `Ok(None)` on turn fault, `Ok(Some(false))` if
/// the reviewer rejected/revised, or `Ok(Some(true))` if every batch in the pass continued.
#[expect(
    clippy::too_many_arguments,
    reason = "internal pass loop shared by initial batches and coverage follow-ups"
)]
async fn run_pass<T, FFormat, FExtract>(
    ctx: &Arc<RunCtx>,
    turn: &mut TurnSpec,
    state: &mut VerifierState,
    batches: &[DiffBatch],
    (round, max_followups, has_prior_followup): (usize, usize, bool),
    last_reply: &mut Option<T>,
    format: &mut FFormat,
    extract: &mut FExtract,
) -> Result<Option<bool>, EngineError>
where
    T: DeserializeOwned,
    FFormat: FnMut(&DiffBatch, usize, usize) -> String,
    FExtract: FnMut(&T) -> (&[String], bool),
{
    for (idx, batch) in batches.iter().enumerate() {
        if idx > 0 || has_prior_followup {
            set_verifier_followup(&mut turn.step, &state.covered, round);
        }
        state.shown.extend(batch.shown_paths());
        state.delivered.extend(batch.completed_paths());
        turn.brief = format(batch, idx + 1, batches.len());
        let Some(parsed) = ctx.run_turn_parsed_reply::<T>(turn).await? else {
            return Ok(None);
        };
        let (claimed, cont) = extract(&parsed.value);
        let cov = batch_coverage(
            &state.files_to_review,
            &state.delivered,
            &state.shown,
            &state.generated_files,
            claimed,
        );
        record_turn_coverage(ctx, &parsed.step, &cov).await?;
        state.covered.extend(cov.reviewed_files);
        *last_reply = Some(parsed.value);
        if !cont {
            return Ok(Some(false));
        }
        let more_batches = idx + 1 < batches.len();
        let needs_followup = !unreviewed_from(&state.files_to_review, &state.covered).is_empty()
            && round < max_followups;
        if more_batches || needs_followup {
            let next_round = round + usize::from(!more_batches);
            set_verifier_followup(&mut turn.step, &state.covered, next_round);
            let _ = ctx
                .submit(SchedulerEvent::StepRecorded {
                    step: parsed.step,
                    action: turn.step.clone(),
                })
                .await;
        }
    }
    Ok(Some(true))
}
