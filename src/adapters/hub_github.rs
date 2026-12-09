//! Dedicated Axum sub-router for full in-app GitHub operations:
//! Issues, Pull Requests, Reviews, Merge, Actions, Draft-Brief, and Push-PR.

use std::path::Path as FsPath;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::adapters::drivers::TurnExecutor;
use crate::adapters::github::{GitHubClient, GitHubError};
use crate::adapters::hub::lifecycle::github_pr::push_branch_to_origin;
use crate::adapters::hub::{AdvisorStore, HubError, HubEvent, RegisteredRepo, SwarmHub};
use crate::adapters::hub_integrations::effective_repo_integrations;
use crate::adapters::integrations::resolve_github_token_for_repo;
use crate::adapters::platform::background_tokio_command;
use crate::core::error::CoreError;
use crate::core::github::{
    CreateIssueInput, CreatePrInput, MergePrInput, SubmitReviewInput, UpdateIssueInput,
    summarize_ci_checks, validate_comment_body, validate_create_issue, validate_create_pr,
    validate_merge_pr, validate_safe_branch_name, validate_submit_review, validate_update_issue,
};
use crate::core::github_scope::repo_github_token_secret_key;
use crate::core::integrations::{
    ExternalIssueLink, GitHubRepoBinding, IntegrationProvider, format_issue_brief_prompt,
};
use crate::core::types::ProofTier;

/// Builds the GitHub HTTP sub-router, merged BEFORE `remote_auth_and_host_guard`.
pub fn build_github_router<E: TurnExecutor + 'static>(hub: Arc<SwarmHub<E>>) -> Router {
    let p = |s: &str| format!("/api/repos/{{repo_id}}/github{s}");
    Router::new()
        .route(&p("/issues"), get(list_issues::<E>).post(create_issue::<E>))
        .route(
            &p("/issues/{number}"),
            get(get_issue::<E>).patch(update_issue::<E>),
        )
        .route(
            &p("/issues/{number}/comments"),
            post(create_issue_comment::<E>),
        )
        .route(
            &p("/issues/{number}/draft-brief"),
            post(draft_issue_brief::<E>),
        )
        .route(&p("/pulls"), get(list_pulls::<E>).post(create_pull::<E>))
        .route(
            &p("/pulls/{number}"),
            get(get_pull::<E>).patch(update_pull::<E>),
        )
        .route(
            &p("/pulls/{number}/comments"),
            post(create_issue_comment::<E>),
        )
        .route(&p("/pulls/{number}/reviews"), post(submit_pull_review::<E>))
        .route(&p("/pulls/{number}/merge"), post(merge_pull::<E>))
        .route(&p("/actions/runs"), get(list_action_runs::<E>))
        .route(&p("/actions/runs/{run_id}/rerun"), post(rerun_action::<E>))
        .route(&p("/push-pr"), post(push_and_open_pr::<E>))
        .with_state(hub)
}

#[derive(Debug, Default, Deserialize)]
struct StateQuery {
    state: Option<String>,
}
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CommentBodyInput {
    body: String,
}
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct UpdatePullInput {
    title: Option<String>,
    body: Option<String>,
    state: Option<String>,
}
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct PushPrInput {
    title: String,
    body: Option<String>,
    branch: Option<String>,
    base: Option<String>,
    draft: Option<bool>,
}

