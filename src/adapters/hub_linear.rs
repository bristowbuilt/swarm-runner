//! Dedicated Axum sub-router for in-app Linear workspace operations:
//! team metadata, issue listing/detail/CRUD, comments, Send to Advisor, and Create Brief.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::adapters::drivers::TurnExecutor;
use crate::adapters::hub::{AdvisorStore, HubError, SwarmHub};
use crate::adapters::linear::{
    LINEAR_DEFAULT_TIMEOUT, LinearClient, LinearClientError, LinearIssueListFilter,
};
use crate::core::integrations::{
    ExternalIssueLink, IntegrationProvider, LinearRepoBinding, format_issue_brief_prompt,
};
use crate::core::linear::{
    CreateLinearCommentInput, CreateLinearIssueInput, LinearIssue, UpdateLinearIssueInput,
    build_linear_brief_seed, validate_create_linear_comment, validate_create_linear_issue,
    validate_update_linear_issue,
};
use crate::core::types::ProofTier;

/// Builds the Linear HTTP sub-router.
///
/// Merged inside `build_hub_router_with_updater` BEFORE the fail-closed
/// `remote_auth_and_host_guard` middleware layer so every endpoint enforces
/// loopback or paired remote auth automatically.
pub fn build_linear_router<E: TurnExecutor + 'static>(hub: Arc<SwarmHub<E>>) -> Router {
    Router::new()
        .route(
            "/api/repos/{repo_id}/linear/metadata",
            get(get_linear_metadata::<E>),
        )
        .route(
            "/api/repos/{repo_id}/linear/issues",
            get(list_linear_issues::<E>).post(create_linear_issue::<E>),
        )
        .route(
            "/api/repos/{repo_id}/linear/issues/{issue_id}",
            get(get_linear_issue::<E>).patch(patch_linear_issue::<E>),
        )
        .route(
            "/api/repos/{repo_id}/linear/issues/{issue_id}/comments",
            post(create_linear_comment::<E>),
        )
        .route(
            "/api/repos/{repo_id}/linear/issues/{issue_id}/send-to-advisor",
            post(send_linear_issue_to_advisor::<E>),
        )
        .route(
            "/api/repos/{repo_id}/linear/issues/{issue_id}/create-brief",
            post(create_brief_from_linear_issue::<E>),
        )
        .with_state(hub)
}

#[derive(Debug, Default, Deserialize)]
struct ListLinearIssuesQuery {
    #[serde(default)]
    state_id: Option<String>,
    #[serde(default)]
    cycle_id: Option<String>,
    #[serde(default)]
    project_id: Option<String>,
    #[serde(default)]
    assignee_id: Option<String>,
    #[serde(default)]
    priority: Option<u8>,
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    limit: Option<u32>,
}

#[derive(Debug, Serialize)]
struct EnrichedLinearIssue {
    #[serde(flatten)]
    issue: LinearIssue,
    #[serde(skip_serializing_if = "Option::is_none")]
    link: Option<ExternalIssueLink>,
}

fn open_linear_context<E: TurnExecutor + 'static>(
    hub: &SwarmHub<E>,
    repo_id: &str,
) -> Result<(AdvisorStore, LinearClient, LinearRepoBinding), Box<Response>> {
    let (_repo, store) = hub
        .open_store(repo_id)
        .map_err(|e| Box::new(hub_err_response(&e)))?;
    let endpoints = hub.integration_endpoints();
    let client = LinearClient::from_hub(hub.hub_home(), &endpoints, LINEAR_DEFAULT_TIMEOUT)
        .map_err(|e| Box::new(linear_err_response(&e)))?;
    let cfg = store
        .get_repo_integrations()
        .map_err(|e| Box::new(hub_err_response(&e)))?;
    let Some(binding) = cfg.linear else {
        return Err(Box::new(
            (
                StatusCode::PRECONDITION_FAILED,
                Json(json!({
                    "error": "No Linear team is bound to this repository (configure a Linear team in Settings -> Integrations)",
                    "code": "missing_binding"
                })),
            )
                .into_response(),
        ));
    };
    Ok((store, client, binding))
}

async fn get_linear_metadata<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path(repo_id): Path<String>,
) -> Response {
    let (_store, client, binding) = match open_linear_context(&hub, &repo_id) {
        Ok(ctx) => ctx,
        Err(resp) => return *resp,
    };
    match client.fetch_team_metadata(&binding.team_id).await {
        Ok(meta) => Json(json!({
            "team": meta.team,
            "states": meta.states,
            "cycles": meta.cycles,
            "projects": meta.projects,
            "labels": meta.labels,
            "users": meta.users,
            "binding": binding,
        }))
        .into_response(),
        Err(err) => linear_err_response(&err),
    }
}

