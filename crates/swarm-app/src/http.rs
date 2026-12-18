//! The loopback HTTP + WebSocket Hub: JSON routes over `AppService`, a `/ws` domain event
//! stream, and the web UI. It only ever binds `127.0.0.1`; a guard rejects requests whose
//! `Host` is not loopback or whose `Origin` is not that same `host:port` (DNS rebinding,
//! cross-site and cross-port forms and sockets), and `/api/*` + `/ws` need the Hub token.

use std::net::Ipv4Addr;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{
    FromRequest, FromRequestParts, OptionalFromRequest, Path, Query, Request, State,
};
use axum::http::header::{CONTENT_TYPE, HOST, ORIGIN};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use serde::de::DeserializeOwned;
use swarm_core::controls::ModelReassignment;
use swarm_core::ids::{DecisionCardId, RepoId, RunId, TicketId};
use swarm_core::ports::DomainEvent;
use swarm_git::{ApplyOutcome, GcReport};
use swarm_github::PullRequestInfo;
use swarm_store::{HubRepoEntry, PrBabysitterRecord};
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;

use crate::auth;
use crate::dto::{
    BabysitterStepResponse, BabysittersResponse, DecisionsResponse, DeletedResponse, DoctorFilter,
    DoctorResponse, ErrorBody, GcRequest, HealthResponse, LaunchRunRequest, LaunchRunResponse,
    OkResponse, PrLandRequest, ReassignModelRequest, RegisterRepoRequest, RepoFilter,
    ReposResponse, RerunStepRequest, ResolveDecisionRequest, RunFilter, RunSnapshotResponse,
    RunsResponse, StartBabysitterRequest, SteerRequest, StepFilter, StepsResponse,
    UpdateRepoRequest,
};
use crate::error::AppError;
use crate::service_facade::AppService;
use crate::ui_assets;

type S = State<Arc<AppService>>;
type R<T> = Result<Json<T>, AppError>;

/// Header set only by the local `hub-mcp` adapter (`HubHttpClient::as_agent`) to narrow an
/// authenticated Hub request down to agent authority. Never widens privilege; self-declared
/// `actor` fields in JSON bodies are ignored.
pub(crate) const AGENT_ACTOR_HEADER: &str = "x-swarm-actor";

fn caller_actor(headers: &HeaderMap) -> &'static str {
    match headers
        .get(AGENT_ACTOR_HEADER)
        .and_then(|v| v.to_str().ok())
    {
        Some("agent") => "agent",
        _ => "owner",
    }
}

/// Every Hub route over `service`, behind the loopback guard.
pub fn build_router(service: Arc<AppService>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/auth", get(auth::auth_get).post(auth::auth_post))
        .route("/api/repos", get(list_repos).post(register_repo))
        .route("/api/repos/{id}", patch(update_repo).delete(delete_repo))
        .route("/api/runs", get(list_runs).post(launch_run))
        .route("/api/runs/{id}/snapshot", get(run_snapshot))
        .route("/api/runs/{id}/steps", get(inspect_steps))
        .route("/api/runs/{id}/steps/{step_id}/rerun", post(rerun_step))
        .route("/api/runs/{id}/models/reassign", post(reassign_model))
        .route("/api/runs/{id}/pause", post(pause_run))
        .route("/api/runs/{id}/resume", post(resume_run))
        .route("/api/runs/{id}/cancel", post(cancel_run))
        .route("/api/runs/{id}/apply", post(apply_run))
        .route("/api/runs/{id}/steer", post(steer_run))
        .route("/api/runs/{id}/pr-land", post(land_pr))
        .route(
            "/api/runs/{id}/tickets/{ticket_id}/retry",
            post(retry_ticket),
        )
        .route(
            "/api/runs/{id}/tickets/{ticket_id}/cancel",
            post(cancel_ticket),
        )
        .route("/api/decisions", get(list_decisions))
        .route(
            "/api/runs/{id}/decisions/{card_id}/resolve",
            post(resolve_decision),
        )
        .route(
            "/api/pr-babysitters",
            get(list_babysitters).post(start_babysitter),
        )
        .route("/api/pr-babysitters/{id}/step", post(step_babysitter))
        .route("/api/pr-babysitters/{id}/stop", post(stop_babysitter))
        .route("/api/pr-babysitters/{id}/restart", post(restart_babysitter))
        .route("/api/gc", post(gc))
        .route("/api/doctor", get(doctor))
        .route("/ws", get(ws))
        .fallback(ui_assets::serve)
        .layer(middleware::from_fn_with_state(
            Arc::clone(&service),
            auth::require_token,
        ))
        .layer(middleware::from_fn(loopback_guard))
        .with_state(service)
}

