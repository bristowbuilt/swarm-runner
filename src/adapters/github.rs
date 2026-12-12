//! GitHub REST v3 HTTP adapter and branch push helper.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::Duration;

use reqwest::{Method, StatusCode, header};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use thiserror::Error;

use crate::adapters::integrations::{
    IntegrationEndpoints, RepoProbeTarget, probe_repo_permissions_http,
};
use crate::adapters::secrets::redact_with_vault_secrets;
use crate::core::error::CoreError;
use crate::core::github::{
    CreateIssueInput, CreatePrInput, GitHubCheckRun, GitHubComment, GitHubIssue, GitHubPrFile,
    GitHubPrReview, GitHubPullRequest, GitHubWorkflowRun, MergePrInput, SubmitReviewInput,
    UpdateIssueInput, validate_comment_body, validate_create_issue, validate_create_pr,
    validate_merge_pr, validate_submit_review, validate_update_issue,
};
use crate::core::github_scope::{
    GitHubRepoProbeResult, GitHubTokenOrigin, format_forbidden_scope_error,
    format_repo_not_found_scope_error,
};
use crate::core::integrations::{TokenSource, is_valid_github_owner, is_valid_github_repo};
use crate::core::pr_babysit::{PrReviewSignal, PrReviewThread};
use crate::core::secrets::{mask_secret_value, redact_text_with_secrets};

const GITHUB_API_VERSION: &str = "2022-11-28";
const GITHUB_ACCEPT: &str = "application/vnd.github+json";
const GITHUB_USER_AGENT: &str = "swarm-runner";
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);

type GhRes<T> = Result<T, GitHubError>;

/// Typed error returned by the GitHub REST v3 adapter.
#[derive(Debug, Error)]
pub enum GitHubError {
    #[error("GitHub token must not be empty")]
    InvalidToken,
    #[error("{0}")]
    InvalidInput(String),
    #[error("GitHub authentication failed (401): {0}")]
    Unauthorized(String),
    #[error("GitHub access forbidden (403): {0}")]
    Forbidden(String),
    #[error("GitHub resource not found (404): {0}")]
    NotFound(String),
    #[error("GitHub rejected request (422): {0}")]
    Unprocessable(String),
    #[error("GitHub API error (HTTP {status}): {message}")]
    Upstream { status: u16, message: String },
    #[error("GitHub transport error: {0}")]
    Transport(String),
    #[error("GitHub response parse error: {0}")]
    Parse(String),
    #[error("git push failed: {0}")]
    GitPush(String),
}

impl From<CoreError> for GitHubError {
    fn from(err: CoreError) -> Self {
        Self::InvalidInput(err.to_string())
    }
}

/// Response returned when merging a Pull Request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MergePrResult {
    pub merged: bool,
    pub sha: Option<String>,
    pub message: String,
}

/// Live PR metadata snapshot for PR babysitting (includes `base_sha` and `mergeable_state`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubPullBabysitSnapshot {
    pub number: u64,
    pub state: String,
    pub draft: bool,
    pub merged: bool,
    pub mergeable_state: Option<String>,
    pub head_ref: String,
    pub head_sha: String,
    pub base_ref: String,
    pub base_sha: String,
    pub author: String,
    pub html_url: String,
}

/// Async GitHub REST v3 client targeting configurable `IntegrationEndpoints`.
#[derive(Debug, Clone)]
pub struct GitHubClient {
    base_url: String,
    token: String,
    hub_home: Option<PathBuf>,
    token_origin: GitHubTokenOrigin,
    project_token_key: Option<String>,
    http: reqwest::Client,
}

impl GitHubClient {
    pub fn new(ep: IntegrationEndpoints, token: impl Into<String>) -> GhRes<Self> {
        let token = token.into().trim().to_owned();
        if token.is_empty() {
            return Err(GitHubError::InvalidToken);
        }
        let mut base_url = ep.github_api_base;
        while base_url.ends_with('/') {
            base_url.pop();
        }
        let http = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .build()
            .map_err(|e| GitHubError::Transport(e.to_string()))?;
        let masked_hint = Some(mask_secret_value(&token));
        Ok(Self {
            base_url,
            token,
            hub_home: None,
            token_origin: GitHubTokenOrigin {
                source: TokenSource::None,
                secret_key: None,
                masked_hint,
            },
            project_token_key: None,
            http,
        })
    }

    #[must_use]
    pub fn with_hub_home(mut self, hub_home: impl Into<PathBuf>) -> Self {
        self.hub_home = Some(hub_home.into());
        self
    }

    #[must_use]
    pub fn with_token_origin(mut self, mut origin: GitHubTokenOrigin) -> Self {
        if origin.masked_hint.is_none() {
            origin.masked_hint = Some(mask_secret_value(&self.token));
        }
        self.token_origin = origin;
        self
    }

