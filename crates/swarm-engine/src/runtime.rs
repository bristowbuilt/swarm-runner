//! `RunRuntime`: one event loop per run, the only writer of its `RunSnapshot`.
//!
//! Every message is folded through `WorkflowScheduler::advance`; each new snapshot is
//! persisted to `RunStore` and mirrored into `HubStore` before its actions run. Routine
//! actions become Tokio tasks keyed so the same work is never in flight twice; their result
//! events come back through the same channel. While the run is paused, task results the
//! scheduler cannot take yet are deferred and replayed on resume, and pending work is
//! re-derived from the snapshot (the same path as restart recovery). A failed task, or an
//! active run with nothing left in flight, is reported and paused rather than left hanging.

use std::collections::HashSet;
use std::sync::Arc;

use swarm_core::error::CoreError;
use swarm_core::ids::TicketId;
use swarm_core::ports::DomainEvent;
use swarm_core::scheduler::{
    CoordinatorException, RunSnapshot, RunState, SchedulerAction, SchedulerEvent, WorkflowScheduler,
};
use swarm_core::spec::SpecState;
use swarm_core::types::Rigour;
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};

use crate::context::{Msg, RunCtx};
use crate::error::EngineError;
use crate::time::short_uuid;
use crate::{coordinator, council, final_checks, flow_build, flow_spec, merge, recover, sync};

/// A live run: its shared context and event-loop task.
pub(crate) struct RunRuntime {
    pub ctx: Arc<RunCtx>,
    pub task: JoinHandle<()>,
}

impl RunRuntime {
    /// Starts the loop; `first` (e.g. `RunLaunched` or `Recover`) is processed first.
    pub(crate) fn start(ctx: Arc<RunCtx>, rx: mpsc::UnboundedReceiver<Msg>, first: Msg) -> Self {
        if ctx.tx.send(first).is_err() {
            tracing::warn!(run = %ctx.run_id, "run loop channel closed before start");
        }
        let task = tokio::spawn(run_loop(Arc::clone(&ctx), rx));
        Self { ctx, task }
    }
}

struct RunLoop {
    ctx: Arc<RunCtx>,
    inflight: HashSet<String>,
    deferred: Vec<SchedulerEvent>,
    /// Every action task of the run, aborted when the run ends or the engine shuts down.
    tasks: JoinSet<()>,
    /// Why the scheduler last refused a task's event (the likely cause of a stall).
    last_rejection: Option<String>,
}

/// States in which the run must always have work in flight.
const fn is_active(state: RunState) -> bool {
    matches!(
        state,
        RunState::Planning
            | RunState::Running
            | RunState::FinalVerification
            | RunState::BlindCouncil
    )
}

async fn run_loop(ctx: Arc<RunCtx>, mut rx: mpsc::UnboundedReceiver<Msg>) {
    let mut lp = RunLoop {
        ctx: Arc::clone(&ctx),
        inflight: HashSet::new(),
        deferred: Vec::new(),
        tasks: JoinSet::new(),
        last_rejection: None,
    };
    while let Some(msg) = rx.recv().await {
        match msg {
            Msg::Event { event, reply } => {
                let owner = reply.is_some();
                let result = lp.apply(event, !owner).await;
                match reply {
                    Some(reply) => drop(reply.send(result)),
                    None => {
                        if let Err(err) = result {
                            tracing::debug!(run = %ctx.run_id, %err, "stale task event dropped");
                            lp.last_rejection = Some(err.to_string());
                        }
                    }
                }
            }
            Msg::TurnDone {
                member,
                usage,
                turns,
                reply,
            } => {
                let event = SchedulerEvent::TurnUsageRecorded {
                    member,
                    usage,
                    member_turns: turns,
                };
                let applied = lp.apply(event, false).await.is_ok();
                let state = ctx.snap().state;
                let _sent =
                    reply.send(applied && state != RunState::Paused && !state.is_terminal());
            }
            Msg::Done { key } => {
                lp.inflight.remove(&key);
                while lp.tasks.try_join_next().is_some() {}
                lp.check_stall().await;
            }
            Msg::Failed { message } => lp.halt(message).await,
            Msg::Recover => lp.recover().await,
            Msg::Shutdown => break,
        }
        if ctx.snap().state.is_terminal() && lp.inflight.is_empty() {
            break;
        }
    }
    lp.stop_tasks();
    while lp.tasks.join_next().await.is_some() {}
    ctx.shared.driver.release_run(&ctx.run_id).await;
    ctx.mcp.shutdown().await;
}