/// Binds `127.0.0.1:<port>` (`0` picks a free port).
pub async fn bind_loopback(port: u16) -> Result<TcpListener, AppError> {
    Ok(TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?)
}

/// Serves the Hub on `listener`, which must be bound to a loopback address.
pub async fn serve_loopback(
    service: Arc<AppService>,
    listener: TcpListener,
) -> Result<(), AppError> {
    let addr = listener.local_addr()?;
    if !addr.ip().is_loopback() {
        return Err(AppError::InvalidInput(format!(
            "the Hub only serves loopback, not {addr}"
        )));
    }
    axum::serve(listener, build_router(service)).await?;
    Ok(())
}

/// `127.0.0.1`, `localhost` or `[::1]`, with an optional numeric port.
pub(crate) fn is_loopback_authority(authority: &str) -> bool {
    ["127.0.0.1", "localhost", "[::1]"]
        .iter()
        .any(|host| match authority.strip_prefix(host) {
            Some("") => true,
            Some(rest) => rest.strip_prefix(':').is_some_and(|port| {
                (1..=5).contains(&port.len()) && port.bytes().all(|b| b.is_ascii_digit())
            }),
            None => false,
        })
}

/// `host:port`, lowercased, with the default port 80 when none is given.
fn normalize_authority(authority: &str) -> String {
    let lower = authority.to_ascii_lowercase();
    let has_port = lower.rsplit_once(':').is_some_and(|(host, port)| {
        !port.is_empty() && !host.ends_with('[') && !port.contains(']')
    });
    if has_port {
        lower
    } else {
        format!("{lower}:80")
    }
}

/// The `Host` must be loopback; an `Origin`, when sent, must be `http://` + that same
/// authority (so another loopback port, e.g. a dev server, cannot drive the Hub).
fn origin_allowed(headers: &HeaderMap) -> bool {
    let header = |name| {
        headers
            .get(name)
            .map(|v: &axum::http::HeaderValue| v.to_str())
    };
    let host = match header(HOST) {
        None => None,
        Some(Ok(host)) if is_loopback_authority(host) => Some(host),
        Some(_) => return false,
    };
    match header(ORIGIN) {
        None => true,
        Some(Ok(origin)) => origin
            .strip_prefix("http://")
            .zip(host)
            .is_some_and(|(o, h)| normalize_authority(o) == normalize_authority(h)),
        Some(Err(_)) => false,
    }
}

/// Rejects a request with a non-loopback `Host` or a foreign `Origin` with 403.
async fn loopback_guard(req: Request, next: Next) -> Response {
    if origin_allowed(req.headers()) {
        return next.run(req).await;
    }
    let body = ErrorBody {
        error: "the Hub only accepts same-origin loopback requests".to_owned(),
        code: "forbidden".to_owned(),
    };
    (StatusCode::FORBIDDEN, Json(body)).into_response()
}

/// `Json` whose rejection is a uniform `AppError` body.
struct Body<T>(T);

impl<T: DeserializeOwned, St: Send + Sync> FromRequest<St> for Body<T> {
    type Rejection = AppError;

    async fn from_request(req: Request, state: &St) -> Result<Self, Self::Rejection> {
        match <Json<T> as FromRequest<St>>::from_request(req, state).await {
            Ok(Json(value)) => Ok(Self(value)),
            Err(rejection) => Err(AppError::InvalidInput(JsonRejection::body_text(&rejection))),
        }
    }
}

/// An optional body: none without a `Content-Type` and an empty body; anything else must be
/// valid JSON sent as `application/json`.
impl<T: DeserializeOwned, St: Send + Sync> OptionalFromRequest<St> for Body<T> {
    type Rejection = AppError;

    async fn from_request(req: Request, state: &St) -> Result<Option<Self>, Self::Rejection> {
        if req.headers().contains_key(CONTENT_TYPE) {
            return <Self as FromRequest<St>>::from_request(req, state)
                .await
                .map(Some);
        }
        let bytes = Bytes::from_request(req, state)
            .await
            .map_err(|e| AppError::InvalidInput(e.body_text()))?;
        if bytes.iter().all(u8::is_ascii_whitespace) {
            Ok(None)
        } else {
            Err(AppError::InvalidInput(
                "a request body must be sent as application/json".to_owned(),
            ))
        }
    }
}

