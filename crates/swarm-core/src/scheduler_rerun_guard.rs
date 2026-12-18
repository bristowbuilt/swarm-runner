//! Pure scheduler guards for step re-runs: unified per-action in-flight fit rules,
//! council-finding authority, live-subject pruning, and cleanup of superseded held actions.

use std::collections::BTreeSet;

use crate::council::{AuditVerdict, CouncilStatus};
use crate::error::CoreError;
use crate::gates::{DecisionStatus, ProofKind};
use crate::ids::{MemberName, TicketId};
use crate::scheduler_control_rules::is_owner_actor;
use crate::scheduler_messages::SchedulerAction;
use crate::scheduler_types::{CoordinatorException, RunSnapshot, RunState};
use crate::ticket::TicketState;
use crate::types::VerifierLens;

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
///
/// For a single-judge action, that judge's own turn is running. For a multi-judge batch action,
/// a judge that has already submitted in this round is no longer in flight (only its remaining
/// siblings are).
pub(crate) fn is_judge_inflight(
    round_id: &str,
    judge: &MemberName,
    submitted_judges: Option<&BTreeSet<MemberName>>,
    inflight: &[SchedulerAction],
) -> bool {
    inflight.iter().any(|a| match a {
        SchedulerAction::StartBlindCouncil {
            round_id: r,
            judges,
            ..
        } if r == round_id && judges.iter().any(|(m, _)| m == judge) => {
            judges.len() == 1 || submitted_judges.is_none_or(|sub| !sub.contains(judge))
        }
        _ => false,
    })
}

/// Unified in-flight fit table: per re-runnable action kind, the exact set of in-flight actions
/// permitted to execute alongside it. Everything outside this set conflicts and is refused,
/// preventing unhandled cross-kind races (such as re-running final checks during a coordinator
/// fix turn, or re-running a blind judge during a trace audit).
fn allowed_alongside_inflight(
    snapshot: &RunSnapshot,
    action: &SchedulerAction,
    running: &SchedulerAction,
) -> bool {
    match action {
        // Planning steps, trace audits, and council fix rounds own their whole phase.
        SchedulerAction::RunBaselineCheck { .. }
        | SchedulerAction::WakeCoordinatorKickoff { .. }
        | SchedulerAction::StartTraceAudit { .. }
        | SchedulerAction::StartCouncilFixRound { .. } => false,
        SchedulerAction::WakeCoordinatorException(exc) => match exc {
            CoordinatorException::FinalCheckFailed { check_id, .. }
                if check_id.starts_with("fast_check:") =>
            {
                !matches!(
                    running,
                    SchedulerAction::WakeCoordinatorException(other)
                        if exception_slot(other) == exception_slot(exc)
                )
            }
            CoordinatorException::FinalCheckFailed { .. } => false,
            _ => {
                let tid = action_ticket_id(action);
                action_ticket_id(running).is_some_and(|other| Some(other) != tid)
            }
        },
        a if work_ticket_id(a).is_some() => {
            let tid = work_ticket_id(a);
            // Independent tickets may run in parallel; any work or exception on this ticket,
            // or any run-wide planning/final/council action, conflicts.
            action_ticket_id(running).is_some_and(|other| Some(other) != tid)
        }
        // Final checks may run alongside non-overlapping scoped final checks only; any
        // coordinator exception, council turn, ticket work, or overlapping final check conflicts.
        SchedulerAction::RunFinalChecks { force_kind, .. } => matches!(
            running,
            SchedulerAction::RunFinalChecks {
                force_kind: other,
                ..
            } if !final_checks_overlap(force_kind.as_ref(), other.as_ref())
        ),
        // A blind judge re-run may run alongside sibling judges of the same round only; an
        // in-flight trace audit, fix round, final check, coordinator turn, or the same judge
        // itself all conflict.
        SchedulerAction::StartBlindCouncil {
            round_id, judges, ..
        } => {
            let submitted = snapshot
                .council
                .as_ref()
                .filter(|r| &r.id == round_id)
                .map(|r| &r.submitted_judges);
            matches!(
                running,
                SchedulerAction::StartBlindCouncil { round_id: r, .. } if r == round_id
            ) && judges.iter().all(|(j, _)| {
                !is_judge_inflight(round_id, j, submitted, std::slice::from_ref(running))
            })
        }
        _ => true,
    }
}

/// Returns a clear refusal reason when re-running `action` conflicts with currently in-flight
/// work. Ensures a re-run is never accepted while conflicting work runs or dropped by `spawn`.
pub(crate) fn inflight_conflict(
    snapshot: &RunSnapshot,
    step_id: &str,
    action: &SchedulerAction,
    inflight: &[SchedulerAction],
) -> Option<String> {
    let running = inflight
        .iter()
        .find(|other| !allowed_alongside_inflight(snapshot, action, other))?;
    Some(format!(
        "cannot re-run {} (step '{step_id}') while {} is in flight; wait for it to finish, \
         then re-run (pausing holds follow-up work once it finishes, not the in-flight step)",
        action_label(action),
        action_label(running),
    ))
}

