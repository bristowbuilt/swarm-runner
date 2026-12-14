#[path = "hub_web_blueprints.rs"]
mod hub_web_blueprints;
#[path = "hub_web_escalations.rs"]
mod hub_web_escalations;
#[path = "hub_web_mechanic.rs"]
mod hub_web_mechanic;

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::{path::PathBuf, sync::Arc, time::Duration};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{any, delete, get, post, put};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;
use tower::ServiceExt;

use crate::adapters::advisor_mcp::advisor_mcp_handler;
use crate::adapters::config::{ConfigError, ModelsConfig, load_or_detect_project_config};
use crate::adapters::drivers::TurnExecutor;
use crate::adapters::hub::{HubError, IncomingAttachment, ProviderSmokeTestRequest, SwarmHub};
use crate::adapters::hub_integrations::build_integrations_router;
use crate::adapters::impact::run_impact_scan;
use crate::adapters::mcp::build_mcp_router;
use crate::adapters::platform::user_home_dir;
use crate::adapters::remote_auth::{RemoteAuthError, now_epoch_secs};
use crate::adapters::secrets::{SecretsError, load_secret_env_map};
use crate::adapters::ui_override::{hub_page_route, ui_dir_from_env};
use crate::adapters::update::UpdateChecker;
use crate::adapters::{hub_github, hub_linear, hub_pr_babysit, hub_system};
use crate::core::advisor::InterviewAnswer;
use crate::core::error::CoreError;
use crate::core::jev::LaunchOverrides;
use crate::core::remote_auth::{
    DEFAULT_SESSION_MAX_AGE_SECS, RemoteAuthDecision, authorize_remote_request,
    build_session_cookie_header, is_loopback_ip,
};
use crate::core::secrets::redact_text_with_secrets;
use crate::core::service::expand_home_tilde;
use crate::core::types::{ProofTier, WorkflowMode};
use crate::core::update::UpdateCheckResult;
use hub_web_escalations::build_escalation_router;

pub const HUB_HTML: &str = include_str!(concat!(env!("OUT_DIR"), "/hub.html"));
const MAX_ADVISOR_MESSAGE_BODY_BYTES: usize = 150 * 1024 * 1024;

/// Optional request extension for in-process `oneshot` tests to supply a deterministic peer IP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerIpOverride(pub IpAddr);

pub fn build_hub_router<E: TurnExecutor + 'static>(hub: Arc<SwarmHub<E>>) -> Router {
    let updater = Arc::new(UpdateChecker::from_env(env!("CARGO_PKG_VERSION")));
    build_hub_router_with_updater(hub, updater)
}

pub fn build_hub_router_with_updater<E: TurnExecutor + 'static>(
    hub: Arc<SwarmHub<E>>,
    updater: Arc<UpdateChecker>,
) -> Router {
    let main_router = Router::new()
        .route("/", hub_page_route(ui_dir_from_env(), HUB_HTML))
        .route("/pair", get(pair_get_handler::<E>))
        .route("/api/pair", post(pair_post_handler::<E>))
        .route("/ws", get(ws_handler::<E>))
        .route("/api/repos", get(list_repos::<E>).post(add_repo::<E>))
        .route("/api/board", get(list_board_cards::<E>))
        .route("/api/providers", get(get_providers::<E>))
        .route("/api/providers/test", post(test_provider_model::<E>))
        .route("/api/providers/{id}/login", post(login_provider::<E>))
        .route(
            "/api/settings/models",
            get(get_models_settings::<E>).put(put_models_settings::<E>),
        )
        .route(
            "/api/settings/secrets",
            get(get_secrets_settings::<E>).put(put_secret_setting::<E>),
        )
        .route(
            "/api/settings/secrets/{key}",
            delete(delete_secret_setting::<E>),
        )
        .route(
            "/api/settings/remote",
            get(get_remote_settings::<E>).put(put_remote_settings::<E>),
        )
        .route("/api/repos/{repo_id}", delete(remove_repo::<E>))
        .route("/api/repos/{repo_id}/state", get(repo_state::<E>))
        .route("/api/repos/{repo_id}/diff", get(repo_diff::<E>))
        .route(
            "/api/repos/{repo_id}/advisor/message",
            post(advisor_message::<E>).layer(DefaultBodyLimit::max(MAX_ADVISOR_MESSAGE_BODY_BYTES)),
        )
        .route(
            "/api/repos/{repo_id}/advisor/attachments/{attachment_id}",
            get(get_advisor_attachment::<E>),
        )
        .route(
            "/api/repos/{repo_id}/advisor/new-session",
            post(advisor_new_session::<E>),
        )
        .route(
            "/api/repos/{repo_id}/interviews/{card_id}/submit",
            post(submit_interview::<E>),
        )
        .route(
            "/api/repos/{repo_id}/interviews/{card_id}/dismiss",
            post(dismiss_interview::<E>),
        )
        .route(
            "/api/repos/{repo_id}/briefs/launch-group",
            post(launch_brief_group::<E>),
        )
        .route(
            "/api/repos/{repo_id}/briefs/{brief_id}",
            put(update_brief::<E>),
        )
        .route(
            "/api/repos/{repo_id}/briefs/{brief_id}/revise",
            post(revise_brief::<E>),
        )
        .route(
            "/api/repos/{repo_id}/briefs/{brief_id}/launch",
            post(hub_web_mechanic::launch_brief::<E>),
        )
        .route(
            "/api/repos/{repo_id}/briefs/{brief_id}/dismiss",
            post(dismiss_brief::<E>),
        )
        .route("/api/repos/{repo_id}/swarm/stop", post(stop_swarm::<E>))
        .route("/api/repos/{repo_id}/swarm/steer", post(steer_swarm::<E>))
        .merge(run_routes::<E>())
        .route(
            "/api/repos/{repo_id}/memory",
            get(get_memory::<E>).put(put_memory::<E>),
        )
        .route("/advisor-mcp/{repo_id}", post(advisor_mcp_handler::<E>))
        .route("/runs/{repo_id}/{run_id}", any(proxy_run_root::<E>))
        .route("/runs/{repo_id}/{run_id}/", any(proxy_run_root::<E>))
        .route("/runs/{repo_id}/{run_id}/{*rest}", any(proxy_run_sub::<E>))
        .with_state(Arc::clone(&hub));

    let update_rt = Router::new()
        .route("/api/update-check", get(get_update_check))
        .with_state(updater);
    spawn_startup_babysit_resume(&hub);
    merge_feature_routers(main_router, &hub)
        .merge(update_rt)
        .layer(middleware::from_fn_with_state(
            hub,
            remote_auth_and_host_guard::<E>,
        ))
}

fn merge_feature_routers<E: TurnExecutor + 'static>(
    router: Router,
    hub: &Arc<SwarmHub<E>>,
) -> Router {
    router
        .merge(build_escalation_router(Arc::clone(hub)))
        .merge(hub_web_mechanic::build_mechanic_router(Arc::clone(hub)))
        .merge(hub_web_blueprints::build_blueprints_router(Arc::clone(hub)))
        .merge(build_integrations_router(Arc::clone(hub)))
        .merge(hub_github::build_github_router(Arc::clone(hub)))
        .merge(hub_pr_babysit::build_pr_babysit_router(Arc::clone(hub)))
        .merge(hub_linear::build_linear_router(Arc::clone(hub)))
        .merge(hub_system::build_system_router(Arc::clone(hub)))
}