impl RunLoop {
    /// Advances the scheduler; a task event that arrives while paused is deferred.
    async fn apply(&mut self, event: SchedulerEvent, deferrable: bool) -> Result<(), EngineError> {
        if let SchedulerEvent::TicketRespecced { ticket_id, .. } = &event
            && self.ticket_busy(ticket_id)
        {
            return Err(EngineError::Conflict(format!(
                "ticket '{ticket_id}' is busy; cannot respec while a task is running in its worktree"
            )));
        }
        let prev = self.ctx.snap();
        let mut next = prev.clone();
        match WorkflowScheduler::advance(&mut next, event.clone()) {
            Ok(actions) => {
                self.commit(&prev, next).await?;
                match &event {
                    SchedulerEvent::TicketRetried { ticket_id } => {
                        self.reset_worktree(ticket_id).await;
                    }
                    SchedulerEvent::TicketRespecced { ticket_id, reason } => {
                        self.respec_ticket(&prev, ticket_id, reason).await;
                    }
                    _ => {}
                }
                for action in actions {
                    self.execute(action).await;
                }
                Ok(())
            }
            Err(CoreError::InvalidTransition { .. })
                if deferrable && prev.state == RunState::Paused =>
            {
                self.deferred.push(event);
                Ok(())
            }
            Err(err) => Err(err.into()),
        }
    }

    async fn commit(&self, prev: &RunSnapshot, next: RunSnapshot) -> Result<(), EngineError> {
        // run.db first (truth), then hub.db, then publish: anyone woken by the new state
        // already sees both stores agree.
        self.ctx.store.save_snapshot(&next).await?;
        let mirrored = sync::mirror(&self.ctx, prev, &next).await;
        self.ctx.set_snap(next);
        for event in mirrored? {
            self.ctx.emit(event).await;
        }
        Ok(())
    }

    /// Whether a (non-coordinator) task of `ticket` is still running in its worktree.
    fn ticket_busy(&self, ticket: &TicketId) -> bool {
        self.inflight.iter().any(|key| {
            !key.starts_with("exc:") && key.split(':').any(|part| part == ticket.as_str())
        })
    }

    /// A re-specced ticket restarts from the prior spec commit (builder code discarded) and
    /// both its spec author and builder are told why.
    async fn respec_ticket(&self, prev: &RunSnapshot, ticket: &TicketId, reason: &str) {
        self.prepare_respec_worktree(prev, ticket).await;
        if let Ok(member) = flow_spec::spec_author_name(ticket) {
            let body = format!("respec requested: {reason}");
            self.ctx.feedback(member.as_str(), &body).await;
        }
        if let Ok(member) = flow_build::builder_name(ticket) {
            let body = format!(
                "ticket '{ticket}' was re-specced ({reason}); the worktree was reset for the updated locked spec — implement cleanly against the new spec once locked"
            );
            self.ctx.feedback(member.as_str(), &body).await;
        }
    }

