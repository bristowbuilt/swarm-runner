//! Pure step re-run preparation: the single shared mechanism used by both
//! `AppCommand::RerunStep` and approving a `DecisionKind::EnvironmentFault` card.

use crate::controls::Actor;
use crate::council::CouncilStatus;
use crate::error::CoreError;
use crate::gates::{ProofKind, ProofRecord, gate_for};
use crate::ids::TicketId;
use crate::scheduler_council_rerun::prepare_council_rerun;
use crate::scheduler_messages::{SchedulerAction, StepRerun};
use crate::scheduler_rerun_guard::{
    check_rerun_authority, clear_stale_followup, clear_superseded_held, inflight_conflict,
};
use crate::scheduler_tickets::find_ticket_mut;
use crate::scheduler_types::{CoordinatorException, RunSnapshot, RunState};
use crate::spec::SpecState;
use crate::ticket::TicketState;
use crate::types::VerifierLens;

pub(crate) fn proof_by_step<'a>(
    snapshot: &'a RunSnapshot,
    step_id: &str,
) -> Option<&'a ProofRecord> {
    let idx = step_id.strip_prefix("proof-")?.parse::<usize>().ok()?;
    idx.checked_sub(1).and_then(|i| snapshot.proofs.get(i))
}

pub(crate) fn waivable_gate_for_step(snapshot: &RunSnapshot, rerun: &StepRerun) -> Option<String> {
    // Only final verification checks map to waivable completion gates (baseline checks,
    // fast checks, red-test checks, and agent turns are never waivable).
    if !matches!(rerun.action, SchedulerAction::RunFinalChecks { .. }) {
        return None;
    }
    let proof = proof_by_step(snapshot, &rerun.step)?;
    // Inherited baseline failures are already satisfied — never offer to waive them as new.
    if proof.inherited_from_baseline {
        return None;
    }
    gate_for(&proof.kind)
}

fn lookup_step_action(snapshot: &RunSnapshot, step_id: &str) -> Option<SchedulerAction> {
    if let Some(action) = snapshot
        .decisions
        .iter()
        .rev()
        .flat_map(|c| c.reruns.iter())
        .find(|r| r.step == step_id)
        .map(|r| r.action.clone())
    {
        return Some(action);
    }
    snapshot.step_reruns.get(step_id).cloned()
}

/// Validates and prepares re-running `step_id`.
///
/// Re-running a passed step cleanly adjusts dependent state:
/// - a re-run blind judge removes only that judge's verdict/findings while keeping siblings;
/// - a re-run check appends a new proof and the latest proof counts (uncached when forced);
/// - a re-run trace audit clears prior verdicts on those findings.
pub(crate) fn prepare_step_rerun(
    snapshot: &mut RunSnapshot,
    step_id: &str,
    force_check: bool,
) -> Result<SchedulerAction, CoreError> {
    prepare_step_rerun_checked(snapshot, step_id, force_check, Actor::Owner, &[])
}