fn spawn_startup_babysit_resume<E: TurnExecutor + 'static>(hub: &Arc<SwarmHub<E>>) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let resume_hub = Arc::clone(hub);
        handle.spawn(async move {
            if let Err(err) =
                crate::adapters::hub::lifecycle::pr_babysit::resume_active_pr_babysitters(
                    &resume_hub,
                )
                .await
            {
                tracing::warn!(%err, "failed to resume active PR babysitters on Hub startup");
            }
        });
    }
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1"
}

fn is_loopback_authority(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let Some((inner, after)) = rest.split_once(']') else {
            return false;
        };
        if inner != "::1" {
            return false;
        }
        return match after {
            "" => true,
            port_part => port_part
                .strip_prefix(':')
                .is_some_and(|p| p.parse::<u16>().is_ok()),
        };
    }
    match trimmed.split_once(':') {
        Some((host, port)) => is_loopback_host(host) && port.parse::<u16>().is_ok(),
        None => is_loopback_host(trimmed),
    }
}

fn parse_origin_authority(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let uri = trimmed.parse::<Uri>().ok()?;
    let scheme = uri.scheme_str()?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    Some(uri.authority()?.as_str().to_owned())
}

fn is_loopback_origin(raw: &str) -> bool {
    parse_origin_authority(raw).is_some_and(|auth| is_loopback_authority(&auth))
}

pub fn check_loopback_host_and_origin(headers: &HeaderMap) -> Option<Response> {
    for host_val in headers.get_all(header::HOST) {
        let Ok(raw) = host_val.to_str() else {
            return Some((StatusCode::FORBIDDEN, "forbidden host").into_response());
        };
        if !is_loopback_authority(raw) {
            return Some((StatusCode::FORBIDDEN, "forbidden host").into_response());
        }
    }
    for origin_val in headers.get_all(header::ORIGIN) {
        let Ok(raw) = origin_val.to_str() else {
            return Some((StatusCode::FORBIDDEN, "forbidden origin").into_response());
        };
        if !is_loopback_origin(raw) {
            return Some((StatusCode::FORBIDDEN, "forbidden origin").into_response());
        }
    }
    None
}

fn check_remote_host_and_origin(headers: &HeaderMap) -> Option<Response> {
    let mut primary_host: Option<&str> = None;
    for host_val in headers.get_all(header::HOST) {
        let Ok(raw) = host_val.to_str() else {
            return Some((StatusCode::FORBIDDEN, "forbidden host").into_response());
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
            return Some((StatusCode::FORBIDDEN, "forbidden host").into_response());
        }
        primary_host.get_or_insert(trimmed);
    }
    for origin_val in headers.get_all(header::ORIGIN) {
        let Ok(raw) = origin_val.to_str() else {
            return Some((StatusCode::FORBIDDEN, "forbidden origin").into_response());
        };
        let Some(origin_auth) = parse_origin_authority(raw) else {
            return Some((StatusCode::FORBIDDEN, "forbidden origin").into_response());
        };
        let same_as_host = primary_host.is_some_and(|h| origin_auth.eq_ignore_ascii_case(h));
        if !same_as_host && !is_loopback_authority(&origin_auth) {
            return Some((StatusCode::FORBIDDEN, "forbidden origin").into_response());
        }
    }
    None
}

/// Exact matcher for scoped-bearer-token MCP RPC endpoints whose handlers
/// enforce their own per-repo / per-member bearer authentication.
fn is_scoped_mcp_route(method: &Method, path: &str) -> bool {
    if *method != Method::POST {
        return false;
    }
    let clean = path.split('?').next().unwrap_or(path);
    let mut segs = clean.split('/').filter(|s| !s.is_empty());
    match (
        segs.next(),
        segs.next(),
        segs.next(),
        segs.next(),
        segs.next(),
    ) {
        (Some("advisor-mcp"), Some(repo), None, None, None) => repo != "." && repo != "..",
        (Some("challenger-mcp"), Some(repo), Some(bp), None, None) => {
            repo != "." && repo != ".." && bp != "." && bp != ".."
        }
        (Some("runs"), Some(repo), Some(run), Some("mcp"), None) => {
            repo != "." && repo != ".." && run != "." && run != ".."
        }
        _ => false,
    }
}

fn unauthorized_response() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Bearer realm=\"swarm-runner\""),
        )],
        Json(json!({
            "error": "unauthorized",
            "pairing_required": true
        })),
    )
        .into_response()
}

fn extract_real_peer_ip(req: &Request) -> Option<String> {
    if let Some(override_ip) = req.extensions().get::<PeerIpOverride>() {
        return Some(override_ip.0.to_string());
    }
    if let Some(connect_info) = req.extensions().get::<ConnectInfo<SocketAddr>>() {
        return Some(connect_info.0.ip().to_string());
    }
    None
}

async fn remote_auth_and_host_guard<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    req: Request,
    next: Next,
) -> Response {
    let remote_cfg = match hub.remote_config() {
        Ok(cfg) => cfg,
        Err(err) => {
            tracing::error!(%err, "failed to load remote auth config; failing closed");
            return unauthorized_response();
        }
    };

    // Strictly derive peer IP from the real TCP socket (or explicit test extension) —
    // NEVER trust spoofable `Host` or `X-Forwarded-For` headers.
    let real_peer_ip = extract_real_peer_ip(&req);

    if !remote_cfg.enabled {
        // Even when remote access is disabled (e.g. toggled off or remote.json removed while
        // still listening on 0.0.0.0), reject any non-loopback peer fail-closed BEFORE trusting
        // the spoofable `Host` header.
        if let Some(peer_ip) = real_peer_ip.as_deref() {
            if !is_loopback_ip(peer_ip) {
                return (
                    StatusCode::FORBIDDEN,
                    "remote access is disabled; loopback peer required",
                )
                    .into_response();
            }
        }
        if let Some(rejection) = check_loopback_host_and_origin(req.headers()) {
            return rejection;
        }
        return next.run(req).await;
    }

    if let Some(rejection) = check_remote_host_and_origin(req.headers()) {
        return rejection;
    }

    let path_and_query = req
        .uri()
        .path_and_query()
        .map_or_else(|| req.uri().path(), axum::http::uri::PathAndQuery::as_str);

    if is_scoped_mcp_route(req.method(), path_and_query) {
        return next.run(req).await;
    }

    // Fail-closed when remote mode is enabled and no socket peer address is attached.
    let peer_ip = real_peer_ip.unwrap_or_else(|| {
        tracing::error!(
            path = %path_and_query,
            "remote auth guard missing ConnectInfo<SocketAddr>; serve router via into_make_service_with_connect_info::<SocketAddr>() (failing closed)"
        );
        String::new()
    });
    let cookie_header = req
        .headers()
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok());
    let auth_header = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());

    match authorize_remote_request(
        &peer_ip,
        true,
        cookie_header,
        auth_header,
        &remote_cfg.secret,
        path_and_query,
        now_epoch_secs(),
        DEFAULT_SESSION_MAX_AGE_SECS,
    ) {
        RemoteAuthDecision::AllowLoopback
        | RemoteAuthDecision::AllowPublicRoute
        | RemoteAuthDecision::AllowAuthenticated => next.run(req).await,
        RemoteAuthDecision::DenyUnauthorized => unauthorized_response(),
    }
}

