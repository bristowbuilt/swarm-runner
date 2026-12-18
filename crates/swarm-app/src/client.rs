//! `HubHttpClient`: the typed client of a running loopback Hub. Its methods mirror
//! `AppService`'s, so the CLI and `hub-mcp` can talk to a live Hub instead of opening the
//! Hub home themselves (which `hub.lock` forbids while a Hub runs). Requests carry the Hub
//! token (`<hub_home>/hub.token`) as a bearer header, never follow redirects and time out
//! after 30s (repair steps and PR landing get longer).

use std::path::Path;
use std::time::Duration;

use reqwest::Method;
use serde::Serialize;
use serde::de::DeserializeOwned;
use swarm_core::controls::ModelReassignment;
use swarm_core::ids::{DecisionCardId, RepoId, RunId, TicketId};
use swarm_git::{ApplyOutcome, GcReport};
use swarm_github::PullRequestInfo;
use swarm_store::{HubRepoEntry, PrBabysitterRecord};

use crate::auth::read_hub_token;
use crate::dto::{
    BabysitterStepResponse, BabysittersResponse, DecisionsResponse, DeletedResponse,
    DoctorResponse, ErrorBody, GcRequest, HUB_SERVICE, HealthResponse, LaunchRunRequest,
    LaunchRunResponse, OkResponse, PrLandRequest, ReassignModelRequest, RegisterRepoRequest,
    ReposResponse, RerunStepRequest, ResolveDecisionRequest, RunSnapshotResponse, RunsResponse,
    StartBabysitterRequest, SteerRequest, StepsResponse, UpdateRepoRequest,
};
use crate::error::AppError;
use crate::http_guards::{AGENT_ACTOR_HEADER, is_loopback_authority};

/// How long `connect` waits for `GET /health`.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// Default per-request timeout.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Requests that may run git pushes, `gh` and a repair agent turn.
const LONG_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// A client of the Hub at a loopback base URL (`http://127.0.0.1:<port>`).
#[derive(Clone)]
pub struct HubHttpClient {
    base: String,
    http: reqwest::Client,
    token: Option<String>,
    agent: bool,
}

impl std::fmt::Debug for HubHttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HubHttpClient")
            .field("base", &self.base)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .finish_non_exhaustive()
    }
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
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(PROBE_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .build()?;
        Ok(Self {
            base: base.to_owned(),
            http,
            token: None,
            agent: false,
        })
    }

    /// The same client sending `token` as `Authorization: Bearer`.
    #[must_use]
    pub fn with_token(mut self, token: Option<String>) -> Self {
        self.token = token;
        self
    }

    /// The same client narrowed to agent authority (`X-Swarm-Actor: agent`) for `hub-mcp`.
    #[must_use]
    pub(crate) fn as_agent(&self) -> Self {
        let mut copy = self.clone();
        copy.agent = true;
        copy
    }

    /// A client of `base_url` when a Hub answers there; `Ok(None)` when nothing does.
    pub async fn connect(base_url: &str) -> Result<Option<Self>, AppError> {
        Self::connect_with_token(base_url, None).await
    }

    /// [`Self::connect`] with a Hub token.
    pub async fn connect_with_token(
        base_url: &str,
        token: Option<String>,
    ) -> Result<Option<Self>, AppError> {
        let client = Self::new(base_url)?.with_token(token);
        Ok(client
            .probe_health(PROBE_TIMEOUT)
            .await
            .ok()
            .map(|_| client))
    }

    /// A client of the Hub of `hub_home` at `base_url`, carrying its `hub.token`. `Ok(None)`
    /// when no healthy Hub answers or it serves another Hub home: the token is read and sent
    /// only after `/health` (which needs none) reports this `hub_home`.
    pub async fn connect_for_home(
        base_url: &str,
        hub_home: &Path,
    ) -> Result<Option<Self>, AppError> {
        let client = Self::new(base_url)?;
        match client.probe_health(PROBE_TIMEOUT).await {
            Ok(health) if same_hub_home(&health.hub_home, hub_home) => {
                Ok(Some(client.with_token(read_hub_token(hub_home)?)))
            }
            _ => Ok(None),
        }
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
        let long = path.ends_with("/pr-land")
            || path.ends_with("/step")
            || (path == "/api/doctor"
                && query.iter().any(|(k, v)| *k == "baseline" && *v == "true"));
        let mut req = self
            .http
            .request(method, format!("{}{path}", self.base))
            .query(query);
        if long {
            req = req.timeout(LONG_TIMEOUT);
        }
        if let Some(token) = &self.token {
            req = req.bearer_auth(token);
        }
        if self.agent {
            req = req.header(AGENT_ACTOR_HEADER, "agent");
        }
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

    pub async fn inspect_steps(
        &self,
        run_id: &RunId,
        step_id: Option<&str>,
    ) -> Result<StepsResponse, AppError> {
        let query: Vec<(&str, &str)> = step_id.map(|id| ("step_id", id)).into_iter().collect();
        self.get(&format!("/api/runs/{run_id}/steps"), &query).await
    }

    pub async fn rerun_step(
        &self,
        run_id: &RunId,
        step_id: &str,
        actor: Option<&str>,
    ) -> Result<OkResponse, AppError> {
        let clean = !step_id.is_empty()
            && step_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        if !clean {
            return Err(AppError::InvalidInput(format!(
                "invalid step id: '{step_id}'"
            )));
        }
        let body = RerunStepRequest {
            actor: actor.map(str::to_owned),
        };
        self.post(&format!("/api/runs/{run_id}/steps/{step_id}/rerun"), &body)
            .await
    }

    pub async fn reassign_model(
        &self,
        run_id: &RunId,
        req: ReassignModelRequest,
    ) -> Result<ModelReassignment, AppError> {
        self.post(&format!("/api/runs/{run_id}/models/reassign"), &req)
            .await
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

    pub async fn doctor(
        &self,
        repo_id: Option<&RepoId>,
        baseline: bool,
    ) -> Result<DoctorResponse, AppError> {
        let mut query: Vec<(&str, &str)> = repo_id
            .map(|id| ("repo_id", id.as_str()))
            .into_iter()
            .collect();
        if baseline {
            query.push(("baseline", "true"));
        }
        self.get("/api/doctor", &query).await
    }
}

/// Whether the `hub_home` a Hub reports on `/health` is `expected` (canonical paths when
/// both resolve, else the plain strings).
pub fn same_hub_home(reported: &str, expected: &Path) -> bool {
    let reported = Path::new(reported);
    match (
        std::fs::canonicalize(reported),
        std::fs::canonicalize(expected),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => reported == expected,
    }
}

/// Whether a healthy swarm-runner Hub of `hub_home` answers at `base_url`.
pub async fn hub_serves_home(base_url: &str, hub_home: &Path) -> bool {
    match HubHttpClient::new(base_url) {
        Ok(client) => client
            .probe_health(PROBE_TIMEOUT)
            .await
            .is_ok_and(|h| same_hub_home(&h.hub_home, hub_home)),
        Err(_) => false,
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
