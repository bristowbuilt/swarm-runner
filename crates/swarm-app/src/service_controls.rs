//! Runtime handler-control operations on `AppService`: step re-runs and model reassignment.

use swarm_core::baseline::is_baseline_proceed_choice;
use swarm_core::controls::{EnvironmentFaultChoice, ModelReassignment};
use swarm_core::gates::DecisionKind;
use swarm_core::ids::{DecisionCardId, RunId, TicketId};
use swarm_engine::ReassignModelSpec;

use crate::dto::{OkResponse, ReassignModelRequest, ResolveDecisionRequest};
use crate::error::AppError;
use crate::service_facade::AppService;

/// Cards that only the human owner may approve or resolve past.
const fn is_owner_only_card(kind: DecisionKind) -> bool {
    matches!(
        kind,
        DecisionKind::GateOverride
            | DecisionKind::CouncilEscalation
            | DecisionKind::EnvironmentFault
    )
}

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
        let actor = match actor.trim() {
            "agent" => "agent",
            _ => "owner",
        };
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

    pub async fn resume_run_as_actor(
        &self,
        run_id: &RunId,
        actor: &str,
    ) -> Result<OkResponse, AppError> {
        self.engine.resume_run_as_actor(run_id, actor).await?;
        Ok(OkResponse::OK)
    }

    pub async fn cancel_run_as_actor(
        &self,
        run_id: &RunId,
        actor: &str,
    ) -> Result<OkResponse, AppError> {
        self.engine.cancel_run_as_actor(run_id, actor).await?;
        Ok(OkResponse::OK)
    }

    pub async fn retry_ticket_as_actor(
        &self,
        run_id: &RunId,
        ticket_id: &TicketId,
        actor: &str,
    ) -> Result<OkResponse, AppError> {
        self.engine
            .retry_ticket_as_actor(run_id, ticket_id, actor)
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
            .cancel_ticket_as_actor(run_id, ticket_id, actor)
            .await?;
        Ok(OkResponse::OK)
    }

    /// Resolves a decision card under an adapter-authenticated `actor` (`"owner"` or `"agent"`).
    /// Agents may reject a card and approve a `BudgetPause`, but never approve `GateOverride`,
    /// `CouncilEscalation`, or `EnvironmentFault` (including halt and `baseline_red` cards), and
    /// never waive a check, override a family rule, proceed past a red baseline, or drop a judge.
    pub async fn resolve_decision_as_actor(
        &self,
        run_id: &RunId,
        card_id: &DecisionCardId,
        req: ResolveDecisionRequest,
        actor: &str,
    ) -> Result<OkResponse, AppError> {
        if actor == "agent" {
            if req
                .reassign
                .as_ref()
                .is_some_and(|r| r.override_family_rule)
            {
                return Err(AppError::Conflict(
                    "overriding cross-family model rules is owner-only; the owner must approve it \
                     in the Hub UI or local CLI, never through MCP"
                        .to_owned(),
                ));
            }
            if is_baseline_proceed_choice(req.choice.as_deref()) {
                return Err(AppError::Conflict(
                    "proceeding past a red baseline is owner-only; the owner must approve it in \
                     the Hub UI or local CLI, never through MCP"
                        .to_owned(),
                ));
            }
            if req.drop_judge.is_some()
                || matches!(
                    EnvironmentFaultChoice::parse(
                        req.choice.as_deref(),
                        req.reassign.is_some(),
                        req.drop_judge.is_some(),
                    ),
                    Ok(EnvironmentFaultChoice::Waive | EnvironmentFaultChoice::ProceedWithoutJudge)
                )
            {
                return Err(AppError::Conflict(
                    "waiving a check or proceeding without a blind judge is owner-only; the owner \
                     must approve it in the Hub UI or local CLI, never through MCP"
                        .to_owned(),
                ));
            }
            if req.approved {
                let cards = self.list_decisions(Some(run_id)).await?.decisions;
                let card = cards
                    .iter()
                    .find(|d| d.card.id == *card_id)
                    .ok_or_else(|| AppError::NotFound(format!("decision card '{card_id}'")))?;
                if is_owner_only_card(card.card.kind) {
                    return Err(AppError::Conflict(format!(
                        "decision card '{card_id}' is an owner gate decision: approve it as a \
                         human in the Hub UI or with the local `swarm-runner decisions approve`, \
                         never through MCP"
                    )));
                }
            }
        }
        self.resolve_decision(run_id, card_id, req).await
    }
}
