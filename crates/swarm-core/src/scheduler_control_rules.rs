//! Pure scheduler control rules: agent authority checks, runtime model reassignment
//! application (including blind-council judge slots), and moot card re-run pruning.

use crate::controls::{Actor, ModelReassignment, ModelTarget};
use crate::council::CouncilPlan;
use crate::error::CoreError;
use crate::gates::{BUDGET_TURN_CAP_GATE_ID, DecisionCard, DecisionKind, DecisionStatus};
use crate::ids::MemberName;
use crate::scheduler_budget::{is_agent_turn_cap_ceiling_reached, is_cost_cap_tripped};
use crate::scheduler_messages::SchedulerAction;
use crate::scheduler_rerun_guard::is_judge_inflight;
use crate::scheduler_types::{PauseReason, RunSnapshot, RunState};
use crate::types::{AGENT_MAX_TURN_CAP_MULTIPLIER, ModelFamily, RoleId, VerifierLens};

pub(crate) use crate::scheduler_card_prune::{
    is_action_moot_for_card, prune_moot_card_reruns, prune_moot_final_card_reruns,
};

const OWNER_UI_HINT: &str =
    "the owner must answer it in the Hub UI or local CLI, never through MCP";

/// Whether an agent (`hub-mcp`) may run a mutating run/ticket/model control on `snapshot`.
/// Refuses whenever any decision card is pending or an explicit owner pause is active.
pub fn require_agent_control_allowed(
    snapshot: &RunSnapshot,
    action: &str,
) -> Result<(), CoreError> {
    if let Some(card) = snapshot.pending_card() {
        return Err(CoreError::invalid_transition(
            snapshot.state.as_str(),
            action,
            format!(
                "run '{}' is waiting on owner decision card '{}' ({:?}): an agent cannot \
                 {action}; the owner must approve it in the Hub UI or local CLI",
                snapshot.run_id, card.id, card.kind
            ),
        ));
    }
    if snapshot.state == RunState::Paused
        && snapshot.pause_reason == Some(PauseReason::OwnerRequested)
    {
        return Err(CoreError::invalid_transition(
            snapshot.state.as_str(),
            action,
            format!(
                "run '{}' is paused by the owner (owner-only): an agent cannot {action}; wait \
                 for the owner to resume it in the Hub UI or local CLI",
                snapshot.run_id
            ),
        ));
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
/// An authenticated project peer can decide the current card under the same scheduler
/// validation as the owner. An unscoped agent may only approve a per-worker turn-cap
/// `BudgetPause` card below the 3x agent turn ceiling (with no cost ceiling trip, no
/// `max_cost_usd` raise, and no explicit owner pause); every other card and every rejection is
/// owner-only.
pub fn check_decision_resolution_authority(
    snapshot: &RunSnapshot,
    card: &DecisionCard,
    status: DecisionStatus,
    new_max_cost_usd: Option<f64>,
    new_max_turns_per_worker: Option<u32>,
    actor: Actor,
) -> Result<(), CoreError> {
    if actor.is_owner() {
        return Ok(());
    }
    let refuse = |reason: String| {
        CoreError::invalid_transition(snapshot.state.as_str(), "DecisionResolved", reason)
    };
    if actor == Actor::ProjectAgent {
        // Decide the live card, never a superseded one or an explicit operator stop.
        if snapshot.state != RunState::Paused
            || snapshot.pause_reason == Some(PauseReason::OwnerRequested)
            || snapshot.pending_card() != Some(card)
        {
            return Err(refuse(
                "project decision requires the current card and no owner pause".into(),
            ));
        }
        return Ok(());
    }
    if status != DecisionStatus::Approved {
        return Err(refuse(format!(
            "rejecting decision card '{}' (cancelling the run) is owner-only: an agent may \
             never reject any decision card; {OWNER_UI_HINT}",
            card.id
        )));
    }
    if new_max_cost_usd.is_some() {
        return Err(refuse(format!(
            "raising max_cost_usd is owner-only; {OWNER_UI_HINT}"
        )));
    }
    // Only the internal execution dispatcher constructs coordinator resolutions.
    // Public controls clamp coordinator to Agent before submitting an event.
    if actor.is_in_run_coordinator()
        && new_max_turns_per_worker.is_none()
        && snapshot.state == RunState::Paused
        && snapshot.pause_reason == Some(PauseReason::for_card(card.kind))
        && snapshot.pending_card() == Some(card)
        && snapshot
            .budget
            .max_cost_usd
            .is_some_and(|n| n.is_finite() && n > 0.0)
        && !is_cost_cap_tripped(snapshot)
        && !crate::scheduler_budget::is_turn_cap_tripped(snapshot)
        && snapshot.unreported_cost_turns == 0
        && matches!(
            card.kind,
            DecisionKind::PlanReview
                | DecisionKind::CouncilEscalation
                | DecisionKind::EnvironmentFault
        )
    {
        return Ok(());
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
             {initial}): higher turn caps are owner-only; {OWNER_UI_HINT}"
        )));
    }
    Ok(())
}

