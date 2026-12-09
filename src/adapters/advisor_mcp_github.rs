//! Read-only Advisor MCP tools for inspecting GitHub issues, pull requests,
//! reviews, files, and CI check rollups without ever exposing raw secrets.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::adapters::drivers::TurnExecutor;
use crate::adapters::github::GitHubClient;
use crate::adapters::hub::{HubError, SwarmHub};
use crate::adapters::hub_integrations::effective_repo_integrations;
use crate::adapters::integrations::resolve_github_token_for_repo;
use crate::core::github::summarize_ci_checks;
use crate::core::github_scope::repo_github_token_secret_key;

pub(super) async fn handle_github_tool<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    name: &str,
    args: &Value,
) -> Result<Value, HubError> {
    let (repo, store) = hub.open_store(repo_id)?;
    let cfg = effective_repo_integrations(&repo, &store)?;
    let binding = cfg.github.ok_or_else(|| {
        HubError::InvalidPath("GitHub repository binding is not configured".to_owned())
    })?;
    let resolved = resolve_github_token_for_repo(hub.hub_home(), Some(repo_id))
        .await
        .ok_or_else(|| HubError::InvalidPath("GitHub token is not configured".to_owned()))?;
    let project_key = repo_github_token_secret_key(repo_id);
    let client = GitHubClient::new(hub.integration_endpoints(), resolved.token.clone())
        .map_err(|e| HubError::InvalidPath(e.to_string()))?
        .with_hub_home(hub.hub_home())
        .with_token_origin(resolved.origin())
        .with_project_token_key(project_key);

    let (owner, gh_repo) = (&binding.owner, &binding.repo);
    match name {
        "github_list_issues" => {
            let state = args.get("state").and_then(Value::as_str);
            let issues = client
                .list_issues(owner, gh_repo, state)
                .await
                .map_err(|e| HubError::InvalidPath(e.to_string()))?;
            Ok(json!({ "owner": owner, "repo": gh_repo, "issues": issues }))
        }
        "github_get_issue" => {
            let number = required_number(args)?;
            let issue = client
                .get_issue(owner, gh_repo, number)
                .await
                .map_err(|e| HubError::InvalidPath(e.to_string()))?;
            let comments = client
                .list_issue_comments(owner, gh_repo, number)
                .await
                .map_err(|e| HubError::InvalidPath(e.to_string()))?;
            Ok(json!({ "issue": issue, "comments": comments }))
        }
        "github_list_pulls" => {
            let state = args.get("state").and_then(Value::as_str);
            let pulls = client
                .list_pulls(owner, gh_repo, state)
                .await
                .map_err(|e| HubError::InvalidPath(e.to_string()))?;
            Ok(json!({ "owner": owner, "repo": gh_repo, "pulls": pulls }))
        }
        "github_get_pull" => {
            let number = required_number(args)?;
            let pull = client
                .get_pull(owner, gh_repo, number)
                .await
                .map_err(|e| HubError::InvalidPath(e.to_string()))?;
            let (files_res, comments_res, reviews_res, checks_res) = tokio::join!(
                client.list_pull_files(owner, gh_repo, number),
                client.list_issue_comments(owner, gh_repo, number),
                client.list_pull_reviews(owner, gh_repo, number),
                client.list_check_runs(owner, gh_repo, &pull.head_sha),
            );
            let files = files_res.map_err(|e| HubError::InvalidPath(e.to_string()))?;
            let comments = comments_res.map_err(|e| HubError::InvalidPath(e.to_string()))?;
            let reviews = reviews_res.map_err(|e| HubError::InvalidPath(e.to_string()))?;
            let checks = checks_res.map_err(|e| HubError::InvalidPath(e.to_string()))?;
            let ci_rollup = summarize_ci_checks(&checks);
            Ok(json!({
                "pull": pull,
                "files": files,
                "comments": comments,
                "reviews": reviews,
                "checks": checks,
                "ci_rollup": ci_rollup,
            }))
        }
        other => Err(HubError::InvalidPath(format!(
            "unknown GitHub advisor tool '{other}'"
        ))),
    }
}

fn required_number(args: &Value) -> Result<u64, HubError> {
    let n = args
        .get("number")
        .and_then(Value::as_u64)
        .filter(|&v| v > 0)
        .ok_or_else(|| HubError::InvalidPath("missing positive integer 'number'".to_owned()))?;
    Ok(n)
}

pub(super) fn append_github_tool_definitions(mut tools: Value) -> Value {
    if let Some(arr) = tools.as_array_mut() {
        arr.extend([
            json!({
                "name": "github_list_issues",
                "description": "Read-only list of GitHub issues for the bound repository (excludes pull requests).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "state": { "type": "string", "enum": ["open", "closed", "all"] }
                    }
                }
            }),
            json!({
                "name": "github_get_issue",
                "description": "Read-only details and comments for a specific GitHub issue number.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "number": { "type": "integer", "minimum": 1 }
                    },
                    "required": ["number"]
                }
            }),
            json!({
                "name": "github_list_pulls",
                "description": "Read-only list of GitHub pull requests for the bound repository.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "state": { "type": "string", "enum": ["open", "closed", "all"] }
                    }
                }
            }),
            json!({
                "name": "github_get_pull",
                "description": "Read-only details for a GitHub pull request including changed files, comments, reviews, check runs, and computed CI rollup.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "number": { "type": "integer", "minimum": 1 }
                    },
                    "required": ["number"]
                }
            }),
        ]);
    }
    tools
}
