//! `@coordinator`'s ticket decisions: plan/append, retry, re-spec and cancel.

use crate::controls::Actor;
use crate::error::CoreError;
use crate::ids::TicketId;
use crate::scheduler::require_state;
use crate::scheduler_control_rules::{
    prune_moot_card_reruns, prune_moot_final_card_reruns, require_agent_control_allowed,
};
use crate::scheduler_council::add_confirmed;
use crate::scheduler_final::enter_final_verification_if_done;
use crate::scheduler_messages::SchedulerAction;
use crate::scheduler_tickets::{find_ticket_mut, locked_spec, schedule_ready_tickets};
use crate::scheduler_types::{RunSnapshot, RunState};
use crate::spec::SpecState;
use crate::ticket::{Ticket, TicketDag, TicketState};

/// Resets coordinator-supplied tickets so they cannot smuggle in progress or SHAs.
fn sanitize_new_tickets(snapshot: &RunSnapshot, tickets: Vec<Ticket>) -> Vec<Ticket> {
    tickets
        .into_iter()
        .map(|mut t| {
            t.state = TicketState::WaitingDeps;
            t.base_sha.clone_from(&snapshot.run_root_head);
            t.head_sha = None;
            t.merged_sha = None;
            t.revision_count = 0;
            t
        })
        .collect()
}

pub(crate) fn handle_plan_submitted(
    snapshot: &mut RunSnapshot,
    tickets: Vec<Ticket>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    require_state(snapshot, RunState::Planning, "PlanSubmitted")?;
    // A delegated revision can rearrange the draft, never extend its fence.
    // An explicit subsequent owner plan approval supersedes that constraint.
    if let Some(card) = snapshot.decisions.iter().rev().find(|card| {
        card.kind == crate::gates::DecisionKind::PlanReview
            && card.status == crate::gates::DecisionStatus::Approved
    }) && card.resolution_choice.as_deref() == Some("revise_plan")
        && card
            .resolution_note
            .as_deref()
            .is_some_and(|n| n.starts_with("execution:"))
    {
        let Some(SchedulerAction::WakeCoordinatorKickoff { draft, .. }) =
            card.reruns.first().map(|r| &r.action)
        else {
            return Err(CoreError::CorruptState(
                "missing delegated plan draft".into(),
            ));
        };
        let paths: std::collections::BTreeSet<_> =
            draft.iter().flat_map(|t| &t.owned_paths).collect();
        if tickets
            .iter()
            .flat_map(|t| &t.owned_paths)
            .any(|path| !paths.contains(path))
        {
            return Err(snapshot.refuse(
                "PlanSubmitted",
                "a delegated revision cannot widen the draft's owned paths",
            ));
        }
    }
    let dag = TicketDag::new(sanitize_new_tickets(snapshot, tickets))?;
    snapshot.tickets = dag.into_tickets();
    snapshot.set_stage(RunState::Running);
    let mut actions = Vec::new();
    schedule_ready_tickets(snapshot, &mut actions);
    Ok(actions)
}

pub(crate) fn handle_tickets_appended(
    snapshot: &mut RunSnapshot,
    tickets: Vec<Ticket>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    if !matches!(
        snapshot.stage(),
        RunState::Running | RunState::FinalVerification | RunState::BlindCouncil
    ) {
        return Err(CoreError::invalid_transition(
            snapshot.stage().as_str(),
            "TicketsAppended",
            "tickets can only be appended while Running, FinalVerification, or BlindCouncil",
        ));
    }
    if snapshot
        .council
        .as_ref()
        .is_some_and(|round| round.status == crate::council::CouncilStatus::Fixing)
    {
        return Err(CoreError::invalid_transition(
            snapshot.stage().as_str(),
            "TicketsAppended",
            "tickets cannot be appended while a council fix round is in flight; confirmed \
             findings would be wiped",
        ));
    }
    if tickets.is_empty() {
        return Err(CoreError::InvalidConfig(
            "TicketsAppended must carry at least one ticket".to_owned(),
        ));
    }
    let merged_ids: std::collections::BTreeSet<_> = snapshot
        .tickets
        .iter()
        .filter(|t| t.state == TicketState::Merged)
        .map(|t| t.id.clone())
        .collect();
    let mut incoming = sanitize_new_tickets(snapshot, tickets);
    for ticket in &mut incoming {
        ticket.depends_on.retain(|dep| !merged_ids.contains(dep));
    }
    let mut combined = snapshot.tickets.clone();
    combined.extend(incoming);
    let dag = TicketDag::new(combined)?;
    snapshot.tickets = dag.into_tickets();
    if let Some(round) = snapshot.council.take() {
        // A round replaced mid-audit still leaves what its audit confirmed so far.
        add_confirmed(&round, &snapshot.run_id, &mut snapshot.unresolved_defects);
    }
    snapshot.prev_council_head = None;
    snapshot.prev_council_findings.clear();
    snapshot.set_stage(RunState::Running);
    prune_moot_final_card_reruns(snapshot);
    let mut actions = Vec::new();
    schedule_ready_tickets(snapshot, &mut actions);
    Ok(actions)
}

