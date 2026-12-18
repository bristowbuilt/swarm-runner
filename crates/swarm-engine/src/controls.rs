//! Engine-side handler controls: step re-runs, runtime model reassignment validation &
//! application, and actor-authenticated scheduler event submission.

use swarm_core::controls::{ModelReassignment, ModelReassignmentInput, ModelTarget};
use swarm_core::gates::DecisionStatus;
use swarm_core::ids::{DecisionCardId, MemberName, RunId, TicketId};
use swarm_core::ports::{DomainEvent, DriverKind};
use swarm_core::scheduler::{
    RunSnapshot, SchedulerAction, SchedulerEvent, WorkflowScheduler,
    check_decision_resolution_authority,
};
use swarm_core::types::RoleId;

use crate::error::EngineError;
use crate::manager::{DecisionResolution, EngineManager};
use crate::model_controls::validate_reassignment;
use crate::model_router::resolve_model_choice;
use crate::time::now_utc;

/// Normalises any external control actor (`"owner"` or `"agent"`). Never allows an external
/// caller to supply the engine-internal `"coordinator"` actor.
fn normalize_external_actor(actor: &str) -> &'static str {
    if actor.trim().eq_ignore_ascii_case("owner") {
        "owner"
    } else {
        "agent"
    }
}

/// Validated input to [`EngineManager::reassign_model`].
#[derive(Debug, Clone)]
pub struct ReassignModelSpec {
    pub target: ModelTarget,
    pub driver: Option<DriverKind>,
    pub provider: String,
    pub model: String,
    pub override_family_rule: bool,
    pub reason: Option<String>,
    pub actor: String,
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
        if let SchedulerEvent::RunSteered {
            channel,
            message,
            actor,
        } = &event
        {
            let sender = if actor.trim().eq_ignore_ascii_case("owner") {
                "owner"
            } else {
                "agent"
            };
            store
                .post_message(channel, sender, message, &now_utc())
                .await?;
        }
        if prev.state != snap.state {
            let ev = DomainEvent::RunStateChanged {
                run_id: run_id.clone(),
                state: snap.state,
            };
            store.append_event(&ev, &now_utc()).await?;
            let _no_subscribers = self.shared.events.send(ev);
        }
        for r in snap
            .model_reassignments
            .iter()
            .skip(prev.model_reassignments.len())
        {
            let ev = DomainEvent::ModelReassigned {
                run_id: run_id.clone(),
                reassignment: r.clone(),
            };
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
        actor: &str,
    ) -> Result<(), EngineError> {
        let step = step_id.trim();
        if step.is_empty() {
            return Err(EngineError::InvalidInput("step_id is required".to_owned()));
        }
        let event = SchedulerEvent::StepRerunRequested {
            step_id: step.to_owned(),
            actor: normalize_external_actor(actor).to_owned(),
            inflight: Vec::new(),
        };
        self.submit(run_id, event).await
    }

    /// Pauses a run under `actor`; authority and pause-reason rules live in the scheduler.
    pub async fn pause_run_as_actor(&self, run_id: &RunId, actor: &str) -> Result<(), EngineError> {
        self.advance(
            run_id,
            SchedulerEvent::OwnerPaused {
                actor: normalize_external_actor(actor).to_owned(),
            },
        )
        .await
    }

    /// Resumes a paused run under `actor`; authority rules live in the scheduler.
    pub async fn resume_run_as_actor(
        &self,
        run_id: &RunId,
        actor: &str,
    ) -> Result<(), EngineError> {
        self.submit(
            run_id,
            SchedulerEvent::OwnerResumed {
                actor: normalize_external_actor(actor).to_owned(),
            },
        )
        .await
    }

    /// Cancels a run under `actor`; open-card and owner-pause rules live in the scheduler.
    pub async fn cancel_run_as_actor(
        &self,
        run_id: &RunId,
        actor: &str,
    ) -> Result<(), EngineError> {
        self.advance(
            run_id,
            SchedulerEvent::OwnerCancelled {
                actor: normalize_external_actor(actor).to_owned(),
            },
        )
        .await
    }

    /// Retries a ticket under `actor`; open-card and owner-pause rules live in the scheduler.
    pub async fn retry_ticket_as_actor(
        &self,
        run_id: &RunId,
        ticket: &TicketId,
        actor: &str,
    ) -> Result<(), EngineError> {
        self.submit(
            run_id,
            SchedulerEvent::TicketRetried {
                ticket_id: ticket.clone(),
                actor: normalize_external_actor(actor).to_owned(),
            },
        )
        .await
    }

