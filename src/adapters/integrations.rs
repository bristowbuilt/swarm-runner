//! GitHub & Linear integration adapters: token resolution (Vault -> Env -> bounded `gh CLI`),
//! safe auth summaries, git origin detection, injectable endpoints, and connection testers.

use std::fmt;
use std::path::Path;
use std::time::Duration;

use reqwest::header;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::timeout;

use crate::adapters::platform::{background_std_command, background_tokio_command};
use crate::adapters::providers::find_provider_binary;
use crate::adapters::secrets::{load_secret_env_map, redact_with_vault_secrets};
use crate::core::github_scope::{GitHubRepoProbeResult, GitHubTokenOrigin};
use crate::core::integrations::{
    IntegrationAuthSummary, TokenSource, parse_github_remote_url, resolve_token_precedence,
};
use crate::core::secrets::{mask_secret_value, redact_text_with_secrets};

pub const GITHUB_API_BASE_ENV: &str = "SWARM_GITHUB_API_BASE";
pub const LINEAR_API_URL_ENV: &str = "SWARM_LINEAR_API_URL";

const DEFAULT_GITHUB_API_BASE: &str = "https://api.github.com";
const DEFAULT_LINEAR_API_URL: &str = "https://api.linear.app/graphql";
const GH_CLI_TIMEOUT: Duration = Duration::from_secs(2);
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);

/// Injectable upstream API endpoints for GitHub REST and Linear GraphQL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntegrationEndpoints {
    pub github_api_base: String,
    pub linear_api_url: String,
}

impl IntegrationEndpoints {
    pub fn new(github_api_base: impl Into<String>, linear_api_url: impl Into<String>) -> Self {
        let gh = github_api_base
            .into()
            .trim()
            .trim_end_matches('/')
            .to_owned();
        let lin = linear_api_url.into().trim().to_owned();
        Self {
            github_api_base: if gh.is_empty() {
                DEFAULT_GITHUB_API_BASE.to_owned()
            } else {
                gh
            },
            linear_api_url: if lin.is_empty() {
                DEFAULT_LINEAR_API_URL.to_owned()
            } else {
                lin
            },
        }
    }

    pub fn from_env() -> Self {
        let gh = std::env::var(GITHUB_API_BASE_ENV)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_GITHUB_API_BASE.to_owned());
        let lin = std::env::var(LINEAR_API_URL_ENV)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_LINEAR_API_URL.to_owned());
        Self::new(gh, lin)
    }
}

impl Default for IntegrationEndpoints {
    fn default() -> Self {
        Self::from_env()
    }
}

/// Safe connection test result for GitHub (`GET /user`), optionally paired with
/// a per-repository permission probe.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitHubTestResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub login: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub source: TokenSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_probe: Option<GitHubRepoProbeResult>,
}

/// Resolved GitHub credential along with its non-secret provenance metadata.
#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedGitHubToken {
    pub token: String,
    pub source: TokenSource,
    pub secret_key: Option<String>,
    pub masked_hint: String,
}

impl fmt::Debug for ResolvedGitHubToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedGitHubToken")
            .field("token", &"[REDACTED]")
            .field("source", &self.source)
            .field("secret_key", &self.secret_key)
            .field("masked_hint", &self.masked_hint)
            .finish()
    }
}

impl ResolvedGitHubToken {
    /// Returns safe, non-secret origin metadata for diagnostics and probe results.
    pub fn origin(&self) -> GitHubTokenOrigin {
        GitHubTokenOrigin {
            source: self.source,
            secret_key: self.secret_key.clone(),
            masked_hint: Some(self.masked_hint.clone()),
        }
    }
}

/// Verified Linear viewer identity returned by connection test.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinearViewer {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
}

/// Linear team summary returned by connection test for repo binding selection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinearTeamSummary {
    pub id: String,
    pub key: String,
    pub name: String,
}

/// Safe connection test result for Linear (`POST /graphql`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinearTestResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub viewer: Option<LinearViewer>,
    #[serde(default)]
    pub teams: Vec<LinearTeamSummary>,
    pub source: TokenSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Resolves the active GitHub token with strict precedence:
/// Vault (`GITHUB_TOKEN`) -> Env (`GITHUB_TOKEN`) -> bounded 2s `gh auth token` fallback.
/// Never panics if `gh` is absent, fails, or times out.
pub async fn resolve_github_token(hub_home: &Path) -> Option<(String, TokenSource)> {
    let vault_map = load_secret_env_map(hub_home);
    let vault = vault_map.get("GITHUB_TOKEN").map(String::as_str);
    let env = std::env::var("GITHUB_TOKEN").ok();

    if let Some(found) = resolve_token_precedence(vault, env.as_deref(), None) {
        return Some(found);
    }

    let gh_cli = read_gh_cli_token().await;
    resolve_token_precedence(vault, env.as_deref(), gh_cli.as_deref())
}

