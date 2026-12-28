//! JSON Schema definitions (`inputSchema`) and actionable rejection diagnostics for the per-run
//! agent MCP tools.

use serde_json::{Map, Value, json};

use crate::error::EngineError;
use crate::mcp_export_search::{LIST_EXPORT_FILES, SEARCH_EXPORT};
use crate::mcp_tools::{EXPAND_TICKET_FENCE, SUBMIT_SPEC_BRIEF};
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

fn spec_brief_schema() -> Value {
    obj(
        &[
            (
                "requirements",
                arr(&obj(
                    &[
                        ("id", ty("string")),
                        ("summary", ty("string")),
                        ("source", ty("string")),
                    ],
                    &["id", "summary", "source"],
                )),
            ),
            (
                "invariants",
                arr(&obj(
                    &[
                        ("id", ty("string")),
                        ("rule", ty("string")),
                        ("source", ty("string")),
                    ],
                    &["id", "rule", "source"],
                )),
            ),
            (
                "existing_patterns",
                arr(&obj(
                    &[("existing_path", ty("string")), ("pattern", ty("string"))],
                    &["existing_path", "pattern"],
                )),
            ),
            ("non_goals", str_arr()),
        ],
        &["requirements"],
    )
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
            ("covers_requirements", str_arr()),
            ("must_haves", str_arr()),
            ("reference_files", str_arr()),
            ("wiring", str_arr()),
            ("handoff_summary", json!({ "type": ["string", "null"] })),
        ],
        &["id", "title", "goal", "owned_paths"],
    )
}

fn scenario_tests_schema() -> Value {
    arr(&obj(
        &[("scenario", ty("string")), ("test", ty("string"))],
        &["scenario", "test"],
    ))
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

fn audit_verdicts_schema() -> Value {
    obj(
        &[(
            "verdicts",
            arr(&obj(
                &[
                    ("finding_id", ty("integer")),
                    (
                        "verdict",
                        str_enum(&["confirmed", "duplicate", "false_positive", "out_of_scope"]),
                    ),
                    ("note", json!({ "type": ["string", "null"] })),
                    ("duplicate_of", json!({ "type": ["integer", "null"] })),
                ],
                &["finding_id", "verdict"],
            )),
        )],
        &["verdicts"],
    )
}

fn blind_findings_schema() -> Value {
    obj(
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
            (
                "quality",
                obj(
                    &[
                        ("maintainability", str_enum(&["approved", "blocked"])),
                        ("reuse", str_enum(&["approved", "blocked"])),
                        ("regression", str_enum(&["approved", "blocked"])),
                    ],
                    &["maintainability", "reuse", "regression"],
                ),
            ),
        ],
        &["findings", "reviewed_files"],
    )
}

fn search_export_schema() -> Value {
    obj(
        &[
            ("query", ty("string")),
            ("path", ty("string")),
            ("glob", ty("string")),
            ("literal", ty("boolean")),
            ("case_insensitive", ty("boolean")),
            ("max_results", ty("integer")),
        ],
        &["query"],
    )
}

