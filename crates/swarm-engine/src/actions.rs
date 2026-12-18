//! The run loop's action table: each action's in-flight key, what it works on, and the
//! flow that runs it.

use std::sync::Arc;

use swarm_core::council::CouncilRound;
use swarm_core::ids::TicketId;
use swarm_core::scheduler::{CoordinatorException, RunSnapshot, SchedulerAction};
use swarm_core::spec::SpecState;

use crate::context::RunCtx;
use crate::error::EngineError;
use crate::time::{now_utc, short_uuid};
use crate::{coordinator, council, final_checks, flow_build, flow_spec, merge};

/// Splits a multi-judge `StartBlindCouncil` into one action per judge so each judge owns its
/// own in-flight slot and leaves `inflight` as soon as its turn finishes.
pub(crate) fn expand_action(action: SchedulerAction) -> Vec<SchedulerAction> {
    match action {
        SchedulerAction::StartBlindCouncil {
            round_id,
            plan,
            judges,
            head_sha,
            code_tree_oid,
            followup,
        } if judges.len() > 1 => judges
            .into_iter()
            .map(|judge| SchedulerAction::StartBlindCouncil {
                round_id: round_id.clone(),
                plan: plan.clone(),
                judges: vec![judge],
                head_sha: head_sha.clone(),
                code_tree_oid: code_tree_oid.clone(),
                followup: followup.clone(),
            })
            .collect(),
        other => vec![other],
    }
}

/// Records on the run's board when an owner final-check re-run discards an active blind
/// council round so its recorded findings never vanish without trace.
pub(crate) async fn record_discarded_council(
    ctx: &RunCtx,
    actor: swarm_core::controls::Actor,
    step_id: &str,
    round: &CouncilRound,
) {
    let mut msg = format!(
        "{} discarded council round '{}' by re-running final check '{step_id}' \
         ({} recorded finding(s))",
        actor.as_str(),
        round.id,
        round.findings.len()
    );
    if !round.findings.is_empty() {
        let items: Vec<String> = round
            .findings
            .iter()
            .map(|f| format!("[{:?} {}: {}]", f.severity, f.file_path, f.summary))
            .collect();
        msg.push_str(": ");
        msg.push_str(&items.join("; "));
    }
    if let Err(err) = ctx
        .store
        .post_message("owner", "hub", &msg, &now_utc())
        .await
    {
        tracing::warn!(%err, "cannot record discarded council round on the board");
    }
}

/// A re-specced ticket restarts from the prior spec commit (builder code discarded) and
/// both its spec author and builder are told why.
pub(crate) async fn respec_ticket(
    ctx: &RunCtx,
    prev: &RunSnapshot,
    ticket: &TicketId,
    reason: &str,
    busy: bool,
) {
    prepare_respec_worktree(ctx, prev, ticket, busy).await;
    if let Ok(member) = flow_spec::spec_author_name(ticket) {
        let body = format!("respec requested: {reason}");
        ctx.feedback(member.as_str(), &body).await;
    }
    if let Ok(member) = flow_build::builder_name(ticket) {
        let body = format!(
            "ticket '{ticket}' was re-specced ({reason}); the worktree was reset for the updated locked spec — implement cleanly against the new spec once locked"
        );
        ctx.feedback(member.as_str(), &body).await;
    }
}

/// Recreates `builders/<ticket>` at the last locked/reviewing spec commit; without one
/// (or on error) `flow_spec::author` falls back to the ticket base.
async fn prepare_respec_worktree(ctx: &RunCtx, prev: &RunSnapshot, ticket: &TicketId, busy: bool) {
    if busy {
        return;
    }
    reset_ticket_worktree(ctx, ticket, false).await;
    let prev_spec_commit = prev
        .specs
        .iter()
        .rev()
        .find(|s| {
            &s.ticket_id == ticket && matches!(s.state, SpecState::Locked | SpecState::Reviewing)
        })
        .map(|s| s.commit_sha.clone());
    let Some(spec_sha) = prev_spec_commit else {
        return;
    };
    let workspaces = &ctx.workspaces;
    if workspaces.builders_dir().join(ticket.as_str()).exists() {
        return;
    }
    if let Err(err) = workspaces
        .create_ticket_worktree(ticket, &spec_sha, true)
        .await
    {
        tracing::warn!(%err, %ticket, "cannot recreate the re-specced ticket's worktree");
    }
}

