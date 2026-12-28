use std::fmt::Write as _;

use crate::council_repair::handle_repair_rejected;
use crate::error::CoreError;
use crate::gates::DecisionKind;
use crate::scheduler_baseline::{
    BaselineCheckPayload, baseline_action, handle_baseline_checked, start_after_baseline,
};
use crate::scheduler_control_rules::{
    apply_model_reassignment, handle_run_steered,
    require_agent_control_allowed as check_agent_allowed,
};
use crate::scheduler_controls::handle_step_rerun_requested;
use crate::scheduler_council::{
    handle_council_audit, handle_council_fix_bounced, handle_council_fix_merged,
    handle_council_judge, handle_council_judge_rotated,
};
use crate::scheduler_fence::handle_ticket_fence_expanded;
use crate::scheduler_final::{
    handle_final_checks_completed, handle_required_checks, handle_turn_usage,
};
use crate::scheduler_final_override::{
    handle_decision_resolved, handle_owner_paused, handle_owner_resumed,
};
use crate::scheduler_merge::{handle_merge_completed, handle_merge_conflict};
use crate::scheduler_messages::{DiffSignoffPayload, FastCheckPayload};
use crate::scheduler_pause::{handle_run_halted, handle_turn_failed, open_pause_decision, settle};
use crate::scheduler_plan_review::{handle_plan_review_escalated, handle_spec_brief_submitted};
use crate::scheduler_ticket_ops::{
    handle_plan_submitted, handle_ticket_cancelled, handle_ticket_respecced, handle_ticket_retried,
    handle_tickets_appended,
};
use crate::scheduler_tickets::{
    handle_builder_committed, handle_diff_signoff, handle_fast_check_completed,
    handle_red_test_evaluated, handle_spec_submitted, handle_spec_verdict,
};
use crate::ticket::Ticket;

pub use crate::controls::Actor;
pub use crate::scheduler_budget::{budget_status_note, cost_ceiling_launch_note};
pub use crate::scheduler_control_rules::{
    check_decision_resolution_authority, council_judge_family_conflict, is_agent_resolvable_card,
    require_agent_control_allowed,
};
pub use crate::scheduler_fence::{MAX_FENCE_EXPANSION_PATHS_PER_CALL, MAX_TICKET_OWNED_PATHS};
pub use crate::scheduler_messages::{
    DiffReviewFollowup, FinalCheckResult as FinalCheckOutcome, JudgeFollowup, SchedulerAction,
    SchedulerEvent, StepRerun,
};
pub use crate::scheduler_rerun_guard::ActionSubject;
pub use crate::scheduler_types::{CoordinatorException, PauseReason, RunSnapshot, RunState};

/// Deterministic Rust workflow state machine replacing prose orchestration.
#[derive(Debug, Clone, Copy, Default)]
pub struct WorkflowScheduler;

impl WorkflowScheduler {
    /// Applies `event` in the run's stage (paused or not) and returns the work to do now;
    /// see `settle` for what a pause holds back. A run bound to an approved design keeps its
    /// previous state when the event would take its brief or tickets outside that design.
    pub fn advance(
        snapshot: &mut RunSnapshot,
        event: SchedulerEvent,
    ) -> Result<Vec<SchedulerAction>, CoreError> {
        let Some(design) = snapshot.approved_design.clone() else {
            return Self::apply(snapshot, event);
        };
        let mut next = snapshot.clone();
        let actions = Self::apply(&mut next, event)?;
        design.check_snapshot(&next)?;
        *snapshot = next;
        Ok(actions)
    }