fn list_export_files_schema() -> Value {
    obj(
        &[
            ("path", ty("string")),
            ("glob", ty("string")),
            ("max_results", ty("integer")),
        ],
        &[],
    )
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
        SUBMIT_SPEC_BRIEF => spec_brief_schema(),
        SUBMIT_PLAN | "append_tickets" => obj(&[("tickets", arr(&ticket_schema()))], &["tickets"]),
        SUBMIT_PLAN_REVIEW => obj(
            &[
                ("verdict", str_enum(&["approve", "revise"])),
                ("feedback", json!({ "type": ["string", "null"] })),
                ("blocking", ty("boolean")),
                ("missing_requirements", str_arr()),
                ("issues", str_arr()),
            ],
            &["verdict"],
        ),
        "retry_ticket" | "cancel_ticket" => obj(&[("ticket_id", ty("string"))], &["ticket_id"]),
        "respec_ticket" => obj(
            &[("ticket_id", ty("string")), ("reason", ty("string"))],
            &["ticket_id", "reason"],
        ),
        EXPAND_TICKET_FENCE => obj(
            &[
                ("ticket_id", ty("string")),
                ("add_paths", str_arr()),
                ("reason", ty("string")),
            ],
            &["ticket_id", "add_paths", "reason"],
        ),
        "request_gate_override" => obj(
            &[("gate_id", ty("string")), ("reason", ty("string"))],
            &["gate_id", "reason"],
        ),
        "escalate" => obj(&[("reason", ty("string"))], &["reason"]),
        SUBMIT_SPEC => obj(
            &[
                ("test_paths", str_arr()),
                ("non_goals", str_arr()),
                ("scenario_tests", scenario_tests_schema()),
            ],
            &["test_paths"],
        ),
        SUBMIT_BUILD => obj(
            &[
                ("summary", ty("string")),
                ("scenario_tests", scenario_tests_schema()),
            ],
            &["summary"],
        ),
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
        SUBMIT_BLIND_FINDINGS => blind_findings_schema(),
        SEARCH_EXPORT => search_export_schema(),
        LIST_EXPORT_FILES => list_export_files_schema(),
        SUBMIT_AUDIT_VERDICTS => audit_verdicts_schema(),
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
    use crate::mcp_tools::{EXPAND_TICKET_FENCE, SUBMIT_SPEC_BRIEF};
    use crate::prompts::{
        SUBMIT_AUDIT_VERDICTS, SUBMIT_BUILD, SUBMIT_PLAN, SUBMIT_PLAN_REVIEW, SUBMIT_SPEC,
    };

    #[test]
    fn submit_audit_verdicts_schema_exposes_optional_duplicate_of() {
        let schema = tool_input_schema(SUBMIT_AUDIT_VERDICTS);
        let item = &schema["properties"]["verdicts"]["items"];
        assert_eq!(item["required"], json!(["finding_id", "verdict"]));
        assert_eq!(
            item["properties"]["verdict"]["enum"],
            json!(["confirmed", "duplicate", "false_positive", "out_of_scope"])
        );
        assert_eq!(
            item["properties"]["duplicate_of"],
            json!({ "type": ["integer", "null"] })
        );
    }

    #[test]
    fn spec_brief_enriched_ticket_and_plan_review_schemas() {
        let brief = tool_input_schema(SUBMIT_SPEC_BRIEF);
        assert_eq!(brief["required"], json!(["requirements"]));
        assert_eq!(brief["properties"]["requirements"]["type"], "array");
        assert_eq!(brief["properties"]["invariants"]["type"], "array");
        assert_eq!(brief["properties"]["existing_patterns"]["type"], "array");
        assert_eq!(brief["properties"]["non_goals"]["type"], "array");

        let plan = tool_input_schema(SUBMIT_PLAN);
        let ticket = &plan["properties"]["tickets"]["items"];
        assert_eq!(
            ticket["required"],
            json!(["id", "title", "goal", "owned_paths"])
        );
        for field in [
            "covers_requirements",
            "must_haves",
            "reference_files",
            "wiring",
        ] {
            assert_eq!(ticket["properties"][field]["type"], "array", "{field}");
        }
        assert_eq!(
            ticket["properties"]["handoff_summary"],
            json!({ "type": ["string", "null"] })
        );

        let review = tool_input_schema(SUBMIT_PLAN_REVIEW);
        assert_eq!(review["required"], json!(["verdict"]));
        assert_eq!(review["properties"]["blocking"]["type"], "boolean");
        assert_eq!(
            review["properties"]["missing_requirements"]["type"],
            "array"
        );
        assert_eq!(review["properties"]["issues"]["type"], "array");
    }

    #[test]
    fn submit_build_and_submit_spec_expose_optional_scenario_tests() {
        for (tool, required) in [
            (SUBMIT_BUILD, json!(["summary"])),
            (SUBMIT_SPEC, json!(["test_paths"])),
        ] {
            let schema = tool_input_schema(tool);
            assert_eq!(schema["required"], required, "{tool}");
            let st = &schema["properties"]["scenario_tests"];
            assert_eq!(st["type"], "array", "{tool}");
            assert_eq!(st["items"]["type"], "object", "{tool}");
            assert_eq!(
                st["items"]["required"],
                json!(["scenario", "test"]),
                "{tool}"
            );
            assert_eq!(st["items"]["properties"]["scenario"]["type"], "string");
            assert_eq!(st["items"]["properties"]["test"]["type"], "string");
        }
    }

    #[test]
    fn expand_ticket_fence_schema_requires_ticket_paths_and_reason() {
        let schema = tool_input_schema(EXPAND_TICKET_FENCE);
        assert_eq!(
            schema["required"],
            json!(["ticket_id", "add_paths", "reason"])
        );
        assert_eq!(schema["properties"]["ticket_id"]["type"], "string");
        assert_eq!(schema["properties"]["add_paths"]["type"], "array");
        assert_eq!(schema["properties"]["add_paths"]["items"]["type"], "string");
        assert_eq!(schema["properties"]["reason"]["type"], "string");
    }
}
