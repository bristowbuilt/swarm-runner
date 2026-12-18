//! JSON Schema definitions (`inputSchema`) and actionable rejection diagnostics for the per-run
//! agent MCP tools.
//!
//! Declaring explicit `properties` (especially `type: "array"` with `items`) ensures MCP clients
//! and LLM tool-calling layers send native JSON arrays/booleans/objects instead of stringifying
//! structured arguments into JSON strings.

use serde_json::{Value, json};

use crate::error::EngineError;
use crate::prompts::{
    SUBMIT_AUDIT_VERDICTS, SUBMIT_BLIND_FINDINGS, SUBMIT_BUILD, SUBMIT_DIFF_SIGNOFF, SUBMIT_PLAN,
    SUBMIT_PLAN_REVIEW, SUBMIT_SPEC, SUBMIT_SPEC_VERDICT,
};

fn string_array_schema() -> Value {
    json!({
        "type": "array",
        "items": {"type": "string"}
    })
}

fn ticket_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "id": {"type": "string"},
            "title": {"type": "string"},
            "goal": {"type": "string"},
            "owned_paths": string_array_schema(),
            "depends_on": string_array_schema(),
            "acceptance_scenarios": string_array_schema(),
        },
        "required": ["id", "title", "goal", "owned_paths"],
    })
}

fn criterion_verdict_schema() -> Value {
    json!({
        "oneOf": [
            {"type": "string", "enum": ["pass"]},
            {
                "type": "object",
                "properties": {"revise": {"type": "string"}},
                "required": ["revise"],
                "additionalProperties": false
            }
        ]
    })
}

/// Complete JSON Schema (`inputSchema`) for one agent MCP tool.
pub(crate) fn tool_input_schema(tool: &str) -> Value {
    if let Some(schema) = coordinator_or_board_schema(tool) {
        return schema;
    }
    match tool {
        SUBMIT_SPEC => json!({
            "type": "object",
            "properties": {
                "test_paths": string_array_schema(),
                "non_goals": string_array_schema(),
            },
            "required": ["test_paths"],
        }),
        SUBMIT_BUILD => json!({
            "type": "object",
            "properties": {"summary": {"type": "string"}},
            "required": ["summary"],
        }),
        SUBMIT_SPEC_VERDICT => json!({
            "type": "object",
            "properties": {
                "correctness": criterion_verdict_schema(),
                "simplicity": criterion_verdict_schema(),
                "scope_fit": criterion_verdict_schema(),
                "reviewed_files": string_array_schema(),
            },
            "required": ["correctness", "simplicity", "scope_fit", "reviewed_files"],
        }),
        SUBMIT_DIFF_SIGNOFF => json!({
            "type": "object",
            "properties": {
                "approved": {"type": "boolean"},
                "summary": {"type": "string"},
                "reviewed_files": string_array_schema(),
            },
            "required": ["approved", "summary", "reviewed_files"],
        }),
        SUBMIT_BLIND_FINDINGS => json!({
            "type": "object",
            "properties": {
                "findings": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "severity": {"type": "string", "enum": ["P0", "P1", "P2"]},
                            "file_path": {"type": "string"},
                            "summary": {"type": "string"},
                        },
                        "required": ["severity", "file_path", "summary"],
                    },
                },
                "reviewed_files": string_array_schema(),
            },
            "required": ["findings", "reviewed_files"],
        }),
        SUBMIT_AUDIT_VERDICTS => json!({
            "type": "object",
            "properties": {
                "verdicts": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "finding_id": {"type": "integer"},
                            "verdict": {
                                "type": "string",
                                "enum": ["confirmed", "false_positive", "out_of_scope"]
                            },
                            "note": {"type": ["string", "null"]},
                        },
                        "required": ["finding_id", "verdict"],
                    },
                },
            },
            "required": ["verdicts"],
        }),
        _ => json!({"type": "object"}),
    }
}

