use crate::error::CoreError;
use crate::gates::DecisionKind;
use crate::scheduler_baseline::{
    BaselineCheckPayload, baseline_action, handle_baseline_checked, start_after_baseline,
};
use crate::scheduler_controls::{handle_model_reassigned, handle_step_rerun_requested};
use crate::scheduler_council::{
    handle_council_audit, handle_council_fix_bounced, handle_council_fix_merged,
    handle_council_judge,
};
use crate::scheduler_final::{
    handle_final_check_completed, handle_final_checks_completed, handle_required_checks,
    handle_turn_usage,
};
use crate::scheduler_final_override::{
    handle_decision_resolved, handle_owner_paused, handle_owner_resumed,
};
use crate::scheduler_merge::{handle_merge_completed, handle_merge_conflict};
use crate::scheduler_messages::{DiffSignoffPayload, FastCheckPayload, FinalCheckResult};
use crate::scheduler_pause::{handle_turn_failed, open_pause_decision, settle};
use crate::scheduler_ticket_ops::{
    handle_ticket_cancelled, handle_ticket_respecced, handle_ticket_retried,
};
use crate::scheduler_tickets::{
    handle_builder_committed, handle_diff_signoff, handle_fast_check_completed,
    handle_red_test_evaluated, handle_spec_submitted, handle_spec_verdict, schedule_ready_tickets,
};
use crate::ticket::{Ticket, TicketDag, TicketState};

pub use crate::scheduler_messages::{
    FinalCheckResult as FinalCheckOutcome, SchedulerAction, SchedulerEvent, StepRerun,
};
pub use crate::scheduler_types::{CoordinatorException, PauseReason, RunSnapshot, RunState};

/// Deterministic Rust workflow state machine replacing prose orchestration.
#[derive(Debug, Clone, Copy, Default)]
pub struct WorkflowScheduler;

impl WorkflowScheduler {
    /// Applies `event` in the run's stage (paused or not) and returns the work to do now;
    /// see `settle` for what a pause holds back.
    pub fn advance(
        snapshot: &mut RunSnapshot,
        event: SchedulerEvent,
    ) -> Result<Vec<SchedulerAction>, CoreError> {
        let was_paused = snapshot.state == RunState::Paused;
        let actions = Self::dispatch(snapshot, event)?;
        Ok(settle(snapshot, was_paused, actions))
    }

    #[expect(
        clippy::too_many_lines,
        reason = "flat single-level dispatch over every SchedulerEvent variant"
    )]
    fn dispatch(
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
            SchedulerEvent::BaselineChecked {
                commit_sha,
                code_tree_oid,
                actor,
                status,
                summary,
                output,
                duration_ms,
                env_keys,
                timestamp_utc,
            } => handle_baseline_checked(
                snapshot,
                BaselineCheckPayload {
                    commit_sha,
                    code_tree_oid,
                    actor,
                    status,
                    summary,
                    output,
                    duration_ms,
                    env_keys,
                    timestamp_utc,
                },
            ),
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
                check,
            } => {
                require_state(snapshot, running, "RedTestEvaluated")?;
                handle_red_test_evaluated(snapshot, &ticket_id, &spec_id, evidence, check)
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
                env_keys,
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
                    env_keys,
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
                check,
            } => {
                require_state(snapshot, running, "MergeCompleted")?;
                if let Some(proof) = check {
                    let head = snapshot
                        .ticket(&ticket_id)
                        .ok()
                        .and_then(|t| t.head_sha.clone())
                        .unwrap_or_else(|| merged_sha.clone());
                    snapshot.proofs.push(proof);
                    snapshot.record_latest_proof_rerun(SchedulerAction::EnqueueMerge {
                        ticket_id: ticket_id.clone(),
                        commit_sha: head,
                    });
                }
                handle_merge_completed(snapshot, &ticket_id, merged_sha, run_root)
            }
            SchedulerEvent::MergeConflict {
                ticket_id,
                detail,
                check,
            } => {
                require_state(snapshot, running, "MergeConflict")?;
                handle_merge_conflict(snapshot, &ticket_id, detail, check)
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
                env_keys,
                timestamp_utc,
            } => {
                require_state(snapshot, RunState::FinalVerification, "FinalCheckCompleted")?;
                let payload = FinalCheckResult {
                    kind,
                    commit_sha,
                    new_run_root_head,
                    code_tree_oid,
                    actor,
                    status,
                    summary,
                    output,
                    duration_ms,
                    env_keys,
                    timestamp_utc,
                };
                handle_final_check_completed(snapshot, payload)
            }
            SchedulerEvent::FinalChecksCompleted { results } => {
                require_state(
                    snapshot,
                    RunState::FinalVerification,
                    "FinalChecksCompleted",
                )?;
                handle_final_checks_completed(snapshot, results)
            }
            SchedulerEvent::CouncilJudgeSubmitted {
                round_id,
                judge,
                judge_family,
                findings,
                coverage,
            } => {
                require_state(snapshot, RunState::BlindCouncil, "CouncilJudgeSubmitted")?;
                handle_council_judge(
                    snapshot,
                    &round_id,
                    &judge,
                    &judge_family,
                    findings,
                    coverage,
                )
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
            SchedulerEvent::CouncilFixMerged {
                round_id,
                run_root,
                check,
            } => {
                require_state(snapshot, RunState::BlindCouncil, "CouncilFixMerged")?;
                if let Some(proof) = check {
                    snapshot.proofs.push(proof);
                    snapshot.record_latest_proof_rerun(SchedulerAction::StartCouncilFixRound {
                        round_id: round_id.clone(),
                        confirmed_finding_ids: Vec::new(),
                        head: None,
                    });
                }
                handle_council_fix_merged(snapshot, &round_id, run_root)
            }
            SchedulerEvent::CouncilFixBounced {
                round_id,
                detail,
                head,
                check,
            } => {
                require_state(snapshot, RunState::BlindCouncil, "CouncilFixBounced")?;
                handle_council_fix_bounced(snapshot, &round_id, detail, head, check)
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
                rerun,
            } => handle_turn_failed(snapshot, &member, &step, &model, &status, &error, rerun),
            SchedulerEvent::CoordinatorExceptionRaised(exc) => {
                Ok(vec![SchedulerAction::WakeCoordinatorException(exc)])
            }
            SchedulerEvent::DecisionResolved {
                card_id,
                status,
                choice,
                note,
                new_max_cost_usd,
                new_max_turns_per_worker,
                reassignment,
                drop_judge,
            } => handle_decision_resolved(
                snapshot,
                &card_id,
                status,
                choice.as_deref(),
                note.as_deref(),
                new_max_cost_usd,
                new_max_turns_per_worker,
                reassignment,
                drop_judge,
            ),
            SchedulerEvent::StepRecorded { step, action } => {
                snapshot.record_step_rerun(step, action);
                Ok(Vec::new())
            }
            SchedulerEvent::StepRerunRequested { step_id, .. } => {
                handle_step_rerun_requested(snapshot, &step_id)
            }
            SchedulerEvent::ModelReassigned(reassignment) => {
                handle_model_reassigned(snapshot, reassignment)
            }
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
                snapshot.set_stage(RunState::Cancelled);
                Ok(vec![SchedulerAction::CancelRun])
            }
        }
    }
}

