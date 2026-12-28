//! Planning brief submission and escalated cross-family `plan_review` decision card flow.

use std::fmt::Write as _;

use crate::controls::DecisionChoice;
use crate::error::CoreError;
use crate::gates::DecisionKind;
use crate::scheduler::require_state;
use crate::scheduler_messages::{SchedulerAction, StepRerun};
use crate::scheduler_pause::open_pause_decision;
use crate::scheduler_ticket_ops::handle_plan_submitted;
use crate::scheduler_types::{PauseReason, RunSnapshot, RunState};
use crate::spec_brief::{RunSpecBrief, normalize_spec_brief};
use crate::ticket::Ticket;

/// Validates and stores `@coordinator`'s structured [`RunSpecBrief`] on `snapshot.spec_brief`.
/// With an approved design the stored obligations are the approved text itself.
pub(crate) fn handle_spec_brief_submitted(
    snapshot: &mut RunSnapshot,
    brief: RunSpecBrief,
) -> Result<Vec<SchedulerAction>, CoreError> {
    require_state(snapshot, RunState::Planning, "SpecBriefSubmitted")?;
    snapshot.spec_brief = Some(match &snapshot.approved_design {
        Some(design) => design.accept_brief(brief)?,
        None => normalize_spec_brief(brief)?,
    });
    Ok(Vec::new())
}

/// Opens an owner-only `DecisionKind::PlanReview` card holding the draft DAG and feedback
/// in `card.reruns[0]` so it persists losslessly across restarts.
pub(crate) fn handle_plan_review_escalated(
    snapshot: &mut RunSnapshot,
    draft: Vec<Ticket>,
    feedback: &str,
) -> Result<Vec<SchedulerAction>, CoreError> {
    require_state(snapshot, RunState::Planning, "PlanReviewEscalated")?;
    if draft.is_empty() {
        return Err(CoreError::InvalidConfig(
            "PlanReviewEscalated draft must contain at least one ticket".to_owned(),
        ));
    }
    let trimmed_feedback = feedback.trim();
    let mut body = String::from(
        "Cross-family plan review escalated this draft plan for owner decision. Choose \
         `Approve & Proceed` to submit the draft as-is, `Revise Plan` (optionally with a note) \
         to wake @coordinator for another revision, or reject (`Cancel Run`) to cancel the run.",
    );
    if !trimmed_feedback.is_empty() {
        let _ = write!(body, "\n\n## Review Feedback\n{trimmed_feedback}");
    }
    body.push_str("\n\n## Draft Tickets");
    for ticket in &draft {
        let _ = write!(body, "\n- `{}`: {}", ticket.id, ticket.title.trim());
    }
    let actions = open_pause_decision(
        snapshot,
        DecisionKind::PlanReview,
        PauseReason::PlanReviewPending,
        Some("plan_review".to_owned()),
        "Plan review requires owner decision",
        body,
    )?;
    if let Some(card) = snapshot.decisions.last_mut() {
        card.options = vec![
            DecisionChoice::OPTION_APPROVE_PROCEED.to_owned(),
            DecisionChoice::OPTION_REVISE_PLAN.to_owned(),
            DecisionChoice::OPTION_CANCEL.to_owned(),
        ];
        card.reruns.push(StepRerun::new(
            format!("plan-review-{}", card.id),
            SchedulerAction::WakeCoordinatorKickoff {
                draft,
                feedback: (!trimmed_feedback.is_empty()).then(|| trimmed_feedback.to_owned()),
            },
        ));
    }
    Ok(actions)
}

/// Validates an approval choice on a `DecisionKind::PlanReview` card.
pub(crate) fn validate_plan_review_choice(
    choice: Option<&str>,
    has_other_payload: bool,
) -> Result<DecisionChoice, CoreError> {
    if has_other_payload {
        return Err(CoreError::InvalidConfig(
            "plan review decision card does not accept budget, model reassignment, or drop_judge"
                .to_owned(),
        ));
    }
    match DecisionChoice::parse_opt(choice)? {
        Some(parsed @ (DecisionChoice::Approve | DecisionChoice::RevisePlan)) => Ok(parsed),
        _ => Err(CoreError::InvalidConfig(format!(
            "invalid plan-review resolution choice; expected '{}' or '{}'",
            DecisionChoice::OPTION_APPROVE_PROCEED,
            DecisionChoice::OPTION_REVISE_PLAN
        ))),
    }
}

/// Applies an approved `DecisionKind::PlanReview` card resolution.
pub(crate) fn resolve_plan_review(
    snapshot: &mut RunSnapshot,
    choice: DecisionChoice,
    reruns: &[StepRerun],
    note: Option<&str>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let Some(StepRerun {
        action: SchedulerAction::WakeCoordinatorKickoff { draft, feedback },
        ..
    }) = reruns.first()
    else {
        return Err(CoreError::CorruptState(
            "plan review decision card is missing draft payload".to_owned(),
        ));
    };
    match choice {
        DecisionChoice::Approve => handle_plan_submitted(snapshot, draft.clone()),
        DecisionChoice::RevisePlan => Ok(vec![SchedulerAction::WakeCoordinatorKickoff {
            draft: draft.clone(),
            feedback: merge_feedback(feedback.as_deref(), note),
        }]),
        _ => Err(CoreError::InvalidConfig(format!(
            "invalid plan-review resolution choice; expected '{}' or '{}'",
            DecisionChoice::OPTION_APPROVE_PROCEED,
            DecisionChoice::OPTION_REVISE_PLAN
        ))),
    }
}

fn merge_feedback(prior: Option<&str>, note: Option<&str>) -> Option<String> {
    let prev = prior.map(str::trim).filter(|s| !s.is_empty());
    let extra = note.map(str::trim).filter(|s| !s.is_empty());
    match (prev, extra) {
        (Some(p), Some(n)) => Some(format!("{p}\n\nOwner note: {n}")),
        (Some(p), None) => Some(p.to_owned()),
        (None, Some(n)) => Some(n.to_owned()),
        (None, None) => None,
    }
}
