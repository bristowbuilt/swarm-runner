//! JSON Schema definitions (`inputSchema`) and actionable rejection diagnostics for the per-run
//! agent MCP tools.

use serde_json::{Map, Value, json};

use crate::error::EngineError;
use crate::prompts::{
    SUBMIT_AUDIT_VERDICTS, SUBMIT_BLIND_FINDINGS, SUBMIT_BUILD, SUBMIT_DIFF_SIGNOFF, SUBMIT_PLAN,
    SUBMIT_PLAN_REVIEW, SUBMIT_SPEC, SUBMIT_SPEC_VERDICT,
};

fn ty(t: &str) -> Value {
    json!({ "type": t })
}

fn str_arr() -> Value {
    json!({ "type": "array", "items": { "type": "string" } })
}

fn arr(items: &Value) -> Value {
    json!({ "type": "array", "items": items })
}

fn str_enum(values: &[&str]) -> Value {
    json!({ "type": "string", "enum": values })
}

fn obj(props: &[(&str, Value)], required: &[&str]) -> Value {
    let properties: Map<String, Value> = props
        .iter()
        .map(|(k, v)| ((*k).to_owned(), v.clone()))
        .collect();
    if required.is_empty() {
        json!({ "type": "object", "properties": properties })
    } else {
        json!({ "type": "object", "properties": properties, "required": required })
    }
}

fn ticket_schema() -> Value {
    obj(
        &[
            ("id", ty("string")),
            ("title", ty("string")),
            ("goal", ty("string")),
            ("owned_paths", str_arr()),
            ("depends_on", str_arr()),
            ("acceptance_scenarios", str_arr()),
        ],
        &["id", "title", "goal", "owned_paths"],
    )
}

fn criterion_verdict_schema() -> Value {
    json!({
        "oneOf": [
            str_enum(&["pass"]),
            {
                "type": "object",
                "properties": { "revise": ty("string") },
                "required": ["revise"],
                "additionalProperties": false
            }
        ]
    })
}

/// Complete JSON Schema (`inputSchema`) for one agent MCP tool.
pub(crate) fn tool_input_schema(tool: &str) -> Value {
    match tool {
        "post_message" => obj(
            &[("channel", ty("string")), ("body", ty("string"))],
            &["body"],
        ),
        "read_messages" => obj(
            &[("channel", ty("string")), ("after_seq", ty("integer"))],
            &[],
        ),
        SUBMIT_PLAN | "append_tickets" => obj(&[("tickets", arr(&ticket_schema()))], &["tickets"]),
        SUBMIT_PLAN_REVIEW => obj(
            &[
                ("verdict", str_enum(&["approve", "revise"])),
                ("feedback", json!({ "type": ["string", "null"] })),
            ],
            &["verdict"],
        ),
        "retry_ticket" | "cancel_ticket" => obj(&[("ticket_id", ty("string"))], &["ticket_id"]),
        "respec_ticket" => obj(
            &[("ticket_id", ty("string")), ("reason", ty("string"))],
            &["ticket_id", "reason"],
        ),
        "request_gate_override" => obj(
            &[("gate_id", ty("string")), ("reason", ty("string"))],
            &["gate_id", "reason"],
        ),
        "escalate" => obj(&[("reason", ty("string"))], &["reason"]),
        SUBMIT_SPEC => obj(
            &[("test_paths", str_arr()), ("non_goals", str_arr())],
            &["test_paths"],
        ),
        SUBMIT_BUILD => obj(&[("summary", ty("string"))], &["summary"]),
        SUBMIT_SPEC_VERDICT => obj(
            &[
                ("correctness", criterion_verdict_schema()),
                ("simplicity", criterion_verdict_schema()),
                ("scope_fit", criterion_verdict_schema()),
                ("reviewed_files", str_arr()),
            ],
            &["correctness", "simplicity", "scope_fit", "reviewed_files"],
        ),
        SUBMIT_DIFF_SIGNOFF => obj(
            &[
                ("approved", ty("boolean")),
                ("summary", ty("string")),
                ("reviewed_files", str_arr()),
            ],
            &["approved", "summary", "reviewed_files"],
        ),
        SUBMIT_BLIND_FINDINGS => obj(
            &[
                (
                    "findings",
                    arr(&obj(
                        &[
                            ("severity", str_enum(&["P0", "P1", "P2"])),
                            ("file_path", ty("string")),
                            ("summary", ty("string")),
                        ],
                        &["severity", "file_path", "summary"],
                    )),
                ),
                ("reviewed_files", str_arr()),
            ],
            &["findings", "reviewed_files"],
        ),
        SUBMIT_AUDIT_VERDICTS => obj(
            &[(
                "verdicts",
                arr(&obj(
                    &[
                        ("finding_id", ty("integer")),
                        (
                            "verdict",
                            str_enum(&["confirmed", "false_positive", "out_of_scope"]),
                        ),
                        ("note", json!({ "type": ["string", "null"] })),
                        ("duplicate_of", json!({ "type": ["integer", "null"] })),
                    ],
                    &["finding_id", "verdict"],
                )),
            )],
            &["verdicts"],
        ),
        _ => json!({ "type": "object" }),
    }
}

/// Formats a concise, actionable rejection message when `args` fails contract validation for
/// `tool`, highlighting missing fields or JSON-stringified arrays/booleans.
pub(crate) fn format_validation_error(
    tool: &str,
    expected_doc: &str,
    args: &Value,
    err: &EngineError,
) -> String {
    let schema = tool_input_schema(tool);
    let mut problems = Vec::new();
    if let Some(obj) = args.as_object() {
        for key in schema
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            if !obj.contains_key(key) {
                problems.push(format!("missing required field `{key}`"));
            }
        }
        for (key, prop) in schema
            .get("properties")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            let Some(val) = obj.get(key) else { continue };
            let Some(want) = prop.get("type").and_then(Value::as_str) else {
                continue;
            };
            let ok = match want {
                "array" => val.is_array(),
                "boolean" => val.is_boolean(),
                "string" => val.is_string(),
                _ => true,
            };
            if !ok {
                let extra = if want == "array" && val.is_string() {
                    " (pass a JSON array, not a JSON-encoded string)"
                } else {
                    ""
                };
                problems.push(format!(
                    "field `{key}` must be a JSON {want}, got {}{extra}",
                    json_kind(val)
                ));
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::tool_input_schema;
    use crate::prompts::SUBMIT_AUDIT_VERDICTS;

    #[test]
    fn submit_audit_verdicts_schema_exposes_optional_duplicate_of() {
        let schema = tool_input_schema(SUBMIT_AUDIT_VERDICTS);
        let item = &schema["properties"]["verdicts"]["items"];
        assert_eq!(item["required"], json!(["finding_id", "verdict"]));
        assert_eq!(
            item["properties"]["duplicate_of"],
            json!({ "type": ["integer", "null"] })
        );
    }
}