fn is_request_https(headers: &HeaderMap, uri: &Uri) -> bool {
    if uri
        .scheme_str()
        .is_some_and(|s| s.eq_ignore_ascii_case("https"))
    {
        return true;
    }
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|proto| {
            proto
                .split(',')
                .next()
                .is_some_and(|first| first.trim().eq_ignore_ascii_case("https"))
        })
}

#[derive(Deserialize)]
struct PairPostReq {
    token: String,
}

async fn pair_post_handler<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    headers: HeaderMap,
    uri: Uri,
    Json(body): Json<PairPostReq>,
) -> Response {
    match hub.redeem_pairing_token(&body.token) {
        Ok(Some(session_token)) => {
            let secure = is_request_https(&headers, &uri);
            let cookie =
                build_session_cookie_header(&session_token, secure, DEFAULT_SESSION_MAX_AGE_SECS);
            let Ok(cookie_val) = HeaderValue::from_str(&cookie) else {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            };
            (
                StatusCode::OK,
                [(header::SET_COOKIE, cookie_val)],
                Json(json!({ "paired": true })),
            )
                .into_response()
        }
        Ok(None) => (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "paired": false,
                "error": "invalid, expired, or already-used pairing token"
            })),
        )
            .into_response(),
        Err(err) => hub_err_response(&err),
    }
}

#[derive(Deserialize)]
struct PairGetQuery {
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    code: Option<String>,
}

async fn pair_get_handler<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    headers: HeaderMap,
    uri: Uri,
    Query(query): Query<PairGetQuery>,
) -> Response {
    let raw_token = query.token.or(query.code).unwrap_or_default();
    match hub.redeem_pairing_token(&raw_token) {
        Ok(Some(session_token)) => {
            let secure = is_request_https(&headers, &uri);
            let cookie =
                build_session_cookie_header(&session_token, secure, DEFAULT_SESSION_MAX_AGE_SECS);
            let Ok(cookie_val) = HeaderValue::from_str(&cookie) else {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            };
            (
                StatusCode::SEE_OTHER,
                [
                    (header::SET_COOKIE, cookie_val),
                    (header::LOCATION, HeaderValue::from_static("/")),
                ],
            )
                .into_response()
        }
        Ok(None) => (
            StatusCode::UNAUTHORIZED,
            Html(
                "<!doctype html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>Pairing Failed</title><style>body{margin:0;min-height:100vh;display:grid;place-items:center;background:#070709;color:#fff;font:14px/1.5 ui-sans-serif,system-ui,sans-serif;padding:24px}.card{max-width:420px;background:#131318;border:1px solid rgba(255,255,255,.14);border-radius:16px;padding:22px}code{font-family:ui-monospace,monospace;background:#0b0b0f;padding:2px 6px;border-radius:6px}a{color:#8da2ff}</style></head><body><div class=\"card\"><h2>Pairing Link Invalid or Expired</h2><p>This one-time pairing token is invalid, expired, or has already been used.</p><p>Run <code>swarm-runner pair</code> on your host machine or generate a fresh link in Settings, then <a href=\"/\">return to Swarm Hub</a>.</p></div></body></html>",
            ),
        )
            .into_response(),
        Err(err) => hub_err_response(&err),
    }
}

async fn get_remote_settings<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
) -> Response {
    match hub.get_remote_settings() {
        Ok(view) => Json(view).into_response(),
        Err(err) => hub_err_response(&err),
    }
}

#[derive(Deserialize)]
struct PutRemoteSettingsReq {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    bind_addr: Option<String>,
    #[serde(default)]
    generate_pair_token: bool,
    #[serde(default)]
    ttl_secs: Option<u64>,
}

async fn put_remote_settings<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Json(body): Json<PutRemoteSettingsReq>,
) -> Response {
    match hub.update_remote_settings(
        body.enabled,
        body.bind_addr.as_deref(),
        body.generate_pair_token,
        body.ttl_secs,
    ) {
        Ok(resp) => Json(resp).into_response(),
        Err(err) => hub_err_response(&err),
    }
}

fn hub_err_response(err: &HubError) -> Response {
    let status = match err {
        HubError::RepoNotFound(_)
        | HubError::ProviderNotFound(_)
        | HubError::RunNotFound(_)
        | HubError::CardNotFound(_)
        | HubError::BriefNotFound(_)
        | HubError::AttachmentNotFound(_)
        | HubError::EscalationNotFound(_)
        | HubError::BlueprintNotFound(_) => StatusCode::NOT_FOUND,
        HubError::SwarmAlreadyActive(_)
        | HubError::AdvisorBusy(_)
        | HubError::BlueprintBusy(_)
        | HubError::SelfUpdateConflict(_)
        | HubError::BatchAddConflict(_) => StatusCode::CONFLICT,
        HubError::Core(_)
        | HubError::BatchAddInvalid(_)
        | HubError::SelfUpdateInvalid(_)
        | HubError::InvalidPath(_)
        | HubError::Json(_)
        | HubError::Secrets(SecretsError::Core(_))
        | HubError::RemoteAuth(RemoteAuthError::InvalidBindAddr(_))
        | HubError::Config(ConfigError::Invalid { .. } | ConfigError::Parse { .. }) => {
            StatusCode::BAD_REQUEST
        }
        HubError::Broker(_)
        | HubError::Sql(_)
        | HubError::Io(_)
        | HubError::Secrets(
            SecretsError::Io { .. } | SecretsError::Parse { .. } | SecretsError::Serialize { .. },
        )
        | HubError::RemoteAuth(
            RemoteAuthError::Io { .. }
            | RemoteAuthError::Parse { .. }
            | RemoteAuthError::Serialize { .. },
        )
        | HubError::Config(
            ConfigError::Read { .. } | ConfigError::Write { .. } | ConfigError::Serialize { .. },
        ) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, err.to_string()).into_response()
}

fn json_or_err<T: serde::Serialize>(res: Result<T, HubError>) -> Response {
    match res {
        Ok(val) => Json(val).into_response(),
        Err(err) => hub_err_response(&err),
    }
}

async fn ws_handler<E: TurnExecutor + 'static>(
    ws: WebSocketUpgrade,
    State(hub): State<Arc<SwarmHub<E>>>,
) -> Response {
    ws.on_upgrade(move |socket| ws_stream(socket, hub))
}

async fn ws_stream<E: TurnExecutor + 'static>(mut socket: WebSocket, hub: Arc<SwarmHub<E>>) {
    const PING_INTERVAL: Duration = Duration::from_secs(20);
    const PONG_TIMEOUT: Duration = Duration::from_secs(60);

    let mut rx = hub.subscribe_events();
    let mut heartbeat = tokio::time::interval(PING_INTERVAL);
    heartbeat.tick().await;
    let mut last_alive = tokio::time::Instant::now();

    loop {
        tokio::select! {
            _ = heartbeat.tick() => {
                if last_alive.elapsed() > PONG_TIMEOUT {
                    break;
                }
                if socket.send(Message::Ping(axum::body::Bytes::from_static(b"hb"))).await.is_err() {
                    break;
                }
            }
            ev = rx.recv() => match ev {
                Ok(ev) => {
                    if let Ok(encoded) = serde_json::to_string(&ev) {
                        if socket.send(Message::Text(encoded.into())).await.is_err() {
                            break;
                        }
                    }
                }
                Err(RecvError::Lagged(_)) => {
                    let hint = json!({ "type": "repos_updated" }).to_string();
                    if socket.send(Message::Text(hint.into())).await.is_err() {
                        break;
                    }
                }
                Err(RecvError::Closed) => break,
            },
            msg = socket.recv() => match msg {
                Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                Some(Ok(Message::Pong(_) | Message::Text(_) | Message::Binary(_))) => {
                    last_alive = tokio::time::Instant::now();
                }
                Some(Ok(Message::Ping(payload))) => {
                    last_alive = tokio::time::Instant::now();
                    if socket.send(Message::Pong(payload)).await.is_err() {
                        break;
                    }
                }
            }
        }
    }
}

