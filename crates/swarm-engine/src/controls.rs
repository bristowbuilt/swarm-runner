//! Engine-side handler controls: step re-runs, runtime model reassignment validation &
//! application, and actor-authenticated scheduler event submission.

use swarm_core::controls::{Actor, ModelReassignment, ModelReassignmentInput, ModelTarget};
use swarm_core::gates::DecisionStatus;
use swarm_core::ids::{DecisionCardId, MemberName, RunId, TicketId};
use swarm_core::ports::{DomainEvent, DriverKind};
use swarm_core::scheduler::{
    RunSnapshot, SchedulerAction, SchedulerEvent, WorkflowScheduler,
    check_decision_resolution_authority,
};

use crate::error::EngineError;
use crate::manager::{DecisionResolution, EngineManager};
use crate::model_controls::validate_reassignment;
use crate::model_router::resolve_model_choice;
use crate::time::now_utc;

/// Validated input to [`EngineManager::reassign_model`].
#[derive(Debug, Clone)]
pub struct ReassignModelSpec {
    pub target: ModelTarget,
    pub driver: Option<DriverKind>,
    pub provider: String,
    pub model: String,
    pub override_family_rule: bool,
    pub reason: Option<String>,
    pub actor: Actor,
}

macro_rules! forward_event {
    ($($fn_name:ident => $method:ident($($arg:ident: $arg_ty:ty),*) => |$actor:ident| $ev:expr;)*) => {
        $(
            pub async fn $fn_name(&self, run_id: &RunId, $($arg: $arg_ty,)* actor: Actor) -> Result<(), EngineError> {
                let $actor = actor.external();
                self.$method(run_id, $ev).await
            }
        )*
    };
}

/// Only for terminal snapshots without a runtime, while holding hub.lock.
pub(crate) async fn release_stored(
    hub: &swarm_store::HubStore,
    id: &RunId,
) -> Result<(), EngineError> {
    if let Some(token) = hub.scoped_owner(id.clone()).await? {
        hub.finish_resources(token).await?;
    }
    Ok(())
}

impl EngineManager {
    /// Applies `event` directly to a stored (non-live) run snapshot, reconciles `hub.db`,
    /// and appends resulting domain events.
    pub(crate) async fn advance_stored(
        &self,
        run_id: &RunId,
        event: SchedulerEvent,
    ) -> Result<(), EngineError> {
        let store = self.run_store(run_id).await?;
        let mut snap = store
            .load_snapshot()
            .await?
            .ok_or_else(|| EngineError::NotFound(format!("snapshot of '{run_id}'")))?;
        if snap.state.is_terminal() {
            return Err(EngineError::Conflict(format!(
                "run '{run_id}' is already {}",
                snap.state.as_str()
            )));
        }
        let prev = snap.clone();
        WorkflowScheduler::advance(&mut snap, event.clone())?;
        store.save_snapshot(&snap).await?;
        crate::sync::reconcile(&self.shared.hub, &snap).await?;
        if snap.state.is_terminal() {
            release_stored(&self.shared.hub, run_id).await?;
        }
        if let SchedulerEvent::RunSteered {
            channel,
            message,
            actor,
        } = &event
        {
            store
                .post_message(channel, actor.as_str(), message, &now_utc())
                .await?;
        }
        let mut emit = Vec::new();
        if prev.state != snap.state {
            emit.push(DomainEvent::RunStateChanged {
                run_id: run_id.clone(),
                state: snap.state,
            });
        }
        for r in snap
            .model_reassignments
            .iter()
            .skip(prev.model_reassignments.len())
        {
            emit.push(DomainEvent::ModelReassigned {
                run_id: run_id.clone(),
                reassignment: r.clone(),
            });
        }
        for ev in emit {
            store.append_event(&ev, &now_utc()).await?;
            let _no_subscribers = self.shared.events.send(ev);
        }
        Ok(())
    }

    /// Explicitly re-runs a previous step (`proof-N` or `turn-N`) using the same re-run record
    /// and scheduler preparation as environment-fault cards.
    pub async fn rerun_step(
        &self,
        run_id: &RunId,
        step_id: &str,
        actor: Actor,
    ) -> Result<(), EngineError> {
        let step = step_id.trim();
        if step.is_empty() {
            return Err(EngineError::InvalidInput("step_id is required".to_owned()));
        }
        let event = SchedulerEvent::StepRerunRequested {
            step_id: step.to_owned(),
            actor: actor.external(),
            inflight: Vec::new(),
        };
        self.submit(run_id, event).await
    }

