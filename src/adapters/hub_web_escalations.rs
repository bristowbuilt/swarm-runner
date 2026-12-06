use std::sync::Arc;

use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde::Deserialize;

use crate::adapters::drivers::TurnExecutor;
use crate::adapters::hub::SwarmHub;

#[derive(Deserialize, Default)]
struct ResolveEscalationReq {
    #[serde(default)]
    resolution: Option<String>,
    #[serde(default)]
    selected_option: Option<String>,
    #[serde(default)]
    reply: Option<String>,
    #[serde(default)]
    use_recommended: bool,
}

#[derive(Deserialize, Default)]
struct DismissEscalationReq {
    #[serde(default)]
    note: Option<String>,
}

pub(super) fn build_escalation_router<E: TurnExecutor + 'static>(hub: Arc<SwarmHub<E>>) -> Router {
    Router::new()
        .route(
            "/api/repos/{repo_id}/escalations/{escalation_id}/resolve",
            post(resolve_escalation::<E>),
        )
        .route(
            "/api/repos/{repo_id}/escalations/{escalation_id}/dismiss",
            post(dismiss_escalation::<E>),
        )
        .with_state(hub)
}

async fn resolve_escalation<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, escalation_id)): Path<(String, String)>,
    Json(body): Json<ResolveEscalationReq>,
) -> Response {
    match hub.resolve_escalation_by_user(
        &repo_id,
        &escalation_id,
        body.resolution.as_deref(),
        body.selected_option.as_deref(),
        body.reply.as_deref(),
        body.use_recommended,
    ) {
        Ok(esc) => Json(esc).into_response(),
        Err(err) => super::hub_err_response(&err),
    }
}

async fn dismiss_escalation<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, escalation_id)): Path<(String, String)>,
    body: Option<Json<DismissEscalationReq>>,
) -> Response {
    let note = body.and_then(|Json(b)| b.note);
    match hub.dismiss_escalation(&repo_id, &escalation_id, note.as_deref()) {
        Ok(esc) => Json(esc).into_response(),
        Err(err) => super::hub_err_response(&err),
    }
}
