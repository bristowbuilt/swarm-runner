//! Typed MCP tool handler and descriptor for `council_submit` (2-judge blind whole-run council).

use serde_json::{Value, json};

use crate::adapters::broker::SwarmBroker;
use crate::core::council::CouncilSubmitPayload;
use crate::core::providers::ProviderId;
use crate::core::types::MemberName;

pub(super) fn council_submit_tool_descriptor() -> Value {
    json!({
        "name": "council_submit",
        "description": "Coordinate and submit structured 2-judge blind council stages (`start`, `judge`, `trace_audit`, `appeal`, `start_fix_round`, `fix_verify`). `start` and `start_fix_round` are coordinator-only (materializing `.swarm/`-free blind snapshots and spawning/dispatching judges); judge stages enforce bearer-token identity and stage/role separation.",
        "inputSchema": {
            "type": "object",
            "required": ["stage"],
            "properties": {
                "stage": {
                    "type": "string",
                    "enum": ["start", "judge", "trace_audit", "appeal", "start_fix_round", "fix_verify"]
                },
                "explicit": { "type": "boolean" },
                "healthy_providers": {
                    "type": "array",
                    "items": {
                        "type": "string",
                        "enum": ["omp", "claude", "antigravity", "codex", "pi", "opencode"]
                    }
                },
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
            let healthy_providers: Option<Vec<ProviderId>> = match args.get("healthy_providers") {
                None | Some(Value::Null) => None,
                Some(raw) => Some(
                    serde_json::from_value(raw.clone())
                        .map_err(|err| format!("invalid 'healthy_providers': {err}"))?,
                ),
            };
            broker
                .launch_blind_council(actor, healthy_providers.as_deref(), explicit)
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