/// `Query` whose rejection is a uniform `AppError` body.
struct Params<T>(T);

impl<T: DeserializeOwned, St: Send + Sync> FromRequestParts<St> for Params<T> {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &St) -> Result<Self, Self::Rejection> {
        match Query::<T>::from_request_parts(parts, state).await {
            Ok(Query(value)) => Ok(Self(value)),
            Err(rejection) => Err(AppError::InvalidInput(QueryRejection::body_text(
                &rejection,
            ))),
        }
    }
}

fn run(id: &str) -> Result<RunId, AppError> {
    Ok(RunId::parse(id)?)
}

fn repo(id: &str) -> Result<RepoId, AppError> {
    Ok(RepoId::parse(id)?)
}

async fn health(State(s): S) -> R<HealthResponse> {
    Ok(Json(s.health().await?))
}

async fn list_repos(State(s): S) -> R<ReposResponse> {
    Ok(Json(s.list_repos().await?))
}

async fn register_repo(State(s): S, Body(req): Body<RegisterRepoRequest>) -> R<HubRepoEntry> {
    Ok(Json(s.register_repo(req).await?))
}

async fn update_repo(
    State(s): S,
    Path(id): Path<String>,
    Body(req): Body<UpdateRepoRequest>,
) -> R<HubRepoEntry> {
    Ok(Json(s.update_repo(&repo(&id)?, req).await?))
}

async fn delete_repo(State(s): S, Path(id): Path<String>) -> R<DeletedResponse> {
    Ok(Json(s.delete_repo(&repo(&id)?).await?))
}

async fn list_runs(State(s): S, Params(f): Params<RepoFilter>) -> R<RunsResponse> {
    Ok(Json(s.list_runs(f.repo_id.as_ref()).await?))
}

async fn launch_run(State(s): S, Body(req): Body<LaunchRunRequest>) -> R<LaunchRunResponse> {
    Ok(Json(s.launch_run(req).await?))
}

async fn run_snapshot(State(s): S, Path(id): Path<String>) -> R<RunSnapshotResponse> {
    Ok(Json(s.run_snapshot(&run(&id)?).await?))
}

async fn inspect_steps(
    State(s): S,
    Path(id): Path<String>,
    Params(f): Params<StepFilter>,
) -> R<StepsResponse> {
    Ok(Json(
        s.inspect_steps(&run(&id)?, f.step_id.as_deref()).await?,
    ))
}

async fn rerun_step(
    State(s): S,
    headers: HeaderMap,
    Path((id, step_id)): Path<(String, String)>,
    _body: Option<Body<RerunStepRequest>>,
) -> R<OkResponse> {
    let actor = caller_actor(&headers);
    Ok(Json(s.rerun_step(&run(&id)?, &step_id, Some(actor)).await?))
}

async fn reassign_model(
    State(s): S,
    headers: HeaderMap,
    Path(id): Path<String>,
    Body(req): Body<ReassignModelRequest>,
) -> R<ModelReassignment> {
    let actor = caller_actor(&headers);
    Ok(Json(
        s.reassign_model_as_actor(&run(&id)?, req, actor).await?,
    ))
}

async fn pause_run(State(s): S, Path(id): Path<String>) -> R<OkResponse> {
    Ok(Json(s.pause_run(&run(&id)?).await?))
}

async fn resume_run(State(s): S, headers: HeaderMap, Path(id): Path<String>) -> R<OkResponse> {
    Ok(Json(
        s.resume_run_as_actor(&run(&id)?, caller_actor(&headers))
            .await?,
    ))
}

async fn cancel_run(State(s): S, headers: HeaderMap, Path(id): Path<String>) -> R<OkResponse> {
    Ok(Json(
        s.cancel_run_as_actor(&run(&id)?, caller_actor(&headers))
            .await?,
    ))
}

async fn apply_run(State(s): S, Path(id): Path<String>) -> R<ApplyOutcome> {
    Ok(Json(s.apply_run(&run(&id)?).await?))
}

async fn steer_run(
    State(s): S,
    Path(id): Path<String>,
    Body(req): Body<SteerRequest>,
) -> R<OkResponse> {
    Ok(Json(s.steer_run(&run(&id)?, req).await?))
}