    /// Cancels a ticket under `actor`; open-card and owner-pause rules live in the scheduler.
    pub async fn cancel_ticket_as_actor(
        &self,
        run_id: &RunId,
        ticket: &TicketId,
        actor: &str,
    ) -> Result<(), EngineError> {
        self.submit(
            run_id,
            SchedulerEvent::TicketCancelled {
                ticket_id: ticket.clone(),
                actor: normalize_external_actor(actor).to_owned(),
            },
        )
        .await
    }

    /// Posts a steering message under `actor`; validated and authorised inside the scheduler
    /// before stamping the board message with `owner` or `agent`.
    pub async fn steer_as_actor(
        &self,
        run_id: &RunId,
        channel: &str,
        message: &str,
        actor: &str,
    ) -> Result<(), EngineError> {
        self.advance(
            run_id,
            SchedulerEvent::RunSteered {
                channel: channel.to_owned(),
                message: message.to_owned(),
                actor: normalize_external_actor(actor).to_owned(),
            },
        )
        .await
    }

    /// Resolves a decision card under an authenticated `actor` (`"owner"` or `"agent"`).
    /// Authority is enforced by the scheduler (`check_decision_resolution_authority`).
    pub async fn resolve_decision_as_actor(
        &self,
        run_id: &RunId,
        card_id: &DecisionCardId,
        resolution: DecisionResolution,
        actor: &str,
    ) -> Result<(), EngineError> {
        let actor = normalize_external_actor(actor);
        let status = if resolution.approved {
            DecisionStatus::Approved
        } else {
            DecisionStatus::Rejected
        };
        if actor != "owner"
            && let Some(input) = resolution.reassign.as_ref().filter(|_| resolution.approved)
        {
            let snap = self.snapshot(run_id).await?;
            if let Some(card) = snap.decisions.iter().find(|c| &c.id == card_id) {
                check_decision_resolution_authority(
                    &snap,
                    card,
                    status,
                    resolution.choice.as_deref(),
                    resolution.new_max_cost_usd,
                    resolution.new_max_turns_per_worker,
                    input.override_family_rule,
                    true,
                    resolution.drop_judge.as_ref(),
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
            actor: actor.to_owned(),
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
        let actor = normalize_external_actor(&spec.actor);
        if actor != "owner" && spec.override_family_rule {
            return Err(EngineError::Conflict(
                "overriding cross-family model rules is owner-only; the owner must approve \
                 it in the Hub UI or local CLI, never through MCP"
                    .to_owned(),
            ));
        }
        let (config, available) = self.effective_config_and_drivers(run_id).await?;
        let members = self.list_members(run_id).await?;
        let blinded = is_blind_target(&snap, &members, &spec.target);
        let choice = resolve_model_choice(
            &config,
            &available,
            spec.driver,
            &spec.provider,
            &spec.model,
            blinded,
        )?;
        let family_rule_override = validate_reassignment(
            &config,
            &available,
            &snap,
            &members,
            &spec.target,
            &choice,
            spec.override_family_rule,
        )?;
        let reassignment = ModelReassignment {
            target: spec.target,
            driver: choice.driver,
            provider: choice.provider,
            model: choice.model,
            family: choice.family,
            family_rule_override,
            actor: actor.to_owned(),
            reason: spec.reason,
            created_at_utc: now_utc(),
        };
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
        actor: &str,
    ) -> Result<ModelReassignment, EngineError> {
        let snap = self.snapshot(run_id).await?;
        let target = match input.target {
            Some(t) => t,
            None => self.infer_card_turn_target(run_id, &snap, card_id).await?,
        };
        let (config, available) = self.effective_config_and_drivers(run_id).await?;
        let members = self.list_members(run_id).await?;
        let blinded = is_blind_target(&snap, &members, &target);
        let choice = resolve_model_choice(
            &config,
            &available,
            input.driver,
            &input.provider,
            &input.model,
            blinded,
        )?;
        let family_rule_override = validate_reassignment(
            &config,
            &available,
            &snap,
            &members,
            &target,
            &choice,
            input.override_family_rule,
        )?;
        Ok(ModelReassignment {
            target,
            driver: choice.driver,
            provider: choice.provider,
            model: choice.model,
            family: choice.family,
            family_rule_override,
            actor: actor.to_owned(),
            reason: input.reason,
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

fn is_blind_target(
    snap: &RunSnapshot,
    members: &[swarm_core::types::MemberRecord],
    target: &ModelTarget,
) -> bool {
    match target {
        ModelTarget::Role(RoleId::Verifier) => snap.rigour.requires_blind_council(),
        ModelTarget::Role(_) => false,
        ModelTarget::Member(member) => {
            snap.council
                .as_ref()
                .is_some_and(|c| c.expected_judges.iter().any(|(m, _)| m == member))
                || members.iter().any(|m| &m.name == member && m.blinded)
                || member.as_str().starts_with("judge-")
        }
    }
}