async fn list_linear_issues<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path(repo_id): Path<String>,
    Query(params): Query<ListLinearIssuesQuery>,
) -> Response {
    let (store, client, binding) = match open_linear_context(&hub, &repo_id) {
        Ok(ctx) => ctx,
        Err(resp) => return *resp,
    };
    let filter = LinearIssueListFilter {
        state_id: params.state_id,
        cycle_id: params.cycle_id,
        project_id: params.project_id,
        assignee_id: params.assignee_id,
        priority: params.priority,
        query: params.q,
        limit: params.limit,
    };
    let issues = match client.list_issues(&binding.team_id, &filter).await {
        Ok(list) => list,
        Err(err) => return linear_err_response(&err),
    };
    let links_by_ext: HashMap<String, ExternalIssueLink> = store
        .list_external_issue_links()
        .unwrap_or_default()
        .into_iter()
        .filter(|l| l.provider == IntegrationProvider::Linear)
        .map(|l| (l.external_id.clone(), l))
        .collect();
    let enriched: Vec<EnrichedLinearIssue> = issues
        .into_iter()
        .map(|issue| {
            let link = links_by_ext.get(&issue.id).cloned();
            EnrichedLinearIssue { issue, link }
        })
        .collect();
    Json(json!({ "issues": enriched, "binding": binding })).into_response()
}

async fn get_linear_issue<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, issue_id)): Path<(String, String)>,
) -> Response {
    let (store, client, binding) = match open_linear_context(&hub, &repo_id) {
        Ok(ctx) => ctx,
        Err(resp) => return *resp,
    };
    let (issue, comments) = match client.get_issue(&issue_id).await {
        Ok(pair) => pair,
        Err(err) => return linear_err_response(&err),
    };
    let metadata = match client.fetch_team_metadata(&binding.team_id).await {
        Ok(meta) => meta,
        Err(err) => return linear_err_response(&err),
    };
    let link = store
        .find_issue_link_by_external(IntegrationProvider::Linear, &issue.id)
        .ok()
        .flatten();
    Json(json!({
        "issue": issue,
        "comments": comments,
        "metadata": metadata,
        "link": link,
        "binding": binding,
    }))
    .into_response()
}

async fn create_linear_issue<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path(repo_id): Path<String>,
    Json(mut input): Json<CreateLinearIssueInput>,
) -> Response {
    let (_store, client, binding) = match open_linear_context(&hub, &repo_id) {
        Ok(ctx) => ctx,
        Err(resp) => return *resp,
    };
    if input.team_id.trim().is_empty() {
        input.team_id.clone_from(&binding.team_id);
    }
    if let Err(err) = validate_create_linear_issue(&input) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response();
    }
    match client.create_issue(&input).await {
        Ok(issue) => (StatusCode::CREATED, Json(json!({ "issue": issue }))).into_response(),
        Err(err) => linear_err_response(&err),
    }
}

async fn patch_linear_issue<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, issue_id)): Path<(String, String)>,
    Json(input): Json<UpdateLinearIssueInput>,
) -> Response {
    let (store, client, _binding) = match open_linear_context(&hub, &repo_id) {
        Ok(ctx) => ctx,
        Err(resp) => return *resp,
    };
    if let Err(err) = validate_update_linear_issue(&input) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response();
    }
    let issue = match client.update_issue(&issue_id, &input).await {
        Ok(updated) => updated,
        Err(err) => return linear_err_response(&err),
    };
    if let Ok(Some(mut link)) =
        store.find_issue_link_by_external(IntegrationProvider::Linear, &issue.id)
    {
        link.title.clone_from(&issue.title);
        link.updated_at_utc = Utc::now().to_rfc3339();
        let _ = store.upsert_external_issue_link(&link);
    }
    Json(json!({ "issue": issue })).into_response()
}

async fn create_linear_comment<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, issue_id)): Path<(String, String)>,
    Json(input): Json<CreateLinearCommentInput>,
) -> Response {
    let (_store, client, _binding) = match open_linear_context(&hub, &repo_id) {
        Ok(ctx) => ctx,
        Err(resp) => return *resp,
    };
    if let Err(err) = validate_create_linear_comment(&input) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response();
    }
    match client.create_comment(&issue_id, &input).await {
        Ok(comment) => (StatusCode::CREATED, Json(json!({ "comment": comment }))).into_response(),
        Err(err) => linear_err_response(&err),
    }
}