struct ApiErr(StatusCode, String);
impl IntoResponse for ApiErr {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}
impl ApiErr {
    fn new(status: StatusCode, msg: &str) -> Self {
        Self(status, msg.to_owned())
    }
    fn precond(msg: &str) -> Self {
        Self(StatusCode::PRECONDITION_FAILED, msg.to_owned())
    }
}
impl From<CoreError> for ApiErr {
    fn from(e: CoreError) -> Self {
        Self::new(StatusCode::BAD_REQUEST, &e.to_string())
    }
}
impl From<HubError> for ApiErr {
    fn from(e: HubError) -> Self {
        let sc = match e {
            HubError::RepoNotFound(_) => StatusCode::NOT_FOUND,
            HubError::Core(_) | HubError::InvalidPath(_) | HubError::Json(_) => {
                StatusCode::BAD_REQUEST
            }
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self::new(sc, &e.to_string())
    }
}
impl From<GitHubError> for ApiErr {
    fn from(e: GitHubError) -> Self {
        let sc = match e {
            GitHubError::InvalidToken => StatusCode::PRECONDITION_FAILED,
            GitHubError::InvalidInput(_) => StatusCode::BAD_REQUEST,
            GitHubError::Forbidden(_) => StatusCode::FORBIDDEN,
            GitHubError::NotFound(_) => StatusCode::NOT_FOUND,
            GitHubError::Unprocessable(_) => StatusCode::UNPROCESSABLE_ENTITY,
            GitHubError::Unauthorized(_)
            | GitHubError::Upstream { .. }
            | GitHubError::Transport(_)
            | GitHubError::Parse(_)
            | GitHubError::GitPush(_) => StatusCode::BAD_GATEWAY,
        };
        Self::new(sc, &e.to_string())
    }
}

struct GitHubCtx {
    repo: RegisteredRepo,
    store: AdvisorStore,
    binding: GitHubRepoBinding,
    client: GitHubClient,
    token: String,
}

async fn resolve_ctx<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
) -> Result<GitHubCtx, ApiErr> {
    let (repo, store) = hub.open_store(repo_id)?;
    let cfg = effective_repo_integrations(&repo, &store)?;
    let binding = cfg.github.ok_or_else(|| {
        ApiErr::precond("GitHub repository binding is not configured for this repository")
    })?;
    let resolved = resolve_github_token_for_repo(hub.hub_home(), Some(repo_id))
        .await
        .ok_or_else(|| {
            ApiErr::precond(
                "GitHub token is not configured (save GITHUB_TOKEN in Settings -> Integrations)",
            )
        })?;
    let client = GitHubClient::new(hub.integration_endpoints(), resolved.token.clone())?
        .with_hub_home(hub.hub_home())
        .with_token_origin(resolved.origin())
        .with_project_token_key(repo_github_token_secret_key(repo_id));
    Ok(GitHubCtx {
        repo,
        store,
        binding,
        client,
        token: resolved.token,
    })
}

async fn list_issues<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path(repo_id): Path<String>,
    Query(q): Query<StateQuery>,
) -> Result<Response, ApiErr> {
    let ctx = resolve_ctx(&hub, &repo_id).await?;
    let (o, r) = (&ctx.binding.owner, &ctx.binding.repo);
    let issues = ctx.client.list_issues(o, r, q.state.as_deref()).await?;
    let links: Vec<ExternalIssueLink> = ctx
        .store
        .list_external_issue_links()
        .unwrap_or_default()
        .into_iter()
        .filter(|l| l.provider == IntegrationProvider::GitHub)
        .collect();
    Ok(Json(json!({ "issues": issues, "binding": ctx.binding, "links": links })).into_response())
}

async fn get_issue<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, number)): Path<(String, u64)>,
) -> Result<Response, ApiErr> {
    let ctx = resolve_ctx(&hub, &repo_id).await?;
    let (o, r) = (&ctx.binding.owner, &ctx.binding.repo);
    let issue = ctx.client.get_issue(o, r, number).await?;
    let comments = ctx.client.list_issue_comments(o, r, number).await?;
    let link = ctx
        .store
        .find_issue_link_by_external(IntegrationProvider::GitHub, &number.to_string())
        .ok()
        .flatten();
    Ok(Json(json!({ "issue": issue, "comments": comments, "link": link })).into_response())
}

async fn create_issue<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path(repo_id): Path<String>,
    Json(input): Json<CreateIssueInput>,
) -> Result<Response, ApiErr> {
    validate_create_issue(&input)?;
    let ctx = resolve_ctx(&hub, &repo_id).await?;
    let (o, r) = (&ctx.binding.owner, &ctx.binding.repo);
    let issue = ctx.client.create_issue(o, r, &input).await?;
    Ok((StatusCode::CREATED, Json(json!({ "issue": issue }))).into_response())
}

async fn update_issue<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, number)): Path<(String, u64)>,
    Json(mut input): Json<UpdateIssueInput>,
) -> Result<Response, ApiErr> {
    input.number = number;
    validate_update_issue(&input)?;
    let ctx = resolve_ctx(&hub, &repo_id).await?;
    let (o, r) = (&ctx.binding.owner, &ctx.binding.repo);
    let issue = ctx.client.update_issue(o, r, &input).await?;
    Ok(Json(json!({ "issue": issue })).into_response())
}