    /// Recreates `builders/<ticket>` at the last locked/reviewing spec commit; without one
    /// (or on error) `flow_spec::author` falls back to the ticket base.
    async fn prepare_respec_worktree(&self, prev: &RunSnapshot, ticket: &TicketId) {
        if self.ticket_busy(ticket) {
            return;
        }
        self.reset_worktree(ticket).await;
        let prev_spec_commit = prev
            .specs
            .iter()
            .rev()
            .find(|s| {
                &s.ticket_id == ticket
                    && matches!(s.state, SpecState::Locked | SpecState::Reviewing)
            })
            .map(|s| s.commit_sha.clone());
        let Some(spec_sha) = prev_spec_commit else {
            return;
        };
        let workspaces = &self.ctx.workspaces;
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
    async fn reset_worktree(&self, ticket: &TicketId) {
        if self.ticket_busy(ticket)
            || !self
                .ctx
                .workspaces
                .builders_dir()
                .join(ticket.as_str())
                .exists()
        {
            return;
        }
        if let Err(err) = self.ctx.workspaces.remove_ticket_worktree(ticket).await {
            tracing::warn!(%err, %ticket, "cannot reset the retried ticket's worktree");
        }
    }

    async fn execute(&mut self, action: SchedulerAction) {
        match action {
            // Cards, pauses and spec locks are already in the snapshot `commit` mirrored.
            SchedulerAction::LockSpec { .. }
            | SchedulerAction::OpenDecisionCard { .. }
            | SchedulerAction::PauseRun { .. } => {}
            SchedulerAction::ResumeRun => {
                if self.ctx.tx.send(Msg::Recover).is_err() {
                    tracing::debug!("resume after loop stopped");
                }
            }
            SchedulerAction::CompleteRun { waived_gates } => {
                let snap = self.ctx.snap();
                if let Some(head_sha) = snap.run_root_head {
                    let event = DomainEvent::RunCompleted {
                        run_id: self.ctx.run_id.clone(),
                        repo_id: self.ctx.repo_id.clone(),
                        head_sha,
                        waived_gates,
                    };
                    self.ctx.emit(event).await;
                }
                self.stop_tasks();
            }
            SchedulerAction::CancelRun => self.stop_tasks(),
            other => self.spawn(other),
        }
    }

    /// Interrupts every turn and aborts every action task (the loop drains them on exit).
    fn stop_tasks(&mut self) {
        self.ctx.cancel.send_replace(true);
        self.tasks.abort_all();
        self.inflight.clear();
    }

    fn spawn(&mut self, action: SchedulerAction) {
        let key = action_key(&action);
        if !self.inflight.insert(key.clone()) {
            tracing::debug!(%key, "action already in flight");
            return;
        }
        let ctx = Arc::clone(&self.ctx);
        self.tasks.spawn(async move {
            if let Err(err) = run_action(&ctx, action).await {
                let msg = Msg::Failed {
                    message: format!("{key}: {err}"),
                };
                drop(ctx.tx.send(msg));
            }
            drop(ctx.tx.send(Msg::Done { key }));
        });
    }

    /// Replays deferred task events, then re-dispatches whatever the snapshot shows pending.
    async fn recover(&mut self) {
        let snap = self.ctx.snap();
        if snap.state == RunState::Paused {
            return;
        }
        if snap.state == RunState::Planning && snap.rigour == Rigour::Tweak {
            // Stopped before its pre-split ticket was recorded: launch it again.
            let launched = match crate::launch::tweak_tickets(&self.ctx.goal) {
                Ok(tickets) => {
                    let event = SchedulerEvent::RunLaunched {
                        pre_split_tickets: Some(tickets),
                    };
                    self.apply(event, false).await
                }
                Err(err) => Err(err),
            };
            if let Err(err) = launched {
                self.halt(format!("cannot relaunch the tweak ticket: {err}"))
                    .await;
            }
            return;
        }
        for event in std::mem::take(&mut self.deferred) {
            if let Err(err) = self.apply(event, true).await {
                tracing::debug!(%err, "deferred event no longer applies");
            }
        }
        for action in recover::pending_actions(&self.ctx.snap()) {
            self.spawn(action);
        }
        self.check_stall().await;
    }

    /// An active run with nothing in flight can never progress on its own: halt it.
    async fn check_stall(&mut self) {
        if !self.inflight.is_empty() || !is_active(self.ctx.snap().state) {
            return;
        }
        let why = self.last_rejection.take().map_or_else(
            || "nothing is left in flight".to_owned(),
            |e| format!("the last task result was refused: {e}"),
        );
        self.halt(format!("the run stalled: {why}")).await;
    }

    /// Surfaces `message` (board + `RunError`) and pauses an active run, so nothing hangs
    /// silently; `resume_run` re-drives it from the snapshot.
    async fn halt(&mut self, message: String) {
        tracing::warn!(run = %self.ctx.run_id, %message, "run halted");
        let posted = self
            .ctx
            .store
            .post_message("owner", "hub", &message, &crate::time::now_utc())
            .await;
        if let Err(err) = posted {
            tracing::warn!(%err, "cannot post run error to the board");
        }
        let event = DomainEvent::RunError {
            run_id: self.ctx.run_id.clone(),
            error: message,
        };
        self.ctx.emit(event).await;
        if is_active(self.ctx.snap().state)
            && let Err(err) = self.apply(SchedulerEvent::OwnerPaused, false).await
        {
            tracing::warn!(%err, "cannot pause the halted run");
        }
    }
}

/// In-flight dedup key: the same stage of the same work is never run twice at once. A task's
/// own follow-up action always has a different key (a task may still be finishing when the
/// event it sent has already been applied).
fn action_key(action: &SchedulerAction) -> String {
    match action {
        SchedulerAction::WakeCoordinatorKickoff => "kickoff".to_owned(),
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
        } => format!("fast:{ticket_id}:{commit_sha}"),
        SchedulerAction::DispatchVerifier {
            ticket_id,
            lens,
            commit_sha,
        } => format!("verify:{}:{ticket_id}:{commit_sha}", lens.as_str()),
        SchedulerAction::EnqueueMerge {
            ticket_id,
            commit_sha,
        } => format!("merge:{ticket_id}:{commit_sha}"),
        SchedulerAction::RunFinalChecks { code_tree_oid, .. } => format!("final:{code_tree_oid}"),
        SchedulerAction::StartBlindCouncil { round_id, .. } => format!("council:{round_id}"),
        SchedulerAction::StartTraceAudit { round_id, .. } => format!("audit:{round_id}"),
        SchedulerAction::StartCouncilFixRound { round_id, .. } => format!("fix:{round_id}"),
        _ => format!("once:{}", short_uuid(12)),
    }
}