fn coordinator_or_board_schema(tool: &str) -> Option<Value> {
    Some(match tool {
        "post_message" => json!({
            "type": "object",
            "properties": {
                "channel": {"type": "string"},
                "body": {"type": "string"},
            },
            "required": ["body"],
        }),
        "read_messages" => json!({
            "type": "object",
            "properties": {
                "channel": {"type": "string"},
                "after_seq": {"type": "integer"},
            },
        }),
        SUBMIT_PLAN | "append_tickets" => json!({
            "type": "object",
            "properties": {
                "tickets": {
                    "type": "array",
                    "items": ticket_schema(),
                },
            },
            "required": ["tickets"],
        }),
        SUBMIT_PLAN_REVIEW => json!({
            "type": "object",
            "properties": {
                "verdict": {"type": "string", "enum": ["approve", "revise"]},
                "feedback": {"type": ["string", "null"]},
            },
            "required": ["verdict"],
        }),
        "retry_ticket" | "cancel_ticket" => json!({
            "type": "object",
            "properties": {"ticket_id": {"type": "string"}},
            "required": ["ticket_id"],
        }),
        "respec_ticket" => json!({
            "type": "object",
            "properties": {
                "ticket_id": {"type": "string"},
                "reason": {"type": "string"},
            },
            "required": ["ticket_id", "reason"],
        }),
        "request_gate_override" => json!({
            "type": "object",
            "properties": {
                "gate_id": {"type": "string"},
                "reason": {"type": "string"},
            },
            "required": ["gate_id", "reason"],
        }),
        "escalate" => json!({
            "type": "object",
            "properties": {"reason": {"type": "string"}},
            "required": ["reason"],
        }),
        _ => return None,
    })
}

/// Formats a concise, actionable rejection message when `args` fails contract validation for
/// `tool`, highlighting missing fields or JSON-stringified arrays/booleans without burying the
/// error behind a giant echoed value.
pub(crate) fn format_validation_error(
    tool: &str,
    expected_doc: &str,
    args: &Value,
    err: &EngineError,
) -> String {
    let schema = tool_input_schema(tool);
    let mut problems = Vec::new();
    if let Some(obj) = args.as_object() {
        if let Some(required) = schema.get("required").and_then(Value::as_array) {
            for key in required.iter().filter_map(Value::as_str) {
                if !obj.contains_key(key) {
                    problems.push(format!("missing required field `{key}`"));
                }
            }
        }
        if let Some(props) = schema.get("properties").and_then(Value::as_object) {
            for (key, prop) in props {
                let Some(val) = obj.get(key) else {
                    continue;
                };
                match prop.get("type").and_then(Value::as_str) {
                    Some("array") if !val.is_array() => {
                        let extra = if val.is_string() {
                            " (pass a JSON array, not a JSON-encoded string)"
                        } else {
                            ""
                        };
                        problems.push(format!(
                            "field `{key}` must be a JSON array, got {}{extra}",
                            json_kind(val)
                        ));
                    }
                    Some("boolean") if !val.is_boolean() => {
                        problems.push(format!(
                            "field `{key}` must be a JSON boolean, got {}",
                            json_kind(val)
                        ));
                    }
                    Some("string") if !val.is_string() => {
                        problems.push(format!(
                            "field `{key}` must be a JSON string, got {}",
                            json_kind(val)
                        ));
                    }
                    _ => {}
                }
            }
        }
    } else {
        problems.push(format!(
            "arguments must be a JSON object, got {}",
            json_kind(args)
        ));
    }
    let detail = if problems.is_empty() {
        truncate_error(&err.to_string(), 300)
    } else {
        problems.join("; ")
    };
    format!("invalid arguments for `{tool}`: {detail}. Expected: {expected_doc}")
}

fn json_kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn truncate_error(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => format!("{}...", &s[..idx]),
        None => s.to_owned(),
    }
}