    #[must_use]
    pub fn with_token_source(mut self, source: TokenSource) -> Self {
        self.token_origin.source = source;
        self
    }

    #[must_use]
    pub fn with_project_token_key(mut self, key: impl Into<String>) -> Self {
        self.project_token_key = Some(key.into());
        self
    }

    fn scrub(&self, raw: &str) -> String {
        let s = self
            .hub_home
            .as_deref()
            .map_or_else(|| raw.to_owned(), |h| redact_with_vault_secrets(h, raw));
        redact_text_with_secrets(&s, &[self.token.as_str()])
    }

    async fn send_raw(
        &self,
        m: Method,
        o: &str,
        r: &str,
        suffix: &str,
        body: Option<Value>,
    ) -> GhRes<reqwest::Response> {
        let url = format!("{}/repos/{o}/{r}{suffix}", self.base_url);
        let mut req = self
            .http
            .request(m, url)
            .header(header::AUTHORIZATION, format!("Bearer {}", self.token))
            .header(header::ACCEPT, GITHUB_ACCEPT)
            .header("X-GitHub-Api-Version", GITHUB_API_VERSION)
            .header(header::USER_AGENT, GITHUB_USER_AGENT);
        if let Some(payload) = body {
            req = req.json(&payload);
        }
        req.send()
            .await
            .map_err(|e| GitHubError::Transport(self.scrub(&e.to_string())))
    }

    async fn is_repo_root_not_found(&self, o: &str, r: &str) -> bool {
        self.send_raw(Method::GET, o, r, "", None)
            .await
            .is_ok_and(|resp| resp.status() == StatusCode::NOT_FOUND)
    }

    async fn req(
        &self,
        m: Method,
        o: &str,
        r: &str,
        suffix: &str,
        body: Option<Value>,
    ) -> GhRes<Value> {
        if !is_valid_github_owner(o) || !is_valid_github_repo(r) {
            return Err(GitHubError::InvalidInput(format!("invalid repo '{o}/{r}'")));
        }
        let method_name = m.as_str().to_owned();
        let resp = self.send_raw(m, o, r, suffix, body).await?;
        let status = resp.status();
        let accepted = header_str(&resp, "x-accepted-github-permissions");
        let scopes = header_str(&resp, "x-oauth-scopes");
        let text = resp
            .text()
            .await
            .map_err(|e| GitHubError::Transport(self.scrub(&e.to_string())))?;
        if !status.is_success() {
            let safe = self.scrub(&extract_error_message(&text));
            return Err(match status {
                StatusCode::UNAUTHORIZED => GitHubError::Unauthorized(safe),
                StatusCode::FORBIDDEN => {
                    let mut msg = format_forbidden_scope_error(
                        &method_name,
                        suffix,
                        o,
                        r,
                        &self.token_origin,
                        accepted.as_deref(),
                        scopes.as_deref(),
                        &safe,
                    );
                    if let Some(key) = self
                        .project_token_key
                        .as_deref()
                        .map(str::trim)
                        .filter(|k| !k.is_empty())
                    {
                        let _ = write!(
                            msg,
                            " Or set a per-project token in Settings -> Secrets under `{key}`."
                        );
                    }
                    GitHubError::Forbidden(self.scrub(&msg))
                }
                StatusCode::NOT_FOUND => {
                    if suffix.is_empty() || self.is_repo_root_not_found(o, r).await {
                        let msg = format_repo_not_found_scope_error(
                            o,
                            r,
                            &self.token_origin,
                            self.project_token_key.as_deref(),
                            &safe,
                        );
                        GitHubError::NotFound(self.scrub(&msg))
                    } else {
                        GitHubError::NotFound(safe)
                    }
                }
                StatusCode::UNPROCESSABLE_ENTITY => GitHubError::Unprocessable(safe),
                _ => GitHubError::Upstream {
                    status: status.as_u16(),
                    message: safe,
                },
            });
        }
        if text.trim().is_empty() {
            return Ok(json!({}));
        }
        serde_json::from_str(&text).map_err(|e| GitHubError::Parse(self.scrub(&e.to_string())))
    }

    fn decode<T: DeserializeOwned>(&self, mut v: Value) -> GhRes<T> {
        normalize_gh_object(&mut v);
        serde_json::from_value(v).map_err(|e| GitHubError::Parse(self.scrub(&e.to_string())))
    }

    fn decode_vec<T: DeserializeOwned>(&self, v: Value) -> GhRes<Vec<T>> {
        let Value::Array(items) = v else {
            return Err(GitHubError::Parse("expected JSON array".into()));
        };
        items.into_iter().map(|i| self.decode(i)).collect()
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: Method,
        owner: &str,
        repo: &str,
        suffix: &str,
        body: Option<Value>,
    ) -> GhRes<T> {
        self.decode(self.req(method, owner, repo, suffix, body).await?)
    }

