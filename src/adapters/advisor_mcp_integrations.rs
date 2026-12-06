//! Read-only Advisor MCP tool for inspecting safe GitHub & Linear integration
//! status and per-repository bindings without ever exposing raw tokens.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::adapters::drivers::TurnExecutor;
use crate::adapters::hub::{HubError, SwarmHub};
use crate::adapters::hub_integrations::effective_repo_integrations;
use crate::adapters::integrations::{
    github_auth_summary, is_gh_cli_installed, linear_auth_summary,
};

pub(super) async fn tool_integrations_status<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
) -> Result<Value, HubError> {
    let (repo, store) = hub.open_store(repo_id)?;
    let github = github_auth_summary(hub.hub_home()).await;
    let linear = linear_auth_summary(hub.hub_home());
    let repo_bindings = effective_repo_integrations(&repo, &store)?;
    let linked_issues = store.list_external_issue_links()?;

    Ok(json!({
        "repo_id": repo.id,
        "github": github,
        "linear": linear,
        "gh_cli_available": is_gh_cli_installed(),
        "repo_bindings": repo_bindings,
        "linked_issues": linked_issues,
    }))
}

pub(super) fn integrations_status_tool_definition() -> Value {
    json!({
        "name": "integrations_status",
        "description": "Read-only summary of GitHub & Linear integration auth status (masked, zero raw secrets), active repository bindings, and linked external issues.",
        "inputSchema": {
            "type": "object",
            "properties": {},
            "additionalProperties": false
        }
    })
}
