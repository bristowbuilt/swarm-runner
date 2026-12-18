//! Pure budget predicates, card copy, and honest read-side ceiling/coverage summaries.

use crate::error::CoreError;
use crate::gates::{
    BUDGET_COST_CAP_GATE_ID, BUDGET_TURN_CAP_GATE_ID, DecisionKind, DecisionStatus,
};
use crate::ids::MemberName;
use crate::scheduler_messages::SchedulerAction;
use crate::scheduler_pause::open_pause_decision;
use crate::scheduler_types::{PauseReason, RunSnapshot, RunState};
use crate::types::AGENT_MAX_TURN_CAP_MULTIPLIER;

/// Whether the run's total cost ceiling (`max_cost_usd`) has been reached or exceeded.
pub(crate) fn is_cost_cap_tripped(snapshot: &RunSnapshot) -> bool {
    let spent = snapshot.usage.cost_usd.unwrap_or(0.0);
    snapshot
        .budget
        .max_cost_usd
        .is_some_and(|cap| !spent.is_finite() || spent >= cap)
}

/// Whether any worker has reached or exceeded the current `max_turns_per_worker` cap.
pub(crate) fn is_turn_cap_tripped(snapshot: &RunSnapshot) -> bool {
    snapshot.peak_member_turns > 0
        && snapshot.peak_member_turns >= snapshot.budget.max_turns_per_worker
}

/// Whether the hard per-worker turn ceiling an agent may grant (`3x` the run's initial cap)
/// has already been reached or exceeded, or cannot be verified (no recorded initial cap).
pub(crate) fn is_agent_turn_cap_ceiling_reached(snapshot: &RunSnapshot) -> bool {
    let Some(ceiling) = snapshot.agent_max_turns_per_worker_ceiling() else {
        return true;
    };
    snapshot.budget.max_turns_per_worker >= ceiling || snapshot.peak_member_turns >= ceiling
}

/// Single rule for both budget caps (cost cap and per-worker turn cap): whenever either cap
/// is crossed — paused or not, and before any held work is released — opens (or upgrades/refreshes)
/// a `BudgetPause` decision card so no further turn is dispatched while over budget.
pub(crate) fn enforce_budget_caps(
    snapshot: &mut RunSnapshot,
    member_hint: Option<(&MemberName, u32)>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let cost_tripped = is_cost_cap_tripped(snapshot);
    let turn_tripped = is_turn_cap_tripped(snapshot);
    if !cost_tripped && !turn_tripped {
        return Ok(Vec::new());
    }
    let (gate_id, copy) = if cost_tripped {
        (BUDGET_COST_CAP_GATE_ID, Some(cost_cap_card_copy(snapshot)))
    } else {
        let limit = snapshot.budget.max_turns_per_worker;
        let copy = match member_hint {
            Some((member, turns)) if turns >= limit => {
                Some(turn_cap_card_copy(snapshot, Some(member), turns, limit))
            }
            Some(_) => None,
            None => Some(turn_cap_card_copy(
                snapshot,
                None,
                snapshot.peak_member_turns,
                limit,
            )),
        };
        (BUDGET_TURN_CAP_GATE_ID, copy)
    };
    if let Some(card) = snapshot
        .decisions
        .iter_mut()
        .find(|c| c.status == DecisionStatus::Pending && c.kind == DecisionKind::BudgetPause)
    {
        // Never downgrade a pending cost-cap card to a turn-cap card; only refresh copy when
        // this event carries a tripped-cap update.
        let keep_cost_gate =
            card.gate_id.as_deref() == Some(BUDGET_COST_CAP_GATE_ID) && !cost_tripped;
        if !keep_cost_gate && let Some((title, body)) = copy {
            card.gate_id = Some(gate_id.to_owned());
            card.title = title;
            card.body = body;
        }
        return Ok(Vec::new());
    }
    let (title, body) = copy.unwrap_or_else(|| {
        turn_cap_card_copy(
            snapshot,
            None,
            snapshot.peak_member_turns,
            snapshot.budget.max_turns_per_worker,
        )
    });
    open_pause_decision(
        snapshot,
        DecisionKind::BudgetPause,
        PauseReason::BudgetExceeded,
        Some(gate_id.to_owned()),
        title,
        body,
    )
}

/// Title and body for a cost-cap (or dual cost+turn) `BudgetPause` card, including an honest
/// note whenever turns reported no dollar cost.
pub(crate) fn cost_cap_card_copy(snapshot: &RunSnapshot) -> (String, String) {
    let spent = snapshot.usage.cost_usd.unwrap_or(0.0);
    let limit = snapshot.budget.max_cost_usd.unwrap_or(0.0);
    let note = if snapshot.unreported_cost_turns == 0 {
        String::new()
    } else {
        format!(
            "\n\nNote: {} turn(s) so far reported no dollar cost (subscription or non-billing \
             driver), so the measured spend above is a floor, not total spend.",
            snapshot.unreported_cost_turns
        )
    };
    if is_turn_cap_tripped(snapshot) {
        let turn_limit = snapshot.budget.max_turns_per_worker;
        let peak = snapshot.peak_member_turns;
        let floor = turn_limit.max(peak);
        (
            format!(
                "Run spend reached budget cap (${spent:.2} / ${limit:.2}) and worker turn limit \
                 ({peak}/{turn_limit})"
            ),
            format!(
                "Both the run cost ceiling (${spent:.2} / ${limit:.2}) and per-worker turn limit \
                 ({peak}/{turn_limit}) were reached. Raising max_cost_usd is owner-only; \
                 approving requires both new_max_cost_usd above ${spent:.2} and \
                 new_max_turns_per_worker above {floor} (or reject to cancel).{note}"
            ),
        )
    } else {
        (
            format!("Run spend reached budget cap (${spent:.2} / ${limit:.2})"),
            format!(
                "Raise --max-cost-usd above ${spent:.2} to continue (owner-only), or reject to \
                 cancel run.{note}"
            ),
        )
    }
}