    fn apply(
        snapshot: &mut RunSnapshot,
        event: SchedulerEvent,
    ) -> Result<Vec<SchedulerAction>, CoreError> {
        let was_paused = snapshot.state == RunState::Paused;
        let actions = Self::dispatch(snapshot, event)?;
        let settled = settle(snapshot, was_paused, actions);
        snapshot.prune_step_reruns();
        Ok(settled)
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
            if let SchedulerEvent::TurnUsageRecorded {
                usage,
                member_turns,
                ..
            } = &event
            {
                snapshot.usage.accumulate(usage);
                if !usage.cost_usd.is_some_and(|c| c.is_finite() && c >= 0.0) {
                    snapshot.unreported_cost_turns =
                        snapshot.unreported_cost_turns.saturating_add(1);
                }
                snapshot.peak_member_turns = snapshot.peak_member_turns.max(*member_turns);
                return Ok(Vec::new());
            }
            // So is the repair a cancelled run was working on.
            if let SchedulerEvent::CouncilRepairRejected { round_id, rejected } = event {
                handle_repair_rejected(snapshot, &round_id, rejected)?;
                return Ok(Vec::new());
            }
            return Err(CoreError::invalid_transition(
                snapshot.state.as_str(),
                "any",
                "run is already in a terminal state",
            ));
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
                failure_signature,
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
                    failure_signature,
                    timestamp_utc,
                },
            ),
            SchedulerEvent::SpecBriefSubmitted { brief } => {
                handle_spec_brief_submitted(snapshot, brief)
            }
            SchedulerEvent::PlanReviewEscalated { draft, feedback } => {
                handle_plan_review_escalated(snapshot, draft, &feedback)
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
                check,
            } => {
                require_state(snapshot, running, "RedTestEvaluated")?;
                handle_red_test_evaluated(snapshot, &ticket_id, &spec_id, evidence, check)
            }
            SchedulerEvent::UnittestRecounted {
                head,
                spec_id,
                commit_sha,
                code_tree_oid,
                failure_events,
                evidence,
            } => {
                let spec = snapshot.specs.iter().position(|s| {
                    s.id == spec_id
                        && s.commit_sha == commit_sha
                        && snapshot
                            .legacy_unittest_proof(s)
                            .is_some_and(|p| p.code_tree_oid == code_tree_oid)
                });
                let Some(old) = spec
                    .and_then(|i| snapshot.specs[i].red_test.as_mut())
                    .filter(|old| {
                        snapshot.run_root_head.as_ref() == Some(&head)
                            && old.failed_tests == failure_events
                            && evidence.total_tests == old.total_tests
                            && evidence.is_valid_red_test()
                            && evidence.failed_tests <= evidence.total_tests
                    })
                else {
                    return Err(CoreError::invalid_transition(
                        snapshot.state.as_str(),
                        "UnittestRecounted",
                        "no matching locked subtest proof",
                    ));
                };
                old.failed_tests = evidence.failed_tests;
                let _ = write!(
                    old.detail,
                    "\nRechecked {commit_sha} at tree {code_tree_oid}: {failure_events} unittest failure events across {} of {} methods.",
                    evidence.failed_tests, evidence.total_tests
                );
                Ok(Vec::new())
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
                handoff_summary,
            } => {
                require_state(snapshot, running, "BuilderCommitted")?;
                handle_builder_committed(snapshot, &ticket_id, builder, commit_sha, handoff_summary)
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
            SchedulerEvent::FinalChecksCompleted { results } => {
                require_state(
                    snapshot,
                    RunState::FinalVerification,
                    "FinalChecksCompleted",
                )?;
                handle_final_checks_completed(snapshot, results)
            }
            SchedulerEvent::CouncilScopeRecorded {
                round_id,
                disposition,
                scope_base_sha,
            } => {
                require_state(snapshot, RunState::BlindCouncil, "CouncilScopeRecorded")?;
                crate::scheduler_council::record_scope(
                    snapshot,
                    &round_id,
                    disposition,
                    scope_base_sha,
                )
            }
            SchedulerEvent::CouncilJudgeFamilyRotated {
                round_id,
                judge,
                from_family,
                to_family,
            } => {
                let event_name = "CouncilJudgeFamilyRotated";
                require_state(snapshot, RunState::BlindCouncil, event_name)?;
                handle_council_judge_rotated(snapshot, &round_id, &judge, &from_family, to_family)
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
                repaired,
            } => {
                require_state(snapshot, RunState::BlindCouncil, "CouncilFixMerged")?;
                if let Some(proof) = check {
                    snapshot.proofs.push(proof);
                    snapshot.record_latest_proof_rerun(SchedulerAction::StartCouncilFixRound {
                        round_id: round_id.clone(),
                        confirmed_finding_ids: Vec::new(),
                        head: None,
                        bounce_feedback: None,
                    });
                }
                handle_council_fix_merged(snapshot, &round_id, run_root, &repaired)
            }
            SchedulerEvent::CouncilRepairRejected { round_id, rejected } => {
                require_state(snapshot, RunState::BlindCouncil, "CouncilRepairRejected")?;
                handle_repair_rejected(snapshot, &round_id, rejected)?;
                Ok(Vec::new())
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
                actor,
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
                actor,
            ),
            SchedulerEvent::StepRecorded { step, action } => {
                snapshot.record_step_rerun(step, action);
                Ok(Vec::new())
            }
            SchedulerEvent::StepRerunRequested {
                step_id,
                actor,
                inflight,
            } => handle_step_rerun_requested(snapshot, &step_id, actor, &inflight),
            SchedulerEvent::ModelReassigned {
                reassignment,
                inflight,
            } => apply_model_reassignment(snapshot, reassignment, &inflight),
            SchedulerEvent::TicketRetried { ticket_id, actor } => {
                require_state(snapshot, running, "TicketRetried")?;
                handle_ticket_retried(snapshot, &ticket_id, actor)
            }
            SchedulerEvent::TicketRespecced { ticket_id, reason } => {
                require_state(snapshot, running, "TicketRespecced")?;
                handle_ticket_respecced(snapshot, &ticket_id, &reason)
            }
            SchedulerEvent::TicketFenceExpanded {
                ticket_id,
                add_paths,
                reason,
                frozen_paths,
                protected_check_paths,
            } => handle_ticket_fence_expanded(
                snapshot,
                &ticket_id,
                &add_paths,
                &reason,
                &frozen_paths,
                &protected_check_paths,
            ),
            SchedulerEvent::TicketCancelled { ticket_id, actor } => {
                require_state(snapshot, running, "TicketCancelled")?;
                handle_ticket_cancelled(snapshot, &ticket_id, actor)
            }
            SchedulerEvent::RequiredChecksUpdated { check_ids } => {
                handle_required_checks(snapshot, check_ids)
            }
            SchedulerEvent::GateOverrideRequested { gate_id, reason } => {
                if !matches!(
                    snapshot.stage(),
                    RunState::FinalVerification | RunState::BlindCouncil
                ) {
                    return Err(CoreError::invalid_transition(
                        snapshot.stage().as_str(),
                        "GateOverrideRequested",
                        "expected state 'final_verification' or 'blind_council'",
                    ));
                }
                open_pause_decision(
                    snapshot,
                    DecisionKind::GateOverride,
                    PauseReason::GateOverridePending,
                    Some(gate_id.clone()),
                    format!("@coordinator asks the owner to decide gate '{gate_id}'"),
                    reason,
                )
            }
            SchedulerEvent::RunHalted { reason } => handle_run_halted(snapshot, &reason),
            SchedulerEvent::ActionParked { action } => {
                require_paused(snapshot, "ActionParked")?;
                Ok(vec![action])
            }
            SchedulerEvent::RunSteered {
                channel,
                message,
                actor,
            } => handle_run_steered(snapshot, &channel, &message, actor),
            SchedulerEvent::OwnerPaused { actor } => handle_owner_paused(snapshot, actor),
            SchedulerEvent::OwnerResumed { actor } => handle_owner_resumed(snapshot, actor),
            SchedulerEvent::OwnerCancelled { actor } => {
                if !actor.is_owner() {
                    check_agent_allowed(snapshot, "cancel the run")?;
                }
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
        return Err(CoreError::invalid_transition(
            snapshot.stage().as_str(),
            event,
            format!("expected state '{}'", expected.as_str()),
        ));
    }
    Ok(())
}

pub(crate) fn require_paused(snapshot: &RunSnapshot, event: &str) -> Result<(), CoreError> {
    if snapshot.state != RunState::Paused {
        return Err(CoreError::invalid_transition(
            snapshot.state.as_str(),
            event,
            "expected state 'paused'",
        ));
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
