//! Runtime handler-control operations on `AppService`: step re-runs and model reassignment.

use swarm_core::controls::ModelReassignment;
use swarm_core::ids::RunId;
use swarm_engine::ReassignModelSpec;

use crate::dto::{OkResponse, ReassignModelRequest};
use crate::error::AppError;
use crate::service_facade::AppService;

impl AppService {
    /// Re-runs one recorded step (`proof-N` or `turn-N`) of `run_id`.
    pub async fn rerun_step(
        &self,
        run_id: &RunId,
        step_id: &str,
        actor: Option<&str>,
    ) -> Result<OkResponse, AppError> {
        let actor = actor
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .unwrap_or("owner");
        self.engine.rerun_step(run_id, step_id, actor).await?;
        Ok(OkResponse::OK)
    }

    /// Reassigns a role or named member's model for the rest of `run_id`.
    pub async fn reassign_model(
        &self,
        run_id: &RunId,
        req: ReassignModelRequest,
    ) -> Result<ModelReassignment, AppError> {
        let actor = req
            .actor
            .as_deref()
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .unwrap_or("owner")
            .to_owned();
        let spec = ReassignModelSpec {
            target: req.target,
            driver: req.driver,
            provider: req.provider,
            model: req.model,
            override_family_rule: req.override_family_rule,
            reason: req.reason,
            actor,
        };
        Ok(self.engine.reassign_model(run_id, spec).await?)
    }
}
