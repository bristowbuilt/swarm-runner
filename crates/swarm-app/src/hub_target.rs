//! `HubMcpTarget`: one Hub API over either transport, a live Hub over HTTP or an in-process
//! `AppService`. `hub-mcp` and the CLI call it without caring which one they got.

use std::sync::Arc;

use swarm_core::controls::{Actor, ModelReassignment};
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

/// Forwards read-only methods directly to the client or the service.
macro_rules! forward_read {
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

/// Forwards actor-scoped control methods to the HTTP client (via `X-Swarm-Actor`) or local service.
macro_rules! forward_control {
    ($(fn $name:ident($($arg:ident: $ty:ty),*) -> $ret:ty;)*) => {
        impl HubMcpTarget {
            $(
                pub async fn $name(&self, $($arg: $ty,)* actor: Actor) -> Result<$ret, AppError> {
                    match self {
                        Self::Http(client) => client.with_actor(actor).$name($($arg),*).await,
                        Self::Local(service) => service.$name($($arg,)* actor).await,
                    }
                }
            )*
        }
    };
}

forward_read! {
    fn health() -> HealthResponse;
    fn list_repos() -> ReposResponse;
    fn list_runs(repo_id: Option<&RepoId>) -> RunsResponse;
    fn run_snapshot(run_id: &RunId) -> RunSnapshotResponse;
    fn inspect_steps(run_id: &RunId, step_id: Option<&str>) -> StepsResponse;
    fn list_decisions(run_id: Option<&RunId>) -> DecisionsResponse;
    fn list_pr_babysitters(repo_id: Option<&RepoId>) -> BabysittersResponse;
    fn doctor(repo_id: Option<&RepoId>, baseline: bool) -> DoctorResponse;
}

forward_control! {
    fn register_repo(req: RegisterRepoRequest) -> HubRepoEntry;
    fn update_repo(id: &RepoId, req: UpdateRepoRequest) -> HubRepoEntry;
    fn delete_repo(id: &RepoId) -> DeletedResponse;
    fn launch_run(req: LaunchRunRequest) -> LaunchRunResponse;
    fn rerun_step(run_id: &RunId, step_id: &str) -> OkResponse;
    fn reassign_model(run_id: &RunId, req: ReassignModelRequest) -> ModelReassignment;
    fn pause_run(run_id: &RunId) -> OkResponse;
    fn resume_run(run_id: &RunId) -> OkResponse;
    fn cancel_run(run_id: &RunId) -> OkResponse;
    fn apply_run(run_id: &RunId) -> ApplyOutcome;
    fn steer_run(run_id: &RunId, req: SteerRequest) -> OkResponse;
    fn retry_ticket(run_id: &RunId, ticket_id: &TicketId) -> OkResponse;
    fn cancel_ticket(run_id: &RunId, ticket_id: &TicketId) -> OkResponse;
    fn resolve_decision(
        run_id: &RunId,
        card_id: &DecisionCardId,
        req: ResolveDecisionRequest
    ) -> OkResponse;
    fn land_pr(run_id: &RunId, req: PrLandRequest) -> PullRequestInfo;
    fn start_pr_babysitter(req: StartBabysitterRequest) -> PrBabysitterRecord;
    fn step_pr_babysitter(id: &str) -> BabysitterStepResponse;
    fn stop_pr_babysitter(id: &str) -> PrBabysitterRecord;
    fn restart_pr_babysitter(id: &str) -> PrBabysitterRecord;
    fn gc(req: GcRequest) -> GcReport;
}
