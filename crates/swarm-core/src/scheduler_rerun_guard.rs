//! Pure scheduler guards for step re-runs: unified per-action in-flight fit rules,
//! council-finding authority, live-subject pruning, and cleanup of superseded held actions.

use std::collections::BTreeSet;

use crate::controls::Actor;
use crate::council::{AuditVerdict, CouncilStatus};
use crate::error::CoreError;
use crate::gates::{DecisionStatus, ProofKind};
use crate::ids::{MemberName, TicketId};
use crate::scheduler_messages::SchedulerAction;
use crate::scheduler_types::{CoordinatorException, RunSnapshot, RunState};
use crate::ticket::TicketState;
use crate::types::VerifierLens;

impl CoordinatorException {
    pub(crate) fn ticket_id(&self) -> Option<&TicketId> {
        match self {
            Self::FenceExpansionRequested { ticket_id, .. }
            | Self::ReviewRoundsExceeded { ticket_id, .. }
            | Self::SpecDispute { ticket_id, .. }
            | Self::MergeConflictEscalated { ticket_id, .. } => Some(ticket_id),
            Self::FinalCheckFailed { .. } => None,
        }
    }

    pub fn expected_stage(&self) -> RunState {
        match self {
            Self::FinalCheckFailed { check_id, .. } if check_id.starts_with("fast_check:") => {
                RunState::Running
            }
            Self::FinalCheckFailed { check_id, .. } if check_id == "council_fix" => {
                RunState::BlindCouncil
            }
            Self::FinalCheckFailed { .. } => RunState::FinalVerification,
            _ => RunState::Running,
        }
    }
}

