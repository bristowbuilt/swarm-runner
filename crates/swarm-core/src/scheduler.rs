use crate::error::CoreError;
use crate::gates::DecisionKind;
use crate::ids::TicketId;
use crate::scheduler_council::{
    handle_council_audit, handle_council_fix_merged, handle_council_judge,
};
use crate::scheduler_final::{
    enter_final_verification_if_done, handle_final_check_completed, handle_required_checks,
    handle_turn_failed, handle_turn_usage, open_pause_decision,
};
use crate::scheduler_final_override::{
    handle_decision_resolved, handle_owner_paused, handle_owner_resumed,
};
use crate::scheduler_tickets::{
    find_ticket_mut, handle_builder_committed, handle_diff_signoff, handle_fast_check_completed,
    handle_merge_completed, handle_merge_conflict, handle_red_test_evaluated,
    handle_spec_submitted, handle_spec_verdict, locked_spec, schedule_ready_tickets,
};
use crate::scheduler_types::{DiffSignoffPayload, FastCheckPayload, FinalCheckPayload};
use crate::spec::SpecState;
use crate::ticket::{Ticket, TicketDag, TicketState};

pub use crate::scheduler_types::{
    CoordinatorException, PauseReason, RunSnapshot, RunState, SchedulerAction, SchedulerEvent,
};

/// Deterministic Rust workflow state machine replacing prose orchestration.
#[derive(Debug, Clone, Copy, Default)]
pub struct WorkflowScheduler;

