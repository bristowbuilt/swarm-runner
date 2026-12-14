//! Advisor MCP Blueprint tools (`propose_blueprint`, `update_blueprint`, `get_blueprint`,
//! `challenge_blueprint`) and dedicated fail-closed Challenger MCP endpoint
//! (`POST /challenger-mcp/{repo_id}/{blueprint_id}`).

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use serde_json::{Value, json};

use crate::adapters::drivers::TurnExecutor;
use crate::adapters::hub::{HubError, SwarmHub};
use crate::adapters::mcp::{JsonRpcRequest, JsonRpcResponse};
use crate::core::blueprint::{BlueprintSpec, ChallengeFinding, ChallengeVerdict};

/// Dedicated fail-closed Challenger MCP endpoint (`POST /challenger-mcp/{repo_id}/{blueprint_id}`).
/// Requires a valid per-challenge ephemeral Bearer token (`401 Unauthorized` otherwise) and exposes
/// ONLY `impact_scan` and `submit_blueprint_challenge`.
pub async fn challenger_mcp_handler<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path((repo_id, blueprint_id)): Path<(String, String)>,
    headers: HeaderMap,
    Json(req): Json<JsonRpcRequest>,
) -> Result<Json<JsonRpcResponse>, StatusCode> {
    let token = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .ok_or(StatusCode::UNAUTHORIZED)?;

    if !hub.verify_challenger_token(&repo_id, &blueprint_id, token) {
        return Err(StatusCode::UNAUTHORIZED);
    }

    let id = req.id.clone().unwrap_or(Value::Null);
    let resp = match req.method.as_str() {
        "initialize" => super::ok_resp(
            id,
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": "swarm-runner-challenger",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        ),
        "notifications/initialized" => super::ok_resp(id, json!({})),
        "tools/list" => super::ok_resp(id, json!({ "tools": challenger_tool_definitions() })),
        "tools/call" => handle_challenger_tool_call(&hub, &repo_id, &blueprint_id, id, &req.params),
        other => super::err_resp(id, -32601, format!("method '{other}' not found")),
    };
    Ok(Json(resp))
}

fn handle_challenger_tool_call<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    blueprint_id: &str,
    id: Value,
    params: &Value,
) -> JsonRpcResponse {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return super::err_resp(id, -32602, "missing tool 'name'".to_owned());
    };
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    let outcome = match name {
        "impact_scan" => super::tool_impact_scan(hub, repo_id, &args),
        "submit_blueprint_challenge" => {
            tool_submit_blueprint_challenge(hub, repo_id, blueprint_id, &args)
        }
        other => Err(HubError::InvalidPath(format!(
            "tool '{other}' is not permitted on /challenger-mcp"
        ))),
    };

    match outcome {
        Ok(val) => super::ok_resp(
            id,
            json!({
                "content": [{
                    "type": "text",
                    "text": serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string())
                }],
                "isError": false
            }),
        ),
        Err(err) => super::ok_resp(
            id,
            json!({
                "content": [{ "type": "text", "text": err.to_string() }],
                "isError": true
            }),
        ),
    }
}

fn tool_submit_blueprint_challenge<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    blueprint_id: &str,
    args: &Value,
) -> Result<Value, HubError> {
    let verdict_val = args
        .get("verdict")
        .cloned()
        .ok_or_else(|| HubError::InvalidPath("missing 'verdict'".to_owned()))?;
    let verdict: ChallengeVerdict = serde_json::from_value(verdict_val)?;
    let summary = args
        .get("summary")
        .and_then(Value::as_str)
        .ok_or_else(|| HubError::InvalidPath("missing 'summary'".to_owned()))?;
    let findings: Vec<ChallengeFinding> = match args.get("findings") {
        None | Some(Value::Null) => Vec::new(),
        Some(v) => serde_json::from_value(v.clone())?,
    };
    let model = args.get("model").and_then(Value::as_str);
    let bp =
        hub.submit_blueprint_challenge(repo_id, blueprint_id, model, verdict, summary, &findings)?;
    let round_num = bp.challenges.last().map_or(1, |r| r.round);
    Ok(json!({
        "recorded": true,
        "blueprint_id": bp.id,
        "round": round_num,
        "verdict": verdict,
        "findings_count": findings.len(),
    }))
}

/// Returns the strictly scoped 2-tool list exposed on `/challenger-mcp`:
/// `impact_scan` and `submit_blueprint_challenge`.
pub fn challenger_tool_definitions() -> Value {
    json!([
        super::impact_scan_tool_definition(),
        {
            "name": "submit_blueprint_challenge",
            "description": "Submit your adversarial Architecture Challenger verdict, summary, and grouped findings for this Blueprint round.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "verdict": { "type": "string", "enum": ["pass", "revise", "reject"] },
                    "summary": { "type": "string", "description": "Concise overall architectural assessment." },
                    "findings": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "severity": { "type": "string", "enum": ["blocker", "major", "minor"] },
                                "category": { "type": "string" },
                                "title": { "type": "string" },
                                "detail": { "type": "string" },
                                "recommendation": { "type": "string" }
                            },
                            "required": ["severity", "category", "title", "detail", "recommendation"]
                        }
                    }
                },
                "required": ["verdict", "summary", "findings"]
            }
        }
    ])
}