    async fn call_vec<T: DeserializeOwned>(&self, o: &str, r: &str, s: &str) -> GhRes<Vec<T>> {
        self.decode_vec(self.req(Method::GET, o, r, s, None).await?)
    }

    pub async fn list_issues(&self, o: &str, r: &str, st: Option<&str>) -> GhRes<Vec<GitHubIssue>> {
        let suffix = format!("/issues?state={}&per_page=50", normalize_state(st)?);
        let Value::Array(items) = self.req(Method::GET, o, r, &suffix, None).await? else {
            return Err(GitHubError::Parse("expected JSON array for issues".into()));
        };
        items
            .into_iter()
            .filter(|i| i.get("pull_request").is_none_or(Value::is_null))
            .map(|i| self.decode(i))
            .collect()
    }

    pub async fn get_issue(&self, o: &str, r: &str, num: u64) -> GhRes<GitHubIssue> {
        ensure_pos("issue number", num)?;
        self.call(Method::GET, o, r, &format!("/issues/{num}"), None)
            .await
    }

    pub async fn create_issue(
        &self,
        o: &str,
        r: &str,
        inp: &CreateIssueInput,
    ) -> GhRes<GitHubIssue> {
        validate_create_issue(inp)?;
        let mut body = Map::from_iter([("title".into(), json!(inp.title.trim()))]);
        opt_insert(&mut body, "body", inp.body.as_deref());
        if !inp.labels.is_empty() {
            let ls: Vec<&str> = inp.labels.iter().map(|s| s.trim()).collect();
            body.insert("labels".into(), json!(ls));
        }
        self.call(Method::POST, o, r, "/issues", Some(Value::Object(body)))
            .await
    }

    pub async fn update_issue(
        &self,
        o: &str,
        r: &str,
        inp: &UpdateIssueInput,
    ) -> GhRes<GitHubIssue> {
        validate_update_issue(inp)?;
        let mut body = Map::new();
        opt_insert(&mut body, "title", inp.title.as_deref());
        opt_insert(&mut body, "body", inp.body.as_deref());
        if let Some(s) = inp.state.as_deref() {
            body.insert("state".into(), json!(s));
        }
        if let Some(l) = inp.labels.as_ref() {
            let ls: Vec<&str> = l.iter().map(|s| s.trim()).collect();
            body.insert("labels".into(), json!(ls));
        }
        let s = format!("/issues/{}", inp.number);
        self.call(Method::PATCH, o, r, &s, Some(Value::Object(body)))
            .await
    }

    pub async fn list_issue_comments(
        &self,
        o: &str,
        r: &str,
        num: u64,
    ) -> GhRes<Vec<GitHubComment>> {
        ensure_pos("issue number", num)?;
        self.call_vec(o, r, &format!("/issues/{num}/comments?per_page=100"))
            .await
    }

    pub async fn create_issue_comment(
        &self,
        o: &str,
        r: &str,
        num: u64,
        body: &str,
    ) -> GhRes<GitHubComment> {
        ensure_pos("issue number", num)?;
        validate_comment_body(body)?;
        let s = format!("/issues/{num}/comments");
        self.call(Method::POST, o, r, &s, Some(json!({ "body": body.trim() })))
            .await
    }

    pub async fn list_pulls(
        &self,
        o: &str,
        r: &str,
        st: Option<&str>,
    ) -> GhRes<Vec<GitHubPullRequest>> {
        let s = format!("/pulls?state={}&per_page=50", normalize_state(st)?);
        self.call_vec(o, r, &s).await
    }

    pub async fn get_pull(&self, o: &str, r: &str, num: u64) -> GhRes<GitHubPullRequest> {
        ensure_pos("pull request number", num)?;
        self.call(Method::GET, o, r, &format!("/pulls/{num}"), None)
            .await
    }

    pub async fn create_pull(
        &self,
        o: &str,
        r: &str,
        inp: &CreatePrInput,
    ) -> GhRes<GitHubPullRequest> {
        validate_create_pr(inp)?;
        let mut body = Map::from_iter([
            ("title".into(), json!(inp.title.trim())),
            ("head".into(), json!(inp.head.trim())),
            ("base".into(), json!(inp.base.trim())),
            ("draft".into(), json!(inp.draft)),
        ]);
        opt_insert(&mut body, "body", inp.body.as_deref());
        self.call(Method::POST, o, r, "/pulls", Some(Value::Object(body)))
            .await
    }

