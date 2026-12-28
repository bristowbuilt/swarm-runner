//! `RunRuntime`: one event loop per run, the only writer of its `RunSnapshot`.
//!
//! Every message is folded through `WorkflowScheduler::advance`; each new snapshot is
//! persisted to `RunStore` and mirrored into `HubStore` before its actions run. Routine
//! actions become Tokio tasks keyed so the same work is never in flight twice; their result
//! events come back through the same channel. A result that arrives while the run is paused
//! is applied like any other; the scheduler holds the work it leads to in the snapshot and
//! releases it (with the steps an environment card re-runs) when the pause lifts. Pending
//! work is re-derived from the snapshot only when something in memory may have been lost: on
//! a Hub restart and after a halt. A failed task, or an active run with nothing left in
//! flight, is reported and paused rather than left hanging.

pub(crate) mod fence;
use std::collections::HashMap;
use std::sync::Arc;

use swarm_core::ids::TicketId;
use swarm_core::ports::DomainEvent;
use swarm_core::scheduler::{
    RunSnapshot, RunState, SchedulerAction, SchedulerEvent, WorkflowScheduler,
};
use swarm_core::types::Rigour;
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};

use crate::actions::{
    action_key, expand_action, record_discarded_council, reset_ticket_worktree, respec_ticket,
    run_action, subjects,
};
use crate::context::{Msg, RunCtx};
use crate::error::EngineError;
use crate::{recover, sync};

/// A live run: its shared context and event-loop task.
pub(crate) struct RunRuntime {
    pub ctx: Arc<RunCtx>,
    pub task: JoinHandle<()>,
}

impl RunRuntime {
    /// Starts the loop; `first` (e.g. `RunLaunched` or `Recover`) is processed first.
    pub(crate) fn start(ctx: Arc<RunCtx>, rx: mpsc::UnboundedReceiver<Msg>, first: Msg) -> Self {
        // A loop started to recover (a Hub restart) has nothing in memory yet.
        let rederive = matches!(first, Msg::Recover);
        if ctx.tx.send(first).is_err() {
            tracing::warn!(run = %ctx.run_id, "run loop channel closed before start");
        }
        let task = tokio::spawn(run_loop(Arc::clone(&ctx), rx, rederive));
        Self { ctx, task }
    }
}