pub(super) fn handle_blueprint_tool<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    name: &str,
    args: &Value,
) -> Result<Value, HubError> {
    match name {
        "propose_blueprint" => {
            let spec = parse_spec_arg(args)?;
            let bp = hub.create_blueprint(repo_id, &spec)?;
            Ok(json!({
                "status": "draft",
                "blueprint_id": bp.id,
                "id": bp.id,
                "revision": bp.revision,
                "blueprint": bp,
                "note": "Blueprint card shown to the user. Run `challenge_blueprint` for an independent adversarial review or end your turn cleanly."
            }))
        }
        "update_blueprint" => {
            let bp_id = req_blueprint_id(args)?;
            let spec = parse_spec_arg(args)?;
            let bp = hub.update_blueprint(repo_id, bp_id, &spec)?;
            Ok(json!({
                "status": "updated",
                "blueprint_id": bp.id,
                "id": bp.id,
                "revision": bp.revision,
                "blueprint": bp,
            }))
        }
        "get_blueprint" => {
            let bp_id = req_blueprint_id(args)?;
            let bp = hub.get_blueprint(repo_id, bp_id)?;
            Ok(serde_json::to_value(bp)?)
        }
        "challenge_blueprint" => {
            let bp_id = req_blueprint_id(args)?;
            let bp = hub.challenge_blueprint(repo_id, bp_id)?;
            Ok(json!({
                "status": "challenging",
                "blueprint_id": bp.id,
                "blueprint": bp,
                "note": "Independent Architecture Challenger round started. End your turn cleanly while it runs."
            }))
        }
        other => Err(HubError::InvalidPath(format!(
            "unknown blueprint tool '{other}'"
        ))),
    }
}

fn req_blueprint_id(args: &Value) -> Result<&str, HubError> {
    args.get("blueprint_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HubError::InvalidPath("missing 'blueprint_id'".to_owned()))
}

fn parse_spec_arg(args: &Value) -> Result<BlueprintSpec, HubError> {
    let raw = args.get("spec").unwrap_or(args);
    if let Some(raw_str) = raw.as_str() {
        Ok(serde_json::from_str(raw_str)?)
    } else {
        Ok(serde_json::from_value(raw.clone())?)
    }
}

pub(super) fn append_blueprint_tool_definitions(mut tools: Value) -> Value {
    if let Some(arr) = tools.as_array_mut() {
        for tool in arr.iter_mut() {
            if tool.get("name").and_then(Value::as_str) == Some("dismiss_card") {
                if let Some(card_type) = tool.pointer_mut("/inputSchema/properties/card_type") {
                    card_type["enum"] = json!(["interview", "brief", "blueprint"]);
                }
                tool["description"] = json!(
                    "Dismiss a superseded or obsolete Pending Interview Card, Brief Proposal, or Draft/Locked Blueprint. Rejects already-Submitted interviews, Launched briefs, and Materialized/Challenging blueprints."
                );
            }
        }
        arr.push(json!({
            "name": "propose_blueprint",
            "description": "Create a new Draft Architecture Blueprint (greenfield or multi-wave feature) with contracts, invariants, `.swarm.toml` layer rules, and wave-ordered tickets with disjoint owned_paths.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "spec": { "type": "object", "description": "Complete BlueprintSpec JSON object." }
                },
                "required": ["spec"]
            }
        }));
        arr.push(json!({
            "name": "update_blueprint",
            "description": "Revise an existing Draft Blueprint IN PLACE by blueprint_id (increments revision, preserves challenge history).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "blueprint_id": { "type": "string" },
                    "spec": { "type": "object", "description": "Revised BlueprintSpec JSON object." }
                },
                "required": ["blueprint_id", "spec"]
            }
        }));
        arr.push(json!({
            "name": "get_blueprint",
            "description": "Read a persisted Blueprint record including its spec, status, challenge rounds, and materialized brief links.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "blueprint_id": { "type": "string" }
                },
                "required": ["blueprint_id"]
            }
        }));
        arr.push(json!({
            "name": "challenge_blueprint",
            "description": "Trigger an independent adversarial Architecture Challenger review (zero shared Advisor history) on a Draft Blueprint.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "blueprint_id": { "type": "string" }
                },
                "required": ["blueprint_id"]
            }
        }));
    }
    tools
}