async fn list_repos<E: TurnExecutor + 'static>(State(hub): State<Arc<SwarmHub<E>>>) -> Response {
    match hub.list_repos() {
        Ok(repos) => Json(json!({ "repos": repos })).into_response(),
        Err(err) => hub_err_response(&err),
    }
}

async fn list_board_cards<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
) -> Response {
    match hub.list_board_cards() {
        Ok(cards) => Json(json!({ "cards": cards })).into_response(),
        Err(err) => hub_err_response(&err),
    }
}

async fn get_providers<E: TurnExecutor + 'static>(State(hub): State<Arc<SwarmHub<E>>>) -> Response {
    Json(hub.discover_providers().await).into_response()
}

async fn test_provider_model<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Json(body): Json<ProviderSmokeTestRequest>,
) -> Response {
    match hub.test_provider_model(body).await {
        Ok(result) => Json(result).into_response(),
        Err(err) => hub_err_response(&err),
    }
}

async fn login_provider<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path(provider_id): Path<String>,
) -> Response {
    match hub.login_provider(&provider_id).await {
        Ok(result) => Json(result).into_response(),
        Err(err) => hub_err_response(&err),
    }
}

async fn get_secrets_settings<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
) -> Response {
    match hub.list_secrets() {
        Ok(secrets) => Json(json!({ "secrets": secrets })).into_response(),
        Err(err) => hub_err_response(&err),
    }
}

#[derive(Deserialize)]
struct PutSecretReq {
    key: String,
    value: String,
}

async fn put_secret_setting<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Json(body): Json<PutSecretReq>,
) -> Response {
    match hub.save_secret(&body.key, &body.value) {
        Ok(saved) => Json(saved).into_response(),
        Err(err) => hub_err_response(&err),
    }
}

async fn delete_secret_setting<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path(key): Path<String>,
) -> Response {
    match hub.delete_secret(&key) {
        Ok(deleted) => Json(deleted).into_response(),
        Err(err) => hub_err_response(&err),
    }
}

#[derive(Deserialize)]
struct ModelsSettingsQuery {
    #[serde(default)]
    repo_id: Option<String>,
}

async fn get_models_settings<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Query(query): Query<ModelsSettingsQuery>,
) -> Response {
    match hub.get_models_settings(query.repo_id.as_deref()).await {
        Ok(settings) => Json(settings).into_response(),
        Err(err) => hub_err_response(&err),
    }
}

async fn put_models_settings<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Json(body): Json<ModelsConfig>,
) -> Response {
    match hub.save_global_models_settings(body) {
        Ok(saved) => Json(saved).into_response(),
        Err(err) => hub_err_response(&err),
    }
}

#[derive(Deserialize)]
struct UpdateCheckQuery {
    #[serde(default)]
    refresh: Option<String>,
}

async fn get_update_check(
    State(updater): State<Arc<UpdateChecker>>,
    Query(query): Query<UpdateCheckQuery>,
) -> Json<UpdateCheckResult> {
    let force_refresh = query.refresh.as_deref().is_some_and(|raw| {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    });
    Json(updater.check(force_refresh).await)
}

#[derive(Deserialize)]
struct AddRepoReq {
    path: String,
}

async fn add_repo<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Json(body): Json<AddRepoReq>,
) -> Response {
    let expanded = expand_tilde(&body.path);
    match hub.register_repo(&expanded) {
        Ok(repo) => Json(repo).into_response(),
        Err(err) => hub_err_response(&err),
    }
}

async fn remove_repo<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path(repo_id): Path<String>,
) -> Response {
    match hub.remove_repo(&repo_id) {
        Ok(()) => Json(json!({ "removed": repo_id })).into_response(),
        Err(err) => hub_err_response(&err),
    }
}

async fn repo_state<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path(repo_id): Path<String>,
) -> Response {
    json_or_err(hub.repo_snapshot(&repo_id))
}

/// Routes for one run of a repository plus autonomous brief/launch/impact endpoints.
fn run_routes<E: TurnExecutor + 'static>() -> Router<Arc<SwarmHub<E>>> {
    Router::new()
        .route("/api/repos/{repo_id}/impact", post(repo_impact_scan::<E>))
        .route("/api/repos/{repo_id}/briefs", post(create_brief::<E>))
        .route(
            "/api/repos/{repo_id}/swarm/launch",
            post(launch_swarm_direct::<E>),
        )
        .route(
            "/api/repos/{repo_id}/runs/{run_id}/progress",
            get(run_progress::<E>),
        )
        .route(
            "/api/repos/{repo_id}/runs/{run_id}/council",
            get(run_council_summary::<E>),
        )
        .route(
            "/api/repos/{repo_id}/runs/{run_id}/jev",
            get(run_jev_summary::<E>),
        )
        .route(
            "/api/repos/{repo_id}/runs/{run_id}/resume",
            post(resume_run::<E>),
        )
        .route(
            "/api/repos/{repo_id}/runs/{run_id}/tickets",
            post(add_run_ticket::<E>),
        )
}

#[derive(Deserialize)]
struct AddRunTicketReq {
    brief_id: String,
    #[serde(default)]
    depends_on: Option<Vec<String>>,
}

async fn add_run_ticket<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, run_id)): Path<(String, String)>,
    Json(body): Json<AddRunTicketReq>,
) -> Response {
    json_or_err(hub.add_ticket_to_running_batch(&repo_id, &run_id, &body.brief_id, body.depends_on))
}

async fn run_progress<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, run_id)): Path<(String, String)>,
) -> Response {
    // It runs git and reads the whole board: off the async workers.
    match tokio::task::spawn_blocking(move || hub.run_view(&repo_id, &run_id)).await {
        Ok(view) => json_or_err(view),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

fn redact_json_with_vault(hub_home: &std::path::Path, val: &mut serde_json::Value) {
    let secret_map = load_secret_env_map(hub_home);
    if secret_map.is_empty() {
        return;
    }
    let secrets: Vec<&str> = secret_map.values().map(String::as_str).collect();
    redact_json_recursive(val, &secrets);
}

fn redact_json_recursive(val: &mut serde_json::Value, secrets: &[&str]) {
    match val {
        serde_json::Value::String(s) => {
            *s = redact_text_with_secrets(s, secrets);
        }
        serde_json::Value::Array(items) => {
            for item in items {
                redact_json_recursive(item, secrets);
            }
        }
        serde_json::Value::Object(map) => {
            for v in map.values_mut() {
                redact_json_recursive(v, secrets);
            }
        }
        _ => {}
    }
}

async fn run_council_summary<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, run_id)): Path<(String, String)>,
) -> Response {
    let broker = match hub.resolve_run_broker(&repo_id, &run_id) {
        Ok(b) => b,
        Err(err) => return hub_err_response(&err),
    };
    let summary = match broker.get_council_summary() {
        Ok(s) => s,
        Err(err) => return hub_err_response(&HubError::Broker(err)),
    };
    let mut payload = json!({
        "run_id": run_id,
        "council": summary,
    });
    redact_json_with_vault(hub.hub_home(), &mut payload);
    Json(payload).into_response()
}