async fn run_action(ctx: &Arc<RunCtx>, action: SchedulerAction) -> Result<(), EngineError> {
    match action {
        SchedulerAction::WakeCoordinatorKickoff => coordinator::kickoff(ctx).await,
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
        } => flow_spec::review(ctx, &ticket_id, &commit_sha).await,
        SchedulerAction::DispatchVerifier {
            ticket_id,
            commit_sha,
            ..
        } => flow_build::diff_review(ctx, &ticket_id, &commit_sha).await,
        SchedulerAction::DispatchBuilder { ticket_id } => flow_build::build(ctx, &ticket_id).await,
        SchedulerAction::RunFastCheck {
            ticket_id,
            commit_sha,
        } => flow_build::fast_check(ctx, &ticket_id, &commit_sha).await,
        SchedulerAction::EnqueueMerge {
            ticket_id,
            commit_sha,
        } => merge::enqueue(ctx, &ticket_id, &commit_sha).await,
        SchedulerAction::RunFinalChecks {
            head_sha,
            code_tree_oid,
            required_project_checks,
        } => final_checks::run(ctx, &head_sha, &code_tree_oid, &required_project_checks).await,
        SchedulerAction::StartBlindCouncil {
            round_id,
            judges,
            head_sha,
            ..
        } => council::start(ctx, &round_id, judges, &head_sha).await,
        SchedulerAction::StartTraceAudit {
            round_id,
            finding_ids,
        } => council::audit(ctx, &round_id, &finding_ids).await,
        SchedulerAction::StartCouncilFixRound {
            round_id,
            confirmed_finding_ids,
        } => council::fix(ctx, &round_id, &confirmed_finding_ids).await,
        SchedulerAction::LockSpec { .. }
        | SchedulerAction::OpenDecisionCard { .. }
        | SchedulerAction::PauseRun { .. }
        | SchedulerAction::ResumeRun
        | SchedulerAction::CompleteRun { .. }
        | SchedulerAction::CancelRun => Ok(()),
    }
}
