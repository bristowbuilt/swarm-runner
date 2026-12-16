//! `RunRuntime`: one event loop per run, the only writer of its `RunSnapshot`.
//!
//! Every message is folded through `WorkflowScheduler::advance`; each new snapshot is
//! persisted to `RunStore` and mirrored into `HubStore` before its actions run. Routine
//! actions become Tokio tasks keyed so the same work is never in flight twice; their result
//! events come back through the same channel. While the run is paused, task results the
//! scheduler cannot take yet are deferred and replayed on resume, and pending work is
//! re-derived from the snapshot (the same path as restart recovery).

use std::collections::HashSet;
use std::sync::Arc;

use swarm_core::error::CoreError;
use swarm_core::gates::{DecisionCard, DecisionKind, DecisionStatus};
use swarm_core::ids::DecisionCardId;
use swarm_core::ports::DomainEvent;
use swarm_core::scheduler::{
    PauseReason, RunSnapshot, RunState, SchedulerAction, SchedulerEvent, WorkflowScheduler,
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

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
}

async fn run_loop(ctx: Arc<RunCtx>, mut rx: mpsc::UnboundedReceiver<Msg>) {
    let mut lp = RunLoop {
        ctx: Arc::clone(&ctx),
        inflight: HashSet::new(),
        deferred: Vec::new(),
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
            }
            Msg::Failed { message } => lp.report(message).await,
            Msg::GateOverride {
                gate_id,
                reason,
                reply,
            } => drop(reply.send(lp.gate_override(gate_id, reason).await)),
            Msg::Recover => lp.recover().await,
            Msg::Shutdown => break,
        }
        if ctx.snap().state.is_terminal() && lp.inflight.is_empty() {
            break;
        }
    }
    ctx.cancel.send_replace(true);
    ctx.mcp.shutdown().await;
}

impl RunLoop {
    /// Advances the scheduler; a task event that arrives while paused is deferred.
    async fn apply(&mut self, event: SchedulerEvent, deferrable: bool) -> Result<(), EngineError> {
        let prev = self.ctx.snap();
        let mut next = prev.clone();
        match WorkflowScheduler::advance(&mut next, event.clone()) {
            Ok(actions) => {
                self.commit(&prev, next).await?;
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
                self.ctx.cancel.send_replace(true);
            }
            SchedulerAction::CancelRun => {
                self.ctx.cancel.send_replace(true);
            }
            other => self.spawn(other),
        }
    }

    fn spawn(&mut self, action: SchedulerAction) {
        let key = action_key(&action);
        if !self.inflight.insert(key.clone()) {
            tracing::debug!(%key, "action already in flight");
            return;
        }
        let ctx = Arc::clone(&self.ctx);
        tokio::spawn(async move {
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
        if self.ctx.snap().state == RunState::Paused {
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
    }

    async fn report(&self, message: String) {
        tracing::warn!(run = %self.ctx.run_id, %message, "run task failed");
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
    }

    /// `request_gate_override`: an owner `DecisionCard` and a pause; never a waiver.
    async fn gate_override(&mut self, gate_id: String, reason: String) -> Result<(), EngineError> {
        let prev = self.ctx.snap();
        if prev.state != RunState::FinalVerification {
            return Err(EngineError::Conflict(format!(
                "gate overrides can only be requested in final verification (run is {})",
                prev.state.as_str()
            )));
        }
        let mut next = prev.clone();
        let id = DecisionCardId::parse(&format!("dc-{}", next.next_decision_seq))?;
        next.next_decision_seq += 1;
        next.decisions.push(DecisionCard {
            id,
            run_id: next.run_id.clone(),
            kind: DecisionKind::GateOverride,
            gate_id: Some(gate_id.clone()),
            code_tree_oid: next.code_tree_oid.clone(),
            title: format!("@coordinator asks the owner to decide gate '{gate_id}'"),
            body: reason,
            options: vec!["Approve & Resume".to_owned(), "Cancel Run".to_owned()],
            status: DecisionStatus::Pending,
            resolution_choice: None,
            resolution_note: None,
        });
        next.paused_from = Some(next.state);
        next.state = RunState::Paused;
        next.pause_reason = Some(PauseReason::GateOverridePending);
        self.commit(&prev, next).await
    }
}

/// In-flight dedup key: the same stage of the same work is never run twice at once. A task's
/// own follow-up action always has a different key (a task may still be finishing when the
/// event it sent has already been applied).
fn action_key(action: &SchedulerAction) -> String {
    match action {
        SchedulerAction::WakeCoordinatorKickoff => "kickoff".to_owned(),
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