impl WorkflowScheduler {
    #[expect(
        clippy::too_many_lines,
        reason = "flat single-level dispatch over every SchedulerEvent variant"
    )]
    pub fn advance(
        snapshot: &mut RunSnapshot,
        event: SchedulerEvent,
    ) -> Result<Vec<SchedulerAction>, CoreError> {
        if snapshot.state.is_terminal() {
            // Spend from a turn that finished after the run ended is still recorded.
            if let SchedulerEvent::TurnUsageRecorded { usage, .. } = &event {
                snapshot.usage.accumulate(usage);
                return Ok(Vec::new());
            }
            return Err(CoreError::InvalidTransition {
                from: snapshot.state.as_str().to_owned(),
                event: "any".to_owned(),
                reason: "run is already in a terminal state".to_owned(),
            });
        }
        let running = RunState::Running;
        match event {
            SchedulerEvent::RunLaunched { pre_split_tickets } => {
                handle_run_launched(snapshot, pre_split_tickets)
            }
            SchedulerEvent::PlanSubmitted { tickets } => handle_plan_submitted(snapshot, tickets),
            SchedulerEvent::TicketsAppended { tickets } => {
                handle_tickets_appended(snapshot, tickets)
            }
            SchedulerEvent::SpecSubmitted {
                ticket_id,
                spec_id,
                author,
                commit_sha,
                test_paths,
                non_goals,
            } => {
                require_state(snapshot, running, "SpecSubmitted")?;
                handle_spec_submitted(
                    snapshot,
                    ticket_id,
                    spec_id,
                    author,
                    commit_sha,
                    &test_paths,
                    non_goals,
                )
            }
            SchedulerEvent::RedTestEvaluated {
                ticket_id,
                spec_id,
                evidence,
            } => {
                require_state(snapshot, running, "RedTestEvaluated")?;
                handle_red_test_evaluated(snapshot, &ticket_id, &spec_id, evidence)
            }
            SchedulerEvent::SpecVerdictSubmitted {
                ticket_id,
                spec_id,
                verdict,
                file_hashes,
            } => {
                require_state(snapshot, running, "SpecVerdictSubmitted")?;
                handle_spec_verdict(snapshot, &ticket_id, &spec_id, verdict, &file_hashes)
            }
            SchedulerEvent::BuilderCommitted {
                ticket_id,
                builder,
                commit_sha,
            } => {
                require_state(snapshot, running, "BuilderCommitted")?;
                handle_builder_committed(snapshot, &ticket_id, builder, commit_sha)
            }
            SchedulerEvent::FastCheckCompleted {
                ticket_id,
                commit_sha,
                code_tree_oid,
                actor,
                status,
                summary,
                output,
                duration_ms,
                timestamp_utc,
            } => {
                require_state(snapshot, running, "FastCheckCompleted")?;
                let payload = FastCheckPayload {
                    ticket_id,
                    commit_sha,
                    code_tree_oid,
                    actor,
                    status,
                    summary,
                    output,
                    duration_ms,
                    timestamp_utc,
                };
                handle_fast_check_completed(snapshot, payload)
            }
            SchedulerEvent::DiffSignoffSubmitted {
                ticket_id,
                reviewer,
                builder,
                commit_sha,
                code_tree_oid,
                approved,
                summary,
                timestamp_utc,
            } => {
                require_state(snapshot, running, "DiffSignoffSubmitted")?;
                let payload = DiffSignoffPayload {
                    ticket_id,
                    reviewer,
                    builder,
                    commit_sha,
                    code_tree_oid,
                    approved,
                    summary,
                    timestamp_utc,
                };
                handle_diff_signoff(snapshot, payload)
            }
            SchedulerEvent::MergeCompleted {
                ticket_id,
                merged_sha,
                run_root,
            } => {
                require_state(snapshot, running, "MergeCompleted")?;
                handle_merge_completed(snapshot, &ticket_id, merged_sha, run_root)
            }
            SchedulerEvent::MergeConflict { ticket_id, detail } => {
                require_state(snapshot, running, "MergeConflict")?;
                handle_merge_conflict(snapshot, &ticket_id, detail)
            }
            SchedulerEvent::FinalCheckCompleted {
                kind,
                commit_sha,
                new_run_root_head,
                code_tree_oid,
                actor,
                status,
                summary,
                output,
                duration_ms,
                timestamp_utc,
            } => {
                require_state(snapshot, RunState::FinalVerification, "FinalCheckCompleted")?;
                let payload = FinalCheckPayload {
                    kind,
                    commit_sha,
                    new_run_root_head,
                    code_tree_oid,
                    actor,
                    status,
                    summary,
                    output,
                    duration_ms,
                    timestamp_utc,
                };
                handle_final_check_completed(snapshot, payload)
            }
            SchedulerEvent::CouncilJudgeSubmitted {
                round_id,
                judge,
                judge_family,
                findings,
            } => {
                require_state(snapshot, RunState::BlindCouncil, "CouncilJudgeSubmitted")?;
                handle_council_judge(snapshot, &round_id, &judge, &judge_family, findings)
            }
            SchedulerEvent::CouncilAuditSubmitted {
                round_id,
                finding_id,
                auditor,
                verdict,
                note,
            } => {
                require_state(snapshot, RunState::BlindCouncil, "CouncilAuditSubmitted")?;
                handle_council_audit(snapshot, &round_id, finding_id, &auditor, verdict, note)
            }
            SchedulerEvent::CouncilFixMerged { round_id, run_root } => {
                require_state(snapshot, RunState::BlindCouncil, "CouncilFixMerged")?;
                handle_council_fix_merged(snapshot, &round_id, run_root)
            }
            SchedulerEvent::TurnUsageRecorded {
                member,
                usage,
                member_turns,
            } => handle_turn_usage(snapshot, &member, &usage, member_turns),
            SchedulerEvent::TurnFailed {
                member,
                step,
                model,
                status,
                error,
            } => handle_turn_failed(snapshot, &member, &step, &model, &status, &error),
            SchedulerEvent::CoordinatorExceptionRaised(exc) => {
                if snapshot.state == RunState::Paused {
                    return Err(CoreError::InvalidTransition {
                        from: snapshot.state.as_str().to_owned(),
                        event: "CoordinatorExceptionRaised".to_owned(),
                        reason: "@coordinator is not woken while the run is paused".to_owned(),
                    });
                }
                Ok(vec![SchedulerAction::WakeCoordinatorException(exc)])
            }
            SchedulerEvent::DecisionResolved {
                card_id,
                status,
                choice,
                note,
                new_max_cost_usd,
                new_max_turns_per_worker,
            } => handle_decision_resolved(
                snapshot,
                &card_id,
                status,
                choice,
                note,
                new_max_cost_usd,
                new_max_turns_per_worker,
            ),
            SchedulerEvent::TicketRetried { ticket_id } => {
                require_state(snapshot, running, "TicketRetried")?;
                handle_ticket_retried(snapshot, &ticket_id)
            }
            SchedulerEvent::TicketRespecced { ticket_id, reason } => {
                require_state(snapshot, running, "TicketRespecced")?;
                handle_ticket_respecced(snapshot, &ticket_id, &reason)
            }
            SchedulerEvent::TicketCancelled { ticket_id } => {
                require_state(snapshot, running, "TicketCancelled")?;
                handle_ticket_cancelled(snapshot, &ticket_id)
            }
            SchedulerEvent::RequiredChecksUpdated { check_ids } => {
                handle_required_checks(snapshot, check_ids)
            }
            SchedulerEvent::GateOverrideRequested { gate_id, reason } => {
                require_state(
                    snapshot,
                    RunState::FinalVerification,
                    "GateOverrideRequested",
                )?;
                open_pause_decision(
                    snapshot,
                    DecisionKind::GateOverride,
                    PauseReason::GateOverridePending,
                    Some(gate_id.clone()),
                    format!("@coordinator asks the owner to decide gate '{gate_id}'"),
                    reason,
                )
            }
            SchedulerEvent::OwnerPaused => Ok(handle_owner_paused(snapshot)),
            SchedulerEvent::OwnerResumed => handle_owner_resumed(snapshot),
            SchedulerEvent::OwnerCancelled => {
                snapshot.state = RunState::Cancelled;
                snapshot.pause_reason = None;
                snapshot.paused_from = None;
                Ok(vec![SchedulerAction::CancelRun])
            }
        }
    }
}

