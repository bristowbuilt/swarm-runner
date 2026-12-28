//! Shared batched diff-review loop for all whole-diff reviewers (`DiffReview`, `SpecReview`,
//! and `BlindJudge`): carries covered files on `turn.step` across initial batches and bounded
//! coverage follow-ups, persists post-batch progress before each next batch starts, and records
//! `ReviewCoverage` on each completed turn's step record. Every batch turn gets the role's full
//! turn time limit; the pass is bounded by its batch count and `max_followups`.

use std::collections::BTreeSet;

use serde::de::DeserializeOwned;
use swarm_core::scheduler::{DiffReviewFollowup, SchedulerAction, SchedulerEvent};

use crate::context::RunCtx;
use crate::error::EngineError;
use crate::review_input::{
    DiffBatch, MAX_REVIEW_BATCH_BYTES, ReviewPacket, batch_coverage, initial_batches,
    record_turn_coverage, set_verifier_followup, unreviewed_from,
};
use crate::supervisor::TurnSpec;

/// Include manifest validation in the turn's single correction budget.
pub(crate) trait ReviewReply: DeserializeOwned {
    fn check_manifest(&self, _files: &[String], _generated: &[String]) -> Result<(), EngineError> {
        Ok(())
    }
}
impl ReviewReply for crate::prompts::SpecVerdictReply {}
impl ReviewReply for crate::prompts::DiffReviewReply {}
impl ReviewReply for crate::prompts::JudgeReply {
    fn check_manifest(&self, files: &[String], generated: &[String]) -> Result<(), EngineError> {
        for finding in &self.findings {
            finding.validate_in_manifest(files, generated)?;
        }
        Ok(())
    }
}

/// Human-readable batch suffix for initial and follow-up review prompts.
pub(crate) fn batch_note(idx: usize, total: usize, followup: bool) -> String {
    match (followup, total > 1) {
        (false, true) => format!(" (batch {idx} of {total})"),
        (false, false) => String::new(),
        (true, true) => format!(" (follow-up batch {idx} of {total})"),
        (true, false) => " (follow-up for unreviewed files)".to_owned(),
    }
}

/// Returns `true` when this review turn is part of a multi-batch pass (`total > 1`) or carries
/// a split-file chunk with `part < total`.
pub(crate) fn is_multi_batch_turn(batch: &DiffBatch, total: usize) -> bool {
    total > 1
        || batch
            .chunks
            .iter()
            .any(|c| c.part.is_some_and(|(part, chunk_total)| part < chunk_total))
}

/// Explicit per-batch JSON reply contract reminder emitted on multi-batch review prompts so
/// reviewers never reply with plain-text acknowledgments like `"Ready for batch 2 of 6."`.
/// Returns an empty string for single-batch turns with no split chunks.
pub(crate) fn multi_batch_reply_reminder(batch: &DiffBatch, idx: usize, total: usize) -> String {
    if !is_multi_batch_turn(batch, total) {
        return String::new();
    }
    let scope = if total > 1 {
        format!("batch {idx} of {total}")
    } else {
        "this partial diff batch".to_owned()
    };
    format!(
        "\nIMPORTANT ({scope}): You MUST reply to this batch now using the exact required JSON \
         reply contract (or its submit MCP tool) for the diff shown in this turn. Do NOT reply \
         with a plain-text acknowledgment (such as \"Ready for batch 2 of 6.\") or wait for \
         later batches before submitting valid JSON.\n"
    )
}

/// Concise fresh-context reminder appended to multi-batch blind judge turns so each isolated
/// batch only claims findings and `reviewed_files` for the diff shown in this turn.
pub(crate) fn stateless_blind_batch_note(idx: usize, total: usize) -> String {
    let scope = if total > 1 {
        format!("batch {idx} of {total}")
    } else {
        "this partial diff batch".to_owned()
    };
    format!(
        "\nNOTE (stateless {scope}): Each diff batch runs in a fresh, isolated review \
         context with no conversation memory of earlier batches. This batch scope overrides \
         blanket checks of all scenarios and files. A defect in an unchanged file caused by \
         an assigned change counts. Report it against the assigned file in `file_path`. \
         Report findings and \
         `reviewed_files` ONLY for the files shown in this batch (you may still read any \
         file in the export directory on disk to check cross-file callers). Shell execution is forbidden.\n"
    )
}

/// Formats one `DiffReview` batch prompt (initial or coverage follow-up), appending
/// [`multi_batch_reply_reminder`] whenever `total > 1` or a split chunk has `part < total`.
pub(crate) fn format_diff_review_batch_prompt(
    ticket_prompt: &str,
    commit: &str,
    manifest: &str,
    batch: &DiffBatch,
    idx: usize,
    total: usize,
    missing: Option<&[String]>,
) -> String {
    let note = batch_note(idx, total, missing.is_some());
    let reminder = multi_batch_reply_reminder(batch, idx, total);
    match missing {
        None => format!(
            "{ticket_prompt}\n## Commit under review: {commit}{note}\n{manifest}\n\
             ```diff\n{}```\n\nInclude `reviewed_files` with the exact repo-relative paths of \
             every hand-written file you reviewed.\n{reminder}",
            batch.render_diff()
        ),
        Some(missing) => format!(
            "{ticket_prompt}\n## Commit under review: {commit}{note}\n{manifest}\n\
             Your previous sign-off missed these hand-written files: {}.\n\
             Review them below and list them in `reviewed_files`:\n\
             ```diff\n{}```\n{reminder}",
            missing.join(", "),
            batch.render_diff()
        ),
    }
}