async fn run_jev_summary<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, run_id)): Path<(String, String)>,
) -> Response {
    let broker = match hub.resolve_run_broker(&repo_id, &run_id) {
        Ok(b) => b,
        Err(err) => return hub_err_response(&err),
    };
    let jev_status = match broker.jev_status_summary() {
        Ok(s) => s,
        Err(err) => return hub_err_response(&HubError::Broker(err)),
    };
    let receipts = jev_status
        .as_ref()
        .map(|s| s.receipts.clone())
        .unwrap_or_default();
    let launch_plan = jev_status.as_ref().and_then(|s| s.launch_plan.clone());
    let mut payload = json!({
        "run_id": run_id,
        "receipts": receipts,
        "launch_plan": launch_plan,
        "jev": jev_status,
    });
    redact_json_with_vault(hub.hub_home(), &mut payload);
    Json(payload).into_response()
}

#[derive(Deserialize)]
struct RepoImpactReq {
    #[serde(default)]
    targets: Vec<String>,
    #[serde(default)]
    max_results: Option<usize>,
}

async fn repo_impact_scan<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path(repo_id): Path<String>,
    Json(body): Json<RepoImpactReq>,
) -> Response {
    let repo = match hub.get_repo(&repo_id) {
        Ok(r) => r,
        Err(err) => return hub_err_response(&err),
    };
    let root = PathBuf::from(&repo.path);
    let targets = body.targets;
    let max_results = body.max_results;
    match tokio::task::spawn_blocking(move || {
        let cfg = load_or_detect_project_config(&root).unwrap_or_default();
        run_impact_scan(&root, &cfg, &targets, max_results)
    })
    .await
    {
        Ok(report) => Json(report).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct CreateBriefReq {
    title: String,
    #[serde(alias = "prompt")]
    goal: String,
    #[serde(default)]
    locked_decisions: Vec<String>,
    #[serde(default)]
    proof_tier: Option<ProofTier>,
    #[serde(default)]
    workflow_mode: Option<WorkflowMode>,
    #[serde(default)]
    benchmark: Option<bool>,
}

async fn create_brief<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path(repo_id): Path<String>,
    Json(body): Json<CreateBriefReq>,
) -> Response {
    let mut brief = match hub.create_brief_proposal(
        &repo_id,
        &body.title,
        &body.goal,
        &body.locked_decisions,
        body.proof_tier.unwrap_or(ProofTier::Standard),
    ) {
        Ok(b) => b,
        Err(err) => return hub_err_response(&err),
    };
    if let Some(mode) = body.workflow_mode {
        match hub.set_brief_workflow_mode(&repo_id, &brief.id, mode) {
            Ok(updated) => brief = updated,
            Err(err) => return hub_err_response(&err),
        }
    }
    if let Some(bench) = body.benchmark {
        match hub.set_brief_benchmark_required(&repo_id, &brief.id, bench) {
            Ok(updated) => brief = updated,
            Err(err) => return hub_err_response(&err),
        }
    }
    Json(brief).into_response()
}

#[derive(Deserialize, Default)]
struct DirectLaunchSwarmReq {
    #[serde(default)]
    brief_id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default, alias = "goal")]
    prompt: Option<String>,
    #[serde(default)]
    locked_decisions: Vec<String>,
    #[serde(default)]
    owned_paths: Vec<String>,
    #[serde(default)]
    proof_tier: Option<ProofTier>,
    #[serde(default)]
    workflow_mode: Option<WorkflowMode>,
    #[serde(default)]
    council: Option<bool>,
    #[serde(default)]
    no_council: bool,
    #[serde(default)]
    no_jev: bool,
    #[serde(default)]
    benchmark: Option<bool>,
    #[serde(default)]
    open_pr: Option<bool>,
    #[serde(default)]
    no_babysit_pr: Option<bool>,
}

fn resolve_council_override(
    council: Option<bool>,
    no_council: bool,
) -> Result<Option<bool>, HubError> {
    if council == Some(true) && no_council {
        return Err(HubError::Core(CoreError::InvalidConfig(
            "cannot set both `council: true` and `no_council: true`".to_owned(),
        )));
    }
    Ok(if no_council { Some(false) } else { council })
}

fn reject_unsupported_per_run_pr_overrides(
    open_pr: Option<bool>,
    no_babysit_pr: Option<bool>,
) -> Result<(), HubError> {
    if open_pr.is_some() || no_babysit_pr.is_some() {
        return Err(HubError::Core(CoreError::InvalidConfig(
            "per-run `open_pr` and `no_babysit_pr` overrides are not supported on Hub launches; \
             configure PR opening and babysitting on the repository's GitHub integration binding \
             (`PUT /api/repos/{repo_id}/integrations`)"
                .to_owned(),
        )));
    }
    Ok(())
}

async fn launch_swarm_direct<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path(repo_id): Path<String>,
    Json(body): Json<DirectLaunchSwarmReq>,
) -> Response {
    if let Err(err) = reject_unsupported_per_run_pr_overrides(body.open_pr, body.no_babysit_pr) {
        return hub_err_response(&err);
    }
    let council_override = match resolve_council_override(body.council, body.no_council) {
        Ok(ov) => ov,
        Err(err) => return hub_err_response(&err),
    };

    let brief_id = if let Some(id) = body.brief_id.filter(|s| !s.trim().is_empty()) {
        if let Some(mode) = body.workflow_mode
            && let Err(err) = hub.set_brief_workflow_mode(&repo_id, &id, mode)
        {
            return hub_err_response(&err);
        }
        if let Some(bench) = body.benchmark
            && let Err(err) = hub.set_brief_benchmark_required(&repo_id, &id, bench)
        {
            return hub_err_response(&err);
        }
        id
    } else {
        let title = body.title.clone().unwrap_or_default();
        let mut goal = body.prompt.clone().unwrap_or_default();
        let mut decisions = body.locked_decisions;
        if !body.owned_paths.is_empty() {
            decisions.push(format!("Owned paths: {}", body.owned_paths.join(", ")));
        }
        if goal.trim().is_empty() && !title.trim().is_empty() {
            goal.clone_from(&title);
        }
        let created = match hub.create_brief_proposal(
            &repo_id,
            &title,
            &goal,
            &decisions,
            body.proof_tier.unwrap_or(ProofTier::Standard),
        ) {
            Ok(b) => b,
            Err(err) => return hub_err_response(&err),
        };
        if let Some(mode) = body.workflow_mode
            && let Err(err) = hub.set_brief_workflow_mode(&repo_id, &created.id, mode)
        {
            return hub_err_response(&err);
        }
        if let Some(bench) = body.benchmark
            && let Err(err) = hub.set_brief_benchmark_required(&repo_id, &created.id, bench)
        {
            return hub_err_response(&err);
        }
        created.id
    };

    let extra_overrides = LaunchOverrides {
        proof_tier: body.proof_tier,
        workflow_mode: body.workflow_mode,
        benchmark: body.benchmark,
        council: council_override,
        no_jev: body.no_jev,
        ..LaunchOverrides::default()
    };

    match hub.launch_brief_with_overrides(
        &repo_id,
        &brief_id,
        body.title,
        body.prompt,
        body.proof_tier,
        &extra_overrides,
    ) {
        Ok(rec) => Json(rec).into_response(),
        Err(err) => hub_err_response(&err),
    }
}

