//! Pure scheduler control rules: agent authority checks, runtime model reassignment
//! application (including blind-council judge slots), and moot card re-run pruning.

use crate::controls::{ModelReassignment, ModelTarget};
use crate::council::CouncilPlan;
use crate::error::CoreError;
use crate::gates::{
    BUDGET_TURN_CAP_GATE_ID, DecisionCard, DecisionKind, DecisionStatus, RUN_HALTED_GATE_ID,
};
use crate::ids::{MemberName, TicketId};
use crate::scheduler_budget::{is_agent_turn_cap_ceiling_reached, is_cost_cap_tripped};
use crate::scheduler_messages::SchedulerAction;
use crate::scheduler_pause::{environment_fault_options, rebuild_env_fault_card};
use crate::scheduler_rerun_guard::{action_ticket_id, is_judge_inflight};
use crate::scheduler_types::{PauseReason, RunSnapshot, RunState};
use crate::spec::SpecState;
use crate::ticket::TicketState;
use crate::types::{AGENT_MAX_TURN_CAP_MULTIPLIER, ModelFamily, RoleId, VerifierLens};

/// Internal engine-assigned actor for `@coordinator`'s own in-run exception replies
/// (`retry_ticket`, `cancel_ticket`). Never accepted from HTTP (`X-Swarm-Actor`), `hub-mcp`,
/// or external `EngineManager` controls, and never grants owner privileges.
pub const INTERNAL_COORDINATOR_ACTOR: &str = "coordinator";

/// Whether `actor` is the human owner (case-insensitive `"owner"`). Any other value fails closed
/// to non-owner (`agent`) authority.
pub(crate) fn is_owner_actor(actor: &str) -> bool {
    actor.trim().eq_ignore_ascii_case("owner")
}

/// Whether `actor` is the engine's own in-run `@coordinator` role applying an in-flight
/// exception decision (`TicketRetried` / `TicketCancelled`).
pub(crate) fn is_in_run_coordinator_actor(actor: &str) -> bool {
    actor == INTERNAL_COORDINATOR_ACTOR
}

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
                "run '{}' is paused by the owner (owner-only): an agent cannot {action}; wait \
                 for the owner to resume it in the Hub UI or local CLI",
                snapshot.run_id
            ),
        });
    }
    Ok(())
}

/// Only a per-worker turn-cap `BudgetPause` card (when a run's initial turn cap is recorded,
/// the run's cost ceiling has not also tripped, the agent's 3x turn ceiling has not been reached,
/// and no explicit owner pause is active) may be approved by an agent. Rejecting any card is
/// always owner-only, and every other pending card — cost-cap budget, turn-cap at/above the
/// agent ceiling, legacy untagged or no-initial-cap budget, gate override, council escalation,
/// or environment fault (including halt and `baseline_red`) — is owner-only.
pub fn is_agent_resolvable_card(snapshot: &RunSnapshot, card: &DecisionCard) -> bool {
    card.kind == DecisionKind::BudgetPause
        && card.gate_id.as_deref() == Some(BUDGET_TURN_CAP_GATE_ID)
        && !is_cost_cap_tripped(snapshot)
        && !is_agent_turn_cap_ceiling_reached(snapshot)
        && snapshot.pause_reason != Some(PauseReason::OwnerRequested)
}

