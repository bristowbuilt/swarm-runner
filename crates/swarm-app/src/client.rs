//! `HubHttpClient`: the typed client of a running loopback Hub. Its methods mirror
//! `AppService`'s, so the CLI and `hub-mcp` can talk to a live Hub instead of opening the
//! Hub home themselves (which `hub.lock` forbids while a Hub runs).

use std::time::Duration;

use reqwest::Method;
use serde::Serialize;
use serde::de::DeserializeOwned;
use swarm_core::ids::{DecisionCardId, RepoId, RunId, TicketId};
use swarm_git::{ApplyOutcome, GcReport};
use swarm_github::PullRequestInfo;
use swarm_store::{HubRepoEntry, PrBabysitterRecord};

use crate::dto::{
    BabysitterStepResponse, BabysittersResponse, DecisionsResponse, DeletedResponse,
    DoctorResponse, ErrorBody, GcRequest, HUB_SERVICE, HealthResponse, LaunchRunRequest,
    LaunchRunResponse, OkResponse, PrLandRequest, RegisterRepoRequest, ReposResponse,
    ResolveDecisionRequest, RunSnapshotResponse, RunsResponse, StartBabysitterRequest,
    SteerRequest, UpdateRepoRequest,
};
use crate::error::AppError;
use crate::http::is_loopback_authority;

/// How long `connect` waits for `GET /health`.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// A client of the Hub at a loopback base URL (`http://127.0.0.1:<port>`).
#[derive(Debug, Clone)]
pub struct HubHttpClient {
    base: String,
    http: reqwest::Client,
}

impl HubHttpClient {
    /// Fails unless `base_url` is `http://` on `127.0.0.1`, `localhost` or `[::1]`.
    pub fn new(base_url: &str) -> Result<Self, AppError> {
        let base = base_url.trim().trim_end_matches('/');
        if !base
            .strip_prefix("http://")
            .is_some_and(is_loopback_authority)
        {
            return Err(AppError::InvalidInput(format!(
                "hub URL must be a loopback http URL such as http://127.0.0.1:7742, not '{base_url}'"
            )));
        }
        let http = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(PROBE_TIMEOUT)
            .build()?;
        Ok(Self {
            base: base.to_owned(),
            http,
        })
    }

    /// A client of `base_url` when a Hub answers there; `Ok(None)` when nothing does.
    pub async fn connect(base_url: &str) -> Result<Option<Self>, AppError> {
        let client = Self::new(base_url)?;
        Ok(client
            .probe_health(PROBE_TIMEOUT)
            .await
            .ok()
            .map(|_| client))
    }

    pub fn base_url(&self) -> &str {
        &self.base
    }

    /// `GET /health` within `timeout`; fails unless a swarm-runner Hub answered healthy.
    pub async fn probe_health(&self, timeout: Duration) -> Result<HealthResponse, AppError> {
        let resp = self
            .http
            .get(format!("{}/health", self.base))
            .timeout(timeout)
            .send()
            .await?;
        let health: HealthResponse = decode(resp).await?;
        if !health.ok || health.service != HUB_SERVICE {
            return Err(AppError::Unavailable(format!(
                "{} is not a healthy swarm-runner Hub",
                self.base
            )));
        }
        Ok(health)
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<&(impl Serialize + Sync)>,
    ) -> Result<T, AppError> {
        let mut req = self
            .http
            .request(method, format!("{}{path}", self.base))
            .query(query);
        if let Some(body) = body {
            req = req.json(body);
        }
        decode(req.send().await?).await
    }

    async fn get<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<T, AppError> {
        self.call(Method::GET, path, query, None::<&()>).await
    }

    async fn post<T: DeserializeOwned>(
        &self,
        path: &str,
        body: &(impl Serialize + Sync),
    ) -> Result<T, AppError> {
        self.call(Method::POST, path, &[], Some(body)).await
    }

    pub async fn health(&self) -> Result<HealthResponse, AppError> {
        self.get("/health", &[]).await
    }

    pub async fn list_repos(&self) -> Result<ReposResponse, AppError> {
        self.get("/api/repos", &[]).await
    }

    pub async fn register_repo(&self, req: RegisterRepoRequest) -> Result<HubRepoEntry, AppError> {
        self.post("/api/repos", &req).await
    }

    pub async fn update_repo(
        &self,
        id: &RepoId,
        req: UpdateRepoRequest,
    ) -> Result<HubRepoEntry, AppError> {
        let path = format!("/api/repos/{id}");
        self.call(Method::PATCH, &path, &[], Some(&req)).await
    }

    pub async fn delete_repo(&self, id: &RepoId) -> Result<DeletedResponse, AppError> {
        let path = format!("/api/repos/{id}");
        self.call(Method::DELETE, &path, &[], None::<&()>).await
    }

    pub async fn list_runs(&self, repo_id: Option<&RepoId>) -> Result<RunsResponse, AppError> {
        let query: Vec<(&str, &str)> = repo_id
            .map(|id| ("repo_id", id.as_str()))
            .into_iter()
            .collect();
        self.get("/api/runs", &query).await
    }

    pub async fn launch_run(&self, req: LaunchRunRequest) -> Result<LaunchRunResponse, AppError> {
        self.post("/api/runs", &req).await
    }

