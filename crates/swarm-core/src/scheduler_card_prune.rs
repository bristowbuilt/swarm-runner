//! Moot environment-fault card re-run pruning extracted from `scheduler_control_rules.rs`.

use crate::gates::{DecisionKind, DecisionStatus, RUN_HALTED_GATE_ID};
use crate::ids::TicketId;
use crate::scheduler_messages::SchedulerAction;
use crate::scheduler_pause::{environment_fault_options, rebuild_env_fault_card};
use crate::scheduler_types::{PauseReason, RunSnapshot, RunState};
use crate::spec::SpecState;
use crate::ticket::TicketState;
use crate::types::VerifierLens;

/// Drops any pending environment-fault card re-runs (and held work) made moot by cancelling,
/// retrying, or re-speccing `tickets`. Rebuilds each modified card's text and options from its
/// remaining structured steps; auto-resolves only untagged step-fault cards (never halt or
/// baseline cards, checked by typed `gate_id`).
pub(crate) fn prune_moot_card_reruns(snapshot: &mut RunSnapshot, tickets: &[TicketId]) {
    if tickets.is_empty() {
        return;
    }
    snapshot
        .held
        .retain(|a| a.subject().ticket_id().is_none_or(|t| !tickets.contains(t)));
    prune_env_cards(snapshot, |action| {
        action
            .subject()
            .ticket_id()
            .is_some_and(|t| tickets.contains(t))
    });
}

/// Drops any pending final-check re-runs (and held final checks) made moot when fix tickets
/// are appended and the run returns to `Running`.
pub(crate) fn prune_moot_final_card_reruns(snapshot: &mut RunSnapshot) {
    snapshot
        .held
        .retain(|a| !matches!(a, SchedulerAction::RunFinalChecks { .. }));
    prune_env_cards(snapshot, |action| {
        matches!(action, SchedulerAction::RunFinalChecks { .. })
    });
}

fn prune_env_cards(snapshot: &mut RunSnapshot, is_moot: impl Fn(&SchedulerAction) -> bool) {
    let mut any_resolved = false;
    let mut recompute_indices = Vec::new();
    for (idx, card) in snapshot.decisions.iter_mut().enumerate() {
        if card.status != DecisionStatus::Pending || card.kind != DecisionKind::EnvironmentFault {
            continue;
        }
        if card.reruns.is_empty() {
            continue;
        }
        let before = card.reruns.len();
        card.reruns.retain(|r| !is_moot(&r.action));
        if card.reruns.len() == before {
            continue;
        }
        let is_halt = card.gate_id.as_deref() == Some(RUN_HALTED_GATE_ID);
        if card.reruns.is_empty() && !is_halt && card.gate_id.is_none() {
            card.status = DecisionStatus::Approved;
            card.resolution_choice = Some("superseded".to_owned());
            card.resolution_note = Some(
                "all faulted steps were superseded by ticket cancellation, retry, or respec"
                    .to_owned(),
            );
            any_resolved = true;
        } else {
            if !card.reruns.is_empty() && card.gate_id.is_none() {
                rebuild_env_fault_card(card);
            }
            recompute_indices.push(idx);
        }
    }
    for idx in recompute_indices {
        let reruns = snapshot.decisions[idx].reruns.clone();
        snapshot.decisions[idx].options = environment_fault_options(snapshot, &reruns);
    }
    if any_resolved
        && snapshot.state == RunState::Paused
        && snapshot.pause_reason == Some(PauseReason::EnvironmentFault)
        && snapshot.pending_card().is_none()
        && let Some(previous) = snapshot.paused_from.take()
    {
        snapshot.state = previous;
        snapshot.pause_reason = None;
    }
}

/// Whether a card's remembered step action has been made moot by a ticket cancel, retry,
/// respec, merge, or newly appended fix ticket so `prepare_many_reruns` skips it cleanly.
pub(crate) fn is_action_moot_for_card(snapshot: &RunSnapshot, action: &SchedulerAction) -> bool {
    if let SchedulerAction::RunFinalChecks { code_tree_oid, .. } = action {
        return snapshot.has_unmerged_tickets()
            || snapshot.code_tree_oid.as_ref() != Some(code_tree_oid);
    }
    let Some(ticket_id) = action.subject().ticket_id() else {
        return false;
    };
    let Ok(ticket) = snapshot.ticket(ticket_id) else {
        return true;
    };
    if matches!(ticket.state, TicketState::Merged | TicketState::Cancelled) {
        return true;
    }
    match action {
        SchedulerAction::RunFastCheck { commit_sha, .. }
        | SchedulerAction::DispatchVerifier {
            lens: VerifierLens::DiffReview,
            commit_sha,
            ..
        }
        | SchedulerAction::EnqueueMerge { commit_sha, .. } => {
            ticket.head_sha.as_ref() != Some(commit_sha)
        }
        SchedulerAction::RunRedTestCheck {
            spec_id,
            commit_sha,
            ..
        } => !snapshot.specs.iter().any(|s| {
            &s.id == spec_id
                && &s.ticket_id == ticket_id
                && &s.commit_sha == commit_sha
                && s.state != SpecState::Superseded
        }),
        SchedulerAction::DispatchVerifier {
            lens: VerifierLens::SpecReview,
            commit_sha,
            ..
        } => !snapshot.specs.iter().any(|s| {
            &s.ticket_id == ticket_id
                && &s.commit_sha == commit_sha
                && s.state != SpecState::Superseded
        }),
        _ => false,
    }
}
