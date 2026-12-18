//! Runtime handler-control operations on `AppService`: launch, pause/resume/cancel/steer,
//! step re-runs, ticket controls, model reassignment, and decision resolution under an actor.

use swarm_core::controls::ModelReassignment;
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

fn normalize_actor(actor: &str) -> &'static str {
    if actor.trim().eq_ignore_ascii_case("owner") {
        "owner"
    } else {
        "agent"
    }
}

impl AppService {
    /// Launches a run under `actor` (`"owner"` or `"agent"`). Agents cannot raise or remove
    /// the owner's configured `max_cost_usd` ceiling.
    pub async fn launch_run_as_actor(
        &self,
        req: LaunchRunRequest,
        actor: &str,
    ) -> Result<LaunchRunResponse, AppError> {
        let actor = normalize_actor(actor);
        let run_id = self
            .engine
            .launch_run_as_actor(launch_spec(req)?, actor)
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
        actor: Option<&str>,
    ) -> Result<OkResponse, AppError> {
        let actor = actor.map_or("owner", normalize_actor);
        self.engine.rerun_step(run_id, step_id, actor).await?;
        Ok(OkResponse::OK)
    }

    /// Reassigns a role or named member's model for the rest of `run_id` as the owner.
    pub async fn reassign_model(
        &self,
        run_id: &RunId,
        req: ReassignModelRequest,
    ) -> Result<ModelReassignment, AppError> {
        self.reassign_model_as_actor(run_id, req, "owner").await
    }

    /// Reassigns a role or named member's model with an adapter-authenticated `actor`
    /// (`"owner"` or `"agent"`), ignoring any self-declared actor in the request body.
    pub async fn reassign_model_as_actor(
        &self,
        run_id: &RunId,
        req: ReassignModelRequest,
        actor: &str,
    ) -> Result<ModelReassignment, AppError> {
        let actor = normalize_actor(actor);
        let spec = ReassignModelSpec {
            target: req.target,
            driver: req.driver,
            provider: req.provider,
            model: req.model,
            override_family_rule: req.override_family_rule,
            reason: req.reason,
            actor: actor.to_owned(),
        };
        Ok(self.engine.reassign_model(run_id, spec).await?)
    }

    pub async fn pause_run_as_actor(
        &self,
        run_id: &RunId,
        actor: &str,
    ) -> Result<OkResponse, AppError> {
        self.engine
            .pause_run_as_actor(run_id, normalize_actor(actor))
            .await?;
        Ok(OkResponse::OK)
    }

    pub async fn resume_run_as_actor(
        &self,
        run_id: &RunId,
        actor: &str,
    ) -> Result<OkResponse, AppError> {
        self.engine
            .resume_run_as_actor(run_id, normalize_actor(actor))
            .await?;
        Ok(OkResponse::OK)
    }

    pub async fn cancel_run_as_actor(
        &self,
        run_id: &RunId,
        actor: &str,
    ) -> Result<OkResponse, AppError> {
        self.engine
            .cancel_run_as_actor(run_id, normalize_actor(actor))
            .await?;
        Ok(OkResponse::OK)
    }

    pub async fn steer_run_as_actor(
        &self,
        run_id: &RunId,
        req: SteerRequest,
        actor: &str,
    ) -> Result<OkResponse, AppError> {
        self.engine
            .steer_as_actor(run_id, &req.channel, &req.message, normalize_actor(actor))
            .await?;
        Ok(OkResponse::OK)
    }

    pub async fn retry_ticket_as_actor(
        &self,
        run_id: &RunId,
        ticket_id: &TicketId,
        actor: &str,
    ) -> Result<OkResponse, AppError> {
        self.engine
            .retry_ticket_as_actor(run_id, ticket_id, normalize_actor(actor))
            .await?;
        Ok(OkResponse::OK)
    }

    pub async fn cancel_ticket_as_actor(
        &self,
        run_id: &RunId,
        ticket_id: &TicketId,
        actor: &str,
    ) -> Result<OkResponse, AppError> {
        self.engine
            .cancel_ticket_as_actor(run_id, ticket_id, normalize_actor(actor))
            .await?;
        Ok(OkResponse::OK)
    }

    /// Resolves a decision card under an adapter-authenticated `actor` (`"owner"` or `"agent"`).
    /// Authority is enforced by the scheduler (`check_decision_resolution_authority`).
    pub async fn resolve_decision_as_actor(
        &self,
        run_id: &RunId,
        card_id: &DecisionCardId,
        req: ResolveDecisionRequest,
        actor: &str,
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
            .resolve_decision_as_actor(run_id, card_id, resolution, normalize_actor(actor))
            .await?;
        Ok(OkResponse::OK)
    }
}
