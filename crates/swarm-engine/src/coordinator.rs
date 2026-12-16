//! `@coordinator`: kickoff planning and exception resolution only. Its decisions become
//! ordinary scheduler events (or an owner decision card); it can never advance a routine
//! ticket or waive a gate.

use std::fmt::Write as _;
use std::sync::Arc;

use swarm_core::ids::MemberName;
use swarm_core::scheduler::{CoordinatorException, SchedulerEvent};
use swarm_core::ticket::Ticket;
use swarm_core::types::RoleId;
use tokio::sync::oneshot;

use crate::context::{Msg, RunCtx};
use crate::error::EngineError;
use crate::prompts::{
    ExceptionReply, PlanReply, PlanTicket, SUBMIT_PLAN, parse_reply, reply_contract,
};
use crate::supervisor::TurnSpec;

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

/// `WakeCoordinatorException`: one decision, applied through the scheduler or the owner.
pub(crate) async fn exception(
    ctx: &Arc<RunCtx>,
    exc: CoordinatorException,
) -> Result<(), EngineError> {
    let snap = ctx.snap();
    let mut spec = turn(ctx);
    let mut brief = format!(
        "# Exception\n\n```json\n{}\n```\n\nRun goal:\n{}\n\n## Tickets\n",
        serde_json::to_string_pretty(&exc)?,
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
        "retry_ticket | cancel_ticket | append_tickets | request_gate_override | escalate",
        r#"{"action": "retry_ticket", "ticket_id": "t1"}"#,
    );
    let Some(reply) = ctx.run_turn(&spec).await? else {
        return Ok(());
    };
    let decision: ExceptionReply = parse_reply(reply.submission.as_ref(), &reply.text)?;
    match decision {
        ExceptionReply::RetryTicket { ticket_id } => {
            ctx.submit(SchedulerEvent::TicketRetried { ticket_id })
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
            let (reply, verdict) = oneshot::channel();
            let msg = Msg::GateOverride {
                gate_id,
                reason,
                reply,
            };
            ctx.tx
                .send(msg)
                .map_err(|e| EngineError::Conflict(format!("run stopped: {e}")))?;
            verdict
                .await
                .map_err(|e| EngineError::Conflict(format!("run stopped: {e}")))?
        }
        ExceptionReply::Escalate { reason } => Err(EngineError::Conflict(format!(
            "@coordinator escalated to the owner: {reason}"
        ))),
    }
}
