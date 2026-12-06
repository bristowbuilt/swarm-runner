use std::sync::Arc;

use serde_json::{Value, json};

use crate::adapters::drivers::TurnExecutor;
use crate::adapters::hub::{HubError, SwarmHub};
use crate::core::escalation::EscalationOption;

pub(super) fn tool_resolve_escalation<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    args: &Value,
) -> Result<Value, HubError> {
    let escalation_id = args
        .get("escalation_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HubError::InvalidPath("missing 'escalation_id'".to_owned()))?;
    let resolution = args
        .get("resolution")
        .or_else(|| args.get("guidance"))
        .and_then(Value::as_str)
        .ok_or_else(|| {
            HubError::InvalidPath("missing 'resolution' (or 'guidance') string".to_owned())
        })?;
    let note_for_user = args.get("note_for_user").and_then(Value::as_str);

    let updated =
        hub.resolve_escalation_by_advisor(repo_id, escalation_id, resolution, note_for_user)?;
    Ok(json!({
        "resolved": true,
        "escalation_id": updated.id,
        "status": updated.status,
        "note": "Resolution posted to @coordinator on the swarm board."
    }))
}

pub(super) fn tool_escalate_to_user<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    args: &Value,
) -> Result<Value, HubError> {
    let escalation_id = args
        .get("escalation_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HubError::InvalidPath("missing 'escalation_id'".to_owned()))?;
    let title = args
        .get("title")
        .and_then(Value::as_str)
        .ok_or_else(|| HubError::InvalidPath("missing 'title'".to_owned()))?;
    let summary = args
        .get("summary")
        .and_then(Value::as_str)
        .ok_or_else(|| HubError::InvalidPath("missing 'summary'".to_owned()))?;
    let options = parse_escalation_options(args.get("options"))?;

    let updated = hub.escalate_to_user(repo_id, escalation_id, title, summary, &options)?;
    Ok(json!({
        "escalated": true,
        "escalation_id": updated.id,
        "status": updated.status,
        "note": "Decision Card surfaced to the user in the Hub. End your turn cleanly."
    }))
}

pub(super) fn tool_raise_decision<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    args: &Value,
) -> Result<Value, HubError> {
    let title = args
        .get("title")
        .and_then(Value::as_str)
        .ok_or_else(|| HubError::InvalidPath("missing 'title'".to_owned()))?;
    let summary = args
        .get("summary")
        .and_then(Value::as_str)
        .ok_or_else(|| HubError::InvalidPath("missing 'summary'".to_owned()))?;
    let options = parse_escalation_options(args.get("options"))?;
    let card = hub.raise_advisor_decision(repo_id, title, summary, &options)?;
    Ok(json!({
        "raised": true,
        "decision_id": card.id,
        "status": card.status,
        "note": "Decision Card shown to the user. End your turn now; their answer will arrive as your next message."
    }))
}

fn parse_escalation_options(raw: Option<&Value>) -> Result<Vec<EscalationOption>, HubError> {
    let Some(val) = raw else {
        return Ok(Vec::new());
    };
    if val.is_null() {
        return Ok(Vec::new());
    }
    let Some(arr) = val.as_array() else {
        return Err(HubError::InvalidPath(
            "'options' must be an array".to_owned(),
        ));
    };
    let mut options = Vec::with_capacity(arr.len());
    for item in arr {
        if let Some(s) = item.as_str() {
            options.push(EscalationOption {
                label: s.to_owned(),
                recommended: false,
            });
        } else if let Some(obj) = item.as_object() {
            let label = obj
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let recommended = obj
                .get("recommended")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            options.push(EscalationOption { label, recommended });
        } else {
            return Err(HubError::InvalidPath(
                "each escalation option must be a string or { label, recommended } object"
                    .to_owned(),
            ));
        }
    }
    Ok(options)
}

pub(super) fn append_escalation_tool_definitions(mut tools: Value) -> Value {
    if let Some(arr) = tools.as_array_mut() {
        arr.push(resolve_escalation_tool_definition());
        arr.push(escalate_to_user_tool_definition());
        arr.push(raise_decision_tool_definition());
    }
    tools
}

fn resolve_escalation_tool_definition() -> Value {
    json!({
        "name": "resolve_escalation",
        "description": "Silently resolve a PendingAdvisor swarm escalation directly from repository context or project memory without interrupting the user. Posts an @coordinator resolution back to the active swarm channel.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "escalation_id": {
                    "type": "string",
                    "description": "ID of the pending_advisor escalation to resolve."
                },
                "resolution": {
                    "type": "string",
                    "description": "Clear actionable guidance posted back to @coordinator."
                },
                "guidance": {
                    "type": "string",
                    "description": "Alias for 'resolution'."
                },
                "note_for_user": {
                    "type": "string",
                    "description": "Optional brief passive note logged in Advisor chat."
                }
            },
            "required": ["escalation_id"]
        }
    })
}

fn escalate_to_user_tool_definition() -> Value {
    json!({
        "name": "escalate_to_user",
        "description": "Promote a PendingAdvisor swarm escalation into a plain-English user Decision Card when human input or external action is genuinely required. Options must be omitted/empty or 2-4 concise choices.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "escalation_id": {
                    "type": "string",
                    "description": "ID of the pending_advisor escalation to surface to the user."
                },
                "title": {
                    "type": "string",
                    "description": "Short plain-English decision title."
                },
                "summary": {
                    "type": "string",
                    "description": "Concise user-friendly explanation of the decision needed."
                },
                "options": {
                    "type": "array",
                    "minItems": 2,
                    "maxItems": 4,
                    "items": {
                        "type": "object",
                        "properties": {
                            "label": { "type": "string" },
                            "recommended": { "type": "boolean" }
                        },
                        "required": ["label"]
                    }
                }
            },
            "required": ["escalation_id", "title", "summary"]
        }
    })
}

fn raise_decision_tool_definition() -> Value {
    json!({
        "name": "raise_decision",
        "description": "Show the user a plain-English Decision Card for a real fork only they can choose, outside an interview and without any swarm. 2-4 options, at most one recommended. End your turn after calling this; the user's answer arrives as your next message.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "title": { "type": "string", "description": "Short plain-English decision title." },
                "summary": { "type": "string", "description": "What the choice is and why it matters, in plain English." },
                "options": {
                    "type": "array",
                    "minItems": 2,
                    "maxItems": 4,
                    "items": {
                        "type": "object",
                        "properties": {
                            "label": { "type": "string" },
                            "recommended": { "type": "boolean" }
                        },
                        "required": ["label"]
                    }
                }
            },
            "required": ["title", "summary", "options"]
        }
    })
}
