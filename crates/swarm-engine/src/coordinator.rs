//! `@coordinator`: kickoff planning and exception resolution only. Its decisions become
//! ordinary scheduler events (or an owner decision card); it can never advance a routine
//! ticket or waive a gate.

use std::fmt::Write as _;
use std::sync::Arc;

use crate::context::RunCtx;
use crate::error::EngineError;
use crate::plan_gate::{format_planning_guidance, review_plan, validate_proposed_tickets};
use crate::prompts::{
    ExceptionReply, PlanReply, PlanReviewVerdict, PlanTicket, SUBMIT_PLAN, parse_reply,
    reply_contract,
};
use crate::supervisor::TurnSpec;
use swarm_core::ids::MemberName;
use swarm_core::scheduler::{
    Actor, CoordinatorException, RunState, SchedulerAction, SchedulerEvent,
};
use swarm_core::ticket::{Ticket, TicketDag};
use swarm_core::types::RoleId;

/// Planning attempts before the run reports an error.
const PLAN_ATTEMPTS: usize = 2;

fn turn(ctx: &RunCtx, step: SchedulerAction) -> TurnSpec {
    TurnSpec::new(
        MemberName::coordinator(),
        RoleId::Coordinator,
        ctx.workspaces.run_root_path().to_path_buf(),
        step,
    )
}

fn tickets(plan: Vec<PlanTicket>) -> Vec<Ticket> {
    plan.into_iter().map(PlanTicket::into_ticket).collect()
}

/// Renders recorded pre-existing baseline failures (when the owner proceeded past a red base)
/// as facts for `@coordinator`.
fn format_known_baseline_failures(failures: &[swarm_core::baseline::BaselineFailure]) -> String {
    if failures.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "\n## Known baseline failures (pre-existing on untouched base commit; owner chose to proceed)\n",
    );
    for f in failures {
        let _ = writeln!(out, "- [{}] {}", f.step, f.summary.trim());
        if !f.signature.failed_stages.is_empty() {
            let _ = writeln!(
                out,
                "  failing stages: {}",
                f.signature.failed_stages.join(", ")
            );
        }
        if !f.signature.failed_tests.is_empty() {
            let _ = writeln!(
                out,
                "  failing tests: {}",
                f.signature.failed_tests.join(", ")
            );
        } else if !f.signature.failed_commands.is_empty() {
            let _ = writeln!(
                out,
                "  failing commands: {}",
                f.signature.failed_commands.join(", ")
            );
        }
    }
    out
}

/// Asks `@coordinator` for a valid `TicketDag` (retrying once on malformed JSON or DAG errors).
async fn propose_valid_dag(
    ctx: &RunCtx,
    revision: Option<(&[Ticket], &str)>,
    step: SchedulerAction,
) -> Result<Option<TicketDag>, EngineError> {
    let mut spec = turn(ctx, step);
    spec.contract = reply_contract(
        SUBMIT_PLAN,
        r#"{"tickets": [{"id": "t1", "title": "...", "goal": "...", "owned_paths": ["src/x.rs"], "depends_on": [], "acceptance_scenarios": ["...", "...", "..."]}]}"#,
    );
    let guidance = format_planning_guidance(&ctx.config.planning);
    let baseline_notes = format_known_baseline_failures(ctx.snap().known_baseline_failures());
    let mut problem = String::new();
    for _ in 0..PLAN_ATTEMPTS {
        let mut brief = format!("# Kickoff\n\nRun goal:\n{}\n", ctx.goal.trim());
        brief.push_str(&guidance);
        brief.push_str(&baseline_notes);
        if let Some((prev_tickets, feedback)) = revision {
            let _ = write!(
                brief,
                "\n## Cross-family plan review requested 1 revision\n{feedback}\n\n\
                 Previous proposed DAG:\n```json\n{}\n```\n\
                 Revise the ticket DAG to address this feedback.\n",
                serde_json::to_string_pretty(prev_tickets)?
            );
        }
        if !problem.is_empty() {
            let _ = write!(brief, "\nYour previous plan was rejected: {problem}\n");
        }
        spec.brief = brief;
        let Some(reply) = ctx.run_turn(&spec).await? else {
            return Ok(None);
        };
        let validated = parse_reply::<PlanReply>(reply.submission.as_ref(), &reply.text)
            .and_then(|plan| validate_proposed_tickets(ctx, plan.tickets));
        match validated {
            Ok(dag) => return Ok(Some(dag)),
            Err(err) => problem = err.to_string(),
        }
    }
    Err(EngineError::InvalidInput(format!(
        "@coordinator produced no valid plan: {problem}"
    )))
}