/// Whether `action` still belongs to a live subject in `snapshot` (used to prune finished
/// steps from `step_reruns` without evicting live subjects).
pub(crate) fn step_rerun_relevant(snapshot: &RunSnapshot, action: &SchedulerAction) -> bool {
    if snapshot.state.is_terminal() {
        return false;
    }
    let stage = snapshot.stage();
    let current_tree = snapshot.code_tree_oid.as_ref();
    let active_round = snapshot.council.as_ref().map(|r| r.id.as_str());
    match action {
        SchedulerAction::RunBaselineCheck { code_tree_oid, .. } => {
            stage == RunState::Planning && current_tree == Some(code_tree_oid)
        }
        SchedulerAction::WakeCoordinatorKickoff { .. } => stage == RunState::Planning,
        SchedulerAction::WakeCoordinatorException(CoordinatorException::FinalCheckFailed {
            check_id,
            ..
        }) => {
            let expected = if check_id.starts_with("fast_check:") {
                RunState::Running
            } else if check_id == "council_fix" {
                RunState::BlindCouncil
            } else {
                RunState::FinalVerification
            };
            stage == expected
                && (expected != RunState::FinalVerification || !snapshot.has_unmerged_tickets())
        }
        a if action_ticket_id(a).is_some() => {
            stage == RunState::Running
                && action_ticket_id(a).is_some_and(|tid| {
                    snapshot.tickets.iter().any(|t| {
                        &t.id == tid
                            && !matches!(t.state, TicketState::Merged | TicketState::Cancelled)
                    })
                })
        }
        SchedulerAction::RunFinalChecks { code_tree_oid, .. } => {
            matches!(stage, RunState::FinalVerification | RunState::BlindCouncil)
                && !snapshot.has_unmerged_tickets()
                && current_tree == Some(code_tree_oid)
        }
        SchedulerAction::StartBlindCouncil {
            round_id,
            code_tree_oid,
            ..
        } => {
            stage == RunState::BlindCouncil
                && active_round == Some(round_id.as_str())
                && current_tree == Some(code_tree_oid)
        }
        SchedulerAction::StartTraceAudit { round_id, .. }
        | SchedulerAction::StartCouncilFixRound { round_id, .. } => {
            stage == RunState::BlindCouncil && active_round == Some(round_id.as_str())
        }
        _ => false,
    }
}

/// Logical subject+phase slot for `step_reruns` deduplication: older duplicates within a slot
/// may be evicted when over cap, while the sole/latest step of every live slot is never evicted.
pub(crate) fn step_rerun_slot(action: &SchedulerAction) -> String {
    match action {
        SchedulerAction::RunBaselineCheck { .. } => "baseline".to_owned(),
        SchedulerAction::WakeCoordinatorKickoff { .. } => "kickoff".to_owned(),
        SchedulerAction::WakeCoordinatorException(exc) => {
            let (kind, id) = exception_slot(exc);
            format!("exc:{kind}:{id}")
        }
        SchedulerAction::DispatchSpecAuthor { ticket_id } => format!("spec:{ticket_id}"),
        SchedulerAction::RunRedTestCheck { ticket_id, .. } => format!("red:{ticket_id}"),
        SchedulerAction::DispatchBuilder { ticket_id } => format!("build:{ticket_id}"),
        SchedulerAction::RunFastCheck { ticket_id, .. } => format!("fast:{ticket_id}"),
        SchedulerAction::DispatchVerifier {
            ticket_id,
            lens: VerifierLens::SpecReview,
            ..
        } => format!("specrev:{ticket_id}"),
        SchedulerAction::DispatchVerifier { ticket_id, .. } => format!("diffrev:{ticket_id}"),
        SchedulerAction::EnqueueMerge { ticket_id, .. } => format!("merge:{ticket_id}"),
        SchedulerAction::RunFinalChecks { force_kind, .. } => {
            format!("final:{force_kind:?}")
        }
        SchedulerAction::StartBlindCouncil {
            round_id, judges, ..
        } => {
            let names: Vec<&str> = judges.iter().map(|(j, _)| j.as_str()).collect();
            format!("judge:{round_id}:{}", names.join(","))
        }
        SchedulerAction::StartTraceAudit { round_id, .. } => format!("audit:{round_id}"),
        SchedulerAction::StartCouncilFixRound { round_id, .. } => format!("fix:{round_id}"),
        _ => "other".to_owned(),
    }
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
    if is_owner_actor(actor) {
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
/// or final-check exception when a final check or judge is re-run while paused).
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
                SchedulerAction::WakeCoordinatorException(
                    CoordinatorException::FinalCheckFailed { check_id, .. },
                ) if !check_id.starts_with("fast_check:") => true,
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

/// Strips persisted `followup` state from prior recorded actions matching a fresh re-run
/// (`followup: None`) so a Hub restart before the fresh attempt finishes never resurrects a
/// discarded attempt's partial batch progress.
pub(crate) fn clear_stale_followup(snapshot: &mut RunSnapshot, action: &SchedulerAction) {
    let strip = |stored: &mut SchedulerAction| match (action, stored) {
        (
            SchedulerAction::StartBlindCouncil {
                round_id,
                judges,
                followup: None,
                ..
            },
            SchedulerAction::StartBlindCouncil {
                round_id: rid,
                judges: sj,
                followup,
                ..
            },
        ) if rid == round_id && sj.iter().any(|(m, _)| judges.iter().any(|(jm, _)| jm == m)) => {
            *followup = None;
        }
        (
            SchedulerAction::DispatchVerifier {
                ticket_id,
                lens,
                commit_sha,
                followup: None,
            },
            SchedulerAction::DispatchVerifier {
                ticket_id: tid,
                lens: sl,
                commit_sha: sha,
                followup,
            },
        ) if tid == ticket_id && sl == lens && sha == commit_sha => {
            *followup = None;
        }
        _ => {}
    };
    for stored in snapshot.step_reruns.values_mut() {
        strip(stored);
    }
    for card in snapshot
        .decisions
        .iter_mut()
        .filter(|c| c.status != DecisionStatus::Pending)
    {
        for rerun in &mut card.reruns {
            strip(&mut rerun.action);
        }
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