    pub async fn update_pull(
        &self,
        o: &str,
        r: &str,
        num: u64,
        title: Option<&str>,
        body_text: Option<&str>,
        state: Option<&str>,
    ) -> GhRes<GitHubPullRequest> {
        ensure_pos("pull request number", num)?;
        let mut body = Map::new();
        for (k, v) in [("title", title), ("body", body_text)] {
            if let Some(s) = v {
                if s.trim().is_empty() {
                    return Err(GitHubError::InvalidInput(format!(
                        "PR {k} must not be empty"
                    )));
                }
                body.insert(k.into(), json!(s.trim()));
            }
        }
        if let Some(s) = state {
            if !matches!(s, "open" | "closed") {
                return Err(GitHubError::InvalidInput(format!("invalid PR state '{s}'")));
            }
            body.insert("state".into(), json!(s));
        }
        if body.is_empty() {
            return Err(GitHubError::InvalidInput(
                "PR update requires a field".into(),
            ));
        }
        let s = format!("/pulls/{num}");
        self.call(Method::PATCH, o, r, &s, Some(Value::Object(body)))
            .await
    }

    pub async fn list_pull_files(&self, o: &str, r: &str, num: u64) -> GhRes<Vec<GitHubPrFile>> {
        ensure_pos("pull request number", num)?;
        self.call_vec(o, r, &format!("/pulls/{num}/files?per_page=100"))
            .await
    }

    pub async fn list_pull_reviews(
        &self,
        o: &str,
        r: &str,
        num: u64,
    ) -> GhRes<Vec<GitHubPrReview>> {
        ensure_pos("pull request number", num)?;
        self.call_vec(o, r, &format!("/pulls/{num}/reviews?per_page=100"))
            .await
    }

    pub async fn submit_pull_review(
        &self,
        o: &str,
        r: &str,
        inp: &SubmitReviewInput,
    ) -> GhRes<GitHubPrReview> {
        validate_submit_review(inp)?;
        let mut body = Map::from_iter([("event".into(), json!(inp.event.as_github_api_event()))]);
        opt_insert(&mut body, "body", inp.body.as_deref());
        let s = format!("/pulls/{}/reviews", inp.number);
        self.call(Method::POST, o, r, &s, Some(Value::Object(body)))
            .await
    }

    pub async fn merge_pull(&self, o: &str, r: &str, inp: &MergePrInput) -> GhRes<MergePrResult> {
        self.merge_pull_with_sha(o, r, inp, None).await
    }

    /// Merges a Pull Request, optionally pinning `sha` so GitHub rejects the merge if a concurrent
    /// push moved `HEAD` between verification and merge.
    pub async fn merge_pull_with_sha(
        &self,
        o: &str,
        r: &str,
        inp: &MergePrInput,
        expected_head_sha: Option<&str>,
    ) -> GhRes<MergePrResult> {
        validate_merge_pr(inp)?;
        let mut body = Map::from_iter([("merge_method".into(), json!(inp.method.as_str()))]);
        opt_insert(&mut body, "commit_title", inp.commit_title.as_deref());
        opt_insert(&mut body, "commit_message", inp.commit_message.as_deref());
        opt_insert(&mut body, "sha", expected_head_sha);
        let s = format!("/pulls/{}/merge", inp.number);
        self.call(Method::PUT, o, r, &s, Some(Value::Object(body)))
            .await
    }

    pub async fn list_check_runs(
        &self,
        o: &str,
        r: &str,
        git_ref: &str,
    ) -> GhRes<Vec<GitHubCheckRun>> {
        if git_ref.trim().is_empty() {
            return Ok(Vec::new());
        }
        let s = format!("/commits/{}/check-runs?per_page=100", git_ref.trim());
        let mut val = self.req(Method::GET, o, r, &s, None).await?;
        let arr = val.get_mut("check_runs").map_or(Value::Null, Value::take);
        self.decode_vec(arr)
    }

    pub async fn list_workflow_runs(&self, o: &str, r: &str) -> GhRes<Vec<GitHubWorkflowRun>> {
        let mut val = self
            .req(Method::GET, o, r, "/actions/runs?per_page=30", None)
            .await?;
        let arr = val
            .get_mut("workflow_runs")
            .map_or(Value::Null, Value::take);
        self.decode_vec(arr)
    }

    pub async fn rerun_workflow(&self, o: &str, r: &str, run_id: u64) -> GhRes<()> {
        ensure_pos("workflow run id", run_id)?;
        let s = format!("/actions/runs/{run_id}/rerun");
        let _ = self.req(Method::POST, o, r, &s, None).await?;
        Ok(())
    }

