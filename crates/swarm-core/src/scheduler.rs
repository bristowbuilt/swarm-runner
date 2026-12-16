use crate::error::CoreError;
use crate::scheduler_final::{
    FinalCheckPayload, handle_council_audit, handle_council_fix_merged, handle_council_judge,
    handle_decision_resolved, handle_final_check_completed, handle_owner_paused,
    handle_owner_resumed, handle_ticket_cancelled, handle_ticket_retried, handle_turn_usage,
};
use crate::scheduler_tickets::{
    DiffSignoffPayload, FastCheckPayload, handle_builder_committed, handle_diff_signoff,
    handle_fast_check_completed, handle_merge_completed, handle_merge_conflict,
    handle_red_test_evaluated, handle_spec_submitted, handle_spec_verdict, schedule_ready_tickets,
};
use crate::ticket::{Ticket, TicketDag};

pub use crate::scheduler_types::{
    CoordinatorException, PauseReason, RunSnapshot, RunState, SchedulerAction, SchedulerEvent,
};

/// Deterministic Rust workflow state machine replacing prose orchestration.
#[derive(Debug, Clone, Copy, Default)]
pub struct WorkflowScheduler;

impl WorkflowScheduler {
    pub fn advance(
        snapshot: &mut RunSnapshot,
        event: SchedulerEvent,
    ) -> Result<Vec<SchedulerAction>, CoreError> {
        if snapshot.state.is_terminal() {
            return Err(CoreError::InvalidTransition {
                from: snapshot.state.as_str().to_owned(),
                event: "any".to_owned(),
                reason: "run is already in a terminal state".to_owned(),
            });
        }
        match event {
            SchedulerEvent::RunLaunched { pre_split_tickets } => {
                handle_run_launched(snapshot, pre_split_tickets)
            }
            SchedulerEvent::PlanSubmitted { tickets } => handle_plan_submitted(snapshot, tickets),
            SchedulerEvent::SpecSubmitted { .. }
            | SchedulerEvent::RedTestEvaluated { .. }
            | SchedulerEvent::SpecVerdictSubmitted { .. }
            | SchedulerEvent::BuilderCommitted { .. }
            | SchedulerEvent::FastCheckCompleted { .. }
            | SchedulerEvent::DiffSignoffSubmitted { .. }
            | SchedulerEvent::MergeCompleted { .. }
            | SchedulerEvent::MergeConflict { .. } => advance_running(snapshot, event),
            SchedulerEvent::FinalCheckCompleted { .. }
            | SchedulerEvent::CouncilJudgeSubmitted { .. }
            | SchedulerEvent::CouncilAuditSubmitted { .. }
            | SchedulerEvent::CouncilFixMerged { .. } => advance_verification(snapshot, event),
            SchedulerEvent::TurnUsageRecorded {
                member,
                usage,
                member_turns,
            } => handle_turn_usage(snapshot, &member, &usage, member_turns),
            SchedulerEvent::CoordinatorExceptionRaised(exc) => {
                Ok(vec![SchedulerAction::WakeCoordinatorException(exc)])
            }
            SchedulerEvent::DecisionResolved {
                card_id,
                status,
                choice,
                note,
            } => handle_decision_resolved(snapshot, &card_id, status, choice, note),
            SchedulerEvent::TicketRetried { ticket_id } => {
                require_state(snapshot, RunState::Running, "TicketRetried")?;
                handle_ticket_retried(snapshot, &ticket_id)
            }
            SchedulerEvent::TicketCancelled { ticket_id } => {
                require_state(snapshot, RunState::Running, "TicketCancelled")?;
                handle_ticket_cancelled(snapshot, &ticket_id)
            }
            SchedulerEvent::OwnerPaused => Ok(handle_owner_paused(snapshot)),
            SchedulerEvent::OwnerResumed => {
                require_state(snapshot, RunState::Paused, "OwnerResumed")?;
                Ok(handle_owner_resumed(snapshot))
            }
            SchedulerEvent::OwnerCancelled => {
                snapshot.state = RunState::Cancelled;
                snapshot.pause_reason = None;
                Ok(vec![SchedulerAction::CancelRun])
            }
        }
    }
}

