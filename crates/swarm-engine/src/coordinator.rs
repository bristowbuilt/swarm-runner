//! `@coordinator`: kickoff planning and exception resolution only. Its decisions become
//! ordinary scheduler events (or an owner decision card); it can never advance a routine
//! ticket or waive a gate.

use std::fmt::Write as _;
use std::sync::Arc;

use crate::context::RunCtx;
use crate::error::EngineError;
use crate::prompts::{
    ExceptionReply, PlanReply, PlanTicket, SUBMIT_PLAN, parse_reply, reply_contract,
};
use crate::supervisor::TurnSpec;
use swarm_core::ids::MemberName;
use swarm_core::scheduler::{CoordinatorException, RunState, SchedulerEvent};
use swarm_core::ticket::Ticket;
use swarm_core::types::RoleId;

/// Planning attempts before the run reports an error.
const PLAN_ATTEMPTS: usize = 2;

fn turn(ctx: &RunCtx) -> TurnSpec {
    let worktree = ctx.workspaces.run_root_path().to_path_buf();
    TurnSpec::new(MemberName::coordinator(), RoleId::Coordinator, worktree)
}

fn tickets(plan: Vec<PlanTicket>) -> Vec<Ticket> {
    plan.into_iter().map(PlanTicket::into_ticket).collect()
}

/// `WakeCoordinatorKickoff`: plan the DAG; a plan the scheduler rejects is retried once with
/// the reason.
pub(crate) async fn kickoff(ctx: &Arc<RunCtx>) -> Result<(), EngineError> {
    let mut spec = turn(ctx);
    spec.contract = reply_contract(
        SUBMIT_PLAN,
        r#"{"tickets": [{"id": "t1", "title": "...", "goal": "...", "owned_paths": ["src/x.rs"], "depends_on": []}]}"#,
    );
    let mut problem = String::new();
    for _ in 0..PLAN_ATTEMPTS {
        spec.brief = format!("# Kickoff\n\nRun goal:\n{}\n", ctx.goal.trim());
        if !problem.is_empty() {
            let _ = write!(spec.brief, "\nYour previous plan was rejected: {problem}\n");
        }
        let Some(reply) = ctx.run_turn(&spec).await? else {
            return Ok(());
        };
        let submitted = match parse_reply::<PlanReply>(reply.submission.as_ref(), &reply.text) {
            Ok(plan) => {
                let event = SchedulerEvent::PlanSubmitted {
                    tickets: tickets(plan.tickets),
                };
                ctx.submit(event).await
            }
            Err(err) => Err(err),
        };
        match submitted {
            Ok(()) => return Ok(()),
            Err(err) => problem = err.to_string(),
        }
    }
    Err(EngineError::InvalidInput(format!(
        "@coordinator produced no valid plan: {problem}"
    )))
}

/// Expected `RunState` for a `FinalCheckFailed` exception, by `check_id`.
fn expected_check_state(check_id: &str) -> RunState {
    if check_id.starts_with("fast_check:") {
        RunState::Running
    } else if check_id == "council_fix" {
        RunState::BlindCouncil
    } else {
        RunState::FinalVerification
    }
}

/// `WakeCoordinatorException`: one decision, applied through the scheduler or the owner.
pub(crate) async fn exception(
    ctx: &Arc<RunCtx>,
    exc: CoordinatorException,
) -> Result<(), EngineError> {
    let _guard = ctx.exc_lock.lock().await;
    let snap = ctx.snap();
    if let CoordinatorException::FinalCheckFailed { check_id, .. } = &exc
        && snap.state != expected_check_state(check_id)
    {
        // An earlier exception turn already moved the run on (new tickets, an owner card).
        tracing::debug!(
            run = %ctx.run_id,
            %check_id,
            state = %snap.state.as_str(),
            "stale check exception dropped"
        );
        return Ok(());
    }
    let mut spec = turn(ctx);
    let mut brief = format!(
        "# Exception\n\n```json\n{}\n```\n\nRun state: {}\n\nRun goal:\n{}\n\n## Tickets\n",
        serde_json::to_string_pretty(&exc)?,
        snap.state.as_str(),
        ctx.goal.trim()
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
    spec.contract = reply_contract(
        "retry_ticket | respec_ticket | cancel_ticket | append_tickets | request_gate_override | escalate",
        r#"{"action": "retry_ticket", "ticket_id": "t1"}"#,
    );
    let Some(decision) = ctx.run_turn_parsed::<ExceptionReply>(&spec).await? else {
        return Ok(());
    };
    match decision {
        ExceptionReply::RetryTicket { ticket_id } => {
            ctx.submit(SchedulerEvent::TicketRetried { ticket_id })
                .await
        }
        ExceptionReply::RespecTicket { ticket_id, reason } => {
            ctx.submit(SchedulerEvent::TicketRespecced { ticket_id, reason })
                .await
        }
        ExceptionReply::CancelTicket { ticket_id } => {
            ctx.submit(SchedulerEvent::TicketCancelled { ticket_id })
                .await
        }
        ExceptionReply::AppendTickets { tickets: plan } => {
            let event = SchedulerEvent::TicketsAppended {
                tickets: tickets(plan),
            };
            ctx.submit(event).await
        }
        ExceptionReply::RequestGateOverride { gate_id, reason } => {
            ctx.submit(SchedulerEvent::GateOverrideRequested { gate_id, reason })
                .await
        }
        ExceptionReply::Escalate { reason } => Err(EngineError::Conflict(format!(
            "@coordinator escalated to the owner: {reason}"
        ))),
    }
}
