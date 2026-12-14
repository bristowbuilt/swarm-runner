//! Axum HTTP sub-router for Project Creation (`POST /api/repos/create`), Blueprint CRUD/workflow
//! (`/api/repos/{repo_id}/blueprints/**`), and the fail-closed Challenger MCP endpoint
//! (`/challenger-mcp/{repo_id}/{blueprint_id}`).

#![allow(
    clippy::todo,
    clippy::unused_async,
    reason = "PDD outline stub awaiting T2 builder implementation"
)]

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;

use crate::adapters::advisor_mcp::challenger_mcp_handler;
use crate::adapters::drivers::TurnExecutor;
use crate::adapters::hub::SwarmHub;
use crate::core::blueprint::BlueprintSpec;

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
    State(_hub): State<Arc<SwarmHub<E>>>,
    Json(body): Json<CreateRepoReq>,
) -> Response {
    let _ = (body.path, body.name);
    todo!("POST /api/repos/create")
}

async fn list_blueprints<E: TurnExecutor + 'static>(
    State(_hub): State<Arc<SwarmHub<E>>>,
    Path(_repo_id): Path<String>,
) -> Response {
    todo!("GET /api/repos/{{repo_id}}/blueprints")
}

async fn create_blueprint<E: TurnExecutor + 'static>(
    State(_hub): State<Arc<SwarmHub<E>>>,
    Path(_repo_id): Path<String>,
    Json(body): Json<BlueprintSpecPayload>,
) -> Response {
    let _ = body.into_spec();
    todo!("POST /api/repos/{{repo_id}}/blueprints")
}

async fn get_blueprint<E: TurnExecutor + 'static>(
    State(_hub): State<Arc<SwarmHub<E>>>,
    Path((_repo_id, _bp_id)): Path<(String, String)>,
) -> Response {
    todo!("GET /api/repos/{{repo_id}}/blueprints/{{bp_id}}")
}

async fn update_blueprint<E: TurnExecutor + 'static>(
    State(_hub): State<Arc<SwarmHub<E>>>,
    Path((_repo_id, _bp_id)): Path<(String, String)>,
    Json(body): Json<BlueprintSpecPayload>,
) -> Response {
    let _ = body.into_spec();
    todo!("PUT /api/repos/{{repo_id}}/blueprints/{{bp_id}}")
}

async fn challenge_blueprint<E: TurnExecutor + 'static>(
    State(_hub): State<Arc<SwarmHub<E>>>,
    Path((_repo_id, _bp_id)): Path<(String, String)>,
) -> Response {
    todo!("POST /api/repos/{{repo_id}}/blueprints/{{bp_id}}/challenge")
}

async fn address_blueprint_findings<E: TurnExecutor + 'static>(
    State(_hub): State<Arc<SwarmHub<E>>>,
    Path((_repo_id, _bp_id)): Path<(String, String)>,
    body: Option<Json<AddressFindingsReq>>,
) -> Response {
    let _ = body.map(|Json(b)| (b.note, b.feedback));
    todo!("POST /api/repos/{{repo_id}}/blueprints/{{bp_id}}/address-findings")
}

async fn lock_blueprint<E: TurnExecutor + 'static>(
    State(_hub): State<Arc<SwarmHub<E>>>,
    Path((_repo_id, _bp_id)): Path<(String, String)>,
    body: Option<Json<LockBlueprintReq>>,
) -> Response {
    let _ = body.map(|Json(b)| b.force);
    todo!("POST /api/repos/{{repo_id}}/blueprints/{{bp_id}}/lock")
}

async fn materialize_blueprint<E: TurnExecutor + 'static>(
    State(_hub): State<Arc<SwarmHub<E>>>,
    Path((_repo_id, _bp_id)): Path<(String, String)>,
    body: Option<Json<MaterializeBlueprintReq>>,
) -> Response {
    let _ = body.map(|Json(b)| (b.apply_to_disk, b.commit_bootstrap));
    todo!("POST /api/repos/{{repo_id}}/blueprints/{{bp_id}}/materialize")
}

async fn dismiss_blueprint<E: TurnExecutor + 'static>(
    State(_hub): State<Arc<SwarmHub<E>>>,
    Path((_repo_id, _bp_id)): Path<(String, String)>,
) -> Response {
    todo!("POST /api/repos/{{repo_id}}/blueprints/{{bp_id}}/dismiss")
}