/// Marker in `WakeCoordinatorKickoff::feedback` distinguishing a re-run of the post-revision
/// `plan_review` verification pass from a re-run of `@coordinator`'s revision turn.
const RECHECK_FEEDBACK_PREFIX: &str = "[plan_review_recheck]\n";

fn normalize_review_feedback(feedback: Option<&str>) -> String {
    feedback
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Revise the ticket DAG to satisfy all 5 plan_review criteria.")
        .to_owned()
}

async fn revise_draft(
    ctx: &RunCtx,
    draft: &[Ticket],
    prior: &str,
) -> Result<Option<Vec<Ticket>>, EngineError> {
    let step = SchedulerAction::WakeCoordinatorKickoff {
        draft: draft.to_vec(),
        feedback: Some(prior.to_owned()),
    };
    let Some(revised) = propose_valid_dag(ctx, Some((draft, prior)), step).await? else {
        return Ok(None);
    };
    Ok(Some(revised.into_tickets()))
}

async fn post_remaining_review_feedback(ctx: &RunCtx, feedback: Option<&str>) {
    let remaining = normalize_review_feedback(feedback);
    let note = format!(
        "Plan review still requested revisions after 1 bounded revision pass; \
         proceeding with the revised DAG.\nRemaining feedback:\n{remaining}"
    );
    if let Err(err) = ctx
        .store
        .post_message("owner", "hub", &note, &crate::time::now_utc())
        .await
    {
        tracing::warn!(
            run = %ctx.run_id,
            %err,
            "cannot post remaining plan_review feedback to the board"
        );
    }
}

/// `WakeCoordinatorKickoff`: plan the DAG, run the cross-family `plan_review` gate when the
/// rigour requires it (at most 1 bounded revision pass + 1 bounded follow-up review pass),
/// and submit `PlanSubmitted`. A `draft` (and the review's `feedback`) skips the steps already
/// done, so re-running a failed review, revision, or re-check turn runs exactly that turn again.
pub(crate) async fn kickoff(
    ctx: &Arc<RunCtx>,
    draft: Vec<Ticket>,
    feedback: Option<String>,
) -> Result<(), EngineError> {
    let draft = if draft.is_empty() {
        let step = SchedulerAction::kickoff();
        let Some(dag) = propose_valid_dag(ctx, None, step).await? else {
            return Ok(());
        };
        dag.into_tickets()
    } else {
        TicketDag::new(draft)?.into_tickets()
    };
    let final_tickets = if ctx.snap().rigour.requires_plan_review() {
        let (revised, prior_feedback) = match feedback {
            Some(fb) => match fb.strip_prefix(RECHECK_FEEDBACK_PREFIX) {
                Some(prior) => (draft, prior.to_owned()),
                None => {
                    let Some(revised) = revise_draft(ctx, &draft, &fb).await? else {
                        return Ok(());
                    };
                    (revised, fb)
                }
            },
            None => {
                let step = SchedulerAction::WakeCoordinatorKickoff {
                    draft: draft.clone(),
                    feedback: None,
                };
                let Some(review) = review_plan(ctx, &draft, None, step).await? else {
                    return Ok(());
                };
                match review.verdict {
                    PlanReviewVerdict::Approve => {
                        return ctx
                            .submit(SchedulerEvent::PlanSubmitted { tickets: draft })
                            .await;
                    }
                    PlanReviewVerdict::Revise => {
                        let prior = normalize_review_feedback(review.feedback.as_deref());
                        let Some(revised) = revise_draft(ctx, &draft, &prior).await? else {
                            return Ok(());
                        };
                        (revised, prior)
                    }
                }
            }
        };
        let recheck_step = SchedulerAction::WakeCoordinatorKickoff {
            draft: revised.clone(),
            feedback: Some(format!("{RECHECK_FEEDBACK_PREFIX}{prior_feedback}")),
        };
        let Some(recheck) =
            review_plan(ctx, &revised, Some(&prior_feedback), recheck_step).await?
        else {
            return Ok(());
        };
        if recheck.verdict == PlanReviewVerdict::Revise {
            post_remaining_review_feedback(ctx, recheck.feedback.as_deref()).await;
        }
        revised
    } else {
        draft
    };
    ctx.submit(SchedulerEvent::PlanSubmitted {
        tickets: final_tickets,
    })
    .await
}

