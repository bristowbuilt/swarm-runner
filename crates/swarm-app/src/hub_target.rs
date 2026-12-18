//! `HubMcpTarget`: one Hub API over either transport, a live Hub over HTTP or an in-process
//! `AppService`. `hub-mcp` and the CLI call it without caring which one they got.

use std::sync::Arc;

use swarm_core::controls::ModelReassignment;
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

impl HubMcpTarget {
    /// [`Self::launch_run`] for an agent (`hub-mcp`): agents inherit the owner's configured
    /// `max_cost_usd` ceiling and may only tighten it, never raise or remove it.
    pub async fn launch_run_as_agent(
        &self,
        req: LaunchRunRequest,
    ) -> Result<LaunchRunResponse, AppError> {
        match self {
            Self::Http(client) => client.as_agent().launch_run(req).await,
            Self::Local(service) => service.launch_run_as_actor(req, "agent").await,
        }
    }

    /// [`Self::pause_run`] for an agent (`hub-mcp`): records an agent pause only on an unpaused
    /// run with no pending card or owner pause.
    pub async fn pause_run_as_agent(&self, run_id: &RunId) -> Result<OkResponse, AppError> {
        match self {
            Self::Http(client) => client.as_agent().pause_run(run_id).await,
            Self::Local(service) => service.pause_run_as_actor(run_id, "agent").await,
        }
    }

    /// [`Self::steer_run`] for an agent (`hub-mcp`): stamps board messages as `"agent"` and is
    /// refused while any decision card is pending or the owner has paused the run.
    pub async fn steer_run_as_agent(
        &self,
        run_id: &RunId,
        req: SteerRequest,
    ) -> Result<OkResponse, AppError> {
        match self {
            Self::Http(client) => client.as_agent().steer_run(run_id, req).await,
            Self::Local(service) => service.steer_run_as_actor(run_id, req, "agent").await,
        }
    }

    /// [`Self::resolve_decision`] for an agent (`hub-mcp`): authority rules are enforced by
    /// `AppService::resolve_decision_as_actor` (over HTTP via `X-Swarm-Actor: agent`).
    pub async fn resolve_decision_as_agent(
        &self,
        run_id: &RunId,
        card_id: &DecisionCardId,
        req: ResolveDecisionRequest,
    ) -> Result<OkResponse, AppError> {
        match self {
            Self::Http(client) => {
                client
                    .as_agent()
                    .resolve_decision(run_id, card_id, req)
                    .await
            }
            Self::Local(service) => {
                service
                    .resolve_decision_as_actor(run_id, card_id, req, "agent")
                    .await
            }
        }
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

    /// [`Self::resume_run`] for an agent (`hub-mcp`): lifts an agent-requested pause; lifting an
    /// owner pause or resolving a pending decision card is owner-only.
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

    /// [`Self::register_repo`] for an agent (`hub-mcp`): refused by the app-layer owner-only rule.
    pub async fn register_repo_as_agent(
        &self,
        req: RegisterRepoRequest,
    ) -> Result<HubRepoEntry, AppError> {
        match self {
            Self::Http(client) => client.as_agent().register_repo(req).await,
            Self::Local(service) => service.register_repo_as_actor(req, "agent").await,
        }
    }

    /// [`Self::apply_run`] for an agent (`hub-mcp`): refused by the app-layer owner-only rule.
    pub async fn apply_run_as_agent(&self, run_id: &RunId) -> Result<ApplyOutcome, AppError> {
        match self {
            Self::Http(client) => client.as_agent().apply_run(run_id).await,
            Self::Local(service) => service.apply_run_as_actor(run_id, "agent").await,
        }
    }

    /// [`Self::land_pr`] for an agent (`hub-mcp`): refused by the app-layer owner-only rule.
    pub async fn land_pr_as_agent(
        &self,
        run_id: &RunId,
        req: PrLandRequest,
    ) -> Result<PullRequestInfo, AppError> {
        match self {
            Self::Http(client) => client.as_agent().land_pr(run_id, req).await,
            Self::Local(service) => service.land_pr_as_actor(run_id, req, "agent").await,
        }
    }

    /// [`Self::start_pr_babysitter`] for an agent (`hub-mcp`): refused by the app-layer owner-only rule.
    pub async fn start_pr_babysitter_as_agent(
        &self,
        req: StartBabysitterRequest,
    ) -> Result<PrBabysitterRecord, AppError> {
        match self {
            Self::Http(client) => client.as_agent().start_pr_babysitter(req).await,
            Self::Local(service) => service.start_pr_babysitter_as_actor(req, "agent").await,
        }
    }

    /// [`Self::step_pr_babysitter`] for an agent (`hub-mcp`): refused by the app-layer owner-only rule.
    pub async fn step_pr_babysitter_as_agent(
        &self,
        id: &str,
    ) -> Result<BabysitterStepResponse, AppError> {
        match self {
            Self::Http(client) => client.as_agent().step_pr_babysitter(id).await,
            Self::Local(service) => service.step_pr_babysitter_as_actor(id, "agent").await,
        }
    }

    /// [`Self::stop_pr_babysitter`] for an agent (`hub-mcp`): refused by the app-layer owner-only rule.
    pub async fn stop_pr_babysitter_as_agent(
        &self,
        id: &str,
    ) -> Result<PrBabysitterRecord, AppError> {
        match self {
            Self::Http(client) => client.as_agent().stop_pr_babysitter(id).await,
            Self::Local(service) => service.stop_pr_babysitter_as_actor(id, "agent").await,
        }
    }

    /// [`Self::gc`] for an agent (`hub-mcp`): refused by the app-layer owner-only rule.
    pub async fn gc_as_agent(&self, req: GcRequest) -> Result<GcReport, AppError> {
        match self {
            Self::Http(client) => client.as_agent().gc(req).await,
            Self::Local(service) => service.gc_as_actor(req, "agent").await,
        }
    }
}
