//! Typed MCP tool handler and descriptor for `council_submit` (2-judge blind whole-run council).

use serde_json::{Value, json};

use crate::adapters::broker::SwarmBroker;
use crate::core::council::{CouncilSubmitPayload, SpecReviewSubmission};
use crate::core::types::MemberName;

pub(super) fn council_submit_tool_descriptor() -> Value {
    let severity = json!({ "type": "string", "enum": ["p0", "p1", "p2"] });
    let finding = json!({
        "type": "object",
        "description": "A judge finding (`judge`: id, severity, file, line, mechanism; P0/P1 also need trigger_scenario and root_cause) or a spec-council finding (`spec_review`: category, file, line, summary).",
        "required": ["file"],
        "properties": {
            "id": { "type": "string" },
            "severity": severity,
            "category": { "type": "string", "enum": ["spec_contradiction", "hollow_test", "missing_assertion", "contract_mismatch"] },
            "file": { "type": "string" },
            "line": { "type": "integer" },
            "mechanism": { "type": "string" },
            "summary": { "type": "string" },
            "trigger_scenario": { "type": "string", "description": "Required on P0/P1: the concrete input or sequence that triggers the defect." },
            "root_cause": { "type": "string", "description": "Required on P0/P1: why the defect happens." },
            "suggested_fix": { "type": "string" },
            "rule5_tag": { "type": "string", "enum": ["none", "inherited_baseline_gap", "spec_conflict", "guard_forced_primitive"] }
        }
    });
    let appeal_bullet = json!({
        "type": "object",
        "required": ["file", "citation", "rationale"],
        "properties": {
            "file": { "type": "string" },
            "line": { "type": "integer" },
            "citation": { "type": "string" },
            "rationale": { "type": "string" }
        }
    });
    let entry = json!({
        "type": "object",
        "required": ["finding_id", "judge_id", "severity", "disposition", "rationale"],
        "properties": {
            "finding_id": { "type": "string" },
            "judge_id": { "type": "string" },
            "severity": severity,
            "disposition": { "type": "string", "enum": ["concede", "baseline_proven", "appeal_defensible"] },
            "rationale": { "type": "string" },
            "appeal_bullets": { "type": "array", "items": appeal_bullet }
        }
    });
    let decision = json!({
        "type": "object",
        "required": ["finding_id", "ruling", "rationale"],
        "properties": {
            "finding_id": { "type": "string" },
            "ruling": { "type": "string", "enum": ["uphold", "dismiss"] },
            "rationale": { "type": "string" },
            "score_delta": { "type": "integer" }
        }
    });
    let verify_item = json!({
        "type": "object",
        "required": ["finding_id", "status", "note"],
        "properties": {
            "finding_id": { "type": "string" },
            "status": { "type": "string", "enum": ["resolved", "still_open"] },
            "note": { "type": "string" }
        }
    });
    json!({
        "name": "council_submit",
        "description": "Coordinate and submit structured 2-judge blind council stages (`start`, `status`, `downgrade`, `judge`, `trace_audit`, `appeal`, `start_fix_round`, `fix_verify`) and lightweight parallel spec-council stages (`spec_start`, `spec_review`). `status` (read-only) reports where the council stands and the next action. `start`, `spec_start`, `downgrade`, and `start_fix_round` are coordinator-only; delegate/judge stages enforce bearer-token identity and stage/role separation.",
        "inputSchema": {
            "type": "object",
            "required": ["stage"],
            "properties": {
                "stage": {
                    "type": "string",
                    "enum": ["start", "status", "downgrade", "judge", "trace_audit", "appeal", "start_fix_round", "fix_verify", "spec_start", "spec_review"]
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
                "findings": { "type": "array", "items": finding },
                "strengths": { "type": "array", "items": { "type": "string" } },
                "weaknesses": { "type": "array", "items": { "type": "string" } },
                "entries": { "type": "array", "items": entry },
                "decisions": { "type": "array", "items": decision },
                "adjusted_total_score": { "type": "integer" },
                "fix_round": { "type": "integer" },
                "items": { "type": "array", "items": verify_item }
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