/// Outcome of a batched verifier pass after initial batches and bounded coverage follow-ups.
pub(crate) struct BatchReviewOutcome<T> {
    pub last_reply: Option<T>,
    pub unreviewed: Vec<String>,
}

/// Configuration for one batched review pass (initial batches + bounded coverage follow-ups).
pub(crate) struct ReviewLoopConfig {
    pub covered: BTreeSet<String>,
    pub ignored_unshown: BTreeSet<String>,
    pub followup_round: u32,
    pub has_prior_followup: bool,
    pub max_followups: usize,
    pub always_persist: bool,
}

/// Accumulated delivery and coverage state returned when a batched review completes.
pub(crate) struct ReviewLoopState {
    pub files: Vec<String>,
    pub generated: Vec<String>,
    pub covered: BTreeSet<String>,
    pub delivered: BTreeSet<String>,
    pub shown: BTreeSet<String>,
    pub ignored_unshown: BTreeSet<String>,
}

/// Runs initial unclipped diff batches plus up to `cfg.max_followups` targeted follow-up rounds
/// for any hand-written files left unreviewed. Returns `Ok(None)` if a turn faulted or timed out.
#[expect(
    clippy::too_many_arguments,
    reason = "shared batched-review driver for verifiers and blind judges"
)]
pub(crate) async fn run_review_batches<T, S, FFormat, FStep, FReply>(
    ctx: &RunCtx,
    turn: &mut TurnSpec,
    packet: &ReviewPacket,
    cfg: ReviewLoopConfig,
    ext: &mut S,
    mut format_batch: FFormat,
    mut update_step: FStep,
    mut on_reply: FReply,
) -> Result<Option<ReviewLoopState>, EngineError>
where
    T: ReviewReply,
    FFormat: FnMut(&DiffBatch, usize, usize, Option<&[String]>) -> String,
    FStep: FnMut(&mut SchedulerAction, &ReviewLoopState, &S, usize),
    FReply: FnMut(&mut S, T) -> (Vec<String>, bool),
{
    let mut state = ReviewLoopState {
        files: packet.review_paths(),
        generated: packet.generated_paths(),
        delivered: cfg.covered.clone(),
        shown: cfg.covered.clone(),
        covered: cfg.covered,
        ignored_unshown: cfg.ignored_unshown,
    };
    let mut followups = usize::try_from(cfg.followup_round)
        .unwrap_or(0)
        .saturating_sub(1);

    if cfg.followup_round == 0 {
        let batches = initial_batches(
            packet,
            &state.files,
            &state.covered,
            cfg.has_prior_followup,
            MAX_REVIEW_BATCH_BYTES,
        );
        let Some(cont) = run_pass(
            ctx,
            turn,
            &mut state,
            ext,
            &batches,
            (
                0,
                cfg.max_followups,
                cfg.has_prior_followup,
                cfg.always_persist,
            ),
            None,
            &mut format_batch,
            &mut update_step,
            &mut on_reply,
        )
        .await?
        else {
            return Ok(None);
        };
        if !cont {
            return Ok(Some(state));
        }
    }

    loop {
        let missing = unreviewed_from(&state.files, &state.covered);
        if missing.is_empty() || followups >= cfg.max_followups {
            return Ok(Some(state));
        }
        followups += 1;
        let follow_batches = packet.batches_for_paths(&missing, MAX_REVIEW_BATCH_BYTES);
        let Some(cont) = run_pass(
            ctx,
            turn,
            &mut state,
            ext,
            &follow_batches,
            (followups, cfg.max_followups, true, cfg.always_persist),
            Some(&missing),
            &mut format_batch,
            &mut update_step,
            &mut on_reply,
        )
        .await?
        else {
            return Ok(None);
        };
        if !cont {
            return Ok(Some(state));
        }
    }
}