pub(crate) fn require_state(
    snapshot: &RunSnapshot,
    expected: RunState,
    event: &str,
) -> Result<(), CoreError> {
    if snapshot.state != expected {
        return Err(CoreError::InvalidTransition {
            from: snapshot.state.as_str().to_owned(),
            event: event.to_owned(),
            reason: format!("expected state '{}'", expected.as_str()),
        });
    }
    Ok(())
}

fn handle_run_launched(
    snapshot: &mut RunSnapshot,
    pre_split_tickets: Option<Vec<Ticket>>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    require_state(snapshot, RunState::Planning, "RunLaunched")?;
    if let Some(tickets) = pre_split_tickets {
        return handle_plan_submitted(snapshot, tickets);
    }
    Ok(vec![SchedulerAction::WakeCoordinatorKickoff])
}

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

fn handle_plan_submitted(
    snapshot: &mut RunSnapshot,
    tickets: Vec<Ticket>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    require_state(snapshot, RunState::Planning, "PlanSubmitted")?;
    let dag = TicketDag::new(sanitize_new_tickets(snapshot, tickets))?;
    snapshot.tickets = dag.into_tickets();
    snapshot.state = RunState::Running;
    let mut actions = Vec::new();
    schedule_ready_tickets(snapshot, &mut actions);
    Ok(actions)
}

fn handle_tickets_appended(
    snapshot: &mut RunSnapshot,
    tickets: Vec<Ticket>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    if !matches!(
        snapshot.state,
        RunState::Running | RunState::FinalVerification
    ) {
        return Err(CoreError::InvalidTransition {
            from: snapshot.state.as_str().to_owned(),
            event: "TicketsAppended".to_owned(),
            reason: "tickets can only be appended while Running or FinalVerification".to_owned(),
        });
    }
    if tickets.is_empty() {
        return Err(CoreError::InvalidConfig(
            "TicketsAppended must carry at least one ticket".to_owned(),
        ));
    }
    let mut combined = snapshot.tickets.clone();
    combined.extend(sanitize_new_tickets(snapshot, tickets));
    let dag = TicketDag::new(combined)?;
    snapshot.tickets = dag.into_tickets();
    snapshot.state = RunState::Running;
    let mut actions = Vec::new();
    schedule_ready_tickets(snapshot, &mut actions);
    Ok(actions)
}

fn handle_ticket_retried(
    snapshot: &mut RunSnapshot,
    ticket_id: &TicketId,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let state = snapshot.ticket(ticket_id)?.state;
    if !matches!(
        state,
        TicketState::SpecAuthoring
            | TicketState::SpecReview
            | TicketState::Building
            | TicketState::DiffReview
    ) {
        return Err(CoreError::InvalidTransition {
            from: state.as_str().to_owned(),
            event: "TicketRetried".to_owned(),
            reason: "only in-progress tickets can be retried".to_owned(),
        });
    }
    let build = !snapshot.rigour.requires_spec() || locked_spec(snapshot, ticket_id).is_some();
    let ticket = find_ticket_mut(&mut snapshot.tickets, ticket_id)?;
    ticket.head_sha = None;
    ticket.revision_count = 0;
    let ticket_id = ticket_id.clone();
    if build {
        ticket.state = TicketState::Building;
        Ok(vec![SchedulerAction::DispatchBuilder { ticket_id }])
    } else {
        ticket.state = TicketState::SpecAuthoring;
        Ok(vec![SchedulerAction::DispatchSpecAuthor { ticket_id }])
    }
}

/// Supersedes every live spec of an in-progress ticket and sends it back to `@spec-author`.
/// `ticket_builders` is kept, so the ticket's builder still cannot author or review its spec.
fn handle_ticket_respecced(
    snapshot: &mut RunSnapshot,
    ticket_id: &TicketId,
    reason: &str,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let invalid = |from: &str, reason: &str| CoreError::InvalidTransition {
        from: from.to_owned(),
        event: "TicketRespecced".to_owned(),
        reason: reason.to_owned(),
    };
    if !snapshot.rigour.requires_spec() {
        return Err(invalid(snapshot.state.as_str(), "this rigour has no specs"));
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
    Ok(vec![SchedulerAction::DispatchSpecAuthor {
        ticket_id: ticket_id.clone(),
    }])
}

fn handle_ticket_cancelled(
    snapshot: &mut RunSnapshot,
    ticket_id: &TicketId,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let state = snapshot.ticket(ticket_id)?.state;
    if matches!(
        state,
        TicketState::Merged | TicketState::MergeQueued | TicketState::Cancelled
    ) {
        return Err(CoreError::InvalidTransition {
            from: state.as_str().to_owned(),
            event: "TicketCancelled".to_owned(),
            reason: "merged, merge-queued, or cancelled tickets cannot be cancelled".to_owned(),
        });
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
    if snapshot
        .tickets
        .iter()
        .all(|t| t.state == TicketState::Cancelled)
    {
        snapshot.state = RunState::Cancelled;
        return Ok(vec![SchedulerAction::CancelRun]);
    }
    let mut actions = Vec::new();
    enter_final_verification_if_done(snapshot, &mut actions);
    Ok(actions)
}