/// `WakeCoordinatorException`: one decision, applied through the scheduler or the owner.
pub(crate) async fn exception(
    ctx: &Arc<RunCtx>,
    exc: CoordinatorException,
) -> Result<(), EngineError> {
    let _guard = ctx.exc_lock.lock().await;
    let snap = ctx.snap();
    if let CoordinatorException::FinalCheckFailed { check_id, .. } = &exc
        && snap.stage() != exc.expected_stage()
    {
        tracing::debug!(run = %ctx.run_id, %check_id, state = %snap.stage().as_str(), "stale check exception dropped");
        return Ok(());
    }
    let mut spec = turn(ctx, SchedulerAction::WakeCoordinatorException(exc.clone()));
    let mut brief = format!(
        "# Exception\n\n```json\n{}\n```\n\nRun state: {}\n\nRun goal:\n{}\n{}\n## Tickets\n",
        serde_json::to_string_pretty(&exc)?,
        snap.stage().as_str(),
        ctx.goal.trim(),
        format_known_baseline_failures(snap.known_baseline_failures())
    );
    for t in &snap.tickets {
        let _ = writeln!(
            brief,
            "- `{}` [{}] revisions={} owned={:?}: {}",
            t.id,
            t.state.as_str(),
            t.revision_count,
            t.owned_paths,
            t.title
        );
    }
    spec.brief = brief;
    let (actions, example) = match snap.stage() {
        RunState::FinalVerification | RunState::BlindCouncil => (
            "append_tickets | request_gate_override | escalate",
            r#"{"action": "request_gate_override", "gate_id": "...", "reason": "..."}"#,
        ),
        _ => (
            "retry_ticket | respec_ticket | cancel_ticket | append_tickets | escalate",
            r#"{"action": "retry_ticket", "ticket_id": "t1"}"#,
        ),
    };
    spec.contract = reply_contract(actions, example);
    let Some(decision) = ctx.run_turn_parsed::<ExceptionReply>(&spec).await? else {
        return Ok(());
    };
    let event = match decision {
        ExceptionReply::RetryTicket { ticket_id } => SchedulerEvent::TicketRetried {
            ticket_id,
            actor: Actor::InRunCoordinator,
        },
        ExceptionReply::RespecTicket { ticket_id, reason } => {
            SchedulerEvent::TicketRespecced { ticket_id, reason }
        }
        ExceptionReply::CancelTicket { ticket_id } => SchedulerEvent::TicketCancelled {
            ticket_id,
            actor: Actor::InRunCoordinator,
        },
        ExceptionReply::AppendTickets { tickets: plan } => SchedulerEvent::TicketsAppended {
            tickets: tickets(plan),
        },
        ExceptionReply::RequestGateOverride { gate_id, reason } => {
            SchedulerEvent::GateOverrideRequested { gate_id, reason }
        }
        ExceptionReply::Escalate { reason } => {
            return Err(EngineError::Conflict(format!(
                "@coordinator escalated to the owner: {reason}"
            )));
        }
    };
    ctx.submit(event).await
}