async fn land_pr(
    State(s): S,
    Path(id): Path<String>,
    body: Option<Body<PrLandRequest>>,
) -> R<PullRequestInfo> {
    // The body is optional: an empty POST lands a ready (non-draft) PR.
    let req = body.map(|Body(req)| req).unwrap_or_default();
    Ok(Json(s.land_pr(&run(&id)?, req).await?))
}

async fn retry_ticket(
    State(s): S,
    headers: HeaderMap,
    Path((id, ticket)): Path<(String, String)>,
) -> R<OkResponse> {
    let ticket = TicketId::parse(&ticket)?;
    Ok(Json(
        s.retry_ticket_as_actor(&run(&id)?, &ticket, caller_actor(&headers))
            .await?,
    ))
}

async fn cancel_ticket(
    State(s): S,
    headers: HeaderMap,
    Path((id, ticket)): Path<(String, String)>,
) -> R<OkResponse> {
    let ticket = TicketId::parse(&ticket)?;
    Ok(Json(
        s.cancel_ticket_as_actor(&run(&id)?, &ticket, caller_actor(&headers))
            .await?,
    ))
}

async fn list_decisions(State(s): S, Params(f): Params<RunFilter>) -> R<DecisionsResponse> {
    Ok(Json(s.list_decisions(f.run_id.as_ref()).await?))
}

async fn resolve_decision(
    State(s): S,
    headers: HeaderMap,
    Path((id, card)): Path<(String, String)>,
    Body(req): Body<ResolveDecisionRequest>,
) -> R<OkResponse> {
    let card = DecisionCardId::parse(&card)?;
    Ok(Json(
        s.resolve_decision_as_actor(&run(&id)?, &card, req, caller_actor(&headers))
            .await?,
    ))
}

async fn list_babysitters(State(s): S, Params(f): Params<RepoFilter>) -> R<BabysittersResponse> {
    Ok(Json(s.list_pr_babysitters(f.repo_id.as_ref()).await?))
}

async fn start_babysitter(
    State(s): S,
    Body(req): Body<StartBabysitterRequest>,
) -> R<PrBabysitterRecord> {
    Ok(Json(s.start_pr_babysitter(req).await?))
}

async fn step_babysitter(State(s): S, Path(id): Path<String>) -> R<BabysitterStepResponse> {
    Ok(Json(s.step_pr_babysitter(&id).await?))
}

async fn stop_babysitter(State(s): S, Path(id): Path<String>) -> R<PrBabysitterRecord> {
    Ok(Json(s.stop_pr_babysitter(&id).await?))
}

async fn restart_babysitter(State(s): S, Path(id): Path<String>) -> R<PrBabysitterRecord> {
    Ok(Json(s.restart_pr_babysitter(&id).await?))
}

async fn gc(State(s): S, Body(req): Body<GcRequest>) -> R<GcReport> {
    Ok(Json(s.gc(req).await?))
}

async fn doctor(State(s): S, Params(f): Params<DoctorFilter>) -> R<DoctorResponse> {
    Ok(Json(s.doctor(f.repo_id.as_ref(), f.baseline).await?))
}

/// Upgrades to a socket that receives every domain event as one JSON text frame.
async fn ws(State(s): S, upgrade: WebSocketUpgrade) -> Response {
    let events = s.subscribe_events();
    upgrade.on_upgrade(move |socket| stream_events(socket, events))
}

async fn stream_events(mut socket: WebSocket, mut events: broadcast::Receiver<DomainEvent>) {
    loop {
        tokio::select! {
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                Some(Ok(_)) => {}
            },
            event = events.recv() => match event {
                Ok(event) => {
                    let text = match serde_json::to_string(&event) {
                        Ok(text) => text,
                        Err(err) => {
                            tracing::warn!(%err, "cannot encode domain event");
                            continue;
                        }
                    };
                    if socket.send(Message::Text(text.into())).await.is_err() {
                        return;
                    }
                }
                Err(RecvError::Lagged(missed)) => {
                    // Clients refetch everything on this marker instead of missing changes.
                    tracing::warn!(missed, "websocket subscriber lagged");
                    let lagged = Message::Text(r#"{"event":"lagged"}"#.into());
                    if socket.send(lagged).await.is_err() {
                        return;
                    }
                }
                Err(RecvError::Closed) => return,
            },
        }
    }
}