async fn send_linear_issue_to_advisor<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, issue_id)): Path<(String, String)>,
) -> Response {
    let (store, client, _binding) = match open_linear_context(&hub, &repo_id) {
        Ok(ctx) => ctx,
        Err(resp) => return *resp,
    };
    let (issue, _comments) = match client.get_issue(&issue_id).await {
        Ok(pair) => pair,
        Err(err) => return linear_err_response(&err),
    };
    let labels: Vec<String> = issue.labels.iter().map(|l| l.name.clone()).collect();
    let prompt = format_issue_brief_prompt(
        IntegrationProvider::Linear,
        &issue.identifier,
        &issue.title,
        issue.description.as_deref().unwrap_or(""),
        &issue.url,
        &labels,
    );
    let link = match upsert_linear_issue_link(&store, &issue, None) {
        Ok(l) => l,
        Err(err) => return hub_err_response(&err),
    };
    let msg = match hub.send_advisor_message(&repo_id, &prompt) {
        Ok(m) => m,
        Err(err) => return hub_err_response(&err),
    };
    Json(json!({ "link": link, "message": msg })).into_response()
}

async fn create_brief_from_linear_issue<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, issue_id)): Path<(String, String)>,
) -> Response {
    let (store, client, _binding) = match open_linear_context(&hub, &repo_id) {
        Ok(ctx) => ctx,
        Err(resp) => return *resp,
    };
    let (issue, _comments) = match client.get_issue(&issue_id).await {
        Ok(pair) => pair,
        Err(err) => return linear_err_response(&err),
    };
    let (title, goal, locked_decisions) = build_linear_brief_seed(&issue);
    let brief = match hub.create_brief_proposal(
        &repo_id,
        &title,
        &goal,
        &locked_decisions,
        ProofTier::Standard,
    ) {
        Ok(b) => b,
        Err(err) => return hub_err_response(&err),
    };
    let link = match upsert_linear_issue_link(&store, &issue, Some(brief.id.clone())) {
        Ok(l) => l,
        Err(err) => return hub_err_response(&err),
    };
    (
        StatusCode::CREATED,
        Json(json!({ "brief": brief, "link": link })),
    )
        .into_response()
}

fn upsert_linear_issue_link(
    store: &AdvisorStore,
    issue: &LinearIssue,
    brief_id: Option<String>,
) -> Result<ExternalIssueLink, HubError> {
    let now = Utc::now().to_rfc3339();
    let existing = store.find_issue_link_by_external(IntegrationProvider::Linear, &issue.id)?;
    let link = match existing {
        Some(mut prev) => {
            prev.key.clone_from(&issue.identifier);
            prev.title.clone_from(&issue.title);
            prev.url.clone_from(&issue.url);
            if let Some(bid) = brief_id {
                prev.brief_id = Some(bid);
            }
            prev.updated_at_utc = now;
            prev
        }
        None => ExternalIssueLink {
            id: format!("lnk-lin-{}", &Uuid::new_v4().simple().to_string()[..12]),
            provider: IntegrationProvider::Linear,
            external_id: issue.id.clone(),
            key: issue.identifier.clone(),
            title: issue.title.clone(),
            url: issue.url.clone(),
            brief_id,
            run_id: None,
            pr_number: None,
            pr_url: None,
            created_at_utc: now.clone(),
            updated_at_utc: now,
        },
    };
    store.upsert_external_issue_link(&link)?;
    Ok(link)
}

fn linear_err_response(err: &LinearClientError) -> Response {
    let (status, code) = match err {
        LinearClientError::MissingApiKey => (StatusCode::PRECONDITION_FAILED, "missing_api_key"),
        LinearClientError::InvalidInput(_) => (StatusCode::BAD_REQUEST, "invalid_input"),
        LinearClientError::NotFound(_) => (StatusCode::NOT_FOUND, "not_found"),
        LinearClientError::Upstream(_) => (StatusCode::BAD_GATEWAY, "upstream_error"),
    };
    (
        status,
        Json(json!({ "error": err.to_string(), "code": code })),
    )
        .into_response()
}

fn hub_err_response(err: &HubError) -> Response {
    let status = match err {
        HubError::RepoNotFound(_) | HubError::RunNotFound(_) => StatusCode::NOT_FOUND,
        HubError::AdvisorBusy(_) | HubError::SwarmAlreadyActive(_) => StatusCode::CONFLICT,
        HubError::Core(_) | HubError::InvalidPath(_) | HubError::Json(_) => StatusCode::BAD_REQUEST,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, Json(json!({ "error": err.to_string() }))).into_response()
}