/// Scheduler-owned authority gate for resolving a decision card.
///
/// Owners may resolve any card. Non-owners (`agent`) may only approve a per-worker turn-cap
/// `BudgetPause` card below the 3x agent turn ceiling (with no cost ceiling trip, no
/// `max_cost_usd` raise, and no explicit owner pause); every other card and every rejection is
/// owner-only.
pub fn check_decision_resolution_authority(
    snapshot: &RunSnapshot,
    card: &DecisionCard,
    status: DecisionStatus,
    new_max_cost_usd: Option<f64>,
    new_max_turns_per_worker: Option<u32>,
    actor: &str,
) -> Result<(), CoreError> {
    if is_owner_actor(actor) {
        return Ok(());
    }
    let refuse = |reason: String| CoreError::InvalidTransition {
        from: snapshot.state.as_str().to_owned(),
        event: "DecisionResolved".to_owned(),
        reason,
    };
    if status != DecisionStatus::Approved {
        return Err(refuse(format!(
            "rejecting decision card '{}' (cancelling the run) is owner-only: an agent may \
             never reject any decision card; the owner must answer it in the Hub UI or local CLI, \
             never through MCP",
            card.id
        )));
    }
    if new_max_cost_usd.is_some() {
        return Err(refuse(
            "raising max_cost_usd is owner-only; the owner must approve it in the Hub UI or \
             local CLI, never through MCP"
                .to_owned(),
        ));
    }
    if !is_agent_resolvable_card(snapshot, card) {
        return Err(refuse(owner_card_refusal_detail(snapshot, card)));
    }
    if let Some(requested) = new_max_turns_per_worker
        && let Some((initial, ceiling)) = snapshot
            .initial_max_turns_per_worker()
            .zip(snapshot.agent_max_turns_per_worker_ceiling())
        && requested > ceiling
    {
        return Err(refuse(format!(
            "raising max_turns_per_worker to {requested} exceeds the agent turn-cap ceiling \
             of {ceiling} ({AGENT_MAX_TURN_CAP_MULTIPLIER}x the run's initial cap of \
             {initial}): higher turn caps are owner-only; the owner must approve it in the \
             Hub UI or local CLI, never through MCP"
        )));
    }
    Ok(())
}

fn owner_card_refusal_detail(snapshot: &RunSnapshot, card: &DecisionCard) -> String {
    if snapshot.pause_reason == Some(PauseReason::OwnerRequested) {
        format!(
            "run '{}' is paused by the owner (owner-only): an agent cannot approve decision \
             card '{}'; wait for the owner in the Hub UI or local CLI",
            snapshot.run_id, card.id
        )
    } else if card.kind == DecisionKind::BudgetPause
        && card.gate_id.as_deref() == Some(BUDGET_TURN_CAP_GATE_ID)
        && !is_cost_cap_tripped(snapshot)
        && is_agent_turn_cap_ceiling_reached(snapshot)
    {
        if let Some((initial, ceiling)) = snapshot
            .initial_max_turns_per_worker()
            .zip(snapshot.agent_max_turns_per_worker_ceiling())
        {
            format!(
                "decision card '{}' reached the agent turn-cap ceiling ({ceiling} turns; \
                 {AGENT_MAX_TURN_CAP_MULTIPLIER}x the run's initial cap of {initial}): \
                 raising max_turns_per_worker further is owner-only; the owner must answer it \
                 in the Hub UI or local CLI, never through MCP",
                card.id
            )
        } else {
            format!(
                "decision card '{}' is on a run with no recorded initial turn cap \
                 (owner-only): an agent cannot approve it; the owner must answer it in the \
                 Hub UI or local CLI, never through MCP",
                card.id
            )
        }
    } else if card.kind == DecisionKind::BudgetPause {
        format!(
            "decision card '{}' is a cost-cap budget pause (owner-only): an agent cannot \
             approve it or raise max_cost_usd; the owner must answer it in the Hub UI or \
             local CLI, never through MCP",
            card.id
        )
    } else {
        format!(
            "decision card '{}' ({:?}) is an owner gate decision: an agent cannot approve it; \
             the owner must answer it in the Hub UI or local CLI, never through MCP",
            card.id, card.kind
        )
    }
}

