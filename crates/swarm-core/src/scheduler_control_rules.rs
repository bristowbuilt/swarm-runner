//! Pure scheduler control rules: agent authority checks, runtime model reassignment
//! application (including blind-council judge slots), and moot card re-run pruning.

use crate::controls::{ModelReassignment, ModelTarget};
use crate::error::CoreError;
use crate::gates::{DecisionKind, DecisionStatus};
use crate::ids::{MemberName, TicketId};
use crate::scheduler_messages::SchedulerAction;
use crate::scheduler_pause::environment_fault_options;
use crate::scheduler_rerun_guard::{action_ticket_id, is_judge_inflight};
use crate::scheduler_types::{PauseReason, RunSnapshot, RunState};
use crate::spec::SpecState;
use crate::ticket::TicketState;
use crate::types::{ModelFamily, RoleId, VerifierLens};

/// Whether an agent (`hub-mcp`) may run a mutating run/ticket/model control on `snapshot`.
/// Refuses whenever any decision card is pending or an explicit owner pause is active.
pub fn require_agent_control_allowed(
    snapshot: &RunSnapshot,
    action: &str,
) -> Result<(), CoreError> {
    if let Some(card) = snapshot.pending_card() {
        return Err(CoreError::InvalidTransition {
            from: snapshot.state.as_str().to_owned(),
            event: action.to_owned(),
            reason: format!(
                "run '{}' is waiting on owner decision card '{}' ({:?}): an agent cannot \
                 {action}; the owner must approve it in the Hub UI or local CLI",
                snapshot.run_id, card.id, card.kind
            ),
        });
    }
    if snapshot.state == RunState::Paused
        && snapshot.pause_reason == Some(PauseReason::OwnerRequested)
    {
        return Err(CoreError::InvalidTransition {
            from: snapshot.state.as_str().to_owned(),
            event: action.to_owned(),
            reason: format!(
                "run '{}' is paused by the owner: an agent cannot {action}; wait for the \
                 owner to resume it in the Hub UI or local CLI",
                snapshot.run_id
            ),
        });
    }
    Ok(())
}

/// Drops any pending environment-fault card re-runs (and held work) made moot by cancelling,
/// retrying, or re-speccing `tickets`. When a card has no remaining re-runs it resolves
/// automatically; if no other pending card or explicit owner pause remains, the pause lifts.
pub(crate) fn prune_moot_card_reruns(snapshot: &mut RunSnapshot, tickets: &[TicketId]) {
    if tickets.is_empty() {
        return;
    }
    snapshot
        .held
        .retain(|a| action_ticket_id(a).is_none_or(|t| !tickets.contains(t)));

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
        card.reruns
            .retain(|r| action_ticket_id(&r.action).is_none_or(|t| !tickets.contains(t)));
        if card.reruns.len() == before {
            continue;
        }
        if card.reruns.is_empty() && !card.body.contains("\n\nAlso halted:") {
            card.status = DecisionStatus::Approved;
            card.resolution_choice = Some("superseded".to_owned());
            card.resolution_note = Some(
                "all faulted steps were superseded by ticket cancellation, retry, or respec"
                    .to_owned(),
            );
            any_resolved = true;
        } else {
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
/// respec, or merge so `prepare_many_reruns` can skip it instead of dead-ending the card.
pub(crate) fn is_action_moot_for_card(snapshot: &RunSnapshot, action: &SchedulerAction) -> bool {
    let Some(ticket_id) = action_ticket_id(action) else {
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

/// Applies a runtime model reassignment in the scheduler:
/// - Enforces agent authority and open-card rules.
/// - Updates active council `expected_judges` for both `ModelTarget::Member` and
///   `ModelTarget::Role(RoleId::Verifier)` (for judges without a member-specific pin),
///   refusing cross-family changes to any judge whose turn is currently in flight or
///   un-overridden family collisions between judges.
pub(crate) fn apply_model_reassignment(
    snapshot: &mut RunSnapshot,
    reassignment: ModelReassignment,
    inflight: &[SchedulerAction],
) -> Result<Vec<SchedulerAction>, CoreError> {
    if reassignment.actor != "owner" {
        if reassignment.family_rule_override.is_some() {
            return Err(CoreError::InvalidTransition {
                from: snapshot.state.as_str().to_owned(),
                event: "ModelReassigned".to_owned(),
                reason: "overriding cross-family model rules is owner-only; the owner must \
                         approve it in the Hub UI or local CLI, never through MCP"
                    .to_owned(),
            });
        }
        require_agent_control_allowed(snapshot, "reassign models")?;
    }
    if let Some(round) = snapshot.council.as_ref() {
        let affected: Vec<(MemberName, ModelFamily)> = match &reassignment.target {
            ModelTarget::Member(member) => round
                .expected_judges
                .iter()
                .filter(|(m, _)| m == member)
                .cloned()
                .collect(),
            ModelTarget::Role(RoleId::Verifier) => round
                .expected_judges
                .iter()
                .filter(|(m, _)| snapshot.active_member_reassignment(m).is_none())
                .cloned()
                .collect(),
            ModelTarget::Role(_) => Vec::new(),
        };
        for (judge, current_family) in &affected {
            if *current_family != reassignment.family
                && is_judge_inflight(&round.id, judge, inflight)
            {
                return Err(CoreError::InvalidTransition {
                    from: snapshot.stage().as_str().to_owned(),
                    event: "ModelReassigned".to_owned(),
                    reason: format!(
                        "cannot reassign '{judge}' from family {current_family:?} to {:?} while \
                         its blind council turn in '{}' is in flight; wait for the turn to \
                         finish (or pause the run first)",
                        reassignment.family, round.id
                    ),
                });
            }
        }
        if !affected.is_empty() && reassignment.family_rule_override.is_none() {
            let resulting: Vec<(&MemberName, &ModelFamily)> = round
                .expected_judges
                .iter()
                .map(|(m, f)| {
                    if affected.iter().any(|(am, _)| am == m) {
                        (m, &reassignment.family)
                    } else {
                        (m, f)
                    }
                })
                .collect();
            for (judge, _) in &affected {
                if let Some((other, _)) = resulting
                    .iter()
                    .find(|(m, fam)| *m != judge && **fam == reassignment.family)
                {
                    return Err(CoreError::InvalidTransition {
                        from: snapshot.stage().as_str().to_owned(),
                        event: "ModelReassigned".to_owned(),
                        reason: format!(
                            "cross-family council judge rule: assigning '{}' to {}/{} would \
                             share family {:?} with '{other}' (pass owner override to bypass)",
                            reassignment.target,
                            reassignment.provider,
                            reassignment.model,
                            reassignment.family
                        ),
                    });
                }
            }
        }
        if !affected.is_empty()
            && let Some(round) = snapshot.council.as_mut()
        {
            for (judge, _) in &affected {
                round.set_judge_family(judge, reassignment.family.clone())?;
            }
            round.sync_degraded_single_family();
        }
    }
    snapshot.model_reassignments.push(reassignment);
    Ok(Vec::new())
}