struct RunLoop {
    ctx: Arc<RunCtx>,
    /// Every action task running, by its dedup key and monotonic spawn id.
    inflight: HashMap<String, (u64, SchedulerAction)>,
    next_task_id: u64,
    /// Every action task of the run, aborted when the run ends or the engine shuts down.
    tasks: JoinSet<()>,
    /// Why the scheduler last refused a task's event (the likely cause of a stall).
    last_rejection: Option<String>,
    /// Work may have been lost from memory (a restart or a halted task): the next recovery
    /// re-derives pending work from the snapshot.
    rederive: bool,
    /// A stall already re-derived its pending work once without any event applying since.
    stall_rederived: bool,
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

async fn run_loop(ctx: Arc<RunCtx>, mut rx: mpsc::UnboundedReceiver<Msg>, rederive: bool) {
    let mut lp = RunLoop {
        ctx: Arc::clone(&ctx),
        inflight: HashMap::new(),
        next_task_id: 0,
        tasks: JoinSet::new(),
        last_rejection: None,
        rederive,
        stall_rederived: false,
    };
    if let Err(err) = fence::attach(&ctx, rederive).await {
        if ctx.snap().state == RunState::Paused {
            // Keep the original decision. Every resume rechecks the lease.
            tracing::warn!(run = %ctx.run_id, %err, "paused execution awaiting resources");
        } else {
            lp.halt(err.to_string()).await;
        }
    }
    lp.tasks.spawn(fence::monitor(Arc::clone(&ctx)));
    while let Some(msg) = rx.recv().await {
        match msg {
            Msg::Event { event, reply } => {
                let result = lp.apply(*event).await;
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
                // A turn that finished is kept even during a pause: the scheduler holds the
                // work its result leads to until the pause lifts.
                let applied = lp.apply(event).await.is_ok();
                let _sent = reply.send(applied && !ctx.snap().state.is_terminal());
            }
            Msg::ParkIfPaused { action, reply } => {
                let key = action_key(&action);
                let state = ctx.snap().state;
                let parked = state.is_terminal()
                    || (state == RunState::Paused
                        && lp
                            .apply(SchedulerEvent::ActionParked { action })
                            .await
                            .is_ok());
                if parked {
                    lp.inflight.remove(&key);
                }
                let _sent = reply.send(parked);
            }
            Msg::Done { key, id } => {
                if lp.inflight.get(&key).is_some_and(|(cur, _)| *cur == id) {
                    lp.inflight.remove(&key);
                }
                while lp.tasks.try_join_next().is_some() {}
                lp.check_stall().await;
            }
            Msg::Failed { message } => lp.halt(message).await,
            Msg::Recover => Box::pin(lp.recover()).await,
            Msg::Shutdown => break,
        }
        if ctx.snap().state.is_terminal() && lp.inflight.is_empty() {
            break;
        }
    }
    lp.stop_tasks();
    while lp.tasks.join_next().await.is_some() {}
    if ctx.snap().state.is_terminal() {
        if let Some(event) = crate::council_repairs::abandoned_repair(&ctx).await
            && let Err(err) = lp.apply(event).await
        {
            tracing::warn!(run = %ctx.run_id, %err, "abandoned repair kept but not recorded");
        }
        ctx.workspaces.sweep_builder_worktrees().await;
    }
    if let Err(err) = ctx.workspaces.cleanup_check_worktrees().await {
        tracing::warn!(run = %ctx.run_id, %err, "cannot clean up throwaway check worktrees");
    }
    ctx.shared.driver.release_run(&ctx.run_id).await;
    ctx.mcp.shutdown().await;
    if ctx.snap().state.is_terminal() {
        if let Err(err) = fence::release(&ctx).await {
            tracing::warn!(%err,"execution release pending");
        }
        ctx.refresh_progress().await;
    }
}

impl RunLoop {
    /// Advances the scheduler and runs the actions it returns.
    async fn apply(&mut self, mut event: SchedulerEvent) -> Result<(), EngineError> {
        if let SchedulerEvent::TicketRespecced { ticket_id, .. } = &event
            && self.ticket_busy(ticket_id)
        {
            return Err(EngineError::Conflict(format!(
                "ticket '{ticket_id}' is busy; cannot respec while a task is running in its worktree"
            )));
        }
        // Supply live in-flight actions so the scheduler owns the busy/conflict rule in one place.
        match &mut event {
            SchedulerEvent::StepRerunRequested { inflight, .. }
            | SchedulerEvent::ModelReassigned { inflight, .. } => {
                *inflight = self.inflight.values().map(|(_, a)| a.clone()).collect();
            }
            _ => {}
        }
        let prev = self.ctx.snap();
        let mut next = prev.clone();
        match WorkflowScheduler::advance(&mut next, event.clone()) {
            Ok(actions) => {
                if prev.state == RunState::Paused && is_active(next.state) {
                    fence::resume(&self.ctx).await?;
                }
                self.commit(&prev, next).await?;
                self.stall_rederived = false;
                match &event {
                    SchedulerEvent::TurnFailed { rerun, .. } => {
                        // The turn has already ended and opened its fault card; clear its in-flight
                        // slot now so an immediate reassignment or re-run does not race post-turn
                        // cleanup (e.g. blind export removal) before `Msg::Done` arrives.
                        self.inflight.remove(&action_key(rerun));
                    }
                    SchedulerEvent::PlanReviewEscalated { .. } => {
                        // Kickoff has handed off to the owner card; clear `"kickoff"` now so an
                        // immediate `Revise Plan` resolution does not collide with the exiting task
                        // and lose its draft/feedback to stall recovery.
                        self.inflight
                            .remove(&action_key(&SchedulerAction::kickoff()));
                    }
                    SchedulerEvent::CouncilFixBounced { round_id, .. } => {
                        // `council_fix::fix` already cleaned up its worktree/session and fix head
                        // before emitting `CouncilFixBounced`; clear `fix:<round_id>` now so the
                        // retry carrying `bounce_feedback` is not dropped as in-flight and lost to
                        // `recover.rs` with `bounce_feedback: None`.
                        self.inflight
                            .remove(&action_key(&SchedulerAction::StartCouncilFixRound {
                                round_id: round_id.clone(),
                                confirmed_finding_ids: Vec::new(),
                                head: None,
                                bounce_feedback: None,
                            }));
                    }
                    SchedulerEvent::TicketRetried { ticket_id, .. } => {
                        let busy = self.ticket_busy(ticket_id);
                        reset_ticket_worktree(&self.ctx, ticket_id, busy).await;
                    }
                    SchedulerEvent::TicketCancelled { ticket_id, .. } => {
                        if !self.ticket_busy(ticket_id) {
                            self.ctx
                                .workspaces
                                .remove_ticket_worktree_best_effort(ticket_id)
                                .await;
                        }
                    }
                    SchedulerEvent::TicketRespecced { ticket_id, reason } => {
                        let busy = self.ticket_busy(ticket_id);
                        respec_ticket(&self.ctx, &prev, ticket_id, reason, busy).await;
                    }
                    SchedulerEvent::RunSteered {
                        channel,
                        message,
                        actor,
                    } => {
                        self.ctx
                            .store
                            .post_message(channel, actor.as_str(), message, &crate::time::now_utc())
                            .await?;
                    }
                    SchedulerEvent::StepRerunRequested { step_id, actor, .. } => {
                        if let Some(discarded) = prev
                            .council
                            .as_ref()
                            .filter(|_| self.ctx.snap().council.is_none())
                        {
                            record_discarded_council(&self.ctx, *actor, step_id, discarded).await;
                        }
                        self.ctx
                            .emit(DomainEvent::StepRerunRequested {
                                run_id: self.ctx.run_id.clone(),
                                step_id: step_id.clone(),
                                actor: actor.as_str().to_owned(),
                            })
                            .await;
                    }
                    _ => {}
                }
                for action in actions {
                    self.execute(action).await;
                }
                Ok(())
            }
            Err(err) => Err(err.into()),
        }
    }