    /// Fetches live PR details including `base.sha` and `mergeable_state` for babysitting.
    pub async fn get_pull_babysit_snapshot(
        &self,
        o: &str,
        r: &str,
        num: u64,
    ) -> GhRes<GitHubPullBabysitSnapshot> {
        ensure_pos("pull request number", num)?;
        let val = self
            .req(Method::GET, o, r, &format!("/pulls/{num}"), None)
            .await?;
        let str_at = |obj: &Value, k: &str| {
            obj.get(k)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        let head = val.get("head").unwrap_or(&Value::Null);
        let base = val.get("base").unwrap_or(&Value::Null);
        let author = val
            .get("user")
            .and_then(|u| u.get("login"))
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        Ok(GitHubPullBabysitSnapshot {
            number: val.get("number").and_then(Value::as_u64).unwrap_or(num),
            state: str_at(&val, "state"),
            draft: val.get("draft").and_then(Value::as_bool).unwrap_or(false),
            merged: val.get("merged").and_then(Value::as_bool).unwrap_or(false),
            mergeable_state: val
                .get("mergeable_state")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            head_ref: str_at(head, "ref"),
            head_sha: str_at(head, "sha"),
            base_ref: str_at(base, "ref"),
            base_sha: str_at(base, "sha"),
            author,
            html_url: str_at(&val, "html_url"),
        })
    }

    /// Fetches PR reviews including `commit_id` for gating review-bot completion tracking.
    pub async fn list_pull_review_signals(
        &self,
        o: &str,
        r: &str,
        num: u64,
    ) -> GhRes<Vec<PrReviewSignal>> {
        ensure_pos("pull request number", num)?;
        let val = self
            .req(
                Method::GET,
                o,
                r,
                &format!("/pulls/{num}/reviews?per_page=100"),
                None,
            )
            .await?;
        let Value::Array(items) = val else {
            return Ok(Vec::new());
        };
        Ok(items
            .into_iter()
            .map(|item| PrReviewSignal {
                id: item.get("id").and_then(Value::as_u64).unwrap_or(0),
                author: item
                    .get("user")
                    .and_then(|u| u.get("login"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned(),
                state: item
                    .get("state")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                commit_sha: item
                    .get("commit_id")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                body: item
                    .get("body")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
            })
            .collect())
    }

    /// Fetches PR review threads with real `isResolved` status via GitHub GraphQL
    /// (`pullRequest.reviewThreads(last: 100)`). Falls back to REST `/pulls/{num}/comments`
    /// ONLY when `/graphql` returns 404 (e.g. REST-only mock server); transient/auth errors
    /// always propagate fail-closed.
    pub async fn list_pull_review_threads(
        &self,
        o: &str,
        r: &str,
        num: u64,
    ) -> GhRes<Vec<PrReviewThread>> {
        ensure_pos("pull request number", num)?;
        if !is_valid_github_owner(o) || !is_valid_github_repo(r) {
            return Err(GitHubError::InvalidInput(format!("invalid repo '{o}/{r}'")));
        }
        match self.fetch_review_threads_graphql(o, r, num).await {
            Ok(threads) => Ok(threads),
            Err(GitHubError::NotFound(_)) => self.fetch_review_threads_rest(o, r, num).await,
            Err(err) => Err(err),
        }
    }

    async fn fetch_review_threads_graphql(
        &self,
        o: &str,
        r: &str,
        num: u64,
    ) -> GhRes<Vec<PrReviewThread>> {
        const QUERY: &str = "query($owner: String!, $repo: String!, $number: Int!) {
            repository(owner: $owner, name: $repo) {
                pullRequest(number: $number) {
                    reviewThreads(last: 100) {
                        nodes {
                            id
                            isResolved
                            path
                            line
                            originalLine
                            comments(first: 50) {
                                nodes {
                                    author { login }
                                    body
                                }
                            }
                        }
                    }
                }
            }
        }";
        let url = format!("{}/graphql", self.base_url);
        let resp = self
            .http
            .post(url)
            .header(header::AUTHORIZATION, format!("Bearer {}", self.token))
            .header(header::ACCEPT, GITHUB_ACCEPT)
            .header(header::USER_AGENT, GITHUB_USER_AGENT)
            .json(&json!({
                "query": QUERY,
                "variables": { "owner": o, "repo": r, "number": num }
            }))
            .send()
            .await
            .map_err(|e| GitHubError::Transport(self.scrub(&e.to_string())))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| GitHubError::Transport(self.scrub(&e.to_string())))?;
        if !status.is_success() {
            let safe = self.scrub(&extract_error_message(&text));
            return Err(match status {
                StatusCode::UNAUTHORIZED => GitHubError::Unauthorized(safe),
                StatusCode::FORBIDDEN => GitHubError::Forbidden(safe),
                StatusCode::NOT_FOUND => GitHubError::NotFound(safe),
                _ => GitHubError::Upstream {
                    status: status.as_u16(),
                    message: safe,
                },
            });
        }
        let val: Value = serde_json::from_str(&text)
            .map_err(|e| GitHubError::Parse(self.scrub(&e.to_string())))?;
        if let Some(errs) = val.get("errors").and_then(Value::as_array)
            && !errs.is_empty()
        {
            let msg = errs
                .first()
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("GraphQL error");
            return Err(GitHubError::Upstream {
                status: 200,
                message: self.scrub(msg),
            });
        }
        let Some(nodes) = val
            .get("data")
            .and_then(|d| d.get("repository"))
            .and_then(|rp| rp.get("pullRequest"))
            .and_then(|pr| pr.get("reviewThreads"))
            .and_then(|rt| rt.get("nodes"))
            .and_then(Value::as_array)
        else {
            return Err(GitHubError::Parse(
                "missing data.repository.pullRequest.reviewThreads.nodes".to_owned(),
            ));
        };
        Ok(nodes.iter().map(parse_graphql_review_thread).collect())
    }

    async fn fetch_review_threads_rest(
        &self,
        o: &str,
        r: &str,
        num: u64,
    ) -> GhRes<Vec<PrReviewThread>> {
        let val = self
            .req(
                Method::GET,
                o,
                r,
                &format!("/pulls/{num}/comments?per_page=100"),
                None,
            )
            .await?;
        let Value::Array(items) = val else {
            return Err(GitHubError::Parse(
                "expected JSON array for pull review comments".to_owned(),
            ));
        };
        Ok(parse_rest_review_threads(&items))
    }

    /// Fetches required status check names from base-branch rulesets and classic branch protection.
    /// Treats 403/404 as "no protection configured" (empty), while propagating transient/auth errors
    /// (5xx, 429, 401, transport) fail-closed.
    pub async fn list_required_status_checks(
        &self,
        o: &str,
        r: &str,
        base_branch: &str,
    ) -> GhRes<Vec<String>> {
        let base = base_branch.trim();
        if base.is_empty() {
            return Ok(Vec::new());
        }
        let mut checks = std::collections::BTreeSet::new();
        match self
            .req(Method::GET, o, r, &format!("/rules/branches/{base}"), None)
            .await
        {
            Ok(Value::Array(rules)) => {
                for rule in rules {
                    if rule.get("type").and_then(Value::as_str) == Some("required_status_checks")
                        && let Some(arr) = rule
                            .get("parameters")
                            .and_then(|p| p.get("required_status_checks"))
                            .and_then(Value::as_array)
                    {
                        for item in arr {
                            if let Some(ctx) = item.get("context").and_then(Value::as_str)
                                && !ctx.trim().is_empty()
                            {
                                checks.insert(ctx.trim().to_owned());
                            }
                        }
                    }
                }
            }
            Ok(_) | Err(GitHubError::NotFound(_) | GitHubError::Forbidden(_)) => {}
            Err(err) => return Err(err),
        }
        match self
            .req(
                Method::GET,
                o,
                r,
                &format!("/branches/{base}/protection/required_status_checks"),
                None,
            )
            .await
        {
            Ok(prot) => {
                if let Some(arr) = prot.get("contexts").and_then(Value::as_array) {
                    for ctx in arr.iter().filter_map(Value::as_str) {
                        if !ctx.trim().is_empty() {
                            checks.insert(ctx.trim().to_owned());
                        }
                    }
                }
                if let Some(arr) = prot.get("checks").and_then(Value::as_array) {
                    for item in arr {
                        if let Some(ctx) = item.get("context").and_then(Value::as_str)
                            && !ctx.trim().is_empty()
                        {
                            checks.insert(ctx.trim().to_owned());
                        }
                    }
                }
            }
            Err(GitHubError::NotFound(_) | GitHubError::Forbidden(_)) => {}
            Err(err) => return Err(err),
        }
        Ok(checks.into_iter().collect())
    }

    /// Lists files changed between `base_old` and `base_new` via REST compare endpoint.
    pub async fn compare_changed_files(
        &self,
        o: &str,
        r: &str,
        base_old: &str,
        base_new: &str,
    ) -> GhRes<Vec<String>> {
        let (old, new) = (base_old.trim(), base_new.trim());
        if old.is_empty() || new.is_empty() || old == new {
            return Ok(Vec::new());
        }
        let val = self
            .req(Method::GET, o, r, &format!("/compare/{old}...{new}"), None)
            .await?;
        let files = val
            .get("files")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|f| f.get("filename").and_then(Value::as_str))
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        Ok(files)
    }