async fn repo_diff<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path(repo_id): Path<String>,
) -> Response {
    json_or_err(hub.repo_diff_snapshot(&repo_id))
}

#[derive(Deserialize)]
struct AdvisorMsgReq {
    #[serde(default)]
    text: String,
    #[serde(default)]
    attachments: Vec<IncomingAttachment>,
}

async fn advisor_message<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path(repo_id): Path<String>,
    Json(body): Json<AdvisorMsgReq>,
) -> Response {
    json_or_err(hub.send_advisor_message_with_attachments(&repo_id, &body.text, body.attachments))
}

async fn get_advisor_attachment<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, attachment_id)): Path<(String, String)>,
) -> Response {
    match hub.read_advisor_attachment(&repo_id, &attachment_id) {
        Ok((mime_type, bytes)) => {
            let content_type = HeaderValue::from_str(&mime_type)
                .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
            (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, content_type),
                    (
                        header::X_CONTENT_TYPE_OPTIONS,
                        HeaderValue::from_static("nosniff"),
                    ),
                    (
                        header::CACHE_CONTROL,
                        HeaderValue::from_static("private, max-age=31536000, immutable"),
                    ),
                ],
                bytes,
            )
                .into_response()
        }
        Err(err) => hub_err_response(&err),
    }
}

async fn advisor_new_session<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path(repo_id): Path<String>,
) -> Response {
    json_or_err(hub.reset_advisor_session(&repo_id))
}

#[derive(Deserialize)]
struct SubmitInterviewReq {
    #[serde(default)]
    answers: Option<Vec<InterviewAnswer>>,
    #[serde(default)]
    use_recommended: bool,
}

async fn submit_interview<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, card_id)): Path<(String, String)>,
    Json(body): Json<SubmitInterviewReq>,
) -> Response {
    json_or_err(hub.submit_interview(&repo_id, &card_id, body.answers, body.use_recommended))
}

async fn dismiss_interview<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, card_id)): Path<(String, String)>,
) -> Response {
    json_or_err(hub.dismiss_interview(&repo_id, &card_id))
}

#[derive(Deserialize)]
struct LaunchBriefGroupReq {
    #[serde(default)]
    brief_ids: Vec<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    depends_on: Option<BTreeMap<String, Vec<String>>>,
    #[serde(default)]
    council: Option<bool>,
    #[serde(default)]
    no_council: bool,
    #[serde(default)]
    no_jev: bool,
    #[serde(default)]
    benchmark: Option<bool>,
    #[serde(default)]
    open_pr: Option<bool>,
    #[serde(default)]
    no_babysit_pr: Option<bool>,
}

async fn launch_brief_group<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path(repo_id): Path<String>,
    Json(body): Json<LaunchBriefGroupReq>,
) -> Response {
    if let Err(err) = reject_unsupported_per_run_pr_overrides(body.open_pr, body.no_babysit_pr) {
        return hub_err_response(&err);
    }
    let council_override = match resolve_council_override(body.council, body.no_council) {
        Ok(ov) => ov,
        Err(err) => return hub_err_response(&err),
    };
    let extra_overrides = LaunchOverrides {
        benchmark: body.benchmark,
        council: council_override,
        no_jev: body.no_jev,
        ..LaunchOverrides::default()
    };
    match hub.launch_brief_group_with_overrides(
        &repo_id,
        &body.brief_ids,
        body.title,
        body.depends_on,
        &extra_overrides,
    ) {
        Ok(run) => Json(run).into_response(),
        Err(err) => hub_err_response(&err),
    }
}

#[derive(Deserialize)]
struct UpdateBriefReq {
    title: String,
    goal: String,
    #[serde(default)]
    locked_decisions: Option<Vec<String>>,
    #[serde(default)]
    proof_tier: Option<ProofTier>,
    #[serde(default)]
    workflow_mode: Option<WorkflowMode>,
}

async fn update_brief<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, brief_id)): Path<(String, String)>,
    Json(body): Json<UpdateBriefReq>,
) -> Response {
    let res = match (body.locked_decisions.as_deref(), body.proof_tier) {
        (Some(decisions), Some(tier)) => hub.update_brief_proposal(
            &repo_id,
            &brief_id,
            &body.title,
            &body.goal,
            decisions,
            tier,
        ),
        (decisions, tier) => hub.patch_brief_proposal(
            &repo_id,
            &brief_id,
            Some(&body.title),
            Some(&body.goal),
            decisions,
            tier,
        ),
    };
    let res = match (res, body.workflow_mode) {
        (Ok(_), Some(mode)) => hub.set_brief_workflow_mode(&repo_id, &brief_id, mode),
        (other, _) => other,
    };
    match res {
        Ok(brief) => Json(brief).into_response(),
        Err(err) => hub_err_response(&err),
    }
}

#[derive(Deserialize)]
struct ReviseBriefReq {
    #[serde(default)]
    feedback: String,
}

async fn revise_brief<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, brief_id)): Path<(String, String)>,
    Json(body): Json<ReviseBriefReq>,
) -> Response {
    match hub.revise_brief_with_advisor(&repo_id, &brief_id, &body.feedback) {
        Ok(message) => Json(json!({
            "revising": true,
            "brief_id": brief_id,
            "message": message,
        }))
        .into_response(),
        Err(err) => hub_err_response(&err),
    }
}

async fn dismiss_brief<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, brief_id)): Path<(String, String)>,
) -> Response {
    json_or_err(hub.dismiss_brief(&repo_id, &brief_id))
}

async fn stop_swarm<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path(repo_id): Path<String>,
) -> Response {
    match hub.stop_active_swarm(&repo_id) {
        Ok(run_id) => Json(json!({ "stopping": true, "run_id": run_id })).into_response(),
        Err(err) => hub_err_response(&err),
    }
}

#[derive(Deserialize)]
struct SteerReq {
    message: String,
}

async fn steer_swarm<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path(repo_id): Path<String>,
    Json(body): Json<SteerReq>,
) -> Response {
    match hub.steer_active_swarm(&repo_id, &body.message) {
        Ok(seq) => Json(json!({ "steered": true, "seq": seq })).into_response(),
        Err(err) => hub_err_response(&err),
    }
}

async fn resume_run<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, run_id)): Path<(String, String)>,
) -> Response {
    json_or_err(hub.resume_run(&repo_id, &run_id))
}

async fn get_memory<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path(repo_id): Path<String>,
) -> Response {
    match (hub.read_repo_memory(&repo_id), hub.read_user_memory()) {
        (Ok(repo_memory), Ok(user_memory)) => Json(json!({
            "repo_memory": repo_memory,
            "user_memory": user_memory,
        }))
        .into_response(),
        (Err(err), _) | (_, Err(err)) => hub_err_response(&err),
    }
}

#[derive(Deserialize)]
struct PutMemoryReq {
    scope: String,
    content: String,
}