/// Validates and authorises a steering message inside the scheduler. Owners may steer any
/// non-terminal run; agents are refused while any decision card is pending or the owner has
/// paused the run.
pub(crate) fn handle_run_steered(
    snapshot: &RunSnapshot,
    channel: &str,
    message: &str,
    actor: &str,
) -> Result<Vec<SchedulerAction>, CoreError> {
    if channel != "all" {
        MemberName::parse(channel)?;
    }
    if message.trim().is_empty() {
        return Err(CoreError::InvalidConfig(
            "empty steering message".to_owned(),
        ));
    }
    if !is_owner_actor(actor) {
        require_agent_control_allowed(snapshot, "steer the run")?;
    }
    Ok(Vec::new())
}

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
        .retain(|a| action_ticket_id(a).is_none_or(|t| !tickets.contains(t)));
    prune_env_cards(snapshot, |action| {
        action_ticket_id(action).is_some_and(|t| tickets.contains(t))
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

/// Checks whether reassigning `target` to `(provider, model, family)` would put two
/// blind-council judges (in the active round or next planned round) onto the same model family.
pub fn council_judge_family_conflict(
    snapshot: &RunSnapshot,
    target: &ModelTarget,
    provider: &str,
    model: &str,
    family: &ModelFamily,
) -> Option<String> {
    let judges = match (&snapshot.council, target) {
        (Some(round), _) => round.expected_judges.clone(),
        (None, ModelTarget::Member(member)) => {
            let (seq, _) = parse_judge_slot(member.as_str())?;
            if seq < snapshot.next_council_seq {
                return None;
            }
            planned_council_judges(snapshot, seq)?
        }
        (None, ModelTarget::Role(RoleId::Verifier)) => {
            planned_council_judges(snapshot, snapshot.next_council_seq)?
        }
        (None, ModelTarget::Role(_)) => return None,
    };
    if judges.len() < 2 {
        return None;
    }
    let affected: Vec<&MemberName> = match target {
        ModelTarget::Member(member) => judges
            .iter()
            .filter(|(m, _)| m == member)
            .map(|(m, _)| m)
            .collect(),
        ModelTarget::Role(RoleId::Verifier) => judges
            .iter()
            .filter(|(m, _)| snapshot.active_member_reassignment(m).is_none())
            .map(|(m, _)| m)
            .collect(),
        ModelTarget::Role(_) => Vec::new(),
    };
    if affected.is_empty() {
        return None;
    }
    let resulting: Vec<(&MemberName, &ModelFamily)> = judges
        .iter()
        .map(|(m, fam)| (m, if affected.contains(&m) { family } else { fam }))
        .collect();
    for judge in &affected {
        if let Some((other, _)) = resulting
            .iter()
            .find(|(m, fam)| m != judge && **fam == *family)
        {
            return Some(format!(
                "cross-family council judge rule: assigning '{target}' to {provider}/{model} \
                 would share family {family:?} with '{other}'"
            ));
        }
    }
    None
}

fn parse_judge_slot(name: &str) -> Option<(u64, usize)> {
    let (seq, idx) = name.strip_prefix("judge-")?.split_once('-')?;
    Some((seq.parse().ok()?, idx.parse().ok()?))
}

fn planned_council_judges(
    snapshot: &RunSnapshot,
    seq: u64,
) -> Option<Vec<(MemberName, ModelFamily)>> {
    if !snapshot.rigour.requires_blind_council() {
        return None;
    }
    let plan = CouncilPlan::from_healthy_families(&snapshot.healthy_families).ok()?;
    let mut judges = Vec::with_capacity(plan.judge_count());
    for (idx, default_fam) in (1..).zip(plan.families()) {
        let member = MemberName::parse(&format!("judge-{seq}-{idx}")).ok()?;
        let fam = snapshot
            .active_model_reassignment(&member, RoleId::Verifier)
            .map_or(default_fam, |r| r.family.clone());
        judges.push((member, fam));
    }
    Some(judges)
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
    if !is_owner_actor(&reassignment.actor) {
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
                && is_judge_inflight(&round.id, judge, Some(&round.submitted_judges), inflight)
            {
                return Err(CoreError::InvalidTransition {
                    from: snapshot.stage().as_str().to_owned(),
                    event: "ModelReassigned".to_owned(),
                    reason: format!(
                        "cannot reassign '{judge}' from family {current_family:?} to {:?} while \
                         its blind council turn in '{}' is in flight; wait for the turn to finish, \
                         then reassign (pausing holds follow-up work, not an in-flight turn)",
                        reassignment.family, round.id
                    ),
                });
            }
        }
        if !affected.is_empty()
            && reassignment.family_rule_override.is_none()
            && let Some(rule) = council_judge_family_conflict(
                snapshot,
                &reassignment.target,
                &reassignment.provider,
                &reassignment.model,
                &reassignment.family,
            )
        {
            return Err(CoreError::InvalidTransition {
                from: snapshot.stage().as_str().to_owned(),
                event: "ModelReassigned".to_owned(),
                reason: format!("{rule} (pass owner override to bypass)"),
            });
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