/// Convenience wrapper for `DiffReview` and `SpecReview` verifiers.
#[expect(
    clippy::too_many_arguments,
    reason = "shared verifier wrapper over run_review_batches"
)]
pub(crate) async fn run_verifier_batches<T, FInit, FFollow, FExtract>(
    ctx: &RunCtx,
    turn: &mut TurnSpec,
    packet: &ReviewPacket,
    followup: Option<DiffReviewFollowup>,
    max_followups: usize,
    mut format_initial: FInit,
    mut format_followup: FFollow,
    mut extract: FExtract,
) -> Result<Option<BatchReviewOutcome<T>>, EngineError>
where
    T: ReviewReply,
    FInit: FnMut(&DiffBatch, usize, usize) -> String,
    FFollow: FnMut(&DiffBatch, usize, usize, &[String]) -> String,
    FExtract: FnMut(&T) -> (&[String], bool),
{
    let cfg = ReviewLoopConfig {
        covered: followup
            .as_ref()
            .map(|f| f.covered_files.iter().cloned().collect())
            .unwrap_or_default(),
        ignored_unshown: BTreeSet::new(),
        followup_round: followup.as_ref().map_or(0, |f| f.followup_round),
        has_prior_followup: followup.is_some(),
        max_followups,
        always_persist: false,
    };
    let mut last_reply: Option<T> = None;
    let Some(state) = run_review_batches(
        ctx,
        turn,
        packet,
        cfg,
        &mut last_reply,
        |batch, idx, total, missing| match missing {
            Some(m) => format_followup(batch, idx, total, m),
            None => format_initial(batch, idx, total),
        },
        |step, st, _, round| set_verifier_followup(step, &st.covered, round),
        |slot: &mut Option<T>, value: T| {
            let (claimed, cont) = extract(&value);
            let claimed = claimed.to_vec();
            *slot = Some(value);
            (claimed, cont)
        },
    )
    .await?
    else {
        return Ok(None);
    };
    let unreviewed = unreviewed_from(&state.files, &state.covered);
    Ok(Some(BatchReviewOutcome {
        last_reply,
        unreviewed,
    }))
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal pass loop shared by initial batches and coverage follow-ups"
)]
async fn run_pass<T, S, FFormat, FStep, FReply>(
    ctx: &RunCtx,
    turn: &mut TurnSpec,
    state: &mut ReviewLoopState,
    ext: &mut S,
    batches: &[DiffBatch],
    (round, max_followups, has_prior_followup, always_persist): (usize, usize, bool, bool),
    missing: Option<&[String]>,
    format_batch: &mut FFormat,
    update_step: &mut FStep,
    on_reply: &mut FReply,
) -> Result<Option<bool>, EngineError>
where
    T: ReviewReply,
    FFormat: FnMut(&DiffBatch, usize, usize, Option<&[String]>) -> String,
    FStep: FnMut(&mut SchedulerAction, &ReviewLoopState, &S, usize),
    FReply: FnMut(&mut S, T) -> (Vec<String>, bool),
{
    for (idx, batch) in batches.iter().enumerate() {
        if idx > 0 || has_prior_followup {
            update_step(&mut turn.step, state, ext, round);
            if turn.blinded {
                ctx.shared
                    .driver
                    .release_member(&ctx.run_id, &turn.member)
                    .await;
            }
        }
        state.shown.extend(batch.shown_paths());
        state.delivered.extend(batch.completed_paths());
        turn.brief = format_batch(batch, idx + 1, batches.len(), missing);
        if turn.blinded && is_multi_batch_turn(batch, batches.len()) {
            turn.brief
                .push_str(&stateless_blind_batch_note(idx + 1, batches.len()));
        }
        let Some(parsed) = ctx
            .run_turn_parsed_reply::<T>(turn, |reply| {
                reply.check_manifest(&state.files, &state.generated)
            })
            .await?
        else {
            return Ok(None);
        };
        let (claimed, cont) = on_reply(ext, parsed.value);
        let cov = batch_coverage(
            &state.files,
            &state.delivered,
            &state.shown,
            &state.generated,
            &claimed,
        );
        record_turn_coverage(ctx, &parsed.step, &cov).await?;
        state.covered.extend(cov.reviewed_files);
        state.ignored_unshown.extend(cov.ignored_unshown_claims);
        if !cont {
            return Ok(Some(false));
        }
        let more_batches = idx + 1 < batches.len();
        let needs_followup =
            !unreviewed_from(&state.files, &state.covered).is_empty() && round < max_followups;
        if always_persist || more_batches || needs_followup {
            let next_round = round + usize::from(!more_batches);
            update_step(&mut turn.step, state, ext, next_round);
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

#[cfg(test)]
mod tests {
    use super::stateless_blind_batch_note;

    #[test]
    fn stateless_blind_batch_note_formats_multi_and_partial_scopes() {
        let multi = stateless_blind_batch_note(2, 4);
        assert!(multi.contains("NOTE (stateless batch 2 of 4):"), "{multi}");
        assert!(multi.contains("fresh, isolated review context"), "{multi}");
        assert!(multi.contains("`reviewed_files` ONLY"), "{multi}");

        let partial = stateless_blind_batch_note(1, 1);
        assert!(
            partial.contains("NOTE (stateless this partial diff batch):"),
            "{partial}"
        );
        assert!(partial.contains("export directory on disk"), "{partial}");
        for note in [multi, partial] {
            assert!(note.contains("batch scope overrides blanket checks"));
            assert!(note.contains("unchanged file caused by an assigned change counts"));
            assert!(note.contains("Report it against the assigned file in `file_path`"));
            assert!(note.contains("Shell execution is forbidden"));
        }
    }
}