fn advance_running(
    snapshot: &mut RunSnapshot,
    event: SchedulerEvent,
) -> Result<Vec<SchedulerAction>, CoreError> {
    require_state(snapshot, RunState::Running, "ticket_event")?;
    match event {
        SchedulerEvent::SpecSubmitted {
            ticket_id,
            spec_id,
            author,
            commit_sha,
            test_paths,
            non_goals,
        } => handle_spec_submitted(
            snapshot, ticket_id, spec_id, author, commit_sha, test_paths, non_goals,
        ),
        SchedulerEvent::RedTestEvaluated {
            ticket_id,
            spec_id,
            evidence,
        } => handle_red_test_evaluated(snapshot, &ticket_id, &spec_id, evidence),
        SchedulerEvent::SpecVerdictSubmitted {
            ticket_id,
            spec_id,
            verdict,
            file_hashes,
        } => handle_spec_verdict(snapshot, &ticket_id, &spec_id, verdict, file_hashes),
        SchedulerEvent::BuilderCommitted {
            ticket_id,
            commit_sha,
        } => handle_builder_committed(snapshot, &ticket_id, commit_sha),
        SchedulerEvent::FastCheckCompleted {
            ticket_id,
            commit_sha,
            code_tree_oid,
            actor,
            passed,
            summary,
            timestamp_utc,
        } => handle_fast_check_completed(
            snapshot,
            FastCheckPayload {
                ticket_id,
                commit_sha,
                code_tree_oid,
                actor,
                passed,
                summary,
                timestamp_utc,
            },
        ),
        SchedulerEvent::DiffSignoffSubmitted {
            ticket_id,
            reviewer,
            builder,
            commit_sha,
            code_tree_oid,
            approved,
            summary,
            timestamp_utc,
        } => handle_diff_signoff(
            snapshot,
            DiffSignoffPayload {
                ticket_id,
                reviewer,
                builder,
                commit_sha,
                code_tree_oid,
                approved,
                summary,
                timestamp_utc,
            },
        ),
        SchedulerEvent::MergeCompleted {
            ticket_id,
            merged_sha,
            new_run_root_head,
            new_code_tree_oid,
        } => handle_merge_completed(
            snapshot,
            &ticket_id,
            merged_sha,
            new_run_root_head,
            new_code_tree_oid,
        ),
        SchedulerEvent::MergeConflict { ticket_id, detail } => {
            handle_merge_conflict(snapshot, &ticket_id, detail)
        }
        _ => unreachable_branch(),
    }
}

fn advance_verification(
    snapshot: &mut RunSnapshot,
    event: SchedulerEvent,
) -> Result<Vec<SchedulerAction>, CoreError> {
    match event {
        SchedulerEvent::FinalCheckCompleted {
            kind,
            commit_sha,
            code_tree_oid,
            actor,
            passed,
            summary,
            timestamp_utc,
        } => {
            require_state(snapshot, RunState::FinalVerification, "FinalCheckCompleted")?;
            handle_final_check_completed(
                snapshot,
                FinalCheckPayload {
                    kind,
                    commit_sha,
                    code_tree_oid,
                    actor,
                    passed,
                    summary,
                    timestamp_utc,
                },
            )
        }
        SchedulerEvent::CouncilJudgeSubmitted {
            judge,
            judge_family,
            findings,
        } => {
            require_state(snapshot, RunState::BlindCouncil, "CouncilJudgeSubmitted")?;
            handle_council_judge(snapshot, &judge, &judge_family, findings)
        }
        SchedulerEvent::CouncilAuditSubmitted {
            finding_id,
            auditor,
            verdict,
            note,
        } => {
            require_state(snapshot, RunState::BlindCouncil, "CouncilAuditSubmitted")?;
            handle_council_audit(snapshot, finding_id, &auditor, verdict, note)
        }
        SchedulerEvent::CouncilFixMerged {
            new_run_root_head,
            new_code_tree_oid,
        } => {
            require_state(snapshot, RunState::BlindCouncil, "CouncilFixMerged")?;
            Ok(handle_council_fix_merged(
                snapshot,
                new_run_root_head,
                new_code_tree_oid,
            ))
        }
        _ => unreachable_branch(),
    }
}

fn require_state(snapshot: &RunSnapshot, expected: RunState, event: &str) -> Result<(), CoreError> {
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
    if !snapshot.tickets.is_empty() {
        return Err(CoreError::InvalidTransition {
            from: snapshot.state.as_str().to_owned(),
            event: "RunLaunched".to_owned(),
            reason: "run already launched".to_owned(),
        });
    }
    if let Some(tickets) = pre_split_tickets {
        return handle_plan_submitted(snapshot, tickets);
    }
    Ok(vec![SchedulerAction::WakeCoordinatorKickoff])
}

fn handle_plan_submitted(
    snapshot: &mut RunSnapshot,
    tickets: Vec<Ticket>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    require_state(snapshot, RunState::Planning, "PlanSubmitted")?;
    let dag = TicketDag::new(tickets)?;
    snapshot.tickets = dag.into_tickets();
    snapshot.state = RunState::Running;
    let mut actions = Vec::new();
    schedule_ready_tickets(snapshot, &mut actions);
    Ok(actions)
}

fn unreachable_branch() -> Result<Vec<SchedulerAction>, CoreError> {
    Err(CoreError::InvalidTransition {
        from: "unknown".to_owned(),
        event: "unexpected".to_owned(),
        reason: "internal scheduler dispatch mismatch".to_owned(),
    })
}
