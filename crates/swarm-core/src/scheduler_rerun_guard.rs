//! Pure scheduler guards for step re-runs: in-flight conflict checks, council-finding
//! authority, and cleanup of superseded held actions.

use crate::council::{AuditVerdict, CouncilStatus};
use crate::error::CoreError;
use crate::gates::ProofKind;
use crate::ids::{MemberName, TicketId};
use crate::scheduler_messages::SchedulerAction;
use crate::scheduler_types::{CoordinatorException, RunSnapshot, RunState};

/// The ticket an action operates on, if any (including ticket-scoped coordinator exceptions).
pub(crate) fn action_ticket_id(action: &SchedulerAction) -> Option<&TicketId> {
    match action {
        SchedulerAction::DispatchSpecAuthor { ticket_id }
        | SchedulerAction::RunRedTestCheck { ticket_id, .. }
        | SchedulerAction::LockSpec { ticket_id, .. }
        | SchedulerAction::DispatchBuilder { ticket_id }
        | SchedulerAction::RunFastCheck { ticket_id, .. }
        | SchedulerAction::DispatchVerifier { ticket_id, .. }
        | SchedulerAction::EnqueueMerge { ticket_id, .. }
        | SchedulerAction::WakeCoordinatorException(
            CoordinatorException::FenceExpansionRequested { ticket_id, .. }
            | CoordinatorException::ReviewRoundsExceeded { ticket_id, .. }
            | CoordinatorException::SpecDispute { ticket_id, .. }
            | CoordinatorException::MergeConflictEscalated { ticket_id, .. },
        ) => Some(ticket_id),
        _ => None,
    }
}

/// Non-exception ticket work that touches a ticket's worktree or advances its state machine.
fn work_ticket_id(action: &SchedulerAction) -> Option<&TicketId> {
    match action {
        SchedulerAction::DispatchSpecAuthor { ticket_id }
        | SchedulerAction::RunRedTestCheck { ticket_id, .. }
        | SchedulerAction::DispatchBuilder { ticket_id }
        | SchedulerAction::RunFastCheck { ticket_id, .. }
        | SchedulerAction::DispatchVerifier { ticket_id, .. }
        | SchedulerAction::EnqueueMerge { ticket_id, .. } => Some(ticket_id),
        _ => None,
    }
}

fn exception_slot(exc: &CoordinatorException) -> (&'static str, &str) {
    match exc {
        CoordinatorException::FenceExpansionRequested { ticket_id, .. }
        | CoordinatorException::ReviewRoundsExceeded { ticket_id, .. }
        | CoordinatorException::SpecDispute { ticket_id, .. }
        | CoordinatorException::MergeConflictEscalated { ticket_id, .. } => {
            ("ticket", ticket_id.as_str())
        }
        CoordinatorException::FinalCheckFailed { check_id, .. } => ("check", check_id.as_str()),
    }
}

/// Whether `judge` currently has an in-flight blind-council turn in `round_id`.
pub(crate) fn is_judge_inflight(
    round_id: &str,
    judge: &MemberName,
    inflight: &[SchedulerAction],
) -> bool {
    inflight.iter().any(|a| match a {
        SchedulerAction::StartBlindCouncil {
            round_id: r,
            judges,
            ..
        } => r == round_id && judges.iter().any(|(m, _)| m == judge),
        _ => false,
    })
}

/// Returns a clear refusal reason when re-running `action` conflicts with currently in-flight
/// work (either the same action is already running or its subject has conflicting work in
/// flight). Ensures a re-run is never accepted and then dropped by `RunLoop::spawn`.
pub(crate) fn inflight_conflict(
    step_id: &str,
    action: &SchedulerAction,
    inflight: &[SchedulerAction],
) -> Option<String> {
    match action {
        SchedulerAction::RunBaselineCheck { .. }
        | SchedulerAction::WakeCoordinatorKickoff { .. } => {
            if inflight.iter().any(|a| {
                matches!(
                    a,
                    SchedulerAction::RunBaselineCheck { .. }
                        | SchedulerAction::WakeCoordinatorKickoff { .. }
                )
            }) {
                return Some(format!(
                    "cannot re-run planning step '{step_id}' while baseline or kickoff is already \
                     in flight; wait for it to finish first"
                ));
            }
        }
        SchedulerAction::WakeCoordinatorException(exc) => {
            let slot = exception_slot(exc);
            if inflight.iter().any(|a| {
                matches!(
                    a,
                    SchedulerAction::WakeCoordinatorException(other) if exception_slot(other) == slot
                )
            }) {
                return Some(format!(
                    "cannot re-run coordinator exception step '{step_id}' while that exception \
                     turn is already in flight; wait for it to finish first"
                ));
            }
        }
        a if work_ticket_id(a).is_some() => {
            let ticket_id = work_ticket_id(a)?;
            if let Some(running) = inflight
                .iter()
                .find(|other| work_ticket_id(other) == Some(ticket_id))
            {
                return Some(format!(
                    "cannot re-run step '{step_id}' for ticket '{ticket_id}' while {} is in \
                     flight for that ticket; wait for it to finish (or pause the run first)",
                    action_label(running)
                ));
            }
        }
        SchedulerAction::RunFinalChecks { force_kind, .. } => {
            if let Some(running) = inflight.iter().find(|a| match a {
                SchedulerAction::RunFinalChecks {
                    force_kind: other, ..
                } => final_checks_overlap(force_kind.as_ref(), other.as_ref()),
                SchedulerAction::StartBlindCouncil { .. }
                | SchedulerAction::StartTraceAudit { .. }
                | SchedulerAction::StartCouncilFixRound { .. } => true,
                _ => false,
            }) {
                return Some(format!(
                    "cannot re-run final check '{step_id}' while {} is in flight; wait for active \
                     work to finish (or pause the run and let it settle) first",
                    action_label(running)
                ));
            }
        }
        SchedulerAction::StartBlindCouncil { .. }
        | SchedulerAction::StartTraceAudit { .. }
        | SchedulerAction::StartCouncilFixRound { .. } => {
            return council_inflight_conflict(step_id, action, inflight);
        }
        _ => {}
    }
    None
}

