//! `HubMcpTarget`: one Hub API over either transport, a live Hub over HTTP or an in-process
//! `AppService`. `hub-mcp` and the CLI call it without caring which one they got.

use std::sync::Arc;

use swarm_core::baseline::is_baseline_proceed_choice;
use swarm_core::controls::{EnvironmentFaultChoice, ModelReassignment};
use swarm_core::gates::DecisionKind;
use swarm_core::ids::{DecisionCardId, RepoId, RunId, TicketId};
use swarm_git::{ApplyOutcome, GcReport};
use swarm_github::PullRequestInfo;
use swarm_store::{HubRepoEntry, PrBabysitterRecord};

use crate::client::HubHttpClient;
use crate::dto::{
    BabysitterStepResponse, BabysittersResponse, DecisionsResponse, DeletedResponse,
    DoctorResponse, GcRequest, HealthResponse, LaunchRunRequest, LaunchRunResponse, OkResponse,
    PrLandRequest, ReassignModelRequest, RegisterRepoRequest, ReposResponse,
    ResolveDecisionRequest, RunSnapshotResponse, RunsResponse, StartBabysitterRequest,
    SteerRequest, StepsResponse, UpdateRepoRequest,
};
use crate::error::AppError;
use crate::service_facade::AppService;

/// Where Hub calls go. Neither transport offers the CLI-only gate override.
#[derive(Debug, Clone)]
pub enum HubMcpTarget {
    /// A running Hub (it holds `hub.lock`).
    Http(HubHttpClient),
    /// This process owns the Hub home.
    Local(Arc<AppService>),
}

/// Forwards each method to the same-named method of the client or the service.
macro_rules! forward {
    ($(fn $name:ident($($arg:ident: $ty:ty),*) -> $ret:ty;)*) => {
        impl HubMcpTarget {
            $(
                pub async fn $name(&self, $($arg: $ty),*) -> Result<$ret, AppError> {
                    match self {
                        Self::Http(client) => client.$name($($arg),*).await,
                        Self::Local(service) => service.$name($($arg),*).await,
                    }
                }
            )*
        }
    };
}

forward! {
    fn health() -> HealthResponse;
    fn list_repos() -> ReposResponse;
    fn register_repo(req: RegisterRepoRequest) -> HubRepoEntry;
    fn update_repo(id: &RepoId, req: UpdateRepoRequest) -> HubRepoEntry;
    fn delete_repo(id: &RepoId) -> DeletedResponse;
    fn list_runs(repo_id: Option<&RepoId>) -> RunsResponse;
    fn launch_run(req: LaunchRunRequest) -> LaunchRunResponse;
    fn run_snapshot(run_id: &RunId) -> RunSnapshotResponse;
    fn inspect_steps(run_id: &RunId, step_id: Option<&str>) -> StepsResponse;
    fn rerun_step(run_id: &RunId, step_id: &str, actor: Option<&str>) -> OkResponse;
    fn reassign_model(run_id: &RunId, req: ReassignModelRequest) -> ModelReassignment;
    fn pause_run(run_id: &RunId) -> OkResponse;
    fn resume_run(run_id: &RunId) -> OkResponse;
    fn cancel_run(run_id: &RunId) -> OkResponse;
    fn apply_run(run_id: &RunId) -> ApplyOutcome;
    fn steer_run(run_id: &RunId, req: SteerRequest) -> OkResponse;
    fn retry_ticket(run_id: &RunId, ticket_id: &TicketId) -> OkResponse;
    fn cancel_ticket(run_id: &RunId, ticket_id: &TicketId) -> OkResponse;
    fn list_decisions(run_id: Option<&RunId>) -> DecisionsResponse;
    fn resolve_decision(
        run_id: &RunId,
        card_id: &DecisionCardId,
        req: ResolveDecisionRequest
    ) -> OkResponse;
    fn land_pr(run_id: &RunId, req: PrLandRequest) -> PullRequestInfo;
    fn list_pr_babysitters(repo_id: Option<&RepoId>) -> BabysittersResponse;
    fn start_pr_babysitter(req: StartBabysitterRequest) -> PrBabysitterRecord;
    fn step_pr_babysitter(id: &str) -> BabysitterStepResponse;
    fn stop_pr_babysitter(id: &str) -> PrBabysitterRecord;
    fn restart_pr_babysitter(id: &str) -> PrBabysitterRecord;
    fn gc(req: GcRequest) -> GcReport;
    fn doctor(repo_id: Option<&RepoId>, baseline: bool) -> DoctorResponse;
}

