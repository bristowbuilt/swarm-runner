use std::sync::Arc;

use serde_json::{Value, json};

use crate::adapters::drivers::TurnExecutor;
use crate::adapters::hub::{HubError, SwarmHub};
use crate::core::types::WorkflowMode;

pub(super) async fn tool_dispatch_mechanic<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    args: &Value,
) -> Result<Value, HubError> {
    let title = args
        .get("title")
        .and_then(Value::as_str)
        .ok_or_else(|| HubError::InvalidPath("missing 'title'".to_owned()))?;
    let instructions = args
        .get("instructions")
        .and_then(Value::as_str)
        .ok_or_else(|| HubError::InvalidPath("missing 'instructions'".to_owned()))?;
    let allowed_paths: Vec<String> = args
        .get("allowed_paths")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let run_jigs = args
        .get("run_jigs")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let run = hub
        .dispatch_mechanic(repo_id, title, instructions, &allowed_paths, run_jigs)
        .await?;
    Ok(serde_json::to_value(run)?)
}

pub(super) fn tool_revert_mechanic<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    args: &Value,
) -> Result<Value, HubError> {
    let mechanic_id = args
        .get("mechanic_id")
        .and_then(Value::as_str)
        .ok_or_else(|| HubError::InvalidPath("missing 'mechanic_id'".to_owned()))?;
    let run = hub.revert_mechanic(repo_id, mechanic_id)?;
    Ok(serde_json::to_value(run)?)
}

pub(super) fn parse_workflow_mode_arg(args: &Value) -> Result<Option<WorkflowMode>, HubError> {
    match args.get("workflow_mode") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => WorkflowMode::parse(raw).map(Some).ok_or_else(|| {
            HubError::InvalidPath(format!(
                "invalid workflow_mode '{raw}'; expected standard, design_iteration, or quick_fix"
            ))
        }),
        Some(_) => Err(HubError::InvalidPath(
            "'workflow_mode' must be a string".to_owned(),
        )),
    }
}

pub(super) fn parse_benchmark_required_arg(args: &Value) -> Result<Option<bool>, HubError> {
    match args.get("benchmark_required") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(flag)) => Ok(Some(*flag)),
        Some(_) => Err(HubError::InvalidPath(
            "'benchmark_required' must be a boolean".to_owned(),
        )),
    }
}

pub(super) fn append_mechanic_tool_definitions(mut tools: Value) -> Value {
    if let Some(arr) = tools.as_array_mut() {
        arr.push(json!({
            "name": "dispatch_mechanic",
            "description": "Dispatch the surgical Mechanic agent for small, well-scoped tweaks (copy, CSS, minor UI polish, config updates, 1-4 file fixes). Runs in an isolated git worktree, verifies with run_check (1 auto-retry), auto-merges cleanly if green (leaving main untouched on any failure), and provides 1-click Undo/Revert.",
            "inputSchema": {
                "type": "object",
                "required": ["title", "instructions"],
                "properties": {
                    "title": { "type": "string", "description": "Short human-readable summary of the tweak." },
                    "instructions": { "type": "string", "description": "Precise self-contained instructions for the Mechanic." },
                    "allowed_paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional relative path/glob fence limiting which files the Mechanic may touch."
                    },
                    "run_jigs": { "type": "boolean", "description": "Run full repo jigs in addition to static checks (default true)." }
                }
            }
        }));
        arr.push(json!({
            "name": "revert_mechanic",
            "description": "Cleanly revert a previously merged Mechanic tweak by mechanic_id via git revert.",
            "inputSchema": {
                "type": "object",
                "required": ["mechanic_id"],
                "properties": {
                    "mechanic_id": { "type": "string" }
                }
            }
        }));
    }
    tools
}

pub(super) fn dismiss_card_tool_definition() -> Value {
    json!({
        "name": "dismiss_card",
        "description": "Dismiss a superseded or obsolete Pending Interview Card or Brief Proposal. Rejects already-Submitted interviews and already-Launched briefs.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "card_type": { "type": "string", "enum": ["interview", "brief"] },
                "card_id": { "type": "string" }
            },
            "required": ["card_type", "card_id"]
        }
    })
}

pub(super) fn update_swarm_brief_tool_definition() -> Value {
    json!({
        "name": "update_swarm_brief",
        "description": "Update an existing pending Swarm Brief IN PLACE on the Kanban board by brief_id. Any omitted fields preserve their current values. Never creates a duplicate brief. End your turn cleanly after calling this.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "brief_id": { "type": "string" },
                "title": { "type": "string" },
                "goal": { "type": "string" },
                "locked_decisions": { "type": "array", "items": { "type": "string" } },
                "proof_tier": { "type": "string", "enum": ["fast", "standard", "formal"] },
                "workflow_mode": { "type": "string", "enum": ["standard", "design_iteration", "quick_fix"] },
                "benchmark_required": { "type": "boolean", "description": "Require passing `.swarm/bench/` benchmark gates before completion (opt-in for performance-critical work)." }
            },
            "required": ["brief_id"]
        }
    })
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "unit tests assert MCP schema and argument parsing directly"
)]
mod tests {
    use super::*;
    use crate::adapters::advisor_mcp::advisor_tool_definitions;

    #[test]
    fn parses_benchmark_required_arg_and_exposes_schema_on_brief_tools() {
        assert_eq!(
            parse_benchmark_required_arg(&json!({})).expect("absent"),
            None
        );
        assert_eq!(
            parse_benchmark_required_arg(&json!({"benchmark_required": null})).expect("null"),
            None
        );
        assert_eq!(
            parse_benchmark_required_arg(&json!({"benchmark_required": true})).expect("true"),
            Some(true)
        );
        assert_eq!(
            parse_benchmark_required_arg(&json!({"benchmark_required": false})).expect("false"),
            Some(false)
        );
        assert!(parse_benchmark_required_arg(&json!({"benchmark_required": "yes"})).is_err());

        let tools = advisor_tool_definitions();
        let arr = tools.as_array().expect("tool definitions array");
        for name in ["propose_swarm_brief", "update_swarm_brief"] {
            let def = arr
                .iter()
                .find(|t| t.get("name").and_then(Value::as_str) == Some(name))
                .expect("brief tool exists");
            let prop = def
                .pointer("/inputSchema/properties/benchmark_required/type")
                .and_then(Value::as_str);
            assert_eq!(
                prop,
                Some("boolean"),
                "{name} missing benchmark_required schema"
            );
        }
    }
}