fn council_inflight_conflict(
    step_id: &str,
    action: &SchedulerAction,
    inflight: &[SchedulerAction],
) -> Option<String> {
    match action {
        SchedulerAction::StartBlindCouncil {
            round_id, judges, ..
        } => {
            for (judge, _) in judges {
                if is_judge_inflight(round_id, judge, inflight) {
                    return Some(format!(
                        "cannot re-run judge '{judge}' (step '{step_id}') while its turn in \
                         council round '{round_id}' is already in flight; wait for it to finish"
                    ));
                }
            }
            if inflight.iter().any(|a| {
                matches!(
                    a,
                    SchedulerAction::StartCouncilFixRound { round_id: r, .. } if r == round_id
                )
            }) {
                return Some(format!(
                    "cannot re-run judge step '{step_id}' while council fix round for \
                     '{round_id}' is in flight; wait for the fix round to finish"
                ));
            }
        }
        SchedulerAction::StartTraceAudit { round_id, .. }
        | SchedulerAction::StartCouncilFixRound { round_id, .. } => {
            let kind = if matches!(action, SchedulerAction::StartTraceAudit { .. }) {
                "trace audit"
            } else {
                "council fix"
            };
            if let Some(running) = inflight.iter().find(|a| match a {
                SchedulerAction::StartBlindCouncil { round_id: r, .. }
                | SchedulerAction::StartTraceAudit { round_id: r, .. }
                | SchedulerAction::StartCouncilFixRound { round_id: r, .. } => r == round_id,
                _ => false,
            }) {
                return Some(format!(
                    "cannot re-run {kind} step '{step_id}' while {} is in flight for council \
                     round '{round_id}'; wait for it to finish first",
                    action_label(running)
                ));
            }
        }
        _ => {}
    }
    None
}

fn action_label(action: &SchedulerAction) -> &'static str {
    match action {
        SchedulerAction::RunBaselineCheck { .. } => "baseline check",
        SchedulerAction::WakeCoordinatorKickoff { .. } => "coordinator kickoff",
        SchedulerAction::WakeCoordinatorException(_) => "coordinator exception",
        SchedulerAction::DispatchSpecAuthor { .. } => "spec authoring",
        SchedulerAction::RunRedTestCheck { .. } => "red-test check",
        SchedulerAction::DispatchBuilder { .. } => "builder turn",
        SchedulerAction::RunFastCheck { .. } => "fast check",
        SchedulerAction::DispatchVerifier { .. } => "verifier review",
        SchedulerAction::EnqueueMerge { .. } => "merge",
        SchedulerAction::RunFinalChecks { .. } => "final verification checks",
        SchedulerAction::StartBlindCouncil { .. } => "blind council judging",
        SchedulerAction::StartTraceAudit { .. } => "council trace audit",
        SchedulerAction::StartCouncilFixRound { .. } => "council fix round",
        _ => "another action",
    }
}