    pub async fn run_snapshot(&self, run_id: &RunId) -> Result<RunSnapshotResponse, AppError> {
        self.get(&format!("/api/runs/{run_id}/snapshot"), &[]).await
    }

    pub async fn pause_run(&self, run_id: &RunId) -> Result<OkResponse, AppError> {
        self.post(&format!("/api/runs/{run_id}/pause"), &()).await
    }

    pub async fn resume_run(&self, run_id: &RunId) -> Result<OkResponse, AppError> {
        self.post(&format!("/api/runs/{run_id}/resume"), &()).await
    }

    pub async fn cancel_run(&self, run_id: &RunId) -> Result<OkResponse, AppError> {
        self.post(&format!("/api/runs/{run_id}/cancel"), &()).await
    }

    pub async fn apply_run(&self, run_id: &RunId) -> Result<ApplyOutcome, AppError> {
        self.post(&format!("/api/runs/{run_id}/apply"), &()).await
    }

    pub async fn steer_run(
        &self,
        run_id: &RunId,
        req: SteerRequest,
    ) -> Result<OkResponse, AppError> {
        self.post(&format!("/api/runs/{run_id}/steer"), &req).await
    }

    pub async fn retry_ticket(
        &self,
        run_id: &RunId,
        ticket_id: &TicketId,
    ) -> Result<OkResponse, AppError> {
        let path = format!("/api/runs/{run_id}/tickets/{ticket_id}/retry");
        self.post(&path, &()).await
    }

    pub async fn cancel_ticket(
        &self,
        run_id: &RunId,
        ticket_id: &TicketId,
    ) -> Result<OkResponse, AppError> {
        let path = format!("/api/runs/{run_id}/tickets/{ticket_id}/cancel");
        self.post(&path, &()).await
    }

    pub async fn list_decisions(
        &self,
        run_id: Option<&RunId>,
    ) -> Result<DecisionsResponse, AppError> {
        let query: Vec<(&str, &str)> = run_id
            .map(|id| ("run_id", id.as_str()))
            .into_iter()
            .collect();
        self.get("/api/decisions", &query).await
    }

    pub async fn resolve_decision(
        &self,
        run_id: &RunId,
        card_id: &DecisionCardId,
        req: ResolveDecisionRequest,
    ) -> Result<OkResponse, AppError> {
        let path = format!("/api/runs/{run_id}/decisions/{card_id}/resolve");
        self.post(&path, &req).await
    }

    pub async fn land_pr(
        &self,
        run_id: &RunId,
        req: PrLandRequest,
    ) -> Result<PullRequestInfo, AppError> {
        self.post(&format!("/api/runs/{run_id}/pr-land"), &req)
            .await
    }

    pub async fn list_pr_babysitters(
        &self,
        repo_id: Option<&RepoId>,
    ) -> Result<BabysittersResponse, AppError> {
        let query: Vec<(&str, &str)> = repo_id
            .map(|id| ("repo_id", id.as_str()))
            .into_iter()
            .collect();
        self.get("/api/pr-babysitters", &query).await
    }

    pub async fn start_pr_babysitter(
        &self,
        req: StartBabysitterRequest,
    ) -> Result<PrBabysitterRecord, AppError> {
        self.post("/api/pr-babysitters", &req).await
    }

    pub async fn step_pr_babysitter(&self, id: &str) -> Result<BabysitterStepResponse, AppError> {
        self.post(&babysitter_path(id, "step")?, &()).await
    }

    pub async fn stop_pr_babysitter(&self, id: &str) -> Result<PrBabysitterRecord, AppError> {
        self.post(&babysitter_path(id, "stop")?, &()).await
    }

    pub async fn restart_pr_babysitter(&self, id: &str) -> Result<PrBabysitterRecord, AppError> {
        self.post(&babysitter_path(id, "restart")?, &()).await
    }

    pub async fn gc(&self, req: GcRequest) -> Result<GcReport, AppError> {
        self.post("/api/gc", &req).await
    }

    pub async fn doctor(&self, repo_id: Option<&RepoId>) -> Result<DoctorResponse, AppError> {
        let query: Vec<(&str, &str)> = repo_id
            .map(|id| ("repo_id", id.as_str()))
            .into_iter()
            .collect();
        self.get("/api/doctor", &query).await
    }
}

/// Babysitter ids (`<repo-id>-pr-<n>`) go into the URL path, so they must be plain slugs.
fn babysitter_path(id: &str, action: &str) -> Result<String, AppError> {
    let plain = !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !plain {
        return Err(AppError::InvalidInput(format!(
            "invalid PR babysitter id: '{id}'"
        )));
    }
    Ok(format!("/api/pr-babysitters/{id}/{action}"))
}

async fn decode<T: DeserializeOwned>(resp: reqwest::Response) -> Result<T, AppError> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp.json::<T>().await?);
    }
    let text = resp.text().await?;
    Err(match serde_json::from_str::<ErrorBody>(&text) {
        Ok(body) => AppError::from_wire(&body.code, &body.error),
        Err(_) => AppError::Http(format!("{status}: {text}")),
    })
}