    forward_event! {
        pause_run => advance() => |actor| SchedulerEvent::OwnerPaused { actor };
        resume_run => submit() => |actor| SchedulerEvent::OwnerResumed { actor };
        cancel_run => advance() => |actor| SchedulerEvent::OwnerCancelled { actor };
        retry_ticket => submit(ticket: &TicketId) => |actor| SchedulerEvent::TicketRetried {
            ticket_id: ticket.clone(),
            actor,
        };
        cancel_ticket => submit(ticket: &TicketId) => |actor| SchedulerEvent::TicketCancelled {
            ticket_id: ticket.clone(),
            actor,
        };
        steer => advance(channel: &str, message: &str) => |actor| SchedulerEvent::RunSteered {
            channel: channel.to_owned(),
            message: message.to_owned(),
            actor,
        };
    }

    /// Resolves a decision card under an authenticated `actor`.
    /// Authority is enforced by the scheduler (`check_decision_resolution_authority`).
    pub async fn resolve_decision(
        &self,
        run_id: &RunId,
        card_id: &DecisionCardId,
        resolution: DecisionResolution,
        actor: Actor,
    ) -> Result<(), EngineError> {
        let actor = if actor == Actor::ProjectAgent {
            actor
        } else {
            actor.external()
        };
        if !actor.is_owner()
            && resolution
                .reassign
                .as_ref()
                .is_some_and(|r| r.override_family_rule)
        {
            return Err(EngineError::Conflict(
                "cross-family override is owner-only".into(),
            ));
        }
        let status = if resolution.approved {
            DecisionStatus::Approved
        } else {
            DecisionStatus::Rejected
        };
        if !actor.is_owner() && resolution.approved && resolution.reassign.is_some() {
            let snap = self.snapshot(run_id).await?;
            if let Some(card) = snap.decisions.iter().find(|c| &c.id == card_id) {
                check_decision_resolution_authority(
                    &snap,
                    card,
                    status,
                    resolution.new_max_cost_usd,
                    resolution.new_max_turns_per_worker,
                    actor,
                )?;
            }
        }
        let reassignment = match resolution.reassign {
            Some(input) if resolution.approved => Some(
                self.prepare_decision_reassignment(run_id, card_id, input, actor)
                    .await?,
            ),
            _ => None,
        };
        let event = SchedulerEvent::DecisionResolved {
            card_id: card_id.clone(),
            status,
            choice: resolution.choice,
            note: resolution.note,
            new_max_cost_usd: resolution.new_max_cost_usd,
            new_max_turns_per_worker: resolution.new_max_turns_per_worker,
            reassignment,
            drop_judge: resolution.drop_judge,
            actor,
        };
        self.submit(run_id, event).await
    }

    /// Reassigns a role or named member to another model for the rest of the run, enforcing
    /// cross-family separation rules unless `spec.override_family_rule` is set (owner-only).
    pub async fn reassign_model(
        &self,
        run_id: &RunId,
        spec: ReassignModelSpec,
    ) -> Result<ModelReassignment, EngineError> {
        let snap = self.snapshot(run_id).await?;
        if snap.state.is_terminal() {
            return Err(EngineError::Conflict(format!(
                "run '{run_id}' is already {}",
                snap.state.as_str()
            )));
        }
        let actor = spec.actor.external();
        if !actor.is_owner() && spec.override_family_rule {
            return Err(EngineError::Conflict(
                "overriding cross-family model rules is owner-only; the owner must approve \
                 it in the Hub UI or local CLI, never through MCP"
                    .to_owned(),
            ));
        }
        let reassignment = self.build_reassignment(run_id, &snap, spec).await?;
        self.advance(
            run_id,
            SchedulerEvent::ModelReassigned {
                reassignment: reassignment.clone(),
                inflight: Vec::new(),
            },
        )
        .await?;
        Ok(reassignment)
    }

    /// Resolves and validates a model reassignment attached to a `ResolveDecision` call on an
    /// environment-fault card.
    pub(crate) async fn prepare_decision_reassignment(
        &self,
        run_id: &RunId,
        card_id: &DecisionCardId,
        input: ModelReassignmentInput,
        actor: Actor,
    ) -> Result<ModelReassignment, EngineError> {
        let snap = self.snapshot(run_id).await?;
        let target = match input.target {
            Some(t) => t,
            None => self.infer_card_turn_target(run_id, &snap, card_id).await?,
        };
        let spec = ReassignModelSpec {
            target,
            driver: input.driver,
            provider: input.provider,
            model: input.model,
            override_family_rule: input.override_family_rule,
            reason: input.reason,
            actor,
        };
        self.build_reassignment(run_id, &snap, spec).await
    }