    /// Fetches scrubbed plain-text logs for a GitHub Actions job (capped to last 32 KiB).
    pub async fn get_job_logs(&self, o: &str, r: &str, job_id: u64) -> GhRes<String> {
        ensure_pos("job id", job_id)?;
        if !is_valid_github_owner(o) || !is_valid_github_repo(r) {
            return Err(GitHubError::InvalidInput(format!("invalid repo '{o}/{r}'")));
        }
        let resp = self
            .send_raw(
                Method::GET,
                o,
                r,
                &format!("/actions/jobs/{job_id}/logs"),
                None,
            )
            .await?;
        if !resp.status().is_success() {
            return Err(GitHubError::Upstream {
                status: resp.status().as_u16(),
                message: format!("failed to fetch job {job_id} logs"),
            });
        }
        let raw = resp
            .text()
            .await
            .map_err(|e| GitHubError::Transport(self.scrub(&e.to_string())))?;
        let safe = self.scrub(&raw);
        let max_bytes = 32 * 1024;
        if safe.len() <= max_bytes {
            Ok(safe)
        } else {
            let mut start = safe.len() - max_bytes;
            while start < safe.len() && !safe.is_char_boundary(start) {
                start += 1;
            }
            Ok(safe[start..].to_owned())
        }
    }

