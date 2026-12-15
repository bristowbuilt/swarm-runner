//! Typed MCP tool handler and descriptor for `council_submit` (2-judge blind whole-run council).

use serde_json::{Value, json};

use crate::adapters::broker::SwarmBroker;
use crate::core::council::{CouncilSubmitPayload, SpecReviewSubmission};
use crate::core::types::MemberName;

pub(super) fn council_submit_tool_descriptor() -> Value {
    json!({
        "name": "council_submit",
        "description": "Coordinate and submit structured 2-judge blind council stages (`start`, `downgrade`, `judge`, `trace_audit`, `appeal`, `start_fix_round`, `fix_verify`) and lightweight parallel spec-council stages (`spec_start`, `spec_review`). `start`, `spec_start`, `downgrade`, and `start_fix_round` are coordinator-only; delegate/judge stages enforce bearer-token identity and stage/role separation.",
        "inputSchema": {
            "type": "object",
            "required": ["stage"],
            "properties": {
                "stage": {
                    "type": "string",
                    "enum": ["start", "downgrade", "judge", "trace_audit", "appeal", "start_fix_round", "fix_verify", "spec_start", "spec_review"]
                },
                "explicit": { "type": "boolean" },
                "reason": { "type": "string" },
                "head_sha": { "type": "string" },
                "spec_id": { "type": "string" },
                "commit": { "type": "string" },
                "delegate_id": { "type": "string" },
                "score_out_of_10": { "type": "integer" },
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
        Some("status") => broker.council_status(actor).map_err(|err| err.to_string()),
        Some("spec_start") => {
            let spec_id = args
                .get("spec_id")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing 'spec_id' for stage='spec_start'".to_owned())?;
            let commit = args.get("commit").and_then(Value::as_str);
            broker
                .launch_spec_council(actor, spec_id, commit, None)
                .map_err(|err| err.to_string())
        }
        Some("spec_review") => {
            let submission: SpecReviewSubmission = serde_json::from_value(args.clone())
                .map_err(|err| format!("invalid spec_review payload: {err}"))?;
            broker
                .submit_spec_council_review(actor, submission)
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