/// Resolves the active GitHub token for a specific repository:
/// Project Vault (`repo_github_token_secret_key(repo_id)`) -> Hub Vault (`GITHUB_TOKEN`)
/// -> Env (`GITHUB_TOKEN`) -> bounded 2s `gh auth token` fallback.
#[allow(
    clippy::todo,
    clippy::unused_async,
    reason = "PDD spec outline; builder implements per-project token resolution"
)]
pub async fn resolve_github_token_for_repo(
    _hub_home: &Path,
    _repo_id: Option<&str>,
) -> Option<ResolvedGitHubToken> {
    todo!("resolve per-project vault token override before Hub-wide GITHUB_TOKEN fallback")
}

/// Probes the resolved GitHub token's capabilities against `owner/repo`.
#[allow(
    clippy::todo,
    clippy::unused_async,
    reason = "PDD spec outline; builder implements repo permission probe adapter"
)]
pub async fn probe_github_repo_permissions(
    _hub_home: &Path,
    _endpoints: &IntegrationEndpoints,
    _repo_id: Option<&str>,
    _owner: &str,
    _repo: &str,
) -> GitHubRepoProbeResult {
    todo!("resolve token for repo and probe repository permissions against endpoints")
}

/// Resolves the active Linear API key with strict precedence:
/// Vault (`LINEAR_API_KEY`) -> Env (`LINEAR_API_KEY`).
pub fn resolve_linear_token(hub_home: &Path) -> Option<(String, TokenSource)> {
    let vault_map = load_secret_env_map(hub_home);
    let vault = vault_map.get("LINEAR_API_KEY").map(String::as_str);
    let env = std::env::var("LINEAR_API_KEY").ok();
    resolve_token_precedence(vault, env.as_deref(), None)
}

/// Builds a safe, non-secret auth status summary for GitHub.
pub async fn github_auth_summary(hub_home: &Path) -> IntegrationAuthSummary {
    match resolve_github_token(hub_home).await {
        Some((token, source)) => IntegrationAuthSummary {
            configured: true,
            source,
            masked_hint: Some(mask_secret_value(&token)),
        },
        None => IntegrationAuthSummary::default(),
    }
}

/// Builds a safe, non-secret auth status summary for Linear.
pub fn linear_auth_summary(hub_home: &Path) -> IntegrationAuthSummary {
    match resolve_linear_token(hub_home) {
        Some((token, source)) => IntegrationAuthSummary {
            configured: true,
            source,
            masked_hint: Some(mask_secret_value(&token)),
        },
        None => IntegrationAuthSummary::default(),
    }
}

/// Returns true if a `gh` executable is discoverable via the shared provider binary resolver.
pub fn is_gh_cli_installed() -> bool {
    find_provider_binary("gh", &[]).is_some()
}

/// Detects `(owner, repo)` from `git remote get-url origin` in `repo_root`.
pub fn detect_github_origin(repo_root: &Path) -> Option<(String, String)> {
    let out = background_std_command("git")
        .args(["remote", "get-url", "origin"])
        .current_dir(repo_root)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let url = String::from_utf8_lossy(&out.stdout);
    parse_github_remote_url(url.trim())
}

impl GitHubTestResult {
    fn err(source: TokenSource, error: String) -> Self {
        Self {
            ok: false,
            login: None,
            name: None,
            source,
            error: Some(error),
            repo_probe: None,
        }
    }
}

impl LinearTestResult {
    fn err(source: TokenSource, error: String) -> Self {
        Self {
            ok: false,
            viewer: None,
            teams: Vec::new(),
            source,
            error: Some(error),
        }
    }
}

/// Tests GitHub authentication against `{github_api_base}/user` and redacts any leaked secrets.
pub async fn test_github_connection(
    hub_home: &Path,
    endpoints: &IntegrationEndpoints,
) -> GitHubTestResult {
    let Some((token, source)) = resolve_github_token(hub_home).await else {
        return GitHubTestResult::err(
            TokenSource::None,
            "No GitHub token configured (save GITHUB_TOKEN in vault, set env, or sign in with gh CLI)"
                .to_owned(),
        );
    };
    let client = match build_http_client() {
        Ok(c) => c,
        Err(err) => return GitHubTestResult::err(source, scrub_error(hub_home, &token, &err)),
    };
    let url = format!("{}/user", endpoints.github_api_base.trim_end_matches('/'));
    let resp = match client
        .get(&url)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::USER_AGENT, "swarm-runner")
        .header(header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
    {
        Ok(r) => r,
        Err(err) => {
            return GitHubTestResult::err(source, scrub_error(hub_home, &token, &err.to_string()));
        }
    };
    let status = resp.status();
    let body_text = resp.text().await.unwrap_or_default();
    parse_github_user_response(hub_home, &token, source, status, &body_text)
}

