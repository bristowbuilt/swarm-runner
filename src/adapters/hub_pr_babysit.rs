//! Dedicated Axum sub-router for PR babysitting status & manual controls (GH #58):
//! - `GET  /api/repos/{repo_id}/github/babysit`
//! - `GET  /api/repos/{repo_id}/github/pulls/{number}/babysit`
//! - `POST /api/repos/{repo_id}/github/pulls/{number}/babysit/stop`
//! - `POST /api/repos/{repo_id}/github/pulls/{number}/babysit/resume`
//! - `POST /api/repos/{repo_id}/github/pulls/{number}/babysit/merge`

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;

use crate::adapters::drivers::TurnExecutor;
use crate::adapters::hub::lifecycle::pr_babysit::{
    MergePrNowOutcome, merge_pr_babysitter_now, resume_pr_babysitter, stop_pr_babysitter,
};
use crate::adapters::hub::{HubError, SwarmHub};
use crate::adapters::hub_integrations::effective_repo_integrations;
use crate::core::pr_babysit::PrWatcherKey;

/// Builds the PR babysit HTTP sub-router, merged BEFORE `remote_auth_and_host_guard`.
pub fn build_pr_babysit_router<E: TurnExecutor + 'static>(hub: Arc<SwarmHub<E>>) -> Router {
    let base = |s: &str| format!("/api/repos/{{repo_id}}/github{s}");
    Router::new()
        .route(&base("/babysit"), get(list_babysit_states::<E>))
        .route(
            &base("/pulls/{number}/babysit"),
            get(get_babysit_status::<E>),
        )
        .route(
            &base("/pulls/{number}/babysit/stop"),
            post(post_stop_babysit::<E>),
        )
        .route(
            &base("/pulls/{number}/babysit/resume"),
            post(post_resume_babysit::<E>),
        )
        .route(
            &base("/pulls/{number}/babysit/merge"),
            post(post_merge_babysit_now::<E>),
        )
        .with_state(hub)
}

fn err_response(err: &HubError) -> Response {
    let status = match err {
        HubError::RepoNotFound(_) => StatusCode::NOT_FOUND,
        HubError::Core(_) | HubError::Json(_) => StatusCode::BAD_REQUEST,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, Json(json!({ "error": err.to_string() }))).into_response()
}

async fn list_babysit_states<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path(repo_id): Path<String>,
) -> Response {
    let (_, store) = match hub.open_store(&repo_id) {
        Ok(pair) => pair,
        Err(err) => return err_response(&err),
    };
    let states = match store.list_pr_babysit_states() {
        Ok(list) => list,
        Err(err) => return err_response(&err),
    };
    Json(json!({ "babysitters": states })).into_response()
}

async fn get_babysit_status<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, number)): Path<(String, u64)>,
) -> Response {
    let (repo, store) = match hub.open_store(&repo_id) {
        Ok(pair) => pair,
        Err(err) => return err_response(&err),
    };
    let cfg = match effective_repo_integrations(&repo, &store) {
        Ok(c) => c,
        Err(err) => return err_response(&err),
    };
    let Some(binding) = cfg.github else {
        return (
            StatusCode::PRECONDITION_FAILED,
            Json(json!({ "error": "GitHub repository binding is not configured" })),
        )
            .into_response();
    };
    let key = match PrWatcherKey::new(&binding.owner, &binding.repo, number) {
        Ok(k) => k,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": err.to_string() })),
            )
                .into_response();
        }
    };
    match store.get_pr_babysit_state(&key) {
        Ok(Some(state)) => Json(state).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("No PR babysitter registered for PR #{number}") })),
        )
            .into_response(),
        Err(err) => err_response(&err),
    }
}

async fn post_stop_babysit<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, number)): Path<(String, u64)>,
) -> Response {
    match stop_pr_babysitter(&hub, &repo_id, number).await {
        Ok(state) => Json(state).into_response(),
        Err(err) => err_response(&err),
    }
}

async fn post_resume_babysit<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, number)): Path<(String, u64)>,
) -> Response {
    match resume_pr_babysitter(&hub, &repo_id, number).await {
        Ok(state) => Json(state).into_response(),
        Err(err) => err_response(&err),
    }
}

async fn post_merge_babysit_now<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, number)): Path<(String, u64)>,
) -> Response {
    match merge_pr_babysitter_now(&hub, &repo_id, number).await {
        Ok(MergePrNowOutcome::Merged { sha, method }) => Json(json!({
            "merged": true,
            "sha": sha,
            "method": method,
        }))
        .into_response(),
        Ok(MergePrNowOutcome::Refused { reasons }) => (
            StatusCode::CONFLICT,
            Json(json!({
                "merged": false,
                "reasons": reasons,
                "error": format!("Merge gate refused PR #{number} ({} blocking condition(s))", reasons.len()),
            })),
        )
            .into_response(),
        Err(err) => err_response(&err),
    }
}