fn owner_card_refusal_detail(snapshot: &RunSnapshot, card: &DecisionCard) -> String {
    if snapshot.pause_reason == Some(PauseReason::OwnerRequested) {
        return format!(
            "run '{}' is paused by the owner (owner-only): an agent cannot approve decision \
             card '{}'; wait for the owner in the Hub UI or local CLI",
            snapshot.run_id, card.id
        );
    }
    let prefix = if card.kind == DecisionKind::BudgetPause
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
                 raising max_turns_per_worker further is owner-only",
                card.id
            )
        } else {
            format!(
                "decision card '{}' is on a run with no recorded initial turn cap \
                 (owner-only): an agent cannot approve it",
                card.id
            )
        }
    } else if card.kind == DecisionKind::BudgetPause {
        format!(
            "decision card '{}' is a cost-cap budget pause (owner-only): an agent cannot \
             approve it or raise max_cost_usd",
            card.id
        )
    } else {
        format!(
            "decision card '{}' ({:?}) is an owner gate decision: an agent cannot approve it",
            card.id, card.kind
        )
    };
    format!("{prefix}; {OWNER_UI_HINT}")
}

/// Validates and authorises a steering message inside the scheduler. Owners may steer any
/// non-terminal run; agents are refused while any decision card is pending or the owner has
/// paused the run.
pub(crate) fn handle_run_steered(
    snapshot: &RunSnapshot,
    channel: &str,
    message: &str,
    actor: Actor,
) -> Result<Vec<SchedulerAction>, CoreError> {
    if channel != "all" {
        MemberName::parse(channel)?;
    }
    if message.trim().is_empty() {
        return Err(CoreError::InvalidConfig(
            "empty steering message".to_owned(),
        ));
    }
    if !actor.is_owner() {
        require_agent_control_allowed(snapshot, "steer the run")?;
    }
    Ok(Vec::new())
}

fn affected_judges<'a>(
    snapshot: &RunSnapshot,
    judges: &'a [(MemberName, ModelFamily)],
    target: &ModelTarget,
) -> Vec<&'a (MemberName, ModelFamily)> {
    match target {
        ModelTarget::Member(member) => judges.iter().filter(|(m, _)| m == member).collect(),
        ModelTarget::Lens(VerifierLens::BlindJudge) => judges
            .iter()
            .filter(|(m, _)| snapshot.active_member_reassignment(m).is_none())
            .collect(),
        ModelTarget::Role(RoleId::Verifier) => {
            if snapshot
                .active_lens_reassignment(VerifierLens::BlindJudge)
                .is_some()
            {
                return Vec::new();
            }
            judges
                .iter()
                .filter(|(m, _)| snapshot.active_member_reassignment(m).is_none())
                .collect()
        }
        ModelTarget::Lens(_) | ModelTarget::Role(_) => Vec::new(),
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
        (
            None,
            ModelTarget::Lens(VerifierLens::BlindJudge) | ModelTarget::Role(RoleId::Verifier),
        ) => planned_council_judges(snapshot, snapshot.next_council_seq)?,
        (None, ModelTarget::Lens(_) | ModelTarget::Role(_)) => return None,
    };
    if judges.len() < 2 {
        return None;
    }
    let affected: Vec<&MemberName> = affected_judges(snapshot, &judges, target)
        .into_iter()
        .map(|(m, _)| m)
        .collect();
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
            .active_model_reassignment(&member, RoleId::Verifier, Some(VerifierLens::BlindJudge))
            .map_or(default_fam, |r| r.family.clone());
        judges.push((member, fam));
    }
    Some(judges)
}

/// Applies a runtime model reassignment in the scheduler:
/// - Enforces agent authority and open-card rules.
/// - Updates active council `expected_judges` for `ModelTarget::Member`,
///   `ModelTarget::Lens(VerifierLens::BlindJudge)`, and `ModelTarget::Role(RoleId::Verifier)`
///   (respecting `Member > Lens > Role` precedence), refusing cross-family changes to any
///   judge whose turn is currently in flight or un-overridden family collisions between judges.
pub(crate) fn apply_model_reassignment(
    snapshot: &mut RunSnapshot,
    reassignment: ModelReassignment,
    inflight: &[SchedulerAction],
) -> Result<Vec<SchedulerAction>, CoreError> {
    if !reassignment.actor.is_owner() {
        if reassignment.family_rule_override.is_some() {
            return Err(snapshot.refuse(
                "ModelReassigned",
                format!("overriding cross-family model rules is owner-only; {OWNER_UI_HINT}"),
            ));
        }
        require_agent_control_allowed(snapshot, "reassign models")?;
    }
    if let Some(round) = snapshot.council.as_ref() {
        let affected: Vec<(MemberName, ModelFamily)> =
            affected_judges(snapshot, &round.expected_judges, &reassignment.target)
                .into_iter()
                .cloned()
                .collect();
        for (judge, current_family) in &affected {
            if *current_family != reassignment.family
                && is_judge_inflight(&round.id, judge, Some(&round.submitted_judges), inflight)
            {
                return Err(CoreError::invalid_transition(
                    snapshot.stage().as_str(),
                    "ModelReassigned",
                    format!(
                        "cannot reassign '{judge}' from family {current_family:?} to {:?} while \
                         its blind council turn in '{}' is in flight; wait for the turn to finish, \
                         then reassign (pausing holds follow-up work, not an in-flight turn)",
                        reassignment.family, round.id
                    ),
                ));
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
            return Err(CoreError::invalid_transition(
                snapshot.stage().as_str(),
                "ModelReassigned",
                format!("{rule} (pass owner override to bypass)"),
            ));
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