/// Cards that only the human owner may approve or resolve past.
const fn is_owner_only_card(kind: DecisionKind) -> bool {
    matches!(
        kind,
        DecisionKind::GateOverride
            | DecisionKind::CouncilEscalation
            | DecisionKind::EnvironmentFault
    )
}

impl HubMcpTarget {
    /// [`Self::resolve_decision`] for an agent (`hub-mcp`): it may reject any card and
    /// approve a budget pause, but never approve a gate override, a council escalation or an
    /// environment fault, and never waive a check, override a family rule, or drop a judge.
    pub async fn resolve_decision_as_agent(
        &self,
        run_id: &RunId,
        card_id: &DecisionCardId,
        req: ResolveDecisionRequest,
    ) -> Result<OkResponse, AppError> {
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
                    "decision card '{card_id}' is an owner gate decision: approve it as a human \
                     in the Hub UI or with the local `swarm-runner decisions approve`, never \
                     through MCP"
                )));
            }
        }
        self.resolve_decision(run_id, card_id, req).await
    }

    /// [`Self::rerun_step`] for an agent (`hub-mcp`): authority and open-card rules are enforced
    /// by the scheduler under actor `"agent"`.
    pub async fn rerun_step_as_agent(
        &self,
        run_id: &RunId,
        step_id: &str,
    ) -> Result<OkResponse, AppError> {
        match self {
            Self::Http(client) => client.as_agent().rerun_step(run_id, step_id, None).await,
            Self::Local(service) => service.rerun_step(run_id, step_id, Some("agent")).await,
        }
    }

    /// [`Self::reassign_model`] for an agent (`hub-mcp`): authority, family-rule, and open-card
    /// rules are enforced by the scheduler under actor `"agent"`.
    pub async fn reassign_model_as_agent(
        &self,
        run_id: &RunId,
        req: ReassignModelRequest,
    ) -> Result<ModelReassignment, AppError> {
        match self {
            Self::Http(client) => client.as_agent().reassign_model(run_id, req).await,
            Self::Local(service) => service.reassign_model_as_actor(run_id, req, "agent").await,
        }
    }

    /// [`Self::resume_run`] for an agent (`hub-mcp`): always refused because lifting an owner
    /// pause or halted run is owner-only.
    pub async fn resume_run_as_agent(&self, run_id: &RunId) -> Result<OkResponse, AppError> {
        match self {
            Self::Http(client) => client.as_agent().resume_run(run_id).await,
            Self::Local(service) => service.resume_run_as_actor(run_id, "agent").await,
        }
    }

    /// [`Self::cancel_run`] for an agent (`hub-mcp`): refused while any owner card or owner
    /// pause is active.
    pub async fn cancel_run_as_agent(&self, run_id: &RunId) -> Result<OkResponse, AppError> {
        match self {
            Self::Http(client) => client.as_agent().cancel_run(run_id).await,
            Self::Local(service) => service.cancel_run_as_actor(run_id, "agent").await,
        }
    }

    /// [`Self::retry_ticket`] for an agent (`hub-mcp`): refused while any owner card or owner
    /// pause is active.
    pub async fn retry_ticket_as_agent(
        &self,
        run_id: &RunId,
        ticket_id: &TicketId,
    ) -> Result<OkResponse, AppError> {
        match self {
            Self::Http(client) => client.as_agent().retry_ticket(run_id, ticket_id).await,
            Self::Local(service) => {
                service
                    .retry_ticket_as_actor(run_id, ticket_id, "agent")
                    .await
            }
        }
    }

    /// [`Self::cancel_ticket`] for an agent (`hub-mcp`): refused while any owner card or owner
    /// pause is active.
    pub async fn cancel_ticket_as_agent(
        &self,
        run_id: &RunId,
        ticket_id: &TicketId,
    ) -> Result<OkResponse, AppError> {
        match self {
            Self::Http(client) => client.as_agent().cancel_ticket(run_id, ticket_id).await,
            Self::Local(service) => {
                service
                    .cancel_ticket_as_actor(run_id, ticket_id, "agent")
                    .await
            }
        }
    }
}
