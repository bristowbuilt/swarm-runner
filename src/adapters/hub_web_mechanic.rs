use std::sync::Arc;

use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::post;
use axum::{Json, Router};
use serde::Deserialize;

use super::{hub_err_response, json_or_err};
use crate::adapters::drivers::TurnExecutor;
use crate::adapters::hub::SwarmHub;
use crate::core::types::{ProofTier, WorkflowMode};

pub(super) fn build_mechanic_router<E: TurnExecutor + 'static>(hub: Arc<SwarmHub<E>>) -> Router {
    Router::new()
        .route(
            "/api/repos/{repo_id}/mechanic/{mechanic_id}/revert",
            post(revert_mechanic_handler::<E>),
        )
        .with_state(hub)
}

async fn revert_mechanic_handler<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, mechanic_id)): Path<(String, String)>,
) -> Response {
    json_or_err(hub.revert_mechanic(&repo_id, &mechanic_id))
}

#[derive(Deserialize, Default)]
pub(super) struct LaunchBriefReq {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub goal: Option<String>,
    #[serde(default)]
    pub proof_tier: Option<ProofTier>,
    #[serde(default)]
    pub workflow_mode: Option<WorkflowMode>,
}

pub(super) async fn launch_brief<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, brief_id)): Path<(String, String)>,
    body: Option<Json<LaunchBriefReq>>,
) -> Response {
    let req = body.map(|Json(b)| b).unwrap_or_default();
    if let Some(mode) = req.workflow_mode {
        if let Err(err) = hub.set_brief_workflow_mode(&repo_id, &brief_id, mode) {
            return hub_err_response(&err);
        }
    }
    json_or_err(hub.launch_brief(&repo_id, &brief_id, req.title, req.goal, req.proof_tier))
}
