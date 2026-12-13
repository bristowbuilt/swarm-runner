//! Typed MCP tool handler and descriptor for `council_submit` (2-judge blind whole-run council).

use serde_json::{Value, json};

use crate::adapters::broker::SwarmBroker;
use crate::core::council::CouncilSubmitPayload;
use crate::core::types::MemberName;

pub(super) fn council_submit_tool_descriptor() -> Value {
    json!({
        "name": "council_submit",
        "description": "Coordinate and submit structured 2-judge blind council stages (`start`, `downgrade`, `judge`, `trace_audit`, `appeal`, `start_fix_round`, `fix_verify`). `start`, `downgrade`, and `start_fix_round` are coordinator-only (`start` probes live providers and materializes an out-of-repo `.swarm/`-free blind snapshot; `downgrade` records an owner-confirmed single-reviewer fallback; `start_fix_round` refreshes the blind snapshot in place for raising judges). Judge stages enforce bearer-token identity and stage/role separation.",
        "inputSchema": {
            "type": "object",
            "required": ["stage"],
            "properties": {
                "stage": {
                    "type": "string",
                    "enum": ["start", "downgrade", "judge", "trace_audit", "appeal", "start_fix_round", "fix_verify"]
                },
                "explicit": { "type": "boolean" },
                "reason": { "type": "string" },
                "head_sha": { "type": "string" },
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
    match args.get("stage").and_then(Value::as_str) {
        Some("start") => {
            let explicit = args.get("explicit").and_then(Value::as_bool);
            broker
                .launch_blind_council(actor, None, explicit)
                .map_err(|err| err.to_string())
        }
        Some("downgrade") => {
            let reason = args
                .get("reason")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing 'reason' for stage='downgrade'".to_owned())?;
            broker
                .downgrade_council_to_single_reviewer(actor, reason)
                .map_err(|err| err.to_string())
        }
        Some("start_fix_round") => {
            let head_sha = args
                .get("head_sha")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let dispatch = broker
                .start_council_fix_round(actor, head_sha)
                .map_err(|err| err.to_string())?;
            Ok(json!({
                "status": "started",
                "stage": "start_fix_round",
                "fix_round": dispatch.fix_round,
                "head_sha": dispatch.head_sha,
                "target_judges": dispatch.target_judges,
            }))
        }
        _ => {
            let payload: CouncilSubmitPayload = serde_json::from_value(args.clone())
                .map_err(|err| format!("invalid council_submit payload: {err}"))?;
            broker
                .submit_council(actor, payload)
                .map_err(|err| err.to_string())
        }
    }
}