async fn put_memory<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path(repo_id): Path<String>,
    Json(body): Json<PutMemoryReq>,
) -> Response {
    let res = match body.scope.as_str() {
        "repo" => hub.write_repo_memory(&repo_id, &body.content),
        "user" => hub.write_user_memory(&body.content),
        other => Err(HubError::InvalidPath(format!(
            "scope must be 'repo' or 'user', got '{other}'"
        ))),
    };
    match res {
        Ok(saved) => Json(json!({ "saved": true, "content": saved })).into_response(),
        Err(err) => hub_err_response(&err),
    }
}

async fn proxy_run_root<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, run_id)): Path<(String, String)>,
    req: Request,
) -> Response {
    forward_to_run_router(&hub, &repo_id, &run_id, "/", req).await
}

async fn proxy_run_sub<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, run_id, rest)): Path<(String, String, String)>,
    req: Request,
) -> Response {
    let sub_path = format!("/{rest}");
    forward_to_run_router(&hub, &repo_id, &run_id, &sub_path, req).await
}

async fn forward_to_run_router<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    run_id: &str,
    sub_path: &str,
    mut req: Request,
) -> Response {
    let broker = match hub.resolve_run_broker(repo_id, run_id) {
        Ok(b) => b,
        Err(err) => return hub_err_response(&err),
    };
    let rewritten = match req.uri().query() {
        Some(q) => format!("{sub_path}?{q}"),
        None => sub_path.to_owned(),
    };
    let Ok(uri) = rewritten.parse::<Uri>() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    *req.uri_mut() = uri;
    // Strip outer Hub router extensions (`UrlParams` is crate-private in Axum and
    // would otherwise be appended to by inner `Path` routes such as
    // `/api/screenshot/{seq}/{idx}`, causing a 500 path-argument count mismatch).
    // Preserve `ConnectInfo<SocketAddr>` across all proxied routes, and preserve
    // `hyper::upgrade::OnUpgrade` on `/ws` so proxied WebSocket upgrades succeed.
    if sub_path == "/ws" {
        let _ = req.extensions_mut().remove::<axum::extract::MatchedPath>();
    } else {
        let connect_info = req.extensions_mut().remove::<ConnectInfo<SocketAddr>>();
        req.extensions_mut().clear();
        if let Some(info) = connect_info {
            req.extensions_mut().insert(info);
        }
    }
    let router = build_mcp_router(broker);
    match router.oneshot(req).await {
        Ok(resp) => {
            if sub_path == "/board" && resp.status().is_success() {
                let status = resp.status();
                if let Ok(bytes) = axum::body::to_bytes(resp.into_body(), 32 * 1024 * 1024).await {
                    if let Ok(mut val) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                        redact_json_with_vault(hub.hub_home(), &mut val);
                        return (status, Json(val)).into_response();
                    }
                    return (status, bytes).into_response();
                }
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
            resp
        }
    }
}