/// The run must be in stage `expected`; a pause does not change the stage, so a result that
/// arrives while paused is still applied (`settle` holds what it leads to).
pub(crate) fn require_state(
    snapshot: &RunSnapshot,
    expected: RunState,
    event: &str,
) -> Result<(), CoreError> {
    if snapshot.stage() != expected {
        return Err(CoreError::InvalidTransition {
            from: snapshot.stage().as_str().to_owned(),
            event: event.to_owned(),
            reason: format!("expected state '{}'", expected.as_str()),
        });
    }
    Ok(())
}

pub(crate) fn require_paused(snapshot: &RunSnapshot, event: &str) -> Result<(), CoreError> {
    if snapshot.state != RunState::Paused {
        return Err(CoreError::InvalidTransition {
            from: snapshot.state.as_str().to_owned(),
            event: event.to_owned(),
            reason: "expected state 'paused'".to_owned(),
        });
    }
    Ok(())
}

fn handle_run_launched(
    snapshot: &mut RunSnapshot,
    pre_split_tickets: Option<Vec<Ticket>>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    require_state(snapshot, RunState::Planning, "RunLaunched")?;
    if pre_split_tickets.is_some() {
        snapshot.pre_split_tickets = pre_split_tickets;
    }
    if snapshot.baseline.is_settled() {
        return start_after_baseline(snapshot);
    }
    Ok(vec![baseline_action(snapshot)?])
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

pub(crate) fn handle_plan_submitted(
    snapshot: &mut RunSnapshot,
    tickets: Vec<Ticket>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    require_state(snapshot, RunState::Planning, "PlanSubmitted")?;
    let dag = TicketDag::new(sanitize_new_tickets(snapshot, tickets))?;
    snapshot.tickets = dag.into_tickets();
    snapshot.set_stage(RunState::Running);
    let mut actions = Vec::new();
    schedule_ready_tickets(snapshot, &mut actions);
    Ok(actions)
}

fn handle_tickets_appended(
    snapshot: &mut RunSnapshot,
    tickets: Vec<Ticket>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    if !matches!(
        snapshot.stage(),
        RunState::Running | RunState::FinalVerification
    ) {
        return Err(CoreError::InvalidTransition {
            from: snapshot.stage().as_str().to_owned(),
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
    snapshot.set_stage(RunState::Running);
    let mut actions = Vec::new();
    schedule_ready_tickets(snapshot, &mut actions);
    Ok(actions)
}
