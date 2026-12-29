//! Runtime handler-control operations on `AppService`: launch, pause/resume/cancel/steer,
//! step re-runs, ticket controls, model reassignment, and decision resolution under an [`Actor`].

use swarm_core::controls::{Actor, ModelReassignment};
use swarm_core::ids::{DecisionCardId, RunId, TicketId};
use swarm_engine::rigour_floor::{OrdinaryFloorRequest, resolve_ordinary_floor};
use swarm_engine::{DecisionResolution, ReassignModelSpec};

use crate::dto::{
    LaunchRunRequest, LaunchRunResponse, OkResponse, ReassignModelRequest, ResolveDecisionRequest,
    SteerRequest,
};
use crate::error::AppError;
use crate::service_facade::AppService;
use crate::service_ops::launch_spec;

/// Repository administration and direct application remain owner operations.
pub(crate) fn require_owner_outside_live_run(actor: Actor, action: &str) -> Result<(), AppError> {
    if actor.is_owner() {
        return Ok(());
    }
    Err(AppError::Conflict(format!(
        "{action} is owner-only (changes repository, GitHub, or Hub state outside a live run): \
         an agent cannot perform it; run it from the Hub UI or local CLI"
    )))
}

pub(crate) fn require_publisher(actor: Actor, action: &str) -> Result<(), AppError> {
    if actor == Actor::ProjectAgent {
        return Ok(());
    }
    require_owner_outside_live_run(actor, action)
}

macro_rules! forward_ok {
    ($($fn_name:ident($($arg:ident: $arg_ty:ty),*);)*) => {
        $(
            pub async fn $fn_name(&self, run_id: &RunId, $($arg: $arg_ty,)* actor: Actor) -> Result<OkResponse, AppError> {
                self.check_run_actor(run_id, actor).await?;
                self.engine.$fn_name(run_id, $($arg,)* actor.external()).await?;
                Ok(OkResponse::OK)
            }
        )*
    };
}

impl AppService {
    /// Launches a run under `actor`. Agents cannot raise or remove the owner's configured
    /// `max_cost_usd` ceiling.
    pub async fn launch_run(
        &self,
        req: LaunchRunRequest,
        actor: Actor,
    ) -> Result<LaunchRunResponse, AppError> {
        let spec = launch_spec(req)?;
        self.check_repo_actor(&spec.repo_id, actor)?;
        let actor = actor.external();
        if actor == Actor::Agent {
            let repo = self.repo(&spec.repo_id).await?;
            let repo_path = std::path::Path::new(&repo.path);
            let base_sha = swarm_git::tree::rev_parse_head(repo_path).await?;
            resolve_ordinary_floor(OrdinaryFloorRequest {
                hub_home: &self.engine.options().hub_home,
                repo_path,
                repo_id: &spec.repo_id,
                base_sha: &base_sha,
                requested: spec.rigour,
            })
            .await?;
        }
        let run_id = self.engine.launch_run(spec, actor).await?;
        self.finish_launch(run_id).await
    }

    forward_ok! {
        rerun_step(step_id: &str);
        pause_run();
        resume_run();
        cancel_run();
        retry_ticket(ticket_id: &TicketId);
        cancel_ticket(ticket_id: &TicketId);
    }

    /// Reassigns a role or named member's model under an adapter-authenticated `actor`,
    /// ignoring any self-declared actor in the request body.
    pub async fn reassign_model(
        &self,
        run_id: &RunId,
        req: ReassignModelRequest,
        actor: Actor,
    ) -> Result<ModelReassignment, AppError> {
        self.check_run_actor(run_id, actor).await?;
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

    pub async fn steer_run(
        &self,
        run_id: &RunId,
        req: SteerRequest,
        actor: Actor,
    ) -> Result<OkResponse, AppError> {
        self.check_run_actor(run_id, actor).await?;
        self.engine
            .steer(run_id, &req.channel, &req.message, actor.external())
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
        self.check_run_actor(run_id, actor).await?;
        let actor = if actor == Actor::ProjectAgent {
            actor
        } else {
            actor.external()
        };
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
            .resolve_decision(run_id, card_id, resolution, actor)
            .await?;
        Ok(OkResponse::OK)
    }
}
