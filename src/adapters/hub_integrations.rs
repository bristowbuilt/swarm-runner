//! Dedicated Axum sub-router for GitHub & Linear integration settings,
//! connection tests, and per-repository integration bindings.

use std::path::Path as FsPath;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use crate::adapters::drivers::TurnExecutor;
use crate::adapters::hub::{AdvisorStore, HubError, HubEvent, RegisteredRepo, SwarmHub};
use crate::adapters::integrations::{
    detect_github_origin, github_auth_summary, is_gh_cli_installed, linear_auth_summary,
    probe_github_repo_permissions, test_github_connection, test_github_connection_for_repo,
    test_linear_connection,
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
        .route(
            "/api/repos/{repo_id}/integrations/github/probe",
            post(post_probe_repo_github::<E>),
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
            babysit_pr: crate::core::integrations::PrBabysitMode::UntilReady,
            babysit_max_fix_rounds: crate::core::integrations::DEFAULT_BABYSIT_MAX_FIX_ROUNDS,
            babysit_auto_merge: false,
            babysit_merge_method: crate::core::github::GitHubMergeMethod::Squash,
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

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct GitHubTestRequest {
    repo_id: Option<String>,
}

async fn post_test_github<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    body: Bytes,
) -> Response {
    let req: GitHubTestRequest = if body.is_empty() {
        GitHubTestRequest::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(parsed) => parsed,
            Err(err) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": format!("invalid JSON: {err}") })),
                )
                    .into_response();
            }
        }
    };
    let endpoints = hub.integration_endpoints();
    let repo_id = req
        .repo_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let Some(rid) = repo_id else {
        let result = test_github_connection(hub.hub_home(), &endpoints).await;
        return Json(result).into_response();
    };

    let (repo, store) = match hub.open_store(rid) {
        Ok(pair) => pair,
        Err(err) => return integrations_err_response(&err),
    };
    let cfg = match effective_repo_integrations(&repo, &store) {
        Ok(cfg) => cfg,
        Err(err) => return integrations_err_response(&err),
    };
    let target = cfg
        .github
        .as_ref()
        .map(|b| (b.owner.as_str(), b.repo.as_str()));
    let result =
        test_github_connection_for_repo(hub.hub_home(), &endpoints, Some(rid), target).await;
    Json(result).into_response()
}

