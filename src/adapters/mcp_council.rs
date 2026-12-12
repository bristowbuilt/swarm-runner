//! Typed MCP tool handler and descriptor for `council_submit` (2-judge blind whole-run council).

use serde_json::{Value, json};

use crate::adapters::broker::SwarmBroker;
use crate::core::council::CouncilSubmitPayload;
use crate::core::types::MemberName;

pub(super) fn council_submit_tool_descriptor() -> Value {
    json!({
        "name": "council_submit",
        "description": "Submit a structured 2-judge blind council stage payload (`judge`, `trace_audit`, `appeal`, or `fix_verify`). Enforces caller bearer-token identity and stage/role separation.",
        "inputSchema": {
            "type": "object",
            "required": ["stage"],
            "properties": {
                "stage": {
                    "type": "string",
                    "enum": ["judge", "trace_audit", "appeal", "fix_verify"]
                },
                "judge_id": { "type": "string" },
                "family": { "type": "string" },
                "verdict": {
                    "type": "string",
                    "enum": ["ship", "ship_with_cleanup", "rework"]
                },
                "category_scores": {
                    "type": "object",
                    "additionalProperties": { "type": "integer" }
                },
                "findings": { "type": "array", "items": { "type": "object" } },
                "strengths": { "type": "array", "items": { "type": "string" } },
                "weaknesses": { "type": "array", "items": { "type": "string" } },
                "entries": { "type": "array", "items": { "type": "object" } },
                "decisions": { "type": "array", "items": { "type": "object" } },
                "adjusted_total_score": { "type": "integer" },
                "fix_round": { "type": "integer" },
                "items": { "type": "array", "items": { "type": "object" } }
            }
        }
    })
}

pub(super) fn handle_council_submit(
    broker: &SwarmBroker,
    actor: &MemberName,
    args: &Value,
) -> Result<Value, String> {
    let payload: CouncilSubmitPayload = serde_json::from_value(args.clone())
        .map_err(|err| format!("invalid council_submit payload: {err}"))?;
    broker
        .submit_council(actor, payload)
        .map_err(|err| err.to_string())
}