fn expand_tilde(raw: &str) -> PathBuf {
    match user_home_dir() {
        Some(home) => PathBuf::from(expand_home_tilde(raw, &home.to_string_lossy())),
        None => PathBuf::from(raw.trim()),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use tempfile::TempDir;
    use tower::ServiceExt;

    use super::build_hub_router;
    use crate::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
    use crate::adapters::hub::SwarmHub;

    #[derive(Debug, Default)]
    struct NoopExecutor;

    impl TurnExecutor for NoopExecutor {
        fn execute_turn(&self, _req: TurnRequest) -> BoxTurnFuture<'_> {
            Box::pin(async move {
                Ok(TurnOutcome {
                    session_id: None,
                    final_text: String::new(),
                    quota_exhausted: false,
                })
            })
        }
    }

    #[tokio::test]
    async fn dns_rebinding_guard_blocks_non_loopback_host_and_origin()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let hub = Arc::new(SwarmHub::open(
            tmp.path().join("hub-home"),
            Arc::new(NoopExecutor),
        )?);
        let router = build_hub_router(hub);

        // Non-loopback Host headers must be rejected with 403 Forbidden.
        for bad_host in [
            "evil.example",
            "evil.example:7742",
            "localhost.evil.example:7742",
            "127.0.0.1.evil.example",
            "[::2]:7742",
            "localhost:notaport",
        ] {
            let req = Request::builder()
                .uri("/health")
                .header(header::HOST, bad_host)
                .body(Body::empty())?;
            let resp = router.clone().oneshot(req).await?;
            assert_eq!(
                resp.status(),
                StatusCode::FORBIDDEN,
                "Host '{bad_host}' must be rejected with 403 Forbidden"
            );
        }

        // Loopback Host headers (including case-insensitive localhost and IPv6 [::1]) must succeed.
        for ok_host in [
            "127.0.0.1",
            "127.0.0.1:7742",
            "localhost",
            "localhost:7742",
            "LOCALHOST:7742",
            "[::1]",
            "[::1]:7742",
        ] {
            let req = Request::builder()
                .uri("/health")
                .header(header::HOST, ok_host)
                .body(Body::empty())?;
            let resp = router.clone().oneshot(req).await?;
            assert_eq!(
                resp.status(),
                StatusCode::OK,
                "Host '{ok_host}' must succeed with 200 OK"
            );
        }

        // Internal tower oneshot requests without Host/Origin remain allowed.
        let bare_req = Request::builder().uri("/health").body(Body::empty())?;
        let bare_resp = router.clone().oneshot(bare_req).await?;
        assert_eq!(bare_resp.status(), StatusCode::OK);

        // Non-loopback Origin headers must be rejected with 403 Forbidden.
        for bad_origin in [
            "http://evil.example",
            "https://evil.example:7742",
            "http://localhost.evil.example",
            "http://localhost.evil.example:7742",
            "null",
            "file://localhost",
        ] {
            let req = Request::builder()
                .uri("/health")
                .header(header::HOST, "127.0.0.1:7742")
                .header(header::ORIGIN, bad_origin)
                .body(Body::empty())?;
            let resp = router.clone().oneshot(req).await?;
            assert_eq!(
                resp.status(),
                StatusCode::FORBIDDEN,
                "Origin '{bad_origin}' must be rejected with 403 Forbidden"
            );
        }

        // Guard covers the entire router, including /ws and /advisor-mcp/*.
        for path in ["/ws", "/advisor-mcp/repo-test"] {
            let req = Request::builder()
                .uri(path)
                .header(header::HOST, "evil.example:7742")
                .body(Body::empty())?;
            let resp = router.clone().oneshot(req).await?;
            assert_eq!(
                resp.status(),
                StatusCode::FORBIDDEN,
                "Route '{path}' must reject non-loopback Host with 403 Forbidden"
            );
        }

        // Loopback Origin headers must succeed.
        for ok_origin in [
            "http://127.0.0.1:7742",
            "http://localhost:7742",
            "https://LOCALHOST:7742",
            "http://[::1]:7742",
        ] {
            let req = Request::builder()
                .uri("/health")
                .header(header::HOST, "127.0.0.1:7742")
                .header(header::ORIGIN, ok_origin)
                .body(Body::empty())?;
            let resp = router.clone().oneshot(req).await?;
            assert_eq!(
                resp.status(),
                StatusCode::OK,
                "Origin '{ok_origin}' must succeed with 200 OK"
            );
        }

        Ok(())
    }

    fn init_temp_git_repo(dir: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
        use std::process::Command;

        std::fs::create_dir_all(dir)?;
        for args in [
            &["init", "-q"][..],
            &["config", "user.email", "web-test@local"][..],
            &["config", "user.name", "Web Test"][..],
        ] {
            let st = Command::new("git").args(args).current_dir(dir).status()?;
            assert!(st.success());
        }
        std::fs::write(dir.join("README.md"), "# hub_web campaign test\n")?;
        let add = Command::new("git")
            .args(["add", "."])
            .current_dir(dir)
            .status()?;
        assert!(add.success());
        let commit = Command::new("git")
            .args(["commit", "-q", "-m", "init"])
            .current_dir(dir)
            .status()?;
        assert!(commit.success());
        Ok(())
    }

    async fn post_json(
        router: &axum::Router,
        uri: &str,
        payload: &serde_json::Value,
    ) -> Result<StatusCode, Box<dyn std::error::Error>> {
        let req = Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(payload)?))?;
        Ok(router.clone().oneshot(req).await?.status())
    }

    #[tokio::test]
    async fn launch_brief_group_http_error_mappings_and_atomicity()
    -> Result<(), Box<dyn std::error::Error>> {
        use serde_json::json;

        use crate::adapters::config::{ModelsConfig, save_global_models_config};
        use crate::adapters::hub::AdvisorStore;
        use crate::core::advisor::BriefStatus;
        use crate::core::types::ProofTier;

        let tmp = TempDir::new()?;
        let repo_dir = tmp.path().join("repo-web");
        init_temp_git_repo(&repo_dir)?;

        // A saved model setting, so launching does not probe the agent tools installed here.
        let home = tmp.path().join("hub-home");
        save_global_models_config(&home, &ModelsConfig::default())?;
        let hub = Arc::new(SwarmHub::open(home, Arc::new(NoopExecutor))?);
        let reg = hub.register_repo(&repo_dir)?;
        let router = build_hub_router(Arc::clone(&hub));

        let mut pending = Vec::new();
        for i in 1..=17 {
            pending.push(hub.create_brief_proposal(
                &reg.id,
                &format!("Ticket {i}"),
                &format!("Goal {i}"),
                &[],
                ProofTier::Standard,
            )?);
        }
        let dismissed = hub.create_brief_proposal(
            &reg.id,
            "Dismissed",
            "Do not launch",
            &[],
            ProofTier::Standard,
        )?;
        hub.dismiss_brief(&reg.id, &dismissed.id)?;

        assert_eq!(
            post_json(
                &router,
                "/api/repos/no-such-repo/briefs/launch-group",
                &json!({ "brief_ids": [pending[0].id, pending[1].id] }),
            )
            .await?,
            StatusCode::NOT_FOUND
        );

        let uri = format!("/api/repos/{}/briefs/launch-group", reg.id);
        let cases = [
            (
                "missing brief -> 404",
                json!({ "brief_ids": [pending[0].id, "missing-999"] }),
                StatusCode::NOT_FOUND,
            ),
            (
                "0 briefs -> 400",
                json!({ "brief_ids": [] }),
                StatusCode::BAD_REQUEST,
            ),
            (
                "17 briefs -> 400",
                json!({ "brief_ids": pending.iter().map(|b| &b.id).collect::<Vec<_>>() }),
                StatusCode::BAD_REQUEST,
            ),
            (
                "duplicate brief -> 400",
                json!({ "brief_ids": [pending[0].id, pending[0].id] }),
                StatusCode::BAD_REQUEST,
            ),
            (
                "dismissed brief -> 400",
                json!({ "brief_ids": [pending[0].id, dismissed.id] }),
                StatusCode::BAD_REQUEST,
            ),
        ];

        let store = AdvisorStore::open(&repo_dir)?;
        for (label, payload, expected) in cases {
            assert_eq!(
                post_json(&router, &uri, &payload).await?,
                expected,
                "{label}"
            );
            assert!(!hub.has_active_swarm(&reg.id), "{label}");
            assert!(store.list_run_records()?.is_empty(), "{label}");
            for orig in &pending {
                let cur = store.get_brief_proposal(&orig.id)?;
                assert_eq!(cur.status, BriefStatus::Pending, "{label}");
                assert_eq!(cur.launched_run_id, None, "{label}");
            }
        }

        hub.launch_brief(&reg.id, &pending[0].id, None, None, None)?;
        let conflict_body = json!({ "brief_ids": [pending[1].id, pending[2].id] });
        assert_eq!(
            post_json(&router, &uri, &conflict_body).await?,
            StatusCode::CONFLICT
        );
        for id in [&pending[1].id, &pending[2].id] {
            assert_eq!(store.get_brief_proposal(id)?.status, BriefStatus::Pending);
        }
        hub.stop_active_swarm(&reg.id)?;
        Ok(())
    }

    #[tokio::test]
    async fn direct_launch_applies_no_jev_and_council_before_launch_and_rejects_pr_flags()
    -> Result<(), Box<dyn std::error::Error>> {
        use serde_json::json;

        use crate::adapters::config::{ModelsConfig, save_global_models_config};
        use crate::adapters::secrets::set_secret;
        use crate::core::jev::{DecisionSource, ReviewGateMode};

        let tmp = TempDir::new()?;
        let repo_dir = tmp.path().join("repo-direct");
        init_temp_git_repo(&repo_dir)?;
        let home = tmp.path().join("hub-home");
        save_global_models_config(&home, &ModelsConfig::default())?;
        // Plant an OPENROUTER_API_KEY to prove `no_jev: true` prevents any Jev call before launch.
        set_secret(&home, "OPENROUTER_API_KEY", "sk-or-test-never-called")?;

        let hub = Arc::new(SwarmHub::open(home, Arc::new(NoopExecutor))?);
        let reg = hub.register_repo(&repo_dir)?;
        let router = build_hub_router(Arc::clone(&hub));
        let launch_uri = format!("/api/repos/{}/swarm/launch", reg.id);

        // Per-run `open_pr` and `no_babysit_pr` must fail loudly (400), never silently drop.
        for bad_flag in [
            json!({ "title": "PR flag", "prompt": "Goal", "open_pr": true }),
            json!({ "title": "No babysit", "prompt": "Goal", "no_babysit_pr": true }),
        ] {
            assert_eq!(
                post_json(&router, &launch_uri, &bad_flag).await?,
                StatusCode::BAD_REQUEST
            );
            assert!(!hub.has_active_swarm(&reg.id));
        }

        // `no_jev: true` + `no_council: true` must apply pre-launch (zero Jev receipts!).
        let req = Request::builder()
            .method("POST")
            .uri(&launch_uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(&json!({
                "title": "No Jev Run",
                "prompt": "Verify pre-launch overrides",
                "proof_tier": "standard",
                "no_council": true,
                "no_jev": true
            }))?))?;
        let resp = router.clone().oneshot(req).await?;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await?;
        let body: serde_json::Value = serde_json::from_slice(&bytes)?;
        let run_id = body["run_id"]
            .as_str()
            .ok_or("missing run_id in direct launch response")?;

        let broker = hub.resolve_run_broker(&reg.id, run_id)?;
        assert!(broker.is_jev_disabled()?);
        assert_eq!(broker.get_jev_receipts()?.len(), 0);
        let plan = broker
            .get_jev_launch_plan()?
            .ok_or("missing persisted launch plan")?;
        assert_eq!(plan.review_gate, ReviewGateMode::SingleCrossFamilyReviewer);
        assert_eq!(plan.review_gate_source, DecisionSource::ExplicitOverride);

        hub.stop_active_swarm(&reg.id)?;
        Ok(())
    }
}
