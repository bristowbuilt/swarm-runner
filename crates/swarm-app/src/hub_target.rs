//! `HubMcpTarget`: one Hub API over either transport, a live Hub over HTTP or an in-process
//! `AppService`. `hub-mcp` and the CLI call it without caring which one they got.

use std::sync::Arc;

use swarm_core::gates::DecisionKind;
use swarm_core::ids::{DecisionCardId, RepoId, RunId, TicketId};
use swarm_git::{ApplyOutcome, GcReport};
use swarm_github::PullRequestInfo;
use swarm_store::{HubRepoEntry, PrBabysitterRecord};

use crate::client::HubHttpClient;
use crate::dto::{
    BabysitterStepResponse, BabysittersResponse, DecisionsResponse, DeletedResponse,
    DoctorResponse, GcRequest, HealthResponse, LaunchRunRequest, LaunchRunResponse, OkResponse,
    PrLandRequest, RegisterRepoRequest, ReposResponse, ResolveDecisionRequest, RunSnapshotResponse,
    RunsResponse, StartBabysitterRequest, SteerRequest, StepsResponse, UpdateRepoRequest,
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
    /// [`Self::resolve_decision`] for an agent (`hub-mcp`): it may reject any card and
    /// approve a budget pause, but never approve a gate override, a council escalation or an
    /// environment fault (only the owner can say the machine is fixed).
    pub async fn resolve_decision_as_agent(
        &self,
        run_id: &RunId,
        card_id: &DecisionCardId,
        req: ResolveDecisionRequest,
    ) -> Result<OkResponse, AppError> {
        if req.approved {
            let cards = self.list_decisions(Some(run_id)).await?.decisions;
            let card = cards
                .iter()
                .find(|d| d.card.id == *card_id)
                .ok_or_else(|| AppError::NotFound(format!("decision card '{card_id}'")))?;
            if matches!(
                card.card.kind,
                DecisionKind::GateOverride
                    | DecisionKind::CouncilEscalation
                    | DecisionKind::EnvironmentFault
            ) {
                return Err(AppError::Conflict(format!(
                    "decision card '{card_id}' is an owner gate decision: approve it as a human \
                     in the Hub UI or with the local `swarm-runner decisions approve`, never \
                     through MCP"
                )));
            }
        }
        self.resolve_decision(run_id, card_id, req).await
    }
}