    async fn commit(&self, prev: &RunSnapshot, mut next: RunSnapshot) -> Result<(), EngineError> {
        // run.db first (truth), then hub.db, then publish: anyone woken by the new state
        // already sees both stores agree. run.db keeps each proof's full output; the live
        // snapshot keeps only what the scheduler quotes.
        self.ctx.store.save_snapshot(&next).await?;
        next.compact_proof_outputs();
        let mirrored = sync::mirror(&self.ctx, prev, &next).await;
        self.ctx.set_snap(next);
        for event in mirrored? {
            self.ctx.emit(event).await;
        }
        Ok(())
    }

    /// Whether a (non-coordinator) task of `ticket` is still running in its worktree.
    fn ticket_busy(&self, ticket: &TicketId) -> bool {
        self.inflight.iter().any(|(key, (_, action))| {
            !key.starts_with("exc:") && subjects(action).iter().any(|s| s == ticket.as_str())
        })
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
        for action in expand_action(action) {
            let key = action_key(&action);
            if self.inflight.contains_key(&key) {
                tracing::warn!(%key, "action already in flight; skipping duplicate spawn");
                continue;
            }
            let id = self.next_task_id;
            self.next_task_id = self.next_task_id.wrapping_add(1);
            self.inflight.insert(key.clone(), (id, action.clone()));
            let ctx = Arc::clone(&self.ctx);
            self.tasks.spawn(async move {
                if let Err(err) = run_action(&ctx, action).await {
                    let msg = Msg::Failed {
                        message: format!("{key}: {err}"),
                    };
                    drop(ctx.tx.send(msg));
                }
                drop(ctx.tx.send(Msg::Done { key, id }));
            });
        }
    }

