//! Dedicated Axum sub-router for GitHub & Linear integration settings,
//! connection tests, and per-repository integration bindings.

use std::path::Path as FsPath;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;

use crate::adapters::drivers::TurnExecutor;
use crate::adapters::hub::{AdvisorStore, HubError, HubEvent, RegisteredRepo, SwarmHub};
use crate::adapters::integrations::{
    detect_github_origin, github_auth_summary, is_gh_cli_installed, linear_auth_summary,
    test_github_connection, test_linear_connection,
};
use crate::core::integrations::{
    GitHubRepoBinding, RepoIntegrationsConfig, validate_repo_integrations_config,
};

/// Builds the integrations HTTP router.
///
/// Merged inside `build_hub_router_with_updater` BEFORE the fail-closed
/// `remote_auth_and_host_guard` middleware layer so all 5 endpoints enforce
/// loopback or paired remote auth automatically.
pub fn build_integrations_router<E: TurnExecutor + 'static>(hub: Arc<SwarmHub<E>>) -> Router {
    Router::new()
        .route(
            "/api/settings/integrations",
            get(get_settings_integrations::<E>),
        )
        .route(
            "/api/settings/integrations/github/test",
            post(post_test_github::<E>),
        )
        .route(
            "/api/settings/integrations/linear/test",
            post(post_test_linear::<E>),
        )
        .route(
            "/api/repos/{repo_id}/integrations",
            get(get_repo_integrations::<E>).put(put_repo_integrations::<E>),
        )
        .with_state(hub)
}

/// Computes the effective per-repo integrations config, auto-detecting GitHub
/// `origin` when no explicit GitHub binding has been saved yet.
pub fn effective_repo_integrations(
    repo: &RegisteredRepo,
    store: &AdvisorStore,
) -> Result<RepoIntegrationsConfig, HubError> {
    let mut cfg = store.get_repo_integrations()?;
    if cfg.github.is_none()
        && let Some((owner, repo_name)) = detect_github_origin(FsPath::new(&repo.path))
    {
        cfg.github = Some(GitHubRepoBinding {
            owner,
            repo: repo_name,
            pr_per_swarm: false,
            draft_pr_default: true,
            base_branch: None,
            auto_detected: true,
        });
    }
    Ok(cfg)
}

async fn get_settings_integrations<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
) -> Response {
    let github = github_auth_summary(hub.hub_home()).await;
    let linear = linear_auth_summary(hub.hub_home());
    let gh_cli_available = is_gh_cli_installed();
    Json(json!({
        "github": github,
        "linear": linear,
        "gh_cli_available": gh_cli_available,
    }))
    .into_response()
}

async fn post_test_github<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
) -> Response {
    let endpoints = hub.integration_endpoints();
    let result = test_github_connection(hub.hub_home(), &endpoints).await;
    Json(result).into_response()
}

async fn post_test_linear<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
) -> Response {
    let endpoints = hub.integration_endpoints();
    let result = test_linear_connection(hub.hub_home(), &endpoints).await;
    Json(result).into_response()
}

async fn get_repo_integrations<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path(repo_id): Path<String>,
) -> Response {
    let (repo, store) = match hub.open_store(&repo_id) {
        Ok(pair) => pair,
        Err(err) => return integrations_err_response(&err),
    };
    match effective_repo_integrations(&repo, &store) {
        Ok(cfg) => Json(cfg).into_response(),
        Err(err) => integrations_err_response(&err),
    }
}

async fn put_repo_integrations<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path(repo_id): Path<String>,
    Json(cfg): Json<RepoIntegrationsConfig>,
) -> Response {
    if let Err(err) = validate_repo_integrations_config(&cfg) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response();
    }
    let (_repo, store) = match hub.open_store(&repo_id) {
        Ok(pair) => pair,
        Err(err) => return integrations_err_response(&err),
    };
    if let Err(err) = store.save_repo_integrations(&cfg) {
        return integrations_err_response(&err);
    }
    hub.emit(HubEvent::SettingsUpdated);
    hub.emit(HubEvent::ReposUpdated);
    Json(cfg).into_response()
}

fn integrations_err_response(err: &HubError) -> Response {
    let status = match err {
        HubError::RepoNotFound(_) => StatusCode::NOT_FOUND,
        HubError::Core(_) | HubError::InvalidPath(_) | HubError::Json(_) => StatusCode::BAD_REQUEST,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, Json(json!({ "error": err.to_string() }))).into_response()
}
