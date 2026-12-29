//! `HubHttpClient`: the typed client of a running loopback Hub. Its methods mirror
//! `AppService`'s, so the CLI and `hub-mcp` can talk to a live Hub instead of opening the
//! Hub home themselves (which `hub.lock` forbids while a Hub runs). Requests carry the Hub
//! token (`<hub_home>/hub.token`) as a bearer header, never follow redirects and time out
//! after 30s (repair steps and PR landing get longer).

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use reqwest::Method;
use serde::Serialize;
use serde::de::DeserializeOwned;
use swarm_core::controls::{Actor, ModelReassignment};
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

#[path = "client_reload.rs"]
mod reload;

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
    token: Arc<RwLock<Option<String>>>,
    hub_home: Option<PathBuf>,
    actor: Actor,
}

impl std::fmt::Debug for HubHttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let has_token = reload::read_token(&self.token).is_some();
        f.debug_struct("HubHttpClient")
            .field("base", &self.base)
            .field("token", &has_token.then_some("<redacted>"))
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
            token: Arc::new(RwLock::new(None)),
            hub_home: None,
            actor: Actor::Owner,
        })
    }

    /// The same client sending `token` as `Authorization: Bearer`.
    #[must_use]
    pub fn with_token(mut self, token: Option<String>) -> Self {
        self.token = Arc::new(RwLock::new(token));
        self
    }

    /// The same client acting as `actor` (`X-Swarm-Actor: agent` when non-owner).
    #[must_use]
    pub(crate) fn with_actor(&self, actor: Actor) -> Self {
        let mut copy = self.clone();
        copy.actor = actor.external();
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
        let Some(mut client) = Self::connect_scoped(base_url, hub_home).await? else {
            return Ok(None);
        };
        client.hub_home = Some(hub_home.to_path_buf());
        Ok(Some(client.with_token(read_hub_token(hub_home)?)))
    }

    /// Match the Hub home without ever loading the owner bearer.
    pub async fn connect_scoped(base_url: &str, hub_home: &Path) -> Result<Option<Self>, AppError> {
        let client = Self::new(base_url)?;
        match client.probe_health(PROBE_TIMEOUT).await {
            Ok(h) if same_hub_home(&h.hub_home, hub_home) => Ok(Some(client)),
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

    async fn send_once(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<&(impl Serialize + Sync)>,
        token: Option<&str>,
    ) -> Result<reqwest::Response, AppError> {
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
        if let Some(token) = token {
            req = req.bearer_auth(token);
        }
        if !self.actor.is_owner() {
            req = req.header(AGENT_ACTOR_HEADER, "agent");
        }
        if let Some(body) = body {
            req = req.json(body);
        }
        Ok(req.send().await?)
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<&(impl Serialize + Sync)>,
    ) -> Result<T, AppError> {
        let sent_token = reload::read_token(&self.token);
        let resp = self
            .send_once(method.clone(), path, query, body, sent_token.as_deref())
            .await?;
        let resp = if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
            match self.try_reload_token(sent_token.as_deref()).await {
                Some(new_token) => {
                    self.send_once(method, path, query, body, Some(new_token.as_str()))
                        .await?
                }
                None => resp,
            }
        } else {
            resp
        };
        decode(resp).await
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

    async fn get_filtered<T: DeserializeOwned>(
        &self,
        path: &str,
        key: &str,
        val: Option<&str>,
    ) -> Result<T, AppError> {
        let query: Vec<(&str, &str)> = val.map(|v| (key, v)).into_iter().collect();
        self.get(path, &query).await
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
        self.call(Method::PATCH, &format!("/api/repos/{id}"), &[], Some(&req))
            .await
    }

    pub async fn delete_repo(&self, id: &RepoId) -> Result<DeletedResponse, AppError> {
        self.call(
            Method::DELETE,
            &format!("/api/repos/{id}"),
            &[],
            None::<&()>,
        )
        .await
    }

    pub async fn list_runs(&self, repo_id: Option<&RepoId>) -> Result<RunsResponse, AppError> {
        self.get_filtered("/api/runs", "repo_id", repo_id.map(RepoId::as_str))
            .await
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
        self.get_filtered(&format!("/api/runs/{run_id}/steps"), "step_id", step_id)
            .await
    }

    pub async fn rerun_step(&self, run_id: &RunId, step_id: &str) -> Result<OkResponse, AppError> {
        validate_slug(step_id, "step id")?;
        let body = RerunStepRequest { actor: None };
        self.post(&format!("/api/runs/{run_id}/steps/{step_id}/rerun"), &body)
            .await
    }

    pub async fn list_decisions(
        &self,
        run_id: Option<&RunId>,
    ) -> Result<DecisionsResponse, AppError> {
        self.get_filtered("/api/decisions", "run_id", run_id.map(RunId::as_str))
            .await
    }

    pub async fn resolve_decision(
        &self,
        run_id: &RunId,
        card_id: &DecisionCardId,
        req: ResolveDecisionRequest,
    ) -> Result<OkResponse, AppError> {
        self.post(
            &format!("/api/runs/{run_id}/decisions/{card_id}/resolve"),
            &req,
        )
        .await
    }

    pub async fn list_pr_babysitters(
        &self,
        repo_id: Option<&RepoId>,
    ) -> Result<BabysittersResponse, AppError> {
        self.get_filtered(
            "/api/pr-babysitters",
            "repo_id",
            repo_id.map(RepoId::as_str),
        )
        .await
    }

    pub async fn start_pr_babysitter(
        &self,
        req: StartBabysitterRequest,
    ) -> Result<PrBabysitterRecord, AppError> {
        self.post("/api/pr-babysitters", &req).await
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

macro_rules! client_routes {
    (
        run_post: [$(($rfn:ident, $rseg:literal) -> $rret:ty;)*]
        run_body: [$(($bfn:ident, $bseg:literal, $breq:ty) -> $bret:ty;)*]
        ticket_post: [$(($tfn:ident, $tseg:literal);)*]
        sitter_post: [$(($sfn:ident, $sseg:literal) -> $sret:ty;)*]
    ) => {
        impl HubHttpClient {
            $(
                pub async fn $rfn(&self, run_id: &RunId) -> Result<$rret, AppError> {
                    self.post(&format!("/api/runs/{run_id}/{}", $rseg), &()).await
                }
            )*
            $(
                pub async fn $bfn(&self, run_id: &RunId, req: $breq) -> Result<$bret, AppError> {
                    self.post(&format!("/api/runs/{run_id}/{}", $bseg), &req).await
                }
            )*
            $(
                pub async fn $tfn(&self, run_id: &RunId, ticket_id: &TicketId) -> Result<OkResponse, AppError> {
                    self.post(&format!("/api/runs/{run_id}/tickets/{ticket_id}/{}", $tseg), &()).await
                }
            )*
            $(
                pub async fn $sfn(&self, id: &str) -> Result<$sret, AppError> {
                    validate_slug(id, "PR babysitter id")?;
                    self.post(&format!("/api/pr-babysitters/{id}/{}", $sseg), &()).await
                }
            )*
        }
    };
}

client_routes! {
    run_post: [
        (pause_run, "pause") -> OkResponse;
        (resume_run, "resume") -> OkResponse;
        (cancel_run, "cancel") -> OkResponse;
        (apply_run, "apply") -> ApplyOutcome;
    ]
    run_body: [
        (reassign_model, "models/reassign", ReassignModelRequest) -> ModelReassignment;
        (steer_run, "steer", SteerRequest) -> OkResponse;
        (land_pr, "pr-land", PrLandRequest) -> PullRequestInfo;
    ]
    ticket_post: [
        (retry_ticket, "retry");
        (cancel_ticket, "cancel");
    ]
    sitter_post: [
        (step_pr_babysitter, "step") -> BabysitterStepResponse;
        (stop_pr_babysitter, "stop") -> PrBabysitterRecord;
        (restart_pr_babysitter, "restart") -> PrBabysitterRecord;
    ]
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

/// Validates a URL path segment slug (`step_id`, PR babysitter id).
fn validate_slug(value: &str, kind: &str) -> Result<(), AppError> {
    let plain = !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !plain {
        return Err(AppError::InvalidInput(format!("invalid {kind}: '{value}'")));
    }
    Ok(())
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

impl HubHttpClient {
    pub(crate) async fn scoped<T: DeserializeOwned>(
        &self,
        headers: &axum::http::HeaderMap,
        name: &str,
        args: Option<&serde_json::Value>,
    ) -> Result<T, AppError> {
        let url = format!("{}/api/execution/{name}", self.base);
        let req = match args {
            Some(body) => self.http.post(url).json(body),
            None => self.http.get(url),
        };
        Ok(req
            .headers(headers.clone())
            .timeout(if name == "project" {
                LONG_TIMEOUT
            } else {
                REQUEST_TIMEOUT
            })
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }
}
