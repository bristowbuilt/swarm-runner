use std::sync::Arc;

use serde_json::{Value, json};

use crate::adapters::drivers::TurnExecutor;
use crate::adapters::hub::{HubError, SwarmHub};

pub(super) fn tool_add_ticket_to_batch<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    args: &Value,
) -> Result<Value, HubError> {
    let brief_id = args
        .get("brief_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HubError::BatchAddInvalid("missing 'brief_id' argument".to_owned()))?;
    let depends_on = match args.get("depends_on") {
        None | Some(Value::Null) => None,
        Some(Value::Array(arr)) => {
            let mut deps = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(s) = item.as_str() else {
                    return Err(HubError::BatchAddInvalid(
                        "'depends_on' entries must be strings".to_owned(),
                    ));
                };
                deps.push(s.to_owned());
            }
            Some(deps)
        }
        Some(_) => {
            return Err(HubError::BatchAddInvalid(
                "'depends_on' must be an array of strings".to_owned(),
            ));
        }
    };
    let Some(active) = hub.active_swarm(repo_id) else {
        return Err(HubError::BatchAddConflict(
            "No batch is currently running for this repository, so this brief cannot be added mid-run. You can queue it for the next run or launch it directly.".to_owned(),
        ));
    };
    let added = hub.add_ticket_to_running_batch(repo_id, &active.run_id, brief_id, depends_on)?;
    Ok(serde_json::to_value(added)?)
}

pub(super) fn add_ticket_to_batch_tool_definition() -> Value {
    json!({
        "name": "add_ticket_to_batch",
        "description": "Append a compatible pending brief proposal as a new ticket to this repository's currently running Batch mid-run (or return a plain-words refusal offering to queue for the next run).",
        "inputSchema": {
            "type": "object",
            "properties": {
                "brief_id": { "type": "string", "description": "Pending brief proposal ID to append to the running Batch." },
                "depends_on": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional existing ticket IDs (e.g. 't1') or brief IDs in the running Batch that this ticket waits on before merging."
                }
            },
            "required": ["brief_id"]
        }
    })
}