/// Title and body for a pure per-worker turn-cap `BudgetPause` card, clearly indicating when
/// the agent's 3x turn-cap ceiling has been reached (or no initial cap is recorded) and owner
/// approval is required.
pub(crate) fn turn_cap_card_copy(
    snapshot: &RunSnapshot,
    member: Option<&MemberName>,
    turns: u32,
    limit: u32,
) -> (String, String) {
    let who = member.map_or_else(|| "A worker".to_owned(), |m| format!("Worker '@{m}'"));
    let Some((initial, ceiling)) = snapshot
        .initial_max_turns_per_worker()
        .zip(snapshot.agent_max_turns_per_worker_ceiling())
    else {
        return (
            format!("{who} reached turn limit ({turns}/{limit}) — owner approval required"),
            format!(
                "{who} reached the per-worker turn limit ({turns}/{limit}). This run has no \
                 recorded initial turn cap, so only the owner may raise max_turns_per_worker \
                 above {turns} in the Hub UI or local CLI (or reject to cancel)."
            ),
        );
    };
    if is_agent_turn_cap_ceiling_reached(snapshot) {
        (
            format!("{who} reached turn limit ({turns}/{limit}) — owner approval required"),
            format!(
                "{who} reached the agent turn-cap ceiling ({ceiling} turns; \
                 {AGENT_MAX_TURN_CAP_MULTIPLIER}x the run's initial cap of {initial}). Only the \
                 owner may raise max_turns_per_worker above {turns} in the Hub UI or local CLI \
                 (or reject to cancel)."
            ),
        )
    } else {
        (
            format!("{who} reached turn limit ({turns}/{limit})"),
            format!(
                "Raise max_turns_per_worker above {turns} to continue (an agent may approve up to \
                 {ceiling}, {AGENT_MAX_TURN_CAP_MULTIPLIER}x the initial cap of {initial}; higher \
                 or rejecting requires the owner)."
            ),
        )
    }
}

/// Plain-English notice for launch output when no dollar cost ceiling is configured.
pub fn cost_ceiling_launch_note(max_cost_usd: Option<f64>) -> Option<String> {
    if max_cost_usd.is_some() {
        return None;
    }
    Some(
        "no cost ceiling (max_cost_usd) is in force for this run; configure [budget].max_cost_usd \
         or pass --max-cost-usd to enforce a dollar cap"
            .to_owned(),
    )
}

/// Plain-English budget ceiling and cost-coverage summary for `RunSnapshotResponse` / `status`.
pub fn budget_status_note(snapshot: &RunSnapshot) -> String {
    let unreported = snapshot.unreported_cost_turns;
    match (snapshot.budget.max_cost_usd, unreported) {
        (None, 0) => "no cost ceiling (max_cost_usd) is in force for this run".to_owned(),
        (None, n) => format!(
            "no cost ceiling (max_cost_usd) is in force for this run; {n} turn(s) reported no \
             dollar cost (measured spend is a floor, not total spend)"
        ),
        (Some(cap), 0) => {
            format!("cost ceiling ${cap:.2} is in force (measured spend; 0 turns reported no cost)")
        }
        (Some(cap), n) => format!(
            "cost ceiling ${cap:.2} applies to measured spend only; {n} turn(s) reported no \
             dollar cost (measured spend is a floor, not total spend)"
        ),
    }
}

pub(crate) fn apply_budget_raise(
    snapshot: &mut RunSnapshot,
    new_max_cost_usd: Option<f64>,
    new_max_turns_per_worker: Option<u32>,
) {
    if let Some(cap) = new_max_cost_usd {
        snapshot.budget.max_cost_usd = Some(cap);
    }
    if let Some(turns) = new_max_turns_per_worker {
        snapshot.budget.max_turns_per_worker = turns;
    }
}

/// A budget approval must lift every cap that tripped: a cost cap above the spend so far, and
/// a turn cap above the current cap (and highest recorded worker turns). An empty or partial
/// approval would only re-trip at once.
pub(crate) fn check_budget_raise(
    snapshot: &RunSnapshot,
    card_gate_id: Option<&str>,
    new_max_cost_usd: Option<f64>,
    new_max_turns_per_worker: Option<u32>,
) -> Result<(), CoreError> {
    let spent = snapshot.usage.cost_usd.unwrap_or(0.0);
    let cost_tripped =
        card_gate_id == Some(BUDGET_COST_CAP_GATE_ID) || is_cost_cap_tripped(snapshot);
    let turn_tripped =
        card_gate_id == Some(BUDGET_TURN_CAP_GATE_ID) || is_turn_cap_tripped(snapshot);
    let mut missing = Vec::new();
    if cost_tripped && !new_max_cost_usd.is_some_and(|cap| cap > spent) {
        missing.push(format!("new_max_cost_usd above the ${spent:.2} spent"));
    }
    if turn_tripped || !cost_tripped {
        let floor = snapshot
            .budget
            .max_turns_per_worker
            .max(snapshot.peak_member_turns);
        if new_max_turns_per_worker.is_none_or(|t| t <= floor) {
            missing.push(format!(
                "new_max_turns_per_worker above the current {floor}"
            ));
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    Err(CoreError::InvalidTransition {
        from: RunState::Paused.as_str().to_owned(),
        event: "DecisionResolved".to_owned(),
        reason: format!("approving a budget pause needs {}", missing.join(" and ")),
    })
}
