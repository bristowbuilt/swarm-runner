//! Axum HTTP sub-router for Project Creation (`POST /api/repos/create`), Blueprint CRUD/workflow
//! (`/api/repos/{repo_id}/blueprints/**`), and the fail-closed Challenger MCP endpoint
//! (`/challenger-mcp/{repo_id}/{blueprint_id}`).

use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use crate::adapters::advisor_mcp::challenger_mcp_handler;
use crate::adapters::drivers::TurnExecutor;
use crate::adapters::hub::SwarmHub;
use crate::adapters::platform::user_home_dir;
use crate::core::blueprint::BlueprintSpec;
use crate::core::service::expand_home_tilde;

#[derive(Deserialize)]
struct CreateRepoReq {
    path: String,
    #[serde(default)]
    name: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum BlueprintSpecPayload {
    Wrapped { spec: BlueprintSpec },
    Direct(BlueprintSpec),
}

impl BlueprintSpecPayload {
    fn into_spec(self) -> BlueprintSpec {
        match self {
            Self::Wrapped { spec } | Self::Direct(spec) => spec,
        }
    }
}

#[derive(Deserialize, Default)]
struct AddressFindingsReq {
    #[serde(default)]
    note: Option<String>,
    #[serde(default)]
    feedback: Option<String>,
}

#[derive(Deserialize, Default)]
struct LockBlueprintReq {
    #[serde(default)]
    force: bool,
}

#[derive(Deserialize, Default)]
struct MaterializeBlueprintReq {
    #[serde(default)]
    apply_to_disk: bool,
    #[serde(default)]
    commit_bootstrap: bool,
}

pub(super) fn build_blueprints_router<E: TurnExecutor + 'static>(hub: Arc<SwarmHub<E>>) -> Router {
    Router::new()
        .route("/api/repos/create", post(create_repo::<E>))
        .route(
            "/api/repos/{repo_id}/blueprints",
            get(list_blueprints::<E>).post(create_blueprint::<E>),
        )
        .route(
            "/api/repos/{repo_id}/blueprints/{bp_id}",
            get(get_blueprint::<E>).put(update_blueprint::<E>),
        )
        .route(
            "/api/repos/{repo_id}/blueprints/{bp_id}/challenge",
            post(challenge_blueprint::<E>),
        )
        .route(
            "/api/repos/{repo_id}/blueprints/{bp_id}/address-findings",
            post(address_blueprint_findings::<E>),
        )
        .route(
            "/api/repos/{repo_id}/blueprints/{bp_id}/lock",
            post(lock_blueprint::<E>),
        )
        .route(
            "/api/repos/{repo_id}/blueprints/{bp_id}/materialize",
            post(materialize_blueprint::<E>),
        )
        .route(
            "/api/repos/{repo_id}/blueprints/{bp_id}/dismiss",
            post(dismiss_blueprint::<E>),
        )
        .route(
            "/challenger-mcp/{repo_id}/{blueprint_id}",
            post(challenger_mcp_handler::<E>),
        )
        .with_state(hub)
}

async fn create_repo<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Json(body): Json<CreateRepoReq>,
) -> Response {
    let trimmed = body.path.trim();
    if trimmed.is_empty() {
        return (StatusCode::BAD_REQUEST, "path must not be empty").into_response();
    }
    let home = user_home_dir().map(|p| p.to_string_lossy().into_owned());
    let expanded = home
        .as_deref()
        .map_or_else(|| trimmed.to_owned(), |h| expand_home_tilde(trimmed, h));
    match hub.create_and_register_project(&PathBuf::from(&expanded), body.name.as_deref()) {
        Ok(repo) => (StatusCode::CREATED, Json(repo)).into_response(),
        Err(err) => super::hub_err_response(&err),
    }
}

async fn list_blueprints<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path(repo_id): Path<String>,
) -> Response {
    match hub.list_blueprints(&repo_id) {
        Ok(blueprints) => Json(json!({ "blueprints": blueprints })).into_response(),
        Err(err) => super::hub_err_response(&err),
    }
}

async fn create_blueprint<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path(repo_id): Path<String>,
    Json(body): Json<BlueprintSpecPayload>,
) -> Response {
    match hub.create_blueprint(&repo_id, &body.into_spec()) {
        Ok(bp) => (StatusCode::CREATED, Json(bp)).into_response(),
        Err(err) => super::hub_err_response(&err),
    }
}

async fn get_blueprint<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, bp_id)): Path<(String, String)>,
) -> Response {
    super::json_or_err(hub.get_blueprint(&repo_id, &bp_id))
}

async fn update_blueprint<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, bp_id)): Path<(String, String)>,
    Json(body): Json<BlueprintSpecPayload>,
) -> Response {
    super::json_or_err(hub.update_blueprint(&repo_id, &bp_id, &body.into_spec()))
}

async fn challenge_blueprint<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, bp_id)): Path<(String, String)>,
) -> Response {
    match hub.challenge_blueprint(&repo_id, &bp_id) {
        Ok(bp) => (StatusCode::ACCEPTED, Json(bp)).into_response(),
        Err(err) => super::hub_err_response(&err),
    }
}

async fn address_blueprint_findings<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, bp_id)): Path<(String, String)>,
    body: Option<Json<AddressFindingsReq>>,
) -> Response {
    let extra_note = body.and_then(|Json(b)| b.note.or(b.feedback));
    super::json_or_err(hub.address_blueprint_findings(&repo_id, &bp_id, extra_note.as_deref()))
}

async fn lock_blueprint<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, bp_id)): Path<(String, String)>,
    body: Option<Json<LockBlueprintReq>>,
) -> Response {
    let force = body.is_some_and(|Json(b)| b.force);
    super::json_or_err(hub.lock_blueprint(&repo_id, &bp_id, force))
}

async fn materialize_blueprint<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, bp_id)): Path<(String, String)>,
    body: Option<Json<MaterializeBlueprintReq>>,
) -> Response {
    let (apply_to_disk, commit_bootstrap) = body.map_or((false, false), |Json(b)| {
        (b.apply_to_disk, b.commit_bootstrap)
    });
    super::json_or_err(hub.materialize_blueprint(&repo_id, &bp_id, apply_to_disk, commit_bootstrap))
}

async fn dismiss_blueprint<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, bp_id)): Path<(String, String)>,
) -> Response {
    super::json_or_err(hub.dismiss_blueprint(&repo_id, &bp_id))
}