fn parse_github_user_response(
    hub_home: &Path,
    token: &str,
    source: TokenSource,
    status: reqwest::StatusCode,
    body_text: &str,
) -> GitHubTestResult {
    let parsed: Option<Value> = serde_json::from_str(body_text).ok();
    if !status.is_success() {
        let raw_msg = parsed
            .as_ref()
            .and_then(|v| v.get("message").and_then(Value::as_str))
            .map_or_else(
                || {
                    format!(
                        "GitHub API returned HTTP {}: {}",
                        status.as_u16(),
                        body_text.trim()
                    )
                },
                |m| format!("GitHub API HTTP {}: {m}", status.as_u16()),
            );
        return GitHubTestResult::err(source, scrub_error(hub_home, token, &raw_msg));
    }
    let Some(val) = parsed else {
        return GitHubTestResult::err(source, "GitHub API returned non-JSON response".to_owned());
    };
    let login = val
        .get("login")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let name = val
        .get("name")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    if login.is_none() {
        return GitHubTestResult::err(
            source,
            "GitHub API response did not include authenticated user login".to_owned(),
        );
    }
    GitHubTestResult {
        ok: true,
        login,
        name,
        source,
        error: None,
        repo_probe: None,
    }
}

/// Tests Linear authentication against `{linear_api_url}` (GraphQL `viewer` + `teams`)
/// and redacts any leaked secrets from error messages.
pub async fn test_linear_connection(
    hub_home: &Path,
    endpoints: &IntegrationEndpoints,
) -> LinearTestResult {
    let Some((token, source)) = resolve_linear_token(hub_home) else {
        return LinearTestResult::err(
            TokenSource::None,
            "No Linear API key configured (save LINEAR_API_KEY in vault or set env)".to_owned(),
        );
    };
    let client = match build_http_client() {
        Ok(c) => c,
        Err(err) => return LinearTestResult::err(source, scrub_error(hub_home, &token, &err)),
    };
    let query = json!({
        "query": "query { viewer { id name email } teams(first: 50) { nodes { id key name } } }"
    });
    let resp = match client
        .post(&endpoints.linear_api_url)
        .header(header::AUTHORIZATION, token.as_str())
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::USER_AGENT, "swarm-runner")
        .json(&query)
        .send()
        .await
    {
        Ok(r) => r,
        Err(err) => {
            return LinearTestResult::err(source, scrub_error(hub_home, &token, &err.to_string()));
        }
    };
    let status = resp.status();
    let body_text = resp.text().await.unwrap_or_default();
    parse_linear_graphql_response(hub_home, &token, source, status, &body_text)
}

fn parse_linear_graphql_response(
    hub_home: &Path,
    token: &str,
    source: TokenSource,
    status: reqwest::StatusCode,
    body_text: &str,
) -> LinearTestResult {
    let parsed: Option<Value> = serde_json::from_str(body_text).ok();
    if !status.is_success() {
        let raw_msg = extract_linear_error(parsed.as_ref()).unwrap_or_else(|| {
            format!(
                "Linear API returned HTTP {}: {}",
                status.as_u16(),
                body_text.trim()
            )
        });
        return LinearTestResult::err(source, scrub_error(hub_home, token, &raw_msg));
    }
    let Some(val) = parsed else {
        return LinearTestResult::err(source, "Linear API returned non-JSON response".to_owned());
    };
    if let Some(gql_err) = extract_linear_error(Some(&val)) {
        return LinearTestResult::err(source, scrub_error(hub_home, token, &gql_err));
    }
    let viewer = val.pointer("/data/viewer").and_then(|v| {
        Some(LinearViewer {
            id: v.get("id")?.as_str()?.to_owned(),
            name: v.get("name")?.as_str()?.to_owned(),
            email: v
                .get("email")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
        })
    });
    let Some(viewer) = viewer else {
        return LinearTestResult::err(
            source,
            "Linear API response did not include authenticated viewer".to_owned(),
        );
    };
    let teams = val
        .pointer("/data/teams/nodes")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|t| {
                    Some(LinearTeamSummary {
                        id: t.get("id")?.as_str()?.to_owned(),
                        key: t.get("key")?.as_str()?.to_owned(),
                        name: t.get("name")?.as_str()?.to_owned(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    LinearTestResult {
        ok: true,
        viewer: Some(viewer),
        teams,
        source,
        error: None,
    }
}

async fn read_gh_cli_token() -> Option<String> {
    let gh_bin = find_provider_binary("gh", &[])?;
    let mut cmd = background_tokio_command(&gh_bin);
    cmd.args(["auth", "token"]).kill_on_drop(true);
    let output = timeout(GH_CLI_TIMEOUT, cmd.output()).await.ok()?.ok()?;
    if !output.status.success() {
        return None;
    }
    let token = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if token.is_empty() { None } else { Some(token) }
}

fn build_http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .map_err(|err| format!("failed to initialize HTTP client: {err}"))
}

fn extract_linear_error(val: Option<&Value>) -> Option<String> {
    let errors = val?.get("errors")?.as_array()?;
    let msgs: Vec<&str> = errors
        .iter()
        .filter_map(|e| e.get("message").and_then(Value::as_str))
        .collect();
    if msgs.is_empty() {
        None
    } else {
        Some(msgs.join("; "))
    }
}

fn scrub_error(hub_home: &Path, active_token: &str, raw: &str) -> String {
    let vault_scrubbed = redact_with_vault_secrets(hub_home, raw);
    redact_text_with_secrets(&vault_scrubbed, &[active_token])
}