async fn create_issue_comment<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, number)): Path<(String, u64)>,
    Json(input): Json<CommentBodyInput>,
) -> Result<Response, ApiErr> {
    validate_comment_body(&input.body)?;
    let ctx = resolve_ctx(&hub, &repo_id).await?;
    let (o, r) = (&ctx.binding.owner, &ctx.binding.repo);
    let comment = ctx
        .client
        .create_issue_comment(o, r, number, &input.body)
        .await?;
    Ok((StatusCode::CREATED, Json(json!({ "comment": comment }))).into_response())
}

async fn draft_issue_brief<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, number)): Path<(String, u64)>,
) -> Result<Response, ApiErr> {
    let ctx = resolve_ctx(&hub, &repo_id).await?;
    let (o, r) = (&ctx.binding.owner, &ctx.binding.repo);
    let issue = ctx.client.get_issue(o, r, number).await?;
    let key = format!("#{number}");
    let goal = format_issue_brief_prompt(
        IntegrationProvider::GitHub,
        &key,
        &issue.title,
        issue.body.as_deref().unwrap_or(""),
        &issue.html_url,
        &issue.labels,
    );
    let brief_title = format!("GH {key}: {}", issue.title.trim());
    let locked = vec![format!(
        "Linked GitHub issue: {o}/{r} {key} ({})",
        issue.html_url
    )];
    let brief =
        hub.create_brief_proposal(&repo_id, &brief_title, &goal, &locked, ProofTier::Stateful)?;
    let external_id = number.to_string();
    let now = Utc::now().to_rfc3339();
    let existing = ctx
        .store
        .find_issue_link_by_external(IntegrationProvider::GitHub, &external_id)
        .ok()
        .flatten();
    let link = ExternalIssueLink {
        id: existing.as_ref().map_or_else(
            || format!("lnk-gh-{}", Uuid::new_v4().simple()),
            |l| l.id.clone(),
        ),
        provider: IntegrationProvider::GitHub,
        external_id,
        key,
        title: issue.title.clone(),
        url: issue.html_url.clone(),
        brief_id: Some(brief.id.clone()),
        run_id: existing.as_ref().and_then(|l| l.run_id.clone()),
        pr_number: existing.as_ref().and_then(|l| l.pr_number),
        pr_url: existing.as_ref().and_then(|l| l.pr_url.clone()),
        created_at_utc: existing.map_or_else(|| now.clone(), |l| l.created_at_utc),
        updated_at_utc: now,
    };
    ctx.store.upsert_external_issue_link(&link)?;
    hub.emit(HubEvent::ReposUpdated);
    Ok((
        StatusCode::CREATED,
        Json(json!({ "brief": brief, "link": link, "issue": issue })),
    )
        .into_response())
}

async fn list_pulls<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path(repo_id): Path<String>,
    Query(q): Query<StateQuery>,
) -> Result<Response, ApiErr> {
    let ctx = resolve_ctx(&hub, &repo_id).await?;
    let pulls = ctx
        .client
        .list_pulls(&ctx.binding.owner, &ctx.binding.repo, q.state.as_deref())
        .await?;
    Ok(Json(json!({ "pulls": pulls, "binding": ctx.binding })).into_response())
}

async fn get_pull<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, number)): Path<(String, u64)>,
) -> Result<Response, ApiErr> {
    let ctx = resolve_ctx(&hub, &repo_id).await?;
    let (o, r) = (&ctx.binding.owner, &ctx.binding.repo);
    let pull = ctx.client.get_pull(o, r, number).await?;
    let (files, comments, reviews, checks) = tokio::try_join!(
        ctx.client.list_pull_files(o, r, number),
        ctx.client.list_issue_comments(o, r, number),
        ctx.client.list_pull_reviews(o, r, number),
        ctx.client.list_check_runs(o, r, &pull.head_sha),
    )?;
    let ci_rollup = summarize_ci_checks(&checks);
    Ok(Json(json!({
        "pull": pull, "files": files, "comments": comments,
        "reviews": reviews, "checks": checks, "ci_rollup": ci_rollup,
    }))
    .into_response())
}

async fn create_pull<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path(repo_id): Path<String>,
    Json(input): Json<CreatePrInput>,
) -> Result<Response, ApiErr> {
    validate_create_pr(&input)?;
    let ctx = resolve_ctx(&hub, &repo_id).await?;
    let (o, r) = (&ctx.binding.owner, &ctx.binding.repo);
    let pull = ctx.client.create_pull(o, r, &input).await?;
    Ok((StatusCode::CREATED, Json(json!({ "pull": pull }))).into_response())
}