    async fn build_reassignment(
        &self,
        run_id: &RunId,
        snap: &RunSnapshot,
        spec: ReassignModelSpec,
    ) -> Result<ModelReassignment, EngineError> {
        let (config, available) = self.effective_config_and_drivers(run_id).await?;
        let members = self.list_members(run_id).await?;
        let choice = resolve_model_choice(
            &config,
            &available,
            spec.driver,
            &spec.provider,
            &spec.model,
        )?;
        let family_rule_override = validate_reassignment(
            &config,
            &available,
            snap,
            &members,
            &spec.target,
            &choice,
            spec.override_family_rule,
        )?;
        Ok(ModelReassignment {
            target: spec.target,
            driver: choice.driver,
            provider: choice.provider,
            model: choice.model,
            family: choice.family,
            family_rule_override,
            actor: spec.actor.external(),
            reason: spec.reason,
            created_at_utc: now_utc(),
        })
    }

    async fn infer_card_turn_target(
        &self,
        run_id: &RunId,
        snap: &RunSnapshot,
        card_id: &DecisionCardId,
    ) -> Result<ModelTarget, EngineError> {
        let card = snap
            .decisions
            .iter()
            .find(|c| &c.id == card_id)
            .ok_or_else(|| EngineError::NotFound(format!("decision card '{card_id}'")))?;
        let mut members: Vec<MemberName> = Vec::new();
        for rerun in &card.reruns {
            if let SchedulerAction::StartBlindCouncil { judges, .. } = &rerun.action {
                for (j, _) in judges {
                    if !members.contains(j) {
                        members.push(j.clone());
                    }
                }
                continue;
            }
            if let Some(id) = rerun
                .step
                .strip_prefix("turn-")
                .and_then(|n| n.parse::<i64>().ok())
                && let Some(row) = self.get_turn_usage(run_id, id).await?
                && !members.contains(&row.member)
            {
                members.push(row.member);
            }
        }
        match members.as_slice() {
            [only] => Ok(ModelTarget::Member(only.clone())),
            [] => Err(EngineError::InvalidInput(format!(
                "decision card '{card_id}' has no agent turn to reassign"
            ))),
            _ => Err(EngineError::InvalidInput(format!(
                "decision card '{card_id}' covers multiple members ({members:?}); pass target explicitly"
            ))),
        }
    }
}

mod ledger;
mod recovery;
#[cfg(test)]
mod recovery_tests;
#[cfg(test)]
mod rotation_tests;

impl crate::context::RunCtx {
    /// Keep scoped recovery behind the owner policy. A successful family
    /// change makes `judge_turn` discard the partial review and start over.
    pub(crate) async fn rotate_scoped_judge(
        &self,
        spec: &crate::supervisor::TurnSpec,
        record: &swarm_core::types::MemberRecord,
        result: &Result<swarm_core::ports::TurnOutcome, swarm_drivers::DriverError>,
    ) -> bool {
        use swarm_core::types::VerifierLens;
        use swarm_drivers::recovery::{FailureClass, classify_turn_failure};
        if !self.config.auto_failover
            || !spec.blinded
            || spec.lens != Some(VerifierLens::BlindJudge)
            || classify_turn_failure(result) != Some(FailureClass::QuotaExhausted)
        {
            return false;
        }
        let snap = self.snap();
        let Some(round) = &snap.council else {
            return false;
        };
        let pool = crate::model_router::configured_models(&self.config, &self.available)
            .into_iter()
            .filter(|m| self.available.contains(&m.driver))
            .collect::<Vec<_>>();
        let Some(failed) = pool
            .iter()
            .find(|m| m.provider == record.provider && m.model == record.model)
        else {
            return false;
        };
        let excluded = self.verifier_exclusions(std::slice::from_ref(failed));
        if !pool.iter().any(|m| {
            !round.expected_judges.iter().any(|(_, f)| *f == m.family)
                && !excluded.iter().any(|prior| prior.same_model(m))
        }) {
            return false;
        }
        let models = pool
            .iter()
            .map(|m| format!("{}/{}", m.provider, m.model))
            .collect::<Vec<_>>();
        if !ledger::permit_rotation(&self.shared.hub, &snap, &models)
            .await
            .unwrap_or(false)
        {
            return false;
        }
        if !self.rotate_exhausted_judge(spec, &excluded).await {
            return false;
        }
        crate::context::lock(&self.quota_exhausted_models).push(failed.clone());
        true
    }

    /// Gate the supervisor's existing retry loop after charging the attempt.
    pub(crate) async fn stop_execution_failure(
        &self,
        record: &swarm_core::types::MemberRecord,
        result: &Result<swarm_core::ports::TurnOutcome, swarm_drivers::DriverError>,
    ) -> bool {
        use swarm_drivers::recovery::{FailureClass, classify_turn_failure};
        let Some(class) = classify_turn_failure(result) else {
            return false;
        };
        if class == FailureClass::Cancelled {
            return false;
        }
        let model = format!("{}/{}", record.provider, record.model);
        !ledger::permit_supervisor_retry(&self.shared.hub, &self.snap(), &model, class)
            .await
            .unwrap_or(false)
    }
}
