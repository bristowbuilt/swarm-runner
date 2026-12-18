//! Engine-side handler controls: step re-runs, runtime model reassignment validation &
//! application, and read-side controls summary.

use std::path::Path;

use swarm_checks::load_effective_config_at_base;
use swarm_core::config::EffectiveConfig;
use swarm_core::controls::{
    ModelReassignment, ModelReassignmentInput, ModelTarget, RunControlsView,
};
use swarm_core::gates::DecisionStatus;
use swarm_core::ids::{DecisionCardId, MemberName, RunId, TicketId};
use swarm_core::ports::{DomainEvent, DriverKind};
use swarm_core::scheduler::{
    RunSnapshot, SchedulerAction, SchedulerEvent, WorkflowScheduler,
    check_decision_resolution_authority, require_agent_control_allowed,
};
use swarm_core::types::RoleId;

use crate::error::EngineError;
use crate::manager::{DecisionResolution, EngineManager};
use crate::model_controls::{
    effective_member_models, effective_role_models, validate_reassignment,
};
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
        WorkflowScheduler::advance(&mut snap, event)?;
        store.save_snapshot(&snap).await?;
        crate::sync::reconcile(&self.shared.hub, &snap).await?;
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
            actor: actor.to_owned(),
            inflight: Vec::new(),
        };
        self.submit(run_id, event).await
    }

    /// Resumes an owner pause; refused for non-owner actors (agents cannot lift an owner pause).
    pub async fn resume_run_as_actor(
        &self,
        run_id: &RunId,
        actor: &str,
    ) -> Result<(), EngineError> {
        if actor != "owner" {
            return Err(EngineError::Conflict(
                "resuming an owner pause or halted run is owner-only; the owner must resume it \
                 in the Hub UI or local CLI, never through MCP"
                    .to_owned(),
            ));
        }
        self.resume_run(run_id).await
    }

    /// Cancels a run, enforcing the scheduler's open-card / owner-pause rule for agents.
    pub async fn cancel_run_as_actor(
        &self,
        run_id: &RunId,
        actor: &str,
    ) -> Result<(), EngineError> {
        if actor != "owner" {
            let snap = self.snapshot(run_id).await?;
            require_agent_control_allowed(&snap, "cancel the run")?;
        }
        self.cancel_run(run_id).await
    }

    /// Retries a ticket, enforcing the scheduler's open-card / owner-pause rule for agents.
    pub async fn retry_ticket_as_actor(
        &self,
        run_id: &RunId,
        ticket: &TicketId,
        actor: &str,
    ) -> Result<(), EngineError> {
        if actor != "owner" {
            let snap = self.snapshot(run_id).await?;
            require_agent_control_allowed(&snap, &format!("retry ticket '{ticket}'"))?;
        }
        self.retry_ticket(run_id, ticket).await
    }

    /// Cancels a ticket, enforcing the scheduler's open-card / owner-pause rule for agents.
    pub async fn cancel_ticket_as_actor(
        &self,
        run_id: &RunId,
        ticket: &TicketId,
        actor: &str,
    ) -> Result<(), EngineError> {
        if actor != "owner" {
            let snap = self.snapshot(run_id).await?;
            require_agent_control_allowed(&snap, &format!("cancel ticket '{ticket}'"))?;
        }
        self.cancel_ticket(run_id, ticket).await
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
        let actor = if actor.trim() == "owner" {
            "owner"
        } else {
            "agent"
        };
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
                    input.override_family_rule,
                    true,
                    resolution.drop_judge.as_ref(),
                    actor,
                )?;
            }
        }
        let reassignment = match resolution.reassign {
            Some(input) if resolution.approved => Some(
                self.prepare_decision_reassignment(run_id, card_id, input)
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
        if spec.actor != "owner" {
            if spec.override_family_rule {
                return Err(EngineError::Conflict(
                    "overriding cross-family model rules is owner-only; the owner must approve \
                     it in the Hub UI or local CLI, never through MCP"
                        .to_owned(),
                ));
            }
            require_agent_control_allowed(&snap, "reassign models")?;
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
            actor: spec.actor,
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
            actor: "owner".to_owned(),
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

    /// Read-side controls state for `run_id` (active models, reassignments, waived checks,
    /// reduced councils), working for both live and stored runs.
    pub async fn controls_view(&self, run_id: &RunId) -> Result<RunControlsView, EngineError> {
        let snap = self.snapshot(run_id).await?;
        let members = self.list_members(run_id).await?;
        let (config, available) = self
            .effective_config_and_drivers(run_id)
            .await
            .unwrap_or_else(|_| (EffectiveConfig::default(), Vec::new()));
        let role_models = effective_role_models(&config, &available, &snap.model_reassignments);
        let member_models =
            effective_member_models(&config, &available, &members, &snap.model_reassignments);
        let mut reduced_councils = snap.reduced_councils.clone();
        if let Some(round) = &snap.council
            && let Some(rec) = round.reduced_record()
            && !reduced_councils.iter().any(|r| r.round_id == rec.round_id)
        {
            reduced_councils.push(rec);
        }
        Ok(RunControlsView {
            role_models,
            member_models,
            model_reassignments: snap.model_reassignments.clone(),
            waived_checks: snap.waived_checks(),
            reduced_councils,
        })
    }

    async fn effective_config_and_drivers(
        &self,
        run_id: &RunId,
    ) -> Result<(EffectiveConfig, Vec<DriverKind>), EngineError> {
        if let Ok(ctx) = self.live(run_id).await {
            return Ok((ctx.config.clone(), ctx.available.clone()));
        }
        let entry = self.run_entry(run_id).await?;
        let repo = self.repo(&entry.repo_id).await?;
        let global = self
            .shared
            .opts
            .global_config_path
            .clone()
            .unwrap_or_else(|| self.shared.opts.hub_home.join("config.toml"));
        let config =
            load_effective_config_at_base(Some(&global), Path::new(&repo.path), &entry.base_sha)
                .await?;
        let available = if let Some(list) = &self.shared.opts.available_drivers {
            list.clone()
        } else {
            let env_cfg = config.env.clone();
            tokio::task::spawn_blocking(move || {
                swarm_drivers::providers::discover_providers_with_env(&env_cfg)
            })
            .await
            .map_err(|e| EngineError::Preflight(format!("provider probe failed: {e}")))?
            .into_iter()
            .filter(|p| p.available)
            .map(|p| p.driver)
            .collect()
        };
        Ok((config, available))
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