pub(crate) fn handle_ticket_retried(
    snapshot: &mut RunSnapshot,
    ticket_id: &TicketId,
    actor: Actor,
) -> Result<Vec<SchedulerAction>, CoreError> {
    if !actor.is_owner() && !actor.is_in_run_coordinator() {
        require_agent_control_allowed(snapshot, &format!("retry ticket '{ticket_id}'"))?;
    }
    let state = snapshot.ticket(ticket_id)?.state;
    if !matches!(
        state,
        TicketState::SpecAuthoring
            | TicketState::SpecReview
            | TicketState::Building
            | TicketState::DiffReview
    ) {
        return Err(CoreError::invalid_transition(
            state.as_str(),
            "TicketRetried",
            "only in-progress tickets can be retried",
        ));
    }
    let build = !snapshot.requires_independent_spec() || locked_spec(snapshot, ticket_id).is_some();
    let ticket = find_ticket_mut(&mut snapshot.tickets, ticket_id)?;
    ticket.head_sha = None;
    ticket.revision_count = 0;
    let ticket_id = ticket_id.clone();
    let action = if build {
        ticket.state = TicketState::Building;
        SchedulerAction::DispatchBuilder {
            ticket_id: ticket_id.clone(),
        }
    } else {
        ticket.state = TicketState::SpecAuthoring;
        SchedulerAction::DispatchSpecAuthor {
            ticket_id: ticket_id.clone(),
        }
    };
    prune_moot_card_reruns(snapshot, &[ticket_id]);
    Ok(vec![action])
}

/// Supersedes every live spec of an in-progress ticket and sends it back to `@spec-author`.
/// `ticket_builders` is kept, so the ticket's builder still cannot author or review its spec.
pub(crate) fn handle_ticket_respecced(
    snapshot: &mut RunSnapshot,
    ticket_id: &TicketId,
    reason: &str,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let invalid =
        |from: &str, reason: &str| CoreError::invalid_transition(from, "TicketRespecced", reason);
    if !snapshot.requires_independent_spec() {
        return Err(invalid(
            snapshot.stage().as_str(),
            "this rigour has no specs",
        ));
    }
    if reason.trim().is_empty() {
        return Err(CoreError::InvalidConfig(
            "TicketRespecced needs a non-empty reason".to_owned(),
        ));
    }
    let state = snapshot.ticket(ticket_id)?.state;
    if !matches!(
        state,
        TicketState::SpecAuthoring
            | TicketState::SpecReview
            | TicketState::Building
            | TicketState::DiffReview
    ) {
        return Err(invalid(
            state.as_str(),
            "only in-progress tickets can be re-specced",
        ));
    }
    for spec in snapshot
        .specs
        .iter_mut()
        .filter(|s| &s.ticket_id == ticket_id && s.state != SpecState::Superseded)
    {
        spec.supersede();
    }
    let ticket = find_ticket_mut(&mut snapshot.tickets, ticket_id)?;
    ticket.state = TicketState::SpecAuthoring;
    ticket.head_sha = None;
    ticket.revision_count = 0;
    prune_moot_card_reruns(snapshot, std::slice::from_ref(ticket_id));
    Ok(vec![SchedulerAction::DispatchSpecAuthor {
        ticket_id: ticket_id.clone(),
    }])
}

pub(crate) fn handle_ticket_cancelled(
    snapshot: &mut RunSnapshot,
    ticket_id: &TicketId,
    actor: Actor,
) -> Result<Vec<SchedulerAction>, CoreError> {
    if !actor.is_owner() && !actor.is_in_run_coordinator() {
        require_agent_control_allowed(snapshot, &format!("cancel ticket '{ticket_id}'"))?;
    }
    let state = snapshot.ticket(ticket_id)?.state;
    if matches!(
        state,
        TicketState::Merged | TicketState::MergeQueued | TicketState::Cancelled
    ) {
        return Err(CoreError::invalid_transition(
            state.as_str(),
            "TicketCancelled",
            "merged, merge-queued, or cancelled tickets cannot be cancelled",
        ));
    }
    let mut doomed = vec![ticket_id.clone()];
    while let Some(next) = snapshot.tickets.iter().find(|t| {
        !doomed.contains(&t.id)
            && t.state != TicketState::Merged
            && t.depends_on.iter().any(|d| doomed.contains(d))
    }) {
        doomed.push(next.id.clone());
    }
    for ticket in snapshot
        .tickets
        .iter_mut()
        .filter(|t| doomed.contains(&t.id))
    {
        ticket.state = TicketState::Cancelled;
    }
    prune_moot_card_reruns(snapshot, &doomed);
    if snapshot
        .tickets
        .iter()
        .all(|t| t.state == TicketState::Cancelled)
    {
        snapshot.set_stage(RunState::Cancelled);
        return Ok(vec![SchedulerAction::CancelRun]);
    }
    let mut actions = Vec::new();
    enter_final_verification_if_done(snapshot, &mut actions);
    Ok(actions)
}