async fn update_pull<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, number)): Path<(String, u64)>,
    Json(input): Json<UpdatePullInput>,
) -> Result<Response, ApiErr> {
    let ctx = resolve_ctx(&hub, &repo_id).await?;
    let pull = ctx
        .client
        .update_pull(
            &ctx.binding.owner,
            &ctx.binding.repo,
            number,
            input.title.as_deref(),
            input.body.as_deref(),
            input.state.as_deref(),
        )
        .await?;
    Ok(Json(json!({ "pull": pull })).into_response())
}

async fn submit_pull_review<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, number)): Path<(String, u64)>,
    Json(mut input): Json<SubmitReviewInput>,
) -> Result<Response, ApiErr> {
    input.number = number;
    validate_submit_review(&input)?;
    let ctx = resolve_ctx(&hub, &repo_id).await?;
    let (o, r) = (&ctx.binding.owner, &ctx.binding.repo);
    let review = ctx.client.submit_pull_review(o, r, &input).await?;
    Ok(Json(json!({ "review": review })).into_response())
}

async fn merge_pull<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, number)): Path<(String, u64)>,
    Json(mut input): Json<MergePrInput>,
) -> Result<Response, ApiErr> {
    input.number = number;
    validate_merge_pr(&input)?;
    let ctx = resolve_ctx(&hub, &repo_id).await?;
    let (o, r) = (&ctx.binding.owner, &ctx.binding.repo);
    let res = ctx.client.merge_pull(o, r, &input).await?;
    Ok(Json(res).into_response())
}

async fn list_action_runs<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path(repo_id): Path<String>,
) -> Result<Response, ApiErr> {
    let ctx = resolve_ctx(&hub, &repo_id).await?;
    let runs = ctx
        .client
        .list_workflow_runs(&ctx.binding.owner, &ctx.binding.repo)
        .await?;
    Ok(Json(json!({ "runs": runs })).into_response())
}

async fn rerun_action<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, run_id)): Path<(String, u64)>,
) -> Result<Response, ApiErr> {
    let ctx = resolve_ctx(&hub, &repo_id).await?;
    ctx.client
        .rerun_workflow(&ctx.binding.owner, &ctx.binding.repo, run_id)
        .await?;
    Ok(Json(json!({ "rerun": true, "run_id": run_id })).into_response())
}

async fn push_and_open_pr<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path(repo_id): Path<String>,
    body: Bytes,
) -> Result<Response, ApiErr> {
    let ctx = resolve_ctx(&hub, &repo_id).await?;
    let input: PushPrInput = if body.is_empty() {
        PushPrInput::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| ApiErr::new(StatusCode::BAD_REQUEST, &format!("invalid JSON: {e}")))?
    };
    let repo_path = FsPath::new(&ctx.repo.path);
    let branch = match input
        .branch
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(b) => b.to_owned(),
        None => current_git_branch(repo_path).await.unwrap_or_default(),
    };
    validate_safe_branch_name(&branch)?;
    let base = input
        .base
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(ctx.binding.base_branch.as_deref())
        .unwrap_or("main")
        .to_owned();
    if branch == base {
        return Err(ApiErr::new(
            StatusCode::BAD_REQUEST,
            &format!(
                "cannot open a pull request from `{branch}` into `{base}`; switch to or specify a feature branch"
            ),
        ));
    }
    let pr_input = CreatePrInput {
        title: input.title,
        body: input.body,
        head: branch.clone(),
        base,
        draft: input.draft.unwrap_or(ctx.binding.draft_pr_default),
    };
    validate_create_pr(&pr_input)?;
    push_branch_to_origin(repo_path, &branch, hub.hub_home(), &ctx.token, true).await?;
    let pull = ctx
        .client
        .create_pull(&ctx.binding.owner, &ctx.binding.repo, &pr_input)
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "branch": branch, "pr_number": pull.number, "pr_url": pull.html_url, "pull": pull })),
    )
        .into_response())
}

async fn current_git_branch(repo_path: &FsPath) -> Option<String> {
    let out = background_tokio_command("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .kill_on_drop(true)
        .current_dir(repo_path)
        .output()
        .await
        .ok()?;
    let name = out
        .status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())?;
    (!name.is_empty() && name != "HEAD").then_some(name)
}
