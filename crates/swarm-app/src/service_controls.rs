//! Runtime handler-control operations on `AppService`: launch, pause/resume/cancel/steer,
//! step re-runs, ticket controls, model reassignment, and decision resolution under an [`Actor`].

use swarm_core::controls::{Actor, ModelReassignment};
use swarm_core::ids::{DecisionCardId, RunId, TicketId};
use swarm_core::scheduler::cost_ceiling_launch_note;
use swarm_engine::{DecisionResolution, ReassignModelSpec};

use crate::dto::{
    LaunchRunRequest, LaunchRunResponse, OkResponse, ReassignModelRequest, ResolveDecisionRequest,
    SteerRequest,
};
use crate::error::AppError;
use crate::service_facade::AppService;
use crate::service_ops::launch_spec;

/// Single app-layer authority rule for operations outside a live run's scheduler:
/// any operation that changes the owner's repository, GitHub, or Hub state is owner-only
/// and refused for non-owner (`agent`) actors across both HTTP (`X-Swarm-Actor: agent`)
/// and `hub-mcp`.
pub(crate) fn require_owner_outside_live_run(actor: Actor, action: &str) -> Result<(), AppError> {
    if actor.is_owner() {
        return Ok(());
    }
    Err(AppError::Conflict(format!(
        "{action} is owner-only (changes repository, GitHub, or Hub state outside a live run): \
         an agent cannot perform it; run it from the Hub UI or local CLI"
    )))
}

impl AppService {
    /// Launches a run under `actor`. Agents cannot raise or remove the owner's configured
    /// `max_cost_usd` ceiling.
    pub async fn launch_run(
        &self,
        req: LaunchRunRequest,
        actor: Actor,
    ) -> Result<LaunchRunResponse, AppError> {
        let run_id = self
            .engine
            .launch_run(launch_spec(req)?, actor.external())
            .await?;
        let max_cost_usd = self.engine.get_run(&run_id).await?.max_cost_usd;
        Ok(LaunchRunResponse {
            run_id,
            max_cost_usd,
            cost_ceiling_note: cost_ceiling_launch_note(max_cost_usd),
        })
    }

    /// Re-runs one recorded step (`proof-N` or `turn-N`) of `run_id`.
    pub async fn rerun_step(
        &self,
        run_id: &RunId,
        step_id: &str,
        actor: Actor,
    ) -> Result<OkResponse, AppError> {
        self.engine
            .rerun_step(run_id, step_id, actor.external())
            .await?;
        Ok(OkResponse::OK)
    }

    /// Reassigns a role or named member's model under an adapter-authenticated `actor`,
    /// ignoring any self-declared actor in the request body.
    pub async fn reassign_model(
        &self,
        run_id: &RunId,
        req: ReassignModelRequest,
        actor: Actor,
    ) -> Result<ModelReassignment, AppError> {
        let spec = ReassignModelSpec {
            target: req.target,
            driver: req.driver,
            provider: req.provider,
            model: req.model,
            override_family_rule: req.override_family_rule,
            reason: req.reason,
            actor: actor.external(),
        };
        Ok(self.engine.reassign_model(run_id, spec).await?)
    }

    pub async fn pause_run(&self, run_id: &RunId, actor: Actor) -> Result<OkResponse, AppError> {
        self.engine.pause_run(run_id, actor.external()).await?;
        Ok(OkResponse::OK)
    }

    pub async fn resume_run(&self, run_id: &RunId, actor: Actor) -> Result<OkResponse, AppError> {
        self.engine.resume_run(run_id, actor.external()).await?;
        Ok(OkResponse::OK)
    }

    pub async fn cancel_run(&self, run_id: &RunId, actor: Actor) -> Result<OkResponse, AppError> {
        self.engine.cancel_run(run_id, actor.external()).await?;
        Ok(OkResponse::OK)
    }

    pub async fn steer_run(
        &self,
        run_id: &RunId,
        req: SteerRequest,
        actor: Actor,
    ) -> Result<OkResponse, AppError> {
        self.engine
            .steer(run_id, &req.channel, &req.message, actor.external())
            .await?;
        Ok(OkResponse::OK)
    }

    pub async fn retry_ticket(
        &self,
        run_id: &RunId,
        ticket_id: &TicketId,
        actor: Actor,
    ) -> Result<OkResponse, AppError> {
        self.engine
            .retry_ticket(run_id, ticket_id, actor.external())
            .await?;
        Ok(OkResponse::OK)
    }

    pub async fn cancel_ticket(
        &self,
        run_id: &RunId,
        ticket_id: &TicketId,
        actor: Actor,
    ) -> Result<OkResponse, AppError> {
        self.engine
            .cancel_ticket(run_id, ticket_id, actor.external())
            .await?;
        Ok(OkResponse::OK)
    }

    /// Resolves a decision card under an adapter-authenticated `actor`.
    /// Authority is enforced by the scheduler (`check_decision_resolution_authority`).
    pub async fn resolve_decision(
        &self,
        run_id: &RunId,
        card_id: &DecisionCardId,
        req: ResolveDecisionRequest,
        actor: Actor,
    ) -> Result<OkResponse, AppError> {
        let resolution = DecisionResolution {
            approved: req.approved,
            choice: req.choice,
            note: req.note,
            new_max_cost_usd: req.new_max_cost_usd,
            new_max_turns_per_worker: req.new_max_turns_per_worker,
            reassign: req.reassign,
            drop_judge: req.drop_judge,
        };
        self.engine
            .resolve_decision(run_id, card_id, resolution, actor.external())
            .await?;
        Ok(OkResponse::OK)
    }
}