    /// Probes the resolved token's repository capabilities (read repo, read/write issues,
    /// push / `Contents: write`, and open PR / `Pull requests: write`) without mutating state.
    pub async fn probe_repo_permissions(&self, o: &str, r: &str) -> GitHubRepoProbeResult {
        let target = RepoProbeTarget {
            base_url: &self.base_url,
            token: &self.token,
            hub_home: self.hub_home.as_deref(),
            origin: &self.token_origin,
            project_token_key: self.project_token_key.as_deref(),
            owner: o,
            repo: r,
        };
        probe_repo_permissions_http(&self.http, &target).await
    }
}

fn format_thread_conversation<'a>(
    first_body: &str,
    replies: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> String {
    let mut out = first_body.to_owned();
    for (reply_author, reply_body) in replies {
        out.push_str("\n\n@");
        out.push_str(reply_author);
        out.push_str(": ");
        out.push_str(reply_body);
    }
    out
}

fn parse_graphql_review_thread(node: &Value) -> PrReviewThread {
    let comments = node
        .get("comments")
        .and_then(|c| c.get("nodes"))
        .and_then(Value::as_array);
    let first_comment = comments.and_then(|a| a.first());
    let author = first_comment
        .and_then(|c| c.get("author"))
        .and_then(|a| a.get("login"))
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_owned();
    let first_body = first_comment
        .and_then(|c| c.get("body"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let body = format_thread_conversation(
        first_body,
        comments.into_iter().flat_map(|nodes| {
            nodes.iter().skip(1).map(|c| {
                let reply_author = c
                    .get("author")
                    .and_then(|a| a.get("login"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let reply_body = c.get("body").and_then(Value::as_str).unwrap_or_default();
                (reply_author, reply_body)
            })
        }),
    );
    let line = node
        .get("line")
        .or_else(|| node.get("originalLine"))
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok());
    PrReviewThread {
        id: node
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        is_resolved: node
            .get("isResolved")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        author,
        path: node
            .get("path")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        line,
        body,
    }
}

fn parse_rest_review_threads(items: &[Value]) -> Vec<PrReviewThread> {
    let mut replies_by_root: std::collections::BTreeMap<u64, Vec<(&str, &str)>> =
        std::collections::BTreeMap::new();
    for item in items {
        if let Some(root_id) = item.get("in_reply_to_id").and_then(Value::as_u64) {
            let reply_author = item
                .get("user")
                .and_then(|u| u.get("login"))
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let reply_body = item.get("body").and_then(Value::as_str).unwrap_or_default();
            replies_by_root
                .entry(root_id)
                .or_default()
                .push((reply_author, reply_body));
        }
    }

    items
        .iter()
        .filter(|item| item.get("in_reply_to_id").is_none_or(Value::is_null))
        .map(|item| {
            let numeric_id = item.get("id").and_then(Value::as_u64);
            let id = numeric_id.map_or_else(String::new, |n| n.to_string());
            let line = item
                .get("line")
                .or_else(|| item.get("original_line"))
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok());
            let first_body = item.get("body").and_then(Value::as_str).unwrap_or_default();
            let body = format_thread_conversation(
                first_body,
                numeric_id
                    .and_then(|root| replies_by_root.get(&root))
                    .into_iter()
                    .flat_map(|v| v.iter().copied()),
            );
            PrReviewThread {
                id,
                is_resolved: item
                    .get("is_resolved")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                author: item
                    .get("user")
                    .and_then(|u| u.get("login"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned(),
                path: item
                    .get("path")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                line,
                body,
            }
        })
        .collect()
}

fn normalize_gh_object(v: &mut Value) {
    let Some(obj) = v.as_object_mut() else {
        return;
    };
    if !obj.contains_key("author") {
        let login = obj
            .get("user")
            .and_then(|u| u.get("login"))
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        obj.insert("author".into(), Value::String(login));
    }
    if let Some(c) = obj.get("comments").and_then(Value::as_u64) {
        obj.entry("comments_count").or_insert_with(|| json!(c));
    }
    if let Some(Value::Array(raw_labels)) = obj.get("labels")
        && raw_labels.iter().any(Value::is_object)
    {
        let names: Vec<Value> = raw_labels
            .iter()
            .filter_map(|l| l.get("name").and_then(Value::as_str))
            .map(|s| Value::String(s.to_owned()))
            .collect();
        obj.insert("labels".into(), Value::Array(names));
    }
    if let Some(head) = obj.get("head").and_then(Value::as_object) {
        let href = head.get("ref").and_then(Value::as_str).unwrap_or_default();
        let hsha = head.get("sha").and_then(Value::as_str).unwrap_or_default();
        let (href, hsha) = (href.to_owned(), hsha.to_owned());
        obj.entry("head_ref").or_insert(Value::String(href));
        obj.entry("head_sha").or_insert(Value::String(hsha));
    }
    if let Some(bref) = obj
        .get("base")
        .and_then(|b| b.get("ref"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
    {
        obj.entry("base_ref").or_insert(Value::String(bref));
    }
}

fn opt_insert(map: &mut Map<String, Value>, key: &str, val: Option<&str>) {
    if let Some(s) = val {
        map.insert(key.into(), json!(s.trim()));
    }
}
fn ensure_pos(label: &str, id: u64) -> GhRes<()> {
    if id == 0 {
        return Err(GitHubError::InvalidInput(format!("{label} must be > 0")));
    }
    Ok(())
}
fn normalize_state(state: Option<&str>) -> GhRes<&'static str> {
    match state.unwrap_or("open").trim() {
        "" | "open" => Ok("open"),
        "closed" => Ok("closed"),
        "all" => Ok("all"),
        other => Err(GitHubError::InvalidInput(format!(
            "invalid state '{other}'"
        ))),
    }
}
fn header_str(resp: &reqwest::Response, name: &str) -> Option<String> {
    resp.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned)
}

fn extract_error_message(body: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(body)
        && let Some(m) = v.get("message").and_then(Value::as_str)
    {
        return m.to_owned();
    }
    let t = body.trim();
    if t.is_empty() {
        "empty upstream error response".to_owned()
    } else {
        t.chars().take(240).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::pr_babysit::pr_thread_triage_fingerprint;

    #[test]
    fn parse_graphql_review_thread_joins_replies_and_invalidates_triage_fingerprint() {
        let initial = json!({
            "id": "PRRT_1",
            "isResolved": false,
            "path": "src/lib.rs",
            "line": 42,
            "comments": {
                "nodes": [
                    { "author": { "login": "alice" }, "body": "nit: rename x" }
                ]
            }
        });
        let with_reply = json!({
            "id": "PRRT_1",
            "isResolved": false,
            "path": "src/lib.rs",
            "line": 42,
            "comments": {
                "nodes": [
                    { "author": { "login": "alice" }, "body": "nit: rename x" },
                    { "author": { "login": "bob" }, "body": "no, this is blocking, it panics on empty input" }
                ]
            }
        });

        let t1 = parse_graphql_review_thread(&initial);
        let t2 = parse_graphql_review_thread(&with_reply);
        assert_eq!(t1.author, "alice");
        assert_eq!(t1.body, "nit: rename x");
        assert_eq!(t2.author, "alice");
        assert_eq!(
            t2.body,
            "nit: rename x\n\n@bob: no, this is blocking, it panics on empty input"
        );
        assert_ne!(
            pr_thread_triage_fingerprint(&t1),
            pr_thread_triage_fingerprint(&t2),
            "appended reply must invalidate cached Jev triage fingerprint"
        );
    }

    #[test]
    fn parse_rest_review_threads_joins_replies_and_invalidates_triage_fingerprint() {
        let root_only = vec![json!({
            "id": 100,
            "is_resolved": false,
            "path": "src/lib.rs",
            "line": 12,
            "user": { "login": "alice" },
            "body": "nit: rename x",
            "in_reply_to_id": null
        })];
        let with_reply = vec![
            root_only[0].clone(),
            json!({
                "id": 101,
                "path": "src/lib.rs",
                "line": 12,
                "user": { "login": "bob" },
                "body": "blocking: panics on empty input",
                "in_reply_to_id": 100
            }),
        ];

        let t1 = parse_rest_review_threads(&root_only);
        let t2 = parse_rest_review_threads(&with_reply);
        assert_eq!(t1.len(), 1);
        assert_eq!(t2.len(), 1);
        assert_eq!(t2[0].author, "alice");
        assert_eq!(
            t2[0].body,
            "nit: rename x\n\n@bob: blocking: panics on empty input"
        );
        assert_ne!(
            pr_thread_triage_fingerprint(&t1[0]),
            pr_thread_triage_fingerprint(&t2[0]),
            "REST reply must invalidate cached Jev triage fingerprint"
        );
    }
}