/// A retried ticket starts over in a fresh `builders/<ticket>` (unless one of its tasks
/// is still running in it; that task's result is then dropped as stale).
pub(crate) async fn reset_ticket_worktree(ctx: &RunCtx, ticket: &TicketId, busy: bool) {
    if busy || !ctx.workspaces.builders_dir().join(ticket.as_str()).exists() {
        return;
    }
    if let Err(err) = ctx.workspaces.remove_ticket_worktree(ticket).await {
        tracing::warn!(%err, %ticket, "cannot reset the retried ticket's worktree");
    }
}

/// In-flight dedup key: the same stage of the same work is never run twice at once. A task's
/// own follow-up action always has a different key (a task may still be finishing when the
/// event it sent has already been applied).
pub(crate) fn action_key(action: &SchedulerAction) -> String {
    match action {
        SchedulerAction::RunBaselineCheck { code_tree_oid, .. } => {
            format!("baseline:{code_tree_oid}")
        }
        SchedulerAction::WakeCoordinatorKickoff { .. } => "kickoff".to_owned(),
        SchedulerAction::WakeCoordinatorException(exc) => match exc {
            CoordinatorException::FenceExpansionRequested { ticket_id, .. }
            | CoordinatorException::ReviewRoundsExceeded { ticket_id, .. }
            | CoordinatorException::SpecDispute { ticket_id, .. }
            | CoordinatorException::MergeConflictEscalated { ticket_id, .. } => {
                format!("exc:{ticket_id}")
            }
            CoordinatorException::FinalCheckFailed { check_id, .. } => {
                format!("exc:check:{check_id}")
            }
        },
        SchedulerAction::DispatchSpecAuthor { ticket_id } => format!("spec:{ticket_id}"),
        SchedulerAction::RunRedTestCheck {
            ticket_id, spec_id, ..
        } => format!("red:{ticket_id}:{spec_id}"),
        SchedulerAction::DispatchBuilder { ticket_id } => format!("build:{ticket_id}"),
        SchedulerAction::RunFastCheck {
            ticket_id,
            commit_sha,
            ..
        } => format!("fast:{ticket_id}:{commit_sha}"),
        SchedulerAction::DispatchVerifier {
            ticket_id,
            lens,
            commit_sha,
            ..
        } => format!("verify:{}:{ticket_id}:{commit_sha}", lens.as_str()),
        SchedulerAction::EnqueueMerge {
            ticket_id,
            commit_sha,
        } => format!("merge:{ticket_id}:{commit_sha}"),
        SchedulerAction::RunFinalChecks {
            code_tree_oid,
            force_kind: Some(kind),
            ..
        } => format!("final:{code_tree_oid}:{kind:?}"),
        SchedulerAction::RunFinalChecks { code_tree_oid, .. } => format!("final:{code_tree_oid}"),
        // One key per judge set: a judge re-run starts while its siblings still run.
        SchedulerAction::StartBlindCouncil {
            round_id, judges, ..
        } => {
            let names: Vec<&str> = judges.iter().map(|(j, _)| j.as_str()).collect();
            format!("council:{round_id}:{}", names.join(","))
        }
        SchedulerAction::StartTraceAudit { round_id, .. } => format!("audit:{round_id}"),
        SchedulerAction::StartCouncilFixRound { round_id, .. } => format!("fix:{round_id}"),
        _ => format!("once:{}", short_uuid(12)),
    }
}

