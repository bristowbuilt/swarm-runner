//! Read-only Advisor MCP tools for inspecting Linear issues, details/comments,
//! and team cycles without ever exposing raw API keys or mutating Linear state.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{Value, json};

use crate::adapters::drivers::TurnExecutor;
use crate::adapters::hub::{HubError, SwarmHub};
use crate::adapters::linear::{
    LINEAR_DEFAULT_TIMEOUT, LinearClient, LinearClientError, LinearIssueListFilter,
};
use crate::core::error::CoreError;
use crate::core::integrations::{ExternalIssueLink, IntegrationProvider};

pub(super) async fn dispatch_linear_tool<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    name: &str,
    args: &Value,
) -> Result<Value, HubError> {
    match name {
        "linear_list_issues" => tool_linear_list_issues(hub, repo_id, args).await,
        "linear_get_issue" => tool_linear_get_issue(hub, repo_id, args).await,
        "linear_list_cycles" => tool_linear_list_cycles(hub, repo_id).await,
        other => Err(HubError::InvalidPath(format!(
            "unknown linear advisor tool '{other}'"
        ))),
    }
}

async fn tool_linear_list_issues<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    args: &Value,
) -> Result<Value, HubError> {
    let (_repo, store) = hub.open_store(repo_id)?;
    let binding = require_linear_binding(&store)?;
    let client = open_linear_client(hub)?;

    let priority = args
        .get("priority")
        .and_then(Value::as_u64)
        .and_then(|v| u8::try_from(v).ok());
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok());
    let filter = LinearIssueListFilter {
        state_id: opt_str(args, "state_id"),
        cycle_id: opt_str(args, "cycle_id"),
        project_id: opt_str(args, "project_id"),
        assignee_id: opt_str(args, "assignee_id"),
        priority,
        query: opt_str(args, "q"),
        limit,
    };

    let issues = client
        .list_issues(&binding.team_id, &filter)
        .await
        .map_err(|e| map_linear_err(&e))?;
    let links: HashMap<String, ExternalIssueLink> = store
        .list_external_issue_links()?
        .into_iter()
        .filter(|l| l.provider == IntegrationProvider::Linear)
        .map(|l| (l.external_id.clone(), l))
        .collect();
    let enriched: Vec<Value> = issues
        .into_iter()
        .map(|issue| {
            let link = links.get(&issue.id);
            let mut val = serde_json::to_value(&issue).unwrap_or(Value::Null);
            if let Some(obj) = val.as_object_mut()
                && let Some(lnk) = link
            {
                obj.insert("link".to_owned(), json!(lnk));
            }
            val
        })
        .collect();

    Ok(json!({
        "team": {
            "id": binding.team_id,
            "key": binding.team_key,
            "name": binding.team_name,
        },
        "issues": enriched,
    }))
}

async fn tool_linear_get_issue<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    args: &Value,
) -> Result<Value, HubError> {
    let issue_id = opt_str(args, "issue_id")
        .ok_or_else(|| HubError::InvalidPath("missing required 'issue_id' argument".to_owned()))?;
    let (_repo, store) = hub.open_store(repo_id)?;
    let _binding = require_linear_binding(&store)?;
    let client = open_linear_client(hub)?;

    let (issue, comments) = client
        .get_issue(&issue_id)
        .await
        .map_err(|e| map_linear_err(&e))?;
    let link = store.find_issue_link_by_external(IntegrationProvider::Linear, &issue.id)?;

    Ok(json!({
        "issue": issue,
        "comments": comments,
        "link": link,
    }))
}

async fn tool_linear_list_cycles<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
) -> Result<Value, HubError> {
    let (_repo, store) = hub.open_store(repo_id)?;
    let binding = require_linear_binding(&store)?;
    let client = open_linear_client(hub)?;

    let cycles = client
        .list_cycles(&binding.team_id)
        .await
        .map_err(|e| map_linear_err(&e))?;
    Ok(json!({
        "team": {
            "id": binding.team_id,
            "key": binding.team_key,
            "name": binding.team_name,
        },
        "cycles": cycles,
    }))
}

fn require_linear_binding(
    store: &crate::adapters::hub::AdvisorStore,
) -> Result<crate::core::integrations::LinearRepoBinding, HubError> {
    let cfg = store.get_repo_integrations()?;
    cfg.linear.ok_or_else(|| {
        HubError::Core(CoreError::InvalidConfig(
            "No Linear team bound to this repository (configure in Settings -> Integrations)"
                .to_owned(),
        ))
    })
}

fn open_linear_client<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
) -> Result<LinearClient, HubError> {
    let endpoints = hub.integration_endpoints();
    LinearClient::from_hub(hub.hub_home(), &endpoints, LINEAR_DEFAULT_TIMEOUT)
        .map_err(|e| map_linear_err(&e))
}

fn map_linear_err(err: &LinearClientError) -> HubError {
    HubError::Core(CoreError::InvalidConfig(err.to_string()))
}

fn opt_str(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

pub(super) fn append_linear_tool_definitions(mut tools: Value) -> Value {
    if let Some(arr) = tools.as_array_mut() {
        arr.push(json!({
            "name": "linear_list_issues",
            "description": "Read-only list of Linear issues for the repository's bound Linear team, with optional state/cycle/project/assignee/priority/search filters and linked Swarm brief/run status.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "state_id": { "type": "string", "description": "Optional workflow state ID filter." },
                    "cycle_id": { "type": "string", "description": "Optional cycle ID filter." },
                    "project_id": { "type": "string", "description": "Optional project ID filter." },
                    "assignee_id": { "type": "string", "description": "Optional assignee user ID filter." },
                    "priority": { "type": "integer", "minimum": 0, "maximum": 4, "description": "Optional priority filter (0=none, 1=urgent, 2=high, 3=medium, 4=low)." },
                    "q": { "type": "string", "description": "Optional search substring across identifier, title, and description." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "description": "Optional max issues to return (default 50)." }
                },
                "additionalProperties": false
            }
        }));
        arr.push(json!({
            "name": "linear_get_issue",
            "description": "Read-only fetch of a single Linear issue with its full description, comments, metadata, and any linked local Swarm brief or run.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "issue_id": { "type": "string", "description": "Linear issue ID." }
                },
                "required": ["issue_id"],
                "additionalProperties": false
            }
        }));
        arr.push(json!({
            "name": "linear_list_cycles",
            "description": "Read-only list of Linear cycles (sprints) for the repository's bound Linear team.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }));
    }
    tools
}
