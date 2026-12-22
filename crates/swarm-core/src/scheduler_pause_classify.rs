//! Fault classification for environment-fault pause cards: provider billing/quota
//! exhaustion detection and repeat-stall detection across `(member, lens, code_tree_oid)`.

use crate::gates::DecisionKind;
use crate::ids::TreeOid;
use crate::ports::TurnStatus;
use crate::scheduler_messages::{SchedulerAction, StepRerun};
use crate::scheduler_types::RunSnapshot;
use crate::types::VerifierLens;

/// Text embedded in stall fault titles by `handle_turn_failed`.
pub(crate) const STALL_TITLE_MARKER: &str = "went silent past its inactivity limit";

/// Text embedded in repeat-stall body notes by `handle_turn_failed`.
pub(crate) const REPEAT_STALL_NOTE_MARKER: &str = "Repeat stall:";

/// Identity key for repeat-stall detection: same member, verifier lens (if any), and code tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StallKey<'a> {
    pub(crate) member: &'a str,
    pub(crate) lens: Option<VerifierLens>,
    pub(crate) code_tree_oid: Option<&'a TreeOid>,
}

/// Returns `true` if `text` indicates a provider billing or quota exhaustion error
/// (HTTP 402, `insufficient_balance`, `insufficient balance`, `quota exceeded`, or `billing`).
pub(crate) fn is_billing_or_quota_error(text: &str) -> bool {
    // A denied command can quote arbitrary filenames and search terms.
    if crate::ports::is_refused_tool_error(text) {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    lower.contains("insufficient_balance")
        || lower.contains("insufficient balance")
        || lower.contains("quota exceeded")
        || lower.contains("billing")
        || contains_status_code_402(&lower)
}

/// Returns `true` if a turn fault represents provider billing or quota exhaustion,
/// regardless of which `TurnStatus` variant was reported.
pub(crate) fn is_billing_or_quota_turn_fault(status: &TurnStatus, error: &str) -> bool {
    if matches!(status, TurnStatus::QuotaExhausted) {
        return true;
    }
    if is_billing_or_quota_error(error) {
        return true;
    }
    if let TurnStatus::Failed(msg) = status {
        return is_billing_or_quota_error(msg);
    }
    false
}

/// Returns `true` if a recorded `StepRerun` represents a billing/quota fault.
pub(crate) fn is_billing_or_quota_step(rerun: &StepRerun) -> bool {
    if let Some(title) = rerun.title.as_deref()
        && (is_billing_or_quota_error(title) || title.to_ascii_lowercase().contains("usage quota"))
    {
        return true;
    }
    rerun
        .detail
        .as_deref()
        .is_some_and(is_billing_or_quota_error)
}

/// Returns `true` if `rerun` was recorded from a `TurnStatus::Stalled` turn.
pub(crate) fn is_stall_step(rerun: &StepRerun) -> bool {
    rerun
        .title
        .as_deref()
        .is_some_and(|title| title.contains(STALL_TITLE_MARKER))
}

/// Extracts the verifier lens associated with `action`, if any.
pub(crate) const fn action_lens(action: &SchedulerAction) -> Option<VerifierLens> {
    match action {
        SchedulerAction::DispatchVerifier { lens, .. } => Some(*lens),
        SchedulerAction::StartBlindCouncil { .. } => Some(VerifierLens::BlindJudge),
        SchedulerAction::StartTraceAudit { .. } => Some(VerifierLens::TraceAudit),
        _ => None,
    }
}

/// Resolves the `code_tree_oid` associated with a step action, preferring an explicit OID
/// on the action and falling back to the card/snapshot OID.
pub(crate) const fn rerun_code_tree_oid<'a>(
    action: &'a SchedulerAction,
    fallback_tree_oid: Option<&'a TreeOid>,
) -> Option<&'a TreeOid> {
    match action {
        SchedulerAction::StartBlindCouncil { code_tree_oid, .. } => Some(code_tree_oid),
        _ => fallback_tree_oid,
    }
}

/// Extracts the member name from a standard turn-fault title (`Agent @<member> on ...`).
pub(crate) fn parse_member_from_title(title: &str) -> Option<&str> {
    let rest = title.strip_prefix("Agent @")?;
    let (member, _) = rest.split_once(" on ")?;
    let member = member.trim();
    (!member.is_empty()).then_some(member)
}

/// Builds the `(member, lens, code_tree_oid)` stall key for a recorded `StepRerun`.
pub(crate) fn stall_key_for_rerun<'a>(
    rerun: &'a StepRerun,
    card_tree_oid: Option<&'a TreeOid>,
) -> Option<StallKey<'a>> {
    let member = rerun
        .title
        .as_deref()
        .and_then(parse_member_from_title)
        .or_else(|| match &rerun.action {
            SchedulerAction::StartBlindCouncil { judges, .. } if judges.len() == 1 => {
                judges.first().map(|(m, _)| m.as_str())
            }
            _ => None,
        })?;
    Some(StallKey {
        member,
        lens: action_lens(&rerun.action),
        code_tree_oid: rerun_code_tree_oid(&rerun.action, card_tree_oid),
    })
}

/// Returns `true` if `snapshot.decisions` already contains a prior stall card/step for `key`
/// with a step id other than `exclude_step`.
pub(crate) fn has_prior_stall(
    snapshot: &RunSnapshot,
    key: &StallKey<'_>,
    exclude_step: &str,
) -> bool {
    snapshot
        .decisions
        .iter()
        .filter(|card| card.kind == DecisionKind::EnvironmentFault)
        .any(|card| {
            card.reruns.iter().any(|prior| {
                prior.step != exclude_step
                    && is_stall_step(prior)
                    && stall_key_for_rerun(prior, card.code_tree_oid.as_ref()).as_ref() == Some(key)
            })
        })
}

/// Returns `true` if `rerun` is a repeat stall (either annotated in its detail or matching
/// a prior stall card in `snapshot.decisions`).
pub(crate) fn is_repeat_stall_step(snapshot: &RunSnapshot, rerun: &StepRerun) -> bool {
    if !is_stall_step(rerun) {
        return false;
    }
    if rerun
        .detail
        .as_deref()
        .is_some_and(|d| d.contains(REPEAT_STALL_NOTE_MARKER))
    {
        return true;
    }
    stall_key_for_rerun(rerun, snapshot.code_tree_oid.as_ref())
        .is_some_and(|key| has_prior_stall(snapshot, &key, &rerun.step))
}

/// Returns `true` when `card.options` should place `DecisionChoice::OPTION_REASSIGN` first
/// ahead of `DecisionChoice::OPTION_RERUN`.
pub(crate) fn should_prefer_reassign(snapshot: &RunSnapshot, reruns: &[StepRerun]) -> bool {
    reruns.iter().any(|rerun| {
        rerun.step.starts_with("turn-")
            && (is_billing_or_quota_step(rerun) || is_repeat_stall_step(snapshot, rerun))
    })
}

/// Detects standalone token `402` (not part of a larger number or hex identifier).
fn contains_status_code_402(lower: &str) -> bool {
    let bytes = lower.as_bytes();
    let mut start = 0;
    while let Some(offset) = lower.get(start..).and_then(|s| s.find("402")) {
        let idx = start + offset;
        let before_ok = idx
            .checked_sub(1)
            .and_then(|i| bytes.get(i))
            .is_none_or(|b| !b.is_ascii_alphanumeric());
        let after_ok = bytes
            .get(idx + 3)
            .is_none_or(|b| !b.is_ascii_alphanumeric());
        if before_ok && after_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}