/// What a [`SchedulerAction`] operates on: one match for in-flight conflict checks,
/// step-rerun pruning, held-action superseding, and engine recovery subject tracking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionSubject<'a> {
    Plan,
    TicketWork(&'a TicketId),
    TicketMeta(&'a TicketId),
    TicketException(&'a TicketId),
    CheckException(&'a str),
    FinalChecks(Option<&'a ProofKind>),
    CouncilJudges(&'a str, Vec<&'a MemberName>),
    CouncilAudit(&'a str),
    CouncilFix(&'a str),
    None,
}

impl<'a> ActionSubject<'a> {
    pub(crate) const fn ticket_id(&self) -> Option<&'a TicketId> {
        match self {
            Self::TicketWork(id) | Self::TicketMeta(id) | Self::TicketException(id) => Some(id),
            _ => None,
        }
    }

    /// Subject strings for engine recovery's "already running" check.
    pub fn recovery_keys(&self) -> Vec<String> {
        match self {
            Self::Plan => vec!["plan".to_owned()],
            Self::TicketWork(t) | Self::TicketException(t) => vec![t.as_str().to_owned()],
            Self::CheckException(_) | Self::FinalChecks(_) => vec!["final".to_owned()],
            Self::CouncilJudges(_, judges) => {
                judges.iter().map(|j| j.as_str().to_owned()).collect()
            }
            Self::CouncilAudit(_) => vec!["audit".to_owned()],
            Self::CouncilFix(_) => vec!["fix".to_owned()],
            Self::TicketMeta(_) | Self::None => Vec::new(),
        }
    }
}

impl SchedulerAction {
    pub fn subject(&self) -> ActionSubject<'_> {
        match self {
            Self::RunBaselineCheck { .. } | Self::WakeCoordinatorKickoff { .. } => {
                ActionSubject::Plan
            }
            Self::DispatchSpecAuthor { ticket_id }
            | Self::RunRedTestCheck { ticket_id, .. }
            | Self::DispatchBuilder { ticket_id }
            | Self::RunFastCheck { ticket_id, .. }
            | Self::DispatchVerifier { ticket_id, .. }
            | Self::EnqueueMerge { ticket_id, .. } => ActionSubject::TicketWork(ticket_id),
            Self::LockSpec { ticket_id, .. } => ActionSubject::TicketMeta(ticket_id),
            Self::WakeCoordinatorException(exc) => match exc {
                CoordinatorException::FinalCheckFailed { check_id, .. } => {
                    ActionSubject::CheckException(check_id)
                }
                _ => exc
                    .ticket_id()
                    .map_or(ActionSubject::None, ActionSubject::TicketException),
            },
            Self::RunFinalChecks { force_kind, .. } => {
                ActionSubject::FinalChecks(force_kind.as_ref())
            }
            Self::StartBlindCouncil {
                round_id, judges, ..
            } => ActionSubject::CouncilJudges(round_id, judges.iter().map(|(m, _)| m).collect()),
            Self::StartTraceAudit { round_id, .. } => ActionSubject::CouncilAudit(round_id),
            Self::StartCouncilFixRound { round_id, .. } => ActionSubject::CouncilFix(round_id),
            Self::OpenDecisionCard { .. }
            | Self::PauseRun { .. }
            | Self::ResumeRun
            | Self::CompleteRun { .. }
            | Self::CancelRun => ActionSubject::None,
        }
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

/// Unified in-flight fit table: per re-runnable action subject, the exact in-flight subjects
/// permitted to execute alongside it. Everything else conflicts and is refused.
fn allowed_alongside_inflight(
    snapshot: &RunSnapshot,
    action: &SchedulerAction,
    running: &SchedulerAction,
) -> bool {
    match (action.subject(), running.subject()) {
        (ActionSubject::CheckException(c), ActionSubject::CheckException(other))
            if c.starts_with("fast_check:") =>
        {
            c != other
        }
        (ActionSubject::CheckException(c), _) => c.starts_with("fast_check:"),
        (ActionSubject::TicketWork(tid) | ActionSubject::TicketException(tid), other) => {
            other.ticket_id().is_some_and(|o| o != tid)
        }
        (ActionSubject::FinalChecks(a), ActionSubject::FinalChecks(b)) => {
            !final_checks_overlap(a, b)
        }
        (ActionSubject::CouncilJudges(round_id, judges), ActionSubject::CouncilJudges(r, _))
            if r == round_id =>
        {
            let submitted = snapshot
                .council
                .as_ref()
                .filter(|c| c.id == round_id)
                .map(|c| &c.submitted_judges);
            judges
                .iter()
                .all(|j| !is_judge_inflight(round_id, j, submitted, std::slice::from_ref(running)))
        }
        (
            ActionSubject::Plan
            | ActionSubject::FinalChecks(_)
            | ActionSubject::CouncilJudges(..)
            | ActionSubject::CouncilAudit(_)
            | ActionSubject::CouncilFix(_),
            _,
        ) => false,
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
        SchedulerAction::WakeCoordinatorException(exc) if exc.ticket_id().is_none() => {
            let expected = exc.expected_stage();
            stage == expected
                && (expected != RunState::FinalVerification || !snapshot.has_unmerged_tickets())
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
        a => action.subject().ticket_id().is_some_and(|tid| {
            stage == RunState::Running
                && snapshot.tickets.iter().any(|t| {
                    &t.id == tid && !matches!(t.state, TicketState::Merged | TicketState::Cancelled)
                })
                && !matches!(a, SchedulerAction::LockSpec { .. })
        }),
    }
}

/// Logical subject+phase slot for `step_reruns` deduplication: older duplicates within a slot
/// may be evicted when over cap, while the sole/latest step of every live slot is never evicted.
pub(crate) fn step_rerun_slot(action: &SchedulerAction) -> String {
    match action {
        SchedulerAction::RunBaselineCheck { .. } => "baseline".to_owned(),
        SchedulerAction::WakeCoordinatorKickoff { .. } => "kickoff".to_owned(),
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
        _ => match action.subject() {
            ActionSubject::TicketException(tid) => format!("exc:ticket:{tid}"),
            ActionSubject::CheckException(cid) => format!("exc:check:{cid}"),
            ActionSubject::FinalChecks(kind) => format!("final:{kind:?}"),
            ActionSubject::CouncilJudges(round_id, judges) => {
                let names: Vec<&str> = judges.into_iter().map(MemberName::as_str).collect();
                format!("judge:{round_id}:{}", names.join(","))
            }
            ActionSubject::CouncilAudit(round_id) => format!("audit:{round_id}"),
            ActionSubject::CouncilFix(round_id) => format!("fix:{round_id}"),
            _ => "other".to_owned(),
        },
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
    actor: Actor,
) -> Result<(), CoreError> {
    if actor.is_owner() {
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
    let target = action.subject();
    held.retain(|other| !supersedes_held(&target, &other.subject()));
}

fn supersedes_held(target: &ActionSubject<'_>, other: &ActionSubject<'_>) -> bool {
    match (target, other) {
        (ActionSubject::Plan, ActionSubject::Plan)
        | (
            ActionSubject::FinalChecks(_),
            ActionSubject::CouncilJudges(..)
            | ActionSubject::CouncilAudit(_)
            | ActionSubject::CouncilFix(_),
        ) => true,
        (ActionSubject::TicketException(a), ActionSubject::TicketException(b))
        | (ActionSubject::TicketWork(a), ActionSubject::TicketWork(b)) => a == b,
        (ActionSubject::CheckException(a), ActionSubject::CheckException(b)) => a == b,
        (ActionSubject::FinalChecks(a), ActionSubject::FinalChecks(b)) => {
            final_checks_overlap(*a, *b)
        }
        (ActionSubject::FinalChecks(_), ActionSubject::CheckException(cid)) => {
            !cid.starts_with("fast_check:")
        }
        (
            ActionSubject::CouncilJudges(r, _) | ActionSubject::CouncilAudit(r),
            ActionSubject::CouncilAudit(o) | ActionSubject::CouncilFix(o),
        )
        | (ActionSubject::CouncilFix(r), ActionSubject::CouncilFix(o)) => r == o,
        (ActionSubject::CouncilJudges(r, judges), ActionSubject::CouncilJudges(o, hj))
            if r == o =>
        {
            hj.iter().all(|m| judges.contains(m))
        }
        _ => false,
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
    visit_recorded_actions(snapshot, strip);
}

pub(crate) fn visit_recorded_actions(
    snapshot: &mut RunSnapshot,
    strip: impl Fn(&mut SchedulerAction),
) {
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