/// Authority rule for re-runs that would discard recorded council findings or an active council
/// round: only the human owner may perform those.
pub(crate) fn check_rerun_authority(
    snapshot: &RunSnapshot,
    step_id: &str,
    action: &SchedulerAction,
    actor: &str,
) -> Result<(), CoreError> {
    if actor == "owner" {
        return Ok(());
    }
    let stage = snapshot.stage();
    let refuse = |reason: String| CoreError::InvalidTransition {
        from: stage.as_str().to_owned(),
        event: "StepRerunRequested".to_owned(),
        reason,
    };
    match action {
        SchedulerAction::RunFinalChecks { .. }
            if stage == RunState::BlindCouncil && snapshot.council.is_some() =>
        {
            let round_id = snapshot
                .council
                .as_ref()
                .map_or("active", |r| r.id.as_str());
            Err(refuse(format!(
                "re-running final check '{step_id}' during blind_council would discard council \
                 round '{round_id}'; discarding a blind council round is owner-only"
            )))
        }
        SchedulerAction::StartBlindCouncil {
            round_id, judges, ..
        } => {
            if let Some(round) = snapshot.council.as_ref().filter(|r| &r.id == round_id) {
                if round.status == CouncilStatus::Escalated {
                    return Err(refuse(format!(
                        "re-running judge step '{step_id}' on escalated council round '{round_id}' \
                         is owner-only"
                    )));
                }
                for (judge, _) in judges {
                    if round.findings.iter().any(|f| &f.judge_member == judge) {
                        return Err(refuse(format!(
                            "re-running judge '{judge}' (step '{step_id}') would discard \
                             recorded council finding(s) in round '{round_id}'; only the owner \
                             may discard council findings"
                        )));
                    }
                }
            }
            Ok(())
        }
        SchedulerAction::StartTraceAudit {
            round_id,
            finding_ids,
        } => {
            if let Some(round) = snapshot.council.as_ref().filter(|r| &r.id == round_id) {
                let discards_confirmed = round.findings.iter().any(|f| {
                    f.severity.is_blocking()
                        && (finding_ids.is_empty() || finding_ids.contains(&f.id))
                        && f.audit_verdict == Some(AuditVerdict::Confirmed)
                });
                if discards_confirmed {
                    return Err(refuse(format!(
                        "re-running trace audit '{step_id}' would discard confirmed audit \
                         verdict(s) in round '{round_id}'; only the owner may do that"
                    )));
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Drops held actions superseded by a freshly prepared re-run (e.g. a held `StartTraceAudit`
/// when a final check or judge is re-run while paused).
pub(crate) fn clear_superseded_held(held: &mut Vec<SchedulerAction>, action: &SchedulerAction) {
    match action {
        SchedulerAction::RunBaselineCheck { .. }
        | SchedulerAction::WakeCoordinatorKickoff { .. } => {
            held.retain(|a| {
                !matches!(
                    a,
                    SchedulerAction::RunBaselineCheck { .. }
                        | SchedulerAction::WakeCoordinatorKickoff { .. }
                )
            });
        }
        SchedulerAction::WakeCoordinatorException(exc) => {
            let slot = exception_slot(exc);
            held.retain(|a| {
                !matches!(
                    a,
                    SchedulerAction::WakeCoordinatorException(o) if exception_slot(o) == slot
                )
            });
        }
        a if work_ticket_id(a).is_some() => {
            let tid = work_ticket_id(a);
            held.retain(|other| work_ticket_id(other) != tid);
        }
        SchedulerAction::RunFinalChecks { force_kind, .. } => {
            held.retain(|a| !match a {
                SchedulerAction::RunFinalChecks {
                    force_kind: other, ..
                } => final_checks_overlap(force_kind.as_ref(), other.as_ref()),
                SchedulerAction::StartBlindCouncil { .. }
                | SchedulerAction::StartTraceAudit { .. }
                | SchedulerAction::StartCouncilFixRound { .. } => true,
                _ => false,
            });
        }
        SchedulerAction::StartBlindCouncil {
            round_id, judges, ..
        } => {
            held.retain(|a| match a {
                SchedulerAction::StartTraceAudit { round_id: r, .. }
                | SchedulerAction::StartCouncilFixRound { round_id: r, .. } => r != round_id,
                SchedulerAction::StartBlindCouncil {
                    round_id: r,
                    judges: hj,
                    ..
                } if r == round_id => !hj.iter().all(|(m, _)| judges.iter().any(|(jm, _)| jm == m)),
                _ => true,
            });
        }
        SchedulerAction::StartTraceAudit { round_id, .. } => {
            held.retain(|a| {
                !matches!(
                    a,
                    SchedulerAction::StartTraceAudit { round_id: r, .. }
                        | SchedulerAction::StartCouncilFixRound { round_id: r, .. }
                        if r == round_id
                )
            });
        }
        SchedulerAction::StartCouncilFixRound { round_id, .. } => {
            held.retain(|a| {
                !matches!(
                    a,
                    SchedulerAction::StartCouncilFixRound { round_id: r, .. } if r == round_id
                )
            });
        }
        _ => {}
    }
}

/// Whether two `RunFinalChecks` actions cover overlapping check kinds: two distinct scoped
/// `force_kind: Some(k)` re-runs are independent steps, whereas an unscoped pass (`None`)
/// overlaps every final check.
fn final_checks_overlap(a: Option<&ProofKind>, b: Option<&ProofKind>) -> bool {
    match (a, b) {
        (Some(ka), Some(kb)) => ka == kb,
        _ => true,
    }
}