    /// After a restart or a halt, re-dispatches whatever the snapshot shows pending (and not
    /// already running); then checks the run can still progress.
    async fn recover(&mut self) {
        let snap = self.ctx.snap();
        if snap.state == RunState::Paused {
            return;
        }
        if snap.state == RunState::Planning
            && snap.rigour == Rigour::Tweak
            && snap.pre_split_tickets.is_none()
        {
            // Stopped before its pre-split ticket was recorded: launch it again.
            let launched = match crate::launch::tweak_tickets(&self.ctx.goal) {
                Ok(tickets) => {
                    let event = SchedulerEvent::RunLaunched {
                        pre_split_tickets: Some(tickets),
                    };
                    self.apply(event).await
                }
                Err(err) => Err(err),
            };
            if let Err(err) = launched {
                self.halt(format!("cannot relaunch the tweak ticket: {err}"))
                    .await;
            }
            return;
        }
        if std::mem::take(&mut self.rederive) {
            self.spawn_pending();
        }
        self.check_stall().await;
    }

    /// Spawns the snapshot's pending work, minus what is already in flight: a subject (a
    /// ticket, the plan, the final checks, a judge, the audit, the fix) never runs twice.
    fn spawn_pending(&mut self) {
        let busy: Vec<String> = self
            .inflight
            .values()
            .flat_map(|(_, a)| subjects(a))
            .collect();
        for action in recover::pending_actions(&self.ctx.snap()) {
            let action = match action {
                SchedulerAction::StartBlindCouncil {
                    round_id,
                    plan,
                    judges,
                    head_sha,
                    code_tree_oid,
                    followup,
                } => {
                    let judges: Vec<_> = judges
                        .into_iter()
                        .filter(|(j, _)| !busy.iter().any(|b| b == j.as_str()))
                        .collect();
                    if judges.is_empty() {
                        continue;
                    }
                    SchedulerAction::StartBlindCouncil {
                        round_id,
                        plan,
                        judges,
                        head_sha,
                        code_tree_oid,
                        followup,
                    }
                }
                other if subjects(&other).iter().any(|s| busy.contains(s)) => continue,
                other => other,
            };
            self.spawn(action);
        }
    }

    /// An active run with nothing in flight cannot progress on its own. Work the snapshot
    /// still shows pending is re-dispatched (once per stall); with none, the run halts.
    async fn check_stall(&mut self) {
        if !self.inflight.is_empty() || !is_active(self.ctx.snap().state) {
            return;
        }
        if !self.stall_rederived && self.last_rejection.is_none() {
            self.stall_rederived = true;
            self.spawn_pending();
            if !self.inflight.is_empty() {
                return;
            }
        }
        let why = self.last_rejection.take().map_or_else(
            || "nothing is left in flight".to_owned(),
            |e| format!("the last task result was refused: {e}"),
        );
        self.halt(format!("the run stalled: {why}")).await;
    }

    /// Surfaces `message` (board + `RunError`) and opens a halt decision card (`EnvironmentFault`
    /// pause reason, distinguishable from an owner-requested pause) so nothing hangs silently;
    /// approving the card resumes and re-drives pending work from the snapshot.
    async fn halt(&mut self, message: String) {
        tracing::warn!(run = %self.ctx.run_id, %message, "run halted");
        // The halted task's work is gone from memory: resuming re-derives it.
        self.rederive = true;
        let check_cleanup = if self.inflight.is_empty() {
            self.ctx.workspaces.cleanup_check_worktrees().await
        } else {
            self.ctx.workspaces.prune_check_worktrees().await
        };
        if let Err(err) = check_cleanup {
            tracing::warn!(run = %self.ctx.run_id, %err, "cannot prune check worktrees on halt");
        }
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
            error: message.clone(),
        };
        self.ctx.emit(event).await;
        let snap = self.ctx.snap();
        if !snap.state.is_terminal()
            && let Err(err) = self
                .apply(SchedulerEvent::RunHalted { reason: message })
                .await
        {
            tracing::warn!(%err, "cannot open halt card for the halted run");
        }
    }
}