async fn post_probe_repo_github<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path(repo_id): Path<String>,
) -> Response {
    let (repo, store) = match hub.open_store(&repo_id) {
        Ok(pair) => pair,
        Err(err) => return integrations_err_response(&err),
    };
    let cfg = match effective_repo_integrations(&repo, &store) {
        Ok(cfg) => cfg,
        Err(err) => return integrations_err_response(&err),
    };
    let Some(binding) = cfg.github else {
        return (
            StatusCode::PRECONDITION_FAILED,
            Json(json!({
                "error": "GitHub repository binding is not configured for this repository"
            })),
        )
            .into_response();
    };
    let endpoints = hub.integration_endpoints();
    let probe = probe_github_repo_permissions(
        hub.hub_home(),
        &endpoints,
        Some(&repo_id),
        &binding.owner,
        &binding.repo,
    )
    .await;
    Json(probe).into_response()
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
    Json(raw_val): Json<serde_json::Value>,
) -> Response {
    let mut cfg: RepoIntegrationsConfig = match serde_json::from_value(raw_val.clone()) {
        Ok(parsed) => parsed,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": format!("invalid integrations payload: {err}") })),
            )
                .into_response();
        }
    };
    let (_repo, store) = match hub.open_store(&repo_id) {
        Ok(pair) => pair,
        Err(err) => return integrations_err_response(&err),
    };
    // Preserve persisted `babysit_*` settings whenever the incoming `github` JSON object omits
    // those keys (e.g. legacy UI saves that only send owner/repo/pr_per_swarm/draft/base_branch).
    if let (Some(new_gh), Some(raw_gh)) = (
        cfg.github.as_mut(),
        raw_val.get("github").and_then(serde_json::Value::as_object),
    ) && let Ok(Some(prev_gh)) = store.get_repo_integrations().map(|c| c.github)
    {
        if !raw_gh.contains_key("babysit_pr") {
            new_gh.babysit_pr = prev_gh.babysit_pr;
        }
        if !raw_gh.contains_key("babysit_max_fix_rounds") {
            new_gh.babysit_max_fix_rounds = prev_gh.babysit_max_fix_rounds;
        }
        if !raw_gh.contains_key("babysit_auto_merge") {
            new_gh.babysit_auto_merge = prev_gh.babysit_auto_merge;
        }
        if !raw_gh.contains_key("babysit_merge_method") {
            new_gh.babysit_merge_method = prev_gh.babysit_merge_method;
        }
    }
    if let Err(err) = validate_repo_integrations_config(&cfg) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response();
    }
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

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "unit tests for server-side babysit setting preservation on partial UI save"
)]
mod tests {
    use std::fs;
    use std::sync::Arc;

    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode, header};
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use tower::ServiceExt;

    use super::build_integrations_router;
    use crate::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
    use crate::adapters::hub::{AdvisorStore, SwarmHub};
    use crate::core::github::GitHubMergeMethod;
    use crate::core::integrations::{GitHubRepoBinding, PrBabysitMode, RepoIntegrationsConfig};

    #[derive(Debug, Default)]
    struct DummyExec;
    impl TurnExecutor for DummyExec {
        fn execute_turn(&self, _: TurnRequest) -> BoxTurnFuture<'_> {
            Box::pin(async move {
                Ok(TurnOutcome {
                    session_id: None,
                    final_text: "ok".into(),
                    quota_exhausted: false,
                })
            })
        }
    }

    #[tokio::test]
    async fn put_repo_integrations_preserves_babysit_fields_when_ui_payload_omits_them() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("hub");
        let repo_dir = tmp.path().join("repo");
        fs::create_dir_all(&repo_dir).unwrap();

        let hub = Arc::new(SwarmHub::open(home, Arc::new(DummyExec)).unwrap());
        let reg = hub.register_repo(&repo_dir).unwrap();
        let store = AdvisorStore::open(&repo_dir).unwrap();
        store
            .save_repo_integrations(&RepoIntegrationsConfig {
                github: Some(GitHubRepoBinding {
                    owner: "acme".into(),
                    repo: "demo".into(),
                    pr_per_swarm: true,
                    draft_pr_default: true,
                    base_branch: Some("main".into()),
                    auto_detected: false,
                    babysit_pr: PrBabysitMode::UntilReady,
                    babysit_max_fix_rounds: 5,
                    babysit_auto_merge: true,
                    babysit_merge_method: GitHubMergeMethod::Rebase,
                }),
                linear: None,
            })
            .unwrap();

        let router = build_integrations_router(Arc::clone(&hub));
        // Exact payload shape sent by ui/hub/js/14_settings_integrations.js (omits babysit_* keys).
        let ui_payload = json!({
            "github": {
                "owner": "acme",
                "repo": "demo",
                "pr_per_swarm": true,
                "draft_pr_default": false,
                "base_branch": "main",
                "auto_detected": false
            },
            "linear": null
        });
        let req = Request::builder()
            .method("PUT")
            .uri(format!("/api/repos/{}/integrations", reg.id))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(ui_payload.to_string()))
            .unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["github"]["babysit_pr"].as_str(), Some("until_ready"));
        assert_eq!(body["github"]["babysit_max_fix_rounds"].as_u64(), Some(5));
        assert_eq!(body["github"]["babysit_auto_merge"].as_bool(), Some(true));
        assert_eq!(
            body["github"]["babysit_merge_method"].as_str(),
            Some("rebase")
        );
        assert_eq!(body["github"]["draft_pr_default"].as_bool(), Some(false));

        let reloaded = store.get_repo_integrations().unwrap().github.unwrap();
        assert_eq!(reloaded.babysit_pr, PrBabysitMode::UntilReady);
        assert_eq!(reloaded.babysit_max_fix_rounds, 5);
        assert!(reloaded.babysit_auto_merge);
        assert_eq!(reloaded.babysit_merge_method, GitHubMergeMethod::Rebase);

        // Explicit babysit_pr: "off" still updates cleanly when intentionally sent.
        let explicit_off = json!({
            "github": {
                "owner": "acme",
                "repo": "demo",
                "pr_per_swarm": true,
                "draft_pr_default": false,
                "base_branch": "main",
                "auto_detected": false,
                "babysit_pr": "off"
            },
            "linear": null
        });
        let req2 = Request::builder()
            .method("PUT")
            .uri(format!("/api/repos/{}/integrations", reg.id))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(explicit_off.to_string()))
            .unwrap();
        let resp2 = router.oneshot(req2).await.unwrap();
        assert_eq!(resp2.status(), StatusCode::OK);
        let reloaded2 = store.get_repo_integrations().unwrap().github.unwrap();
        assert_eq!(reloaded2.babysit_pr, PrBabysitMode::Off);
    }
}
