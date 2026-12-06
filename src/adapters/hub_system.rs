//! System health, diagnostics, self-update rebuild, and daemon restart HTTP routes.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::adapters::drivers::TurnExecutor;
use crate::adapters::hub::{BUILD_GIT_SHA, BUILD_TIME_UTC, HubError, SwarmHub};

/// Builds the Hub system/health/diagnostics/self-update router.
///
/// Mounted inside `build_hub_router_with_updater` before the fail-closed
/// `remote_auth_and_host_guard` middleware layer so all non-public endpoints
/// require loopback or paired remote authentication.
pub fn build_system_router<E: TurnExecutor + 'static>(hub: Arc<SwarmHub<E>>) -> Router {
    Router::new()
        .route("/health", get(health_handler))
        .route("/api/diagnostics", get(get_diagnostics::<E>))
        .route(
            "/api/system/update-restart",
            post(post_system_update_restart::<E>),
        )
        .route("/api/system/restart", post(post_system_restart::<E>))
        .with_state(hub)
}

async fn health_handler() -> Json<Value> {
    Json(json!({
        "status": "ok",
        "service": "swarm-runner-hub",
        "version": env!("CARGO_PKG_VERSION"),
        "build_sha": BUILD_GIT_SHA,
        "build_time": BUILD_TIME_UTC,
    }))
}

async fn get_diagnostics<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
) -> Response {
    Json(hub.collect_diagnostics().await).into_response()
}

async fn post_system_update_restart<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
) -> Response {
    match hub.start_self_update() {
        Ok(started) => (StatusCode::ACCEPTED, Json(started)).into_response(),
        Err(err) => system_err_response(&err),
    }
}

#[derive(Debug, Default, Deserialize)]
struct SystemRestartReq {
    #[serde(default)]
    force: bool,
}

async fn post_system_restart<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    body: Bytes,
) -> Response {
    let req = if body.is_empty() {
        SystemRestartReq::default()
    } else {
        match serde_json::from_slice::<SystemRestartReq>(&body) {
            Ok(parsed) => parsed,
            Err(err) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": format!("invalid JSON request body: {err}") })),
                )
                    .into_response();
            }
        }
    };

    match hub.request_system_restart(req.force) {
        Ok(resp) => (StatusCode::ACCEPTED, Json(resp)).into_response(),
        Err(err) => system_err_response(&err),
    }
}

fn system_err_response(err: &HubError) -> Response {
    let status = match err {
        HubError::SelfUpdateConflict(_)
        | HubError::SwarmAlreadyActive(_)
        | HubError::AdvisorBusy(_) => StatusCode::CONFLICT,
        HubError::SelfUpdateInvalid(_)
        | HubError::Core(_)
        | HubError::InvalidPath(_)
        | HubError::Json(_) => StatusCode::BAD_REQUEST,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, Json(json!({ "error": err.to_string() }))).into_response()
}