#[expect(
    clippy::too_many_lines,
    reason = "flat dispatch over every re-runnable SchedulerAction variant"
)]
pub(crate) fn prepare_step_rerun_checked(
    snapshot: &mut RunSnapshot,
    step_id: &str,
    force_check: bool,
    actor: Actor,
    inflight: &[SchedulerAction],
) -> Result<SchedulerAction, CoreError> {
    let action = lookup_step_action(snapshot, step_id).ok_or_else(|| {
        CoreError::InvalidConfig(format!(
            "unknown step '{step_id}': no re-run record is stored for it"
        ))
    })?;
    if matches!(
        action,
        SchedulerAction::StartBlindCouncil { .. }
            | SchedulerAction::StartTraceAudit { .. }
            | SchedulerAction::StartCouncilFixRound { .. }
    ) {
        return prepare_council_rerun(snapshot, step_id, action, force_check, actor, inflight);
    }
    let stage = snapshot.stage();
    let refuse = |reason: String| CoreError::InvalidTransition {
        from: stage.as_str().to_owned(),
        event: "StepRerun".to_owned(),
        reason,
    };
    check_rerun_authority(snapshot, step_id, &action, actor)?;
    if let Some(reason) = inflight_conflict(snapshot, step_id, &action, inflight) {
        return Err(refuse(reason));
    }
    let prepared = match action {
        SchedulerAction::RunBaselineCheck {
            head_sha,
            code_tree_oid,
            ..
        } => {
            if stage != RunState::Planning {
                return Err(refuse(format!(
                    "cannot re-run baseline check '{step_id}': run is already in '{}'",
                    stage.as_str()
                )));
            }
            if snapshot.code_tree_oid.as_ref() != Some(&code_tree_oid) {
                return Err(refuse(format!(
                    "code tree '{code_tree_oid}' is no longer the base tree"
                )));
            }
            snapshot.baseline = crate::baseline::BaselineState::Pending;
            SchedulerAction::RunBaselineCheck {
                head_sha: snapshot.run_root_head.clone().unwrap_or(head_sha),
                code_tree_oid,
                uncached: force_check,
            }
        }
        SchedulerAction::WakeCoordinatorKickoff { draft, feedback } => {
            if stage != RunState::Planning {
                return Err(refuse(format!(
                    "cannot re-run planning step '{step_id}': run is already in '{}'",
                    stage.as_str()
                )));
            }
            SchedulerAction::WakeCoordinatorKickoff { draft, feedback }
        }
        SchedulerAction::WakeCoordinatorException(exc) => {
            validate_exception_rerun(snapshot, step_id, &exc)?;
            SchedulerAction::WakeCoordinatorException(exc)
        }
        SchedulerAction::DispatchSpecAuthor { ticket_id } => {
            require_running_ticket(snapshot, &ticket_id, step_id)?;
            let ticket_state = snapshot.ticket(&ticket_id)?.state;
            if !matches!(
                ticket_state,
                TicketState::SpecAuthoring | TicketState::SpecReview
            ) {
                return Err(refuse(format!(
                    "ticket '{ticket_id}' is already in '{}' (its spec is locked); \
                     use respec or retry ticket instead",
                    ticket_state.as_str()
                )));
            }
            for spec in snapshot.specs.iter_mut().filter(|s| {
                s.ticket_id == ticket_id
                    && matches!(s.state, SpecState::Draft | SpecState::Reviewing)
            }) {
                spec.supersede();
            }
            find_ticket_mut(&mut snapshot.tickets, &ticket_id)?.state = TicketState::SpecAuthoring;
            SchedulerAction::DispatchSpecAuthor { ticket_id }
        }
        SchedulerAction::RunRedTestCheck {
            ticket_id,
            spec_id,
            commit_sha,
            test_paths,
        } => {
            require_running_ticket(snapshot, &ticket_id, step_id)?;
            let spec = snapshot
                .specs
                .iter_mut()
                .find(|s| s.id == spec_id && s.ticket_id == ticket_id)
                .ok_or_else(|| refuse(format!("spec '{spec_id}' no longer exists")))?;
            if spec.commit_sha != commit_sha {
                return Err(refuse(format!(
                    "spec '{spec_id}' moved past commit '{commit_sha}'"
                )));
            }
            match spec.state {
                SpecState::Draft => {}
                SpecState::Reviewing => {
                    spec.state = SpecState::Draft;
                    spec.red_test = None;
                }
                other => {
                    return Err(refuse(format!(
                        "spec '{spec_id}' is already {other:?}; its inputs are no longer an active draft"
                    )));
                }
            }
            find_ticket_mut(&mut snapshot.tickets, &ticket_id)?.state = TicketState::SpecAuthoring;
            SchedulerAction::RunRedTestCheck {
                ticket_id,
                spec_id,
                commit_sha,
                test_paths,
            }
        }
        SchedulerAction::DispatchVerifier {
            ticket_id,
            lens: VerifierLens::SpecReview,
            commit_sha,
            followup,
        } => {
            require_running_ticket(snapshot, &ticket_id, step_id)?;
            let has_build = snapshot.ticket(&ticket_id)?.head_sha.is_some();
            let spec = snapshot
                .specs
                .iter_mut()
                .rev()
                .find(|s| s.ticket_id == ticket_id && s.commit_sha == commit_sha)
                .ok_or_else(|| {
                    refuse(format!(
                        "spec at commit '{commit_sha}' for ticket '{ticket_id}' no longer exists"
                    ))
                })?;
            let was_locked = spec.state == SpecState::Locked;
            match spec.state {
                SpecState::Reviewing => {}
                SpecState::Locked if !has_build => {
                    spec.state = SpecState::Reviewing;
                    spec.verdict = None;
                    spec.locked_hashes.clear();
                }
                SpecState::Locked => {
                    return Err(refuse(format!(
                        "ticket '{ticket_id}' already built on locked spec '{}'; use respec instead",
                        spec.id
                    )));
                }
                other => {
                    return Err(refuse(format!(
                        "spec '{}' is {other:?} and cannot be re-reviewed",
                        spec.id
                    )));
                }
            }
            find_ticket_mut(&mut snapshot.tickets, &ticket_id)?.state = TicketState::SpecReview;
            SchedulerAction::DispatchVerifier {
                ticket_id,
                lens: VerifierLens::SpecReview,
                commit_sha,
                followup: if force_check || was_locked {
                    None
                } else {
                    followup
                },
            }
        }
        SchedulerAction::DispatchBuilder { ticket_id } => {
            require_running_ticket(snapshot, &ticket_id, step_id)?;
            let ticket_state = snapshot.ticket(&ticket_id)?.state;
            if !matches!(
                ticket_state,
                TicketState::Building | TicketState::DiffReview
            ) {
                return Err(refuse(format!(
                    "ticket '{ticket_id}' is in '{}', cannot re-run builder; wait for the merge \
                     to finish or retry the ticket",
                    ticket_state.as_str()
                )));
            }
            find_ticket_mut(&mut snapshot.tickets, &ticket_id)?.state = TicketState::Building;
            SchedulerAction::DispatchBuilder { ticket_id }
        }
        SchedulerAction::RunFastCheck {
            ticket_id,
            commit_sha,
            ..
        } => {
            require_running_ticket(snapshot, &ticket_id, step_id)?;
            let ticket = snapshot.ticket(&ticket_id)?;
            if !matches!(
                ticket.state,
                TicketState::Building | TicketState::DiffReview
            ) {
                return Err(refuse(format!(
                    "ticket '{ticket_id}' is already in '{}', cannot re-run fast check \
                     '{step_id}'; wait for the current stage to finish",
                    ticket.state.as_str()
                )));
            }
            if ticket.head_sha.as_ref() != Some(&commit_sha) {
                return Err(refuse(format!(
                    "commit '{commit_sha}' is no longer ticket '{ticket_id}'s head"
                )));
            }
            find_ticket_mut(&mut snapshot.tickets, &ticket_id)?.state = TicketState::Building;
            SchedulerAction::RunFastCheck {
                ticket_id,
                commit_sha,
                uncached: force_check,
            }
        }
        SchedulerAction::DispatchVerifier {
            ticket_id,
            lens: VerifierLens::DiffReview,
            commit_sha,
            followup,
        } => {
            require_running_ticket(snapshot, &ticket_id, step_id)?;
            let ticket = snapshot.ticket(&ticket_id)?;
            if ticket.state != TicketState::DiffReview {
                return Err(refuse(format!(
                    "ticket '{ticket_id}' is in '{}', not diff_review; cannot re-run diff review \
                     '{step_id}'",
                    ticket.state.as_str()
                )));
            }
            if ticket.head_sha.as_ref() != Some(&commit_sha) {
                return Err(refuse(format!(
                    "commit '{commit_sha}' is no longer ticket '{ticket_id}'s head"
                )));
            }
            find_ticket_mut(&mut snapshot.tickets, &ticket_id)?.state = TicketState::DiffReview;
            SchedulerAction::DispatchVerifier {
                ticket_id,
                lens: VerifierLens::DiffReview,
                commit_sha,
                followup: if force_check { None } else { followup },
            }
        }
        SchedulerAction::EnqueueMerge {
            ticket_id,
            commit_sha,
        } => {
            require_running_ticket(snapshot, &ticket_id, step_id)?;
            let ticket = snapshot.ticket(&ticket_id)?;
            if ticket.state != TicketState::MergeQueued {
                return Err(refuse(format!(
                    "ticket '{ticket_id}' is in '{}', not merge_queued",
                    ticket.state.as_str()
                )));
            }
            if ticket.head_sha.as_ref() != Some(&commit_sha) {
                return Err(refuse(format!(
                    "commit '{commit_sha}' is no longer ticket '{ticket_id}'s head"
                )));
            }
            SchedulerAction::EnqueueMerge {
                ticket_id,
                commit_sha,
            }
        }
        SchedulerAction::RunFinalChecks {
            head_sha,
            code_tree_oid,
            ..
        } => {
            if !matches!(stage, RunState::FinalVerification | RunState::BlindCouncil) {
                return Err(refuse(format!(
                    "cannot re-run final check '{step_id}' while run is in '{}'",
                    stage.as_str()
                )));
            }
            if snapshot.has_unmerged_tickets() {
                return Err(refuse(format!(
                    "cannot re-run final check '{step_id}' while unmerged tickets remain"
                )));
            }
            if snapshot.code_tree_oid.as_ref() != Some(&code_tree_oid) {
                return Err(refuse(format!(
                    "code tree '{code_tree_oid}' is no longer the current run-root tree"
                )));
            }
            if stage == RunState::BlindCouncil
                && let Some(round) = snapshot.council.as_ref()
                && round.status == CouncilStatus::Fixing
            {
                return Err(refuse(format!(
                    "cannot re-run final check '{step_id}' while council round '{}' is in \
                     Fixing; wait for the fix round to merge or bounce",
                    round.id
                )));
            }
            if stage == RunState::BlindCouncil {
                snapshot.council = None;
                snapshot.set_stage(RunState::FinalVerification);
            }
            let force_kind = if force_check {
                proof_by_step(snapshot, step_id).and_then(|p| match &p.kind {
                    ProofKind::FullCheck | ProofKind::SpecTests | ProofKind::ProjectCheck(_) => {
                        Some(p.kind.clone())
                    }
                    _ => None,
                })
            } else {
                None
            };
            SchedulerAction::RunFinalChecks {
                head_sha: snapshot.run_root_head.clone().unwrap_or(head_sha),
                code_tree_oid,
                required_project_checks: snapshot.all_required_project_checks(),
                force_kind,
            }
        }
        other => {
            return Err(refuse(format!(
                "step '{step_id}' action {other:?} is not re-runnable"
            )));
        }
    };
    clear_stale_followup(snapshot, &prepared);
    clear_superseded_held(&mut snapshot.held, &prepared);
    Ok(prepared)
}