/// What an action works on, for recovery's "already running" test: its ticket, the plan,
/// the final checks, each judge, the audit or the fix.
pub(crate) fn subjects(action: &SchedulerAction) -> Vec<String> {
    match action {
        SchedulerAction::RunBaselineCheck { .. }
        | SchedulerAction::WakeCoordinatorKickoff { .. } => vec!["plan".to_owned()],
        SchedulerAction::WakeCoordinatorException(exc) => match exc {
            CoordinatorException::FenceExpansionRequested { ticket_id, .. }
            | CoordinatorException::ReviewRoundsExceeded { ticket_id, .. }
            | CoordinatorException::SpecDispute { ticket_id, .. }
            | CoordinatorException::MergeConflictEscalated { ticket_id, .. } => {
                vec![ticket_id.as_str().to_owned()]
            }
            CoordinatorException::FinalCheckFailed { .. } => vec!["final".to_owned()],
        },
        SchedulerAction::DispatchSpecAuthor { ticket_id }
        | SchedulerAction::RunRedTestCheck { ticket_id, .. }
        | SchedulerAction::DispatchBuilder { ticket_id }
        | SchedulerAction::RunFastCheck { ticket_id, .. }
        | SchedulerAction::DispatchVerifier { ticket_id, .. }
        | SchedulerAction::EnqueueMerge { ticket_id, .. } => vec![ticket_id.as_str().to_owned()],
        SchedulerAction::RunFinalChecks { .. } => vec!["final".to_owned()],
        SchedulerAction::StartBlindCouncil { judges, .. } => {
            judges.iter().map(|(j, _)| j.as_str().to_owned()).collect()
        }
        SchedulerAction::StartTraceAudit { .. } => vec!["audit".to_owned()],
        SchedulerAction::StartCouncilFixRound { .. } => vec!["fix".to_owned()],
        SchedulerAction::LockSpec { .. }
        | SchedulerAction::OpenDecisionCard { .. }
        | SchedulerAction::PauseRun { .. }
        | SchedulerAction::ResumeRun
        | SchedulerAction::CompleteRun { .. }
        | SchedulerAction::CancelRun => Vec::new(),
    }
}

pub(crate) async fn run_action(
    ctx: &Arc<RunCtx>,
    action: SchedulerAction,
) -> Result<(), EngineError> {
    match action {
        SchedulerAction::RunBaselineCheck {
            head_sha,
            code_tree_oid,
            uncached,
        } => final_checks::run_baseline(ctx, &head_sha, &code_tree_oid, uncached).await,
        SchedulerAction::WakeCoordinatorKickoff { draft, feedback } => {
            coordinator::kickoff(ctx, draft, feedback).await
        }
        SchedulerAction::WakeCoordinatorException(exc) => coordinator::exception(ctx, exc).await,
        SchedulerAction::DispatchSpecAuthor { ticket_id } => {
            flow_spec::author(ctx, &ticket_id).await
        }
        SchedulerAction::RunRedTestCheck {
            ticket_id,
            spec_id,
            commit_sha,
            ..
        } => flow_spec::red_test(ctx, &ticket_id, &spec_id, &commit_sha).await,
        SchedulerAction::DispatchVerifier {
            ticket_id,
            lens: swarm_core::types::VerifierLens::SpecReview,
            commit_sha,
            followup,
        } => flow_spec::review(ctx, &ticket_id, &commit_sha, followup).await,
        SchedulerAction::DispatchVerifier {
            ticket_id,
            commit_sha,
            followup,
            ..
        } => flow_build::diff_review(ctx, &ticket_id, &commit_sha, followup).await,
        SchedulerAction::DispatchBuilder { ticket_id } => flow_build::build(ctx, &ticket_id).await,
        SchedulerAction::RunFastCheck {
            ticket_id,
            commit_sha,
            uncached,
        } => flow_build::fast_check(ctx, &ticket_id, &commit_sha, uncached).await,
        SchedulerAction::EnqueueMerge {
            ticket_id,
            commit_sha,
        } => merge::enqueue(ctx, &ticket_id, &commit_sha).await,
        SchedulerAction::RunFinalChecks {
            head_sha,
            code_tree_oid,
            required_project_checks,
            force_kind,
        } => {
            final_checks::run(
                ctx,
                &head_sha,
                &code_tree_oid,
                &required_project_checks,
                force_kind.as_ref(),
            )
            .await
        }
        SchedulerAction::StartBlindCouncil {
            round_id,
            plan,
            judges,
            head_sha,
            code_tree_oid,
            followup,
        } => {
            council::start(
                ctx,
                &round_id,
                &plan,
                judges,
                &head_sha,
                &code_tree_oid,
                followup,
            )
            .await
        }
        SchedulerAction::StartTraceAudit {
            round_id,
            finding_ids,
        } => council::audit(ctx, &round_id, &finding_ids).await,
        SchedulerAction::StartCouncilFixRound {
            round_id,
            confirmed_finding_ids,
            head,
        } => council::fix(ctx, &round_id, &confirmed_finding_ids, head.as_ref()).await,
        SchedulerAction::LockSpec { .. }
        | SchedulerAction::OpenDecisionCard { .. }
        | SchedulerAction::PauseRun { .. }
        | SchedulerAction::ResumeRun
        | SchedulerAction::CompleteRun { .. }
        | SchedulerAction::CancelRun => Ok(()),
    }
}