fn require_running_ticket(
    snapshot: &RunSnapshot,
    ticket_id: &TicketId,
    step_id: &str,
) -> Result<(), CoreError> {
    let stage = snapshot.stage();
    if stage != RunState::Running {
        return Err(CoreError::InvalidTransition {
            from: stage.as_str().to_owned(),
            event: "StepRerun".to_owned(),
            reason: format!(
                "cannot re-run ticket step '{step_id}' while run is in '{}'",
                stage.as_str()
            ),
        });
    }
    let ticket_state = snapshot.ticket(ticket_id)?.state;
    if matches!(ticket_state, TicketState::Merged | TicketState::Cancelled) {
        return Err(CoreError::InvalidTransition {
            from: ticket_state.as_str().to_owned(),
            event: "StepRerun".to_owned(),
            reason: format!(
                "ticket '{ticket_id}' is already {}; cannot re-run step '{step_id}'",
                ticket_state.as_str()
            ),
        });
    }
    Ok(())
}

fn validate_exception_rerun(
    snapshot: &RunSnapshot,
    step_id: &str,
    exc: &CoordinatorException,
) -> Result<(), CoreError> {
    match exc {
        CoordinatorException::FenceExpansionRequested { ticket_id, .. }
        | CoordinatorException::ReviewRoundsExceeded { ticket_id, .. }
        | CoordinatorException::SpecDispute { ticket_id, .. }
        | CoordinatorException::MergeConflictEscalated { ticket_id, .. } => {
            require_running_ticket(snapshot, ticket_id, step_id)
        }
        CoordinatorException::FinalCheckFailed { check_id, .. } => {
            let expected = if check_id.starts_with("fast_check:") {
                RunState::Running
            } else if check_id == "council_fix" {
                RunState::BlindCouncil
            } else {
                RunState::FinalVerification
            };
            if snapshot.stage() != expected {
                return Err(CoreError::InvalidTransition {
                    from: snapshot.stage().as_str().to_owned(),
                    event: "StepRerun".to_owned(),
                    reason: format!(
                        "exception step '{step_id}' belongs to '{}', but run is in '{}'",
                        expected.as_str(),
                        snapshot.stage().as_str()
                    ),
                });
            }
            if expected == RunState::FinalVerification && snapshot.has_unmerged_tickets() {
                return Err(CoreError::InvalidTransition {
                    from: snapshot.stage().as_str().to_owned(),
                    event: "StepRerun".to_owned(),
                    reason: format!(
                        "cannot re-run final-check exception '{step_id}' while unmerged tickets remain"
                    ),
                });
            }
            Ok(())
        }
    }
}
