use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::adapters::broker::{AddWorkerParams, SwarmBroker};
use crate::core::check_mode::CheckMode;
use crate::core::completion::{ProofDetail, ProofKind, QaSignOff};
use crate::core::types::{MemberName, ProofTier, RoleId, Seq, SwarmPlan, WorkspaceMode};

#[path = "mcp_council.rs"]
mod mcp_council;
#[path = "mcp_escalate.rs"]
mod mcp_escalate;
#[path = "mcp_qa.rs"]
mod mcp_qa;
#[path = "mcp_verify.rs"]
mod mcp_verify;

/// Omit redundant `structuredContent` double-serialization once serialized JSON text reaches this
/// byte threshold; full JSON remains available in `content[0].text` while small payloads keep
/// `structuredContent` for backward MCP client compatibility.
const MAX_STRUCTURED_CONTENT_BYTES: usize = 14 * 1024;

#[derive(Debug, Clone)]
pub struct McpAppState {
    pub broker: Arc<SwarmBroker>,
}

#[derive(Debug, Deserialize)]
pub struct JsonRpcRequest {
    #[allow(dead_code, reason = "validated as part of JSON-RPC 2.0 wire envelope")]
    pub jsonrpc: Option<String>,
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Serialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: &'static str,
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

#[derive(Debug, Serialize)]
pub struct JsonRpcError {
    pub code: i32,
    pub message: String,
}

impl JsonRpcResponse {
    fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }

    fn err(id: Value, code: i32, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
            }),
        }
    }
}

/// Builds the local `axum` router exposing `/mcp` (per-member token authenticated JSON-RPC 2.0),
/// `/health`, and `/board` (live JSON snapshot for UI/inspection).
pub fn build_mcp_router(broker: Arc<SwarmBroker>) -> Router {
    let state = McpAppState {
        broker: Arc::clone(&broker),
    };
    Router::new()
        .route("/health", get(health_handler))
        .route("/board", get(board_snapshot_handler))
        .route("/mcp", post(mcp_handler))
        .with_state(state)
        .merge(crate::adapters::web_ui::routes(broker))
}

async fn health_handler() -> Json<Value> {
    Json(json!({ "status": "ok", "service": "swarm-runner" }))
}

struct BoardVerificationProjection {
    proofs: Vec<crate::core::completion::ProofRecord>,
    qa_sign_offs: Vec<QaSignOff>,
    safety_proofs: Vec<Value>,
    verification_packs: Vec<crate::core::verify_pack::VerificationPackRun>,
    formal_checks: Vec<crate::core::formal::FormalCheckRun>,
    benchmarks: Vec<crate::core::benchmark::BenchmarkRun>,
    visual_qa_passed: bool,
    visual_qa_screenshots: Vec<String>,
    full_check_passes: Vec<String>,
    last_full_check_head_sha: Option<String>,
    verification_view: Option<Value>,
}

fn project_board_verification(
    head_sha: Option<&str>,
    obligations: &[crate::core::completion::Obligation],
    verification: Option<&crate::core::completion::VerificationLedger>,
) -> BoardVerificationProjection {
    let proofs = verification
        .map(|ledger| ledger.proofs.clone())
        .unwrap_or_default();
    let qa_sign_offs: Vec<QaSignOff> = verification
        .map(crate::core::completion::VerificationLedger::qa_signoffs)
        .unwrap_or_default();
    let safety_proofs: Vec<Value> = verification
        .map(|ledger| {
            ledger
                .all_safety_proofs()
                .into_iter()
                .map(|(r, p)| {
                    json!({
                        "verifier": &r.runner,
                        "role": r.runner_role,
                        "approved": r.passed,
                        "builder": Value::Null,
                        "commit_sha": &r.commit_sha,
                        "recorded_at_utc": &r.recorded_at_utc,
                        "surface": &p.surface,
                        "safety_fact": &p.safety_fact,
                        "proof_step": p.proof_step,
                        "command": &p.command,
                        "exit_code": p.exit_code,
                        "observed": &p.observed,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let verification_packs = verification
        .map(crate::core::completion::VerificationLedger::verification_pack_runs)
        .unwrap_or_default();
    let formal_checks = verification
        .map(crate::core::completion::VerificationLedger::formal_check_runs)
        .unwrap_or_default();
    let benchmarks = verification
        .map(crate::core::completion::VerificationLedger::benchmark_runs)
        .unwrap_or_default();
    let visual_qa_passed = verification
        .is_some_and(crate::core::completion::VerificationLedger::latest_visual_qa_passed);
    let visual_qa_screenshots = verification
        .map(crate::core::completion::VerificationLedger::latest_visual_qa_screenshots)
        .unwrap_or_default();
    let full_check_passes = verification
        .map(crate::core::completion::VerificationLedger::passed_full_check_commits)
        .unwrap_or_default();
    let last_full_check_head_sha = verification.and_then(|ledger| {
        ledger
            .proofs
            .iter()
            .rev()
            .find(|r| {
                r.kind == ProofKind::FullCheck
                    && matches!(
                        r.detail,
                        ProofDetail::FullCheck {
                            mode: CheckMode::Full,
                            ..
                        }
                    )
            })
            .and_then(|r| r.passed.then(|| r.commit_sha.clone()).flatten())
    });
    let verification_view = verification.map(|ledger| {
        json!({
            "head_sha": head_sha,
            "obligations": obligations,
            "proofs": &ledger.proofs,
            "gate_override_reason": &ledger.gate_override_reason,
            "queue_merges": &ledger.queue_merges,
            "qa_sign_offs": &qa_sign_offs,
            "safety_proofs": &safety_proofs,
            "verification_packs": &verification_packs,
            "formal_checks": &formal_checks,
            "benchmarks": &benchmarks,
            "visual_qa_passed": visual_qa_passed,
            "visual_qa_screenshots": &visual_qa_screenshots,
            "full_check_passes": &full_check_passes,
            "last_full_check_head_sha": &last_full_check_head_sha,
        })
    });
    BoardVerificationProjection {
        proofs,
        qa_sign_offs,
        safety_proofs,
        verification_packs,
        formal_checks,
        benchmarks,
        visual_qa_passed,
        visual_qa_screenshots,
        full_check_passes,
        last_full_check_head_sha,
        verification_view,
    }
}

fn redact_board_json_recursive(val: &mut Value, secrets: &[&str]) {
    match val {
        Value::String(s) => {
            *s = crate::core::secrets::redact_text_with_secrets(s, secrets);
        }
        Value::Array(items) => {
            for item in items {
                redact_board_json_recursive(item, secrets);
            }
        }
        Value::Object(map) => {
            for v in map.values_mut() {
                redact_board_json_recursive(v, secrets);
            }
        }
        _ => {}
    }
}

async fn board_snapshot_handler(
    State(state): State<McpAppState>,
) -> Result<Json<Value>, StatusCode> {
    let internal = |err: crate::adapters::broker::BrokerError| {
        tracing::error!(%err, "board snapshot failed");
        StatusCode::INTERNAL_SERVER_ERROR
    };
    let snap = state.broker.board_snapshot_data().map_err(internal)?;
    let stall = state.broker.check_stall().ok();
    let activity = state.broker.activity_snapshot();
    let obligations = snap.completion_gate.obligations.clone();
    let proj =
        project_board_verification(snap.head_sha.as_deref(), &obligations, Some(&snap.ledger));

    let mut payload = json!({
        "title": snap.title,
        "stall": stall,
        "workflow_mode": snap.workflow_mode,
        "proof_tier": snap.proof_tier,
        "head_sha": snap.head_sha,
        "obligations": obligations,
        "proofs": proj.proofs,
        "completion_gate": snap.completion_gate,
        "verification": proj.verification_view,
        "council": snap.council,
        "jev": snap.jev,
        "qa_sign_offs": proj.qa_sign_offs,
        "safety_proofs": proj.safety_proofs,
        "verification_packs": proj.verification_packs,
        "formal_checks": proj.formal_checks,
        "benchmarks": proj.benchmarks,
        "visual_qa_passed": proj.visual_qa_passed,
        "visual_qa_screenshots": proj.visual_qa_screenshots,
        "full_check_passes": proj.full_check_passes,
        "last_full_check_head_sha": proj.last_full_check_head_sha,
        "members": snap.members,
        "channels": snap.channels.into_iter().map(|c| json!({
            "name": c.name,
            "topic": c.topic,
            "creator": c.creator,
            "archived": c.archived,
        })).collect::<Vec<_>>(),
        "posts": snap.posts,
        "pdd_specs": snap.specs,
        "activity": activity,
    });
    let vault = crate::adapters::secrets::load_secret_env_map(&state.broker.effective_hub_home());
    if !vault.is_empty() {
        let refs: Vec<&str> = vault.values().map(String::as_str).collect();
        redact_board_json_recursive(&mut payload, &refs);
    }

    Ok(Json(payload))
}

async fn mcp_handler(
    State(state): State<McpAppState>,
    headers: HeaderMap,
    Json(req): Json<JsonRpcRequest>,
) -> (StatusCode, Json<JsonRpcResponse>) {
    let id = req.id.clone().unwrap_or(Value::Null);

    let Some(token) = extract_bearer_token(&headers) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(JsonRpcResponse::err(
                id,
                -32001,
                "missing Authorization: Bearer <member-token> header",
            )),
        );
    };

    let actor = match state.broker.resolve_member_by_token(token) {
        Ok(Some(member)) => member.name,
        Ok(None) => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(JsonRpcResponse::err(
                    id,
                    -32001,
                    "invalid member bearer token",
                )),
            );
        }
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(JsonRpcResponse::err(id, -32603, err.to_string())),
            );
        }
    };

    let response = match req.method.as_str() {
        "initialize" => JsonRpcResponse::ok(
            id,
            json!({
                "protocolVersion": "2025-03-26",
                "serverInfo": { "name": "swarm-runner", "version": env!("CARGO_PKG_VERSION") },
                "capabilities": { "tools": {} },
                "authenticatedAs": actor,
            }),
        ),
        "tools/list" => JsonRpcResponse::ok(id, json!({ "tools": tool_descriptors_for(&actor) })),
        "tools/call" => dispatch_tool_call(&state, &actor, id, &req.params).await,
        other => JsonRpcResponse::err(id, -32601, format!("unknown MCP method '{other}'")),
    };

    (StatusCode::OK, Json(response))
}

fn extract_bearer_token(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get("authorization")?.to_str().ok()?;
    raw.strip_prefix("Bearer ").map(str::trim)
}

async fn dispatch_tool_call(
    state: &McpAppState,
    actor: &MemberName,
    id: Value,
    params: &Value,
) -> JsonRpcResponse {
    let broker = state.broker.as_ref();
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return JsonRpcResponse::err(id, -32602, "missing tool 'name'");
    };
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    // A tool call in flight is turn activity; keeps a long `run_check` from tripping the idle timeout.
    // Parking in `swarm_wait` is not activity.
    let _heartbeat = (name != "swarm_wait").then(|| broker.tool_call_heartbeat(actor));
    let refused = refuse_blind_council_judge_tool(broker, actor, name, &args)
        .and_then(|()| refuse_spec_challenger_tool(actor, name, &args))
        .and_then(|()| refuse_scout_tool(broker, actor, name, &args));
    let result: Result<Value, String> = if let Err(msg) = refused {
        Err(msg)
    } else {
        match name {
            "swarm" => handle_swarm_tool(broker, actor, &args),
            "post_message" => handle_post_message(broker, actor, &args),
            "read_board" => handle_read_board(broker, actor, &args),
            "swarm_wait" => handle_swarm_wait(broker, actor, &args).await,
            "pdd" => handle_pdd_tool(broker, actor, &args),
            "verify" => mcp_verify::handle_verify_tool(broker, actor, &args),
            "run_check" => mcp_qa::handle_run_check(&state.broker, actor, &args).await,
            "impact_scan" => off_the_async_threads(|| handle_impact_scan(broker, actor, &args)),
            "run_visual_qa" => mcp_qa::handle_run_visual_qa(broker, actor, &args).await,
            "run_verification_pack" => off_the_async_threads(|| {
                mcp_verify::handle_run_verification_pack(broker, actor, &args)
            }),
            "run_formal_check" => {
                off_the_async_threads(|| mcp_verify::handle_run_formal_check(broker, actor, &args))
            }
            "run_benchmark" => {
                off_the_async_threads(|| mcp_verify::handle_run_benchmark(broker, actor, &args))
            }
            "council_submit" => {
                off_the_async_threads(|| mcp_council::handle_council_submit(broker, actor, &args))
            }
            "escalate" => mcp_escalate::handle_escalate(broker, actor, &args),
            "request_design_check" => {
                mcp_escalate::handle_request_design_check(broker, actor, &args).await
            }
            "write_notes" => handle_write_notes(broker, actor, &args),
            _ => Err(format!("unknown tool '{name}'")),
        }
    };

    match result {
        Ok(payload) => {
            let text = serde_json::to_string(&payload).unwrap_or_default();
            let include_structured = text.len() < MAX_STRUCTURED_CONTENT_BYTES;
            let mut result_obj = serde_json::Map::with_capacity(3);
            result_obj.insert(
                "content".to_owned(),
                json!([{ "type": "text", "text": text }]),
            );
            if include_structured {
                result_obj.insert("structuredContent".to_owned(), payload);
            }
            result_obj.insert("isError".to_owned(), Value::Bool(false));
            JsonRpcResponse::ok(id, Value::Object(result_obj))
        }
        Err(msg) => JsonRpcResponse::ok(
            id,
            json!({
                "content": [{ "type": "text", "text": msg }],
                "isError": true,
            }),
        ),
    }
}

/// Runs a long synchronous tool where the runtime can hand this worker thread's other tasks to
/// another thread, so several `run_check` calls at once cannot occupy every async thread and
/// freeze the server. The current-thread runtime (unit tests) has no other thread to hand to,
/// and `block_in_place` panics there.
fn off_the_async_threads<T>(f: impl FnOnce() -> T) -> T {
    use tokio::runtime::{Handle, RuntimeFlavor};
    if Handle::current().runtime_flavor() == RuntimeFlavor::MultiThread {
        tokio::task::block_in_place(f)
    } else {
        f()
    }
}

fn req_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing '{key}'"))
}

fn handle_swarm_tool(
    broker: &SwarmBroker,
    actor: &MemberName,
    args: &Value,
) -> Result<Value, String> {
    match req_str(args, "action")? {
        "status" => {
            let members = broker.list_members().map_err(|e| e.to_string())?;
            let title = broker.get_title().map_err(|e| e.to_string())?;
            Ok(json!({ "title": title, "members": members }))
        }
        "title" => {
            let title = req_str(args, "title")?;
            broker.set_title(actor, title).map_err(|e| e.to_string())?;
            Ok(json!({ "status": "ok", "title": title }))
        }
        "add" => handle_swarm_add(broker, actor, args),
        "kill" => {
            let target = req_str(args, "name")?;
            broker
                .kill_worker(actor, target)
                .map_err(|e| e.to_string())?;
            Ok(json!({ "status": "killed", "name": target }))
        }
        "model" => {
            let target = args.get("name").and_then(Value::as_str);
            let model = req_str(args, "model")?;
            let updated = broker
                .switch_model(actor, target, model)
                .map_err(|e| e.to_string())?;
            Ok(json!({ "status": "switched", "member": updated }))
        }
        "channel" => handle_swarm_channel(broker, actor, args),
        "merge" => {
            if !actor.is_coordinator() {
                return Err(
                    "only the coordinator runs the merge queue; an approval by a reviewer runs it too"
                        .to_owned(),
                );
            }
            let report =
                off_the_async_threads(|| broker.merge_ready()).map_err(|e| e.to_string())?;
            serde_json::to_value(report).map_err(|e| e.to_string())
        }
        "own" => {
            let target = req_str(args, "name")?;
            let paths = strict_string_array(args, "owned_paths")?;
            if paths.is_empty() {
                return Err("'owned_paths' must list the paths to add".to_owned());
            }
            let owned = broker
                .add_owned_paths(actor, target, paths)
                .map_err(|e| e.to_string())?;
            Ok(json!({ "status": "updated", "name": target, "owned_paths": owned }))
        }
        "plan" => {
            let raw_plan = args
                .get("plan")
                .ok_or_else(|| "missing 'plan'".to_owned())?;
            let plan: SwarmPlan = serde_json::from_value(raw_plan.clone())
                .map_err(|e| format!("invalid 'plan': {e}"))?;
            let saved = broker.set_plan(actor, plan).map_err(|e| e.to_string())?;
            Ok(json!({ "status": "ok", "plan": saved }))
        }
        other => Err(format!("unsupported swarm action '{other}'")),
    }
}

fn handle_swarm_add(
    broker: &SwarmBroker,
    actor: &MemberName,
    args: &Value,
) -> Result<Value, String> {
    let name = args
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing 'name'".to_owned())?
        .to_owned();
    let brief = args
        .get("brief")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing 'brief'".to_owned())?
        .to_owned();
    let role = args
        .get("role")
        .and_then(Value::as_str)
        .and_then(RoleId::parse)
        .ok_or_else(|| {
            let mode = broker.get_workflow_mode().unwrap_or_default();
            if actor.is_coordinator() {
                format!(
                    "missing or unknown 'role'; this run ({}) allows: {}",
                    mode.as_str(),
                    mode.allowed_roles_list()
                )
            } else {
                "missing or unknown 'role'; workers may add only 'helper', and only in a mode that allows helpers".to_owned()
            }
        })?;
    let model = args
        .get("model")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let workspace = match args.get("workspace").and_then(Value::as_str) {
        Some("share") => WorkspaceMode::Share,
        Some("branch") => WorkspaceMode::Branch,
        // A spec author commits its spec and outlines, so by default it gets its own worktree.
        None if role == RoleId::SpecAuthor => WorkspaceMode::Share,
        _ => WorkspaceMode::Inherit,
    };
    let channels = string_array_arg(args, "channels");
    let fork = args
        .get("fork")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let owned_paths = strict_string_array(args, "owned_paths")?;
    let start_parked = match args.get("start_parked") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err("'start_parked' must be a boolean".to_owned()),
    };

    let ticket = args.get("ticket").and_then(Value::as_str);
    let added = broker
        .add_worker_on_ticket_with_options(
            actor,
            AddWorkerParams {
                name,
                role,
                brief,
                model,
                workspace,
                channels,
                fork,
                owned_paths: owned_paths.clone(),
            },
            ticket,
            start_parked,
        )
        .map_err(|e| e.to_string())?;
    Ok(json!({
        "status": "added",
        "name": added.name,
        "role": added.role,
        "model": added.model,
        "workspace_path": added.workspace_path,
        "brief_seq": added.brief_seq,
        "owned_paths": owned_paths,
        "start_parked": added.start_parked,
    }))
}

fn handle_swarm_channel(
    broker: &SwarmBroker,
    actor: &MemberName,
    args: &Value,
) -> Result<Value, String> {
    let op = args
        .get("op")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing channel 'op'".to_owned())?;
    match op {
        "create" => {
            let ch = args
                .get("channel")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing 'channel'".to_owned())?;
            let topic = args.get("topic").and_then(Value::as_str).unwrap_or("");
            let created = broker
                .create_channel(actor, ch, topic)
                .map_err(|e| e.to_string())?;
            Ok(json!({ "status": "created", "channel": created }))
        }
        "archive" => {
            let ch = args
                .get("channel")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing 'channel'".to_owned())?;
            let archived = broker.archive_channel(ch).map_err(|e| e.to_string())?;
            Ok(json!({ "status": "archived", "channel": archived }))
        }
        "list" => {
            let channels = broker.list_channels().map_err(|e| e.to_string())?;
            Ok(json!({
                "channels": channels.into_iter().map(|c| json!({
                    "name": c.name,
                    "topic": c.topic,
                    "creator": c.creator,
                    "archived": c.archived,
                })).collect::<Vec<_>>()
            }))
        }
        other => Err(format!("unsupported channel op '{other}'")),
    }
}

fn handle_post_message(
    broker: &SwarmBroker,
    actor: &MemberName,
    args: &Value,
) -> Result<Value, String> {
    let text = args
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing 'text'".to_owned())?;
    let channel = args.get("channel").and_then(Value::as_str);
    let override_reason = args.get("override_gate_reason").and_then(Value::as_str);
    let post = broker
        .post_message_with_gate(actor, channel, text, override_reason)
        .map_err(|e| e.to_string())?;
    let piggyback = broker
        .collect_piggybacked_unread(actor, &post)
        .unwrap_or_default();
    let mut val = serde_json::to_value(&post).map_err(|e| e.to_string())?;
    if let Value::Object(ref mut map) = val {
        if !piggyback.unread_in_channel.is_empty() {
            map.insert(
                "unread_in_channel".to_owned(),
                serde_json::to_value(&piggyback.unread_in_channel).map_err(|e| e.to_string())?,
            );
        }
        if !piggyback.unread_mentions.is_empty() {
            map.insert(
                "unread_mentions".to_owned(),
                serde_json::to_value(&piggyback.unread_mentions).map_err(|e| e.to_string())?,
            );
        }
    }
    Ok(val)
}

/// Defense-in-depth blinding guard for blind council judges: an allowlist of `council_submit`
/// (stages `judge`, `appeal`, `fix_verify`) and `impact_scan`, with no `.swarm/**` path
/// argument ([`crate::core::council::check_council_judge_mcp_access`]). Normal reviewers and
/// coordinator are unaffected.
fn refuse_blind_council_judge_tool(
    broker: &SwarmBroker,
    actor: &MemberName,
    tool: &str,
    args: &Value,
) -> Result<(), String> {
    let actor_str = actor.as_str();
    let by_name = crate::core::council::is_council_judge_identity(actor_str);
    let by_state = !by_name
        && broker
            .get_council_state()
            .ok()
            .flatten()
            .is_some_and(|st| st.expected_judges.iter().any(|j| j == actor_str));
    if !by_name && !by_state {
        return Ok(());
    }
    let identity = if by_name { actor_str } else { "council-judge" };
    crate::core::council::check_council_judge_mcp_access(identity, tool, args)
        .map_err(|err| err.to_string())
}

/// Defense-in-depth read-only/blinding guard for lightweight parallel spec-council delegates:
/// blocks `read_board`, `pdd`, `run_check`, `verify`, and all tools/stages except
/// `council_submit{stage:"spec_review"}` without `.swarm/**` path references.
fn refuse_spec_challenger_tool(actor: &MemberName, tool: &str, args: &Value) -> Result<(), String> {
    let actor_str = actor.as_str();
    if !crate::core::council::is_spec_challenger_name(actor_str) {
        return Ok(());
    }
    crate::core::council::check_spec_challenger_mcp_access(actor_str, tool, args)
        .map_err(|err| err.to_string())
}

/// Scouts are read-only: they may read PDD status but never change PDD state, run checks, or
/// run visual QA (whose `start_command` the harness runs and whose pass counts toward a gate).
fn refuse_scout_tool(
    broker: &SwarmBroker,
    actor: &MemberName,
    tool: &str,
    args: &Value,
) -> Result<(), String> {
    let (action, reason) = match tool {
        "pdd" | "verify" if args.get("action").and_then(Value::as_str) == Some("status") => {
            return Ok(());
        }
        "pdd" => (
            "pdd",
            "a scout is read-only: only pdd{action:\"status\"} is allowed; report what you found with write_notes",
        ),
        "verify" => (
            "verify",
            "a scout is read-only: only verify{action:\"status\"} is allowed; report what you found with write_notes",
        ),
        "run_check" => (
            "run_check",
            "a scout is read-only and cannot run or record checks; report what you found with write_notes",
        ),
        "run_visual_qa" => (
            "run_visual_qa",
            "a scout is read-only and cannot run commands or record visual QA; ask the coordinator for a QA role",
        ),
        "run_verification_pack" => (
            "run_verification_pack",
            "a scout is read-only and cannot run or record verification packs; ask the coordinator for a QA or verifier role",
        ),
        "run_formal_check" => (
            "run_formal_check",
            "a scout is read-only and cannot run or record formal checks; ask the coordinator for a formal-verifier or reviewer role",
        ),
        "run_benchmark" => (
            "run_benchmark",
            "a scout is read-only and cannot run or record benchmarks; ask the coordinator for a QA or verifier role",
        ),
        "request_design_check" => (
            "request_design_check",
            "a scout is read-only and has no screens to show the owner; report what you found with write_notes",
        ),
        "swarm" if args.get("action").and_then(Value::as_str) == Some("add") => (
            "swarm.add",
            "a scout is read-only and cannot add workers; ask the coordinator",
        ),
        "swarm"
            if args.get("action").and_then(Value::as_str) == Some("channel")
                && matches!(
                    args.get("op").and_then(Value::as_str),
                    Some("create" | "archive")
                ) =>
        {
            (
                "swarm.channel",
                "a scout is read-only and cannot create or archive channels; post in a channel you are in",
            )
        }
        _ => return Ok(()),
    };
    broker
        .refuse_scout(actor, action, reason)
        .map_err(|e| e.to_string())
}

fn handle_write_notes(
    broker: &SwarmBroker,
    actor: &MemberName,
    args: &Value,
) -> Result<Value, String> {
    let text = req_str(args, "text")?;
    let path = broker.write_notes(actor, text).map_err(|e| e.to_string())?;
    Ok(json!({ "path": path }))
}

fn handle_read_board(
    broker: &SwarmBroker,
    actor: &MemberName,
    args: &Value,
) -> Result<Value, String> {
    if args.get("status").and_then(Value::as_bool) == Some(true) {
        let members = broker.list_members().map_err(|e| e.to_string())?;
        let stall = broker.check_stall().map_err(|e| e.to_string())?;
        return Ok(json!({ "members": members, "stall": stall }));
    }
    let since = Seq(args.get("since").and_then(Value::as_u64).unwrap_or(0));
    let channel = args.get("channel").and_then(Value::as_str);
    let limit =
        usize::try_from(args.get("limit").and_then(Value::as_u64).unwrap_or(200)).unwrap_or(200);
    let posts = broker
        .read_board(actor, since, channel, limit)
        .map_err(|e| e.to_string())?;
    Ok(json!({ "posts": posts }))
}

async fn handle_swarm_wait(
    broker: &SwarmBroker,
    actor: &MemberName,
    args: &Value,
) -> Result<Value, String> {
    if !actor.is_coordinator() {
        return Ok(json!({
            "posts": [],
            "notice": "Workers do not call `swarm_wait`. End your turn now to park at $0 cost; the supervisor automatically wakes you on your next `@mention`."
        }));
    }
    let since = Seq(args.get("since").and_then(Value::as_u64).unwrap_or(0));
    let mentions_only = args
        .get("mentions_only")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let timeout_ms = args
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(15_000)
        .min(60_000);
    let posts = broker
        .swarm_wait(
            actor,
            since,
            mentions_only,
            Some(Duration::from_millis(timeout_ms)),
        )
        .await
        .map_err(|e| e.to_string())?;
    Ok(json!({ "posts": posts }))
}

fn handle_pdd_tool(
    broker: &SwarmBroker,
    actor: &MemberName,
    args: &Value,
) -> Result<Value, String> {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing PDD 'action'".to_owned())?;
    match action {
        "status" => {
            let specs = broker.list_pdd_specs().map_err(|e| e.to_string())?;
            let receipts = broker.jev_spec_receipts().map_err(|e| e.to_string())?;
            Ok(json!({ "specs": specs, "jev_spec_receipts": receipts }))
        }
        "submit_spec" => {
            let spec_id = req_str(args, "spec_id")?.to_owned();
            let invariants = string_array_arg(args, "invariants");
            let locked_paths = string_array_arg(args, "locked_paths");
            let supersedes = string_or_array_arg(args, "supersedes")?;
            let tier = args
                .get("tier")
                .and_then(|v| serde_json::from_value::<ProofTier>(v.clone()).ok());
            let command = |key: &str| args.get(key).and_then(Value::as_str).map(ToOwned::to_owned);
            let latest_receipt = |id: &str| broker.jev_spec_receipt(id).ok().flatten();
            let before = latest_receipt(&spec_id).map(|r| r.receipt.id);
            let spec = broker
                .submit_pdd_spec_with_supersedes(
                    actor,
                    spec_id,
                    invariants,
                    locked_paths,
                    tier,
                    command("test_command"),
                    command("build_command"),
                    &supersedes,
                )
                .map_err(|e| e.to_string())?;
            let mut body = serde_json::to_value(&spec).map_err(|e| e.to_string())?;
            // Only a receipt this submission recorded; an older one belongs to an earlier revision.
            if let Some(receipt) = latest_receipt(&spec.spec_id)
                .filter(|r| before.as_deref() != Some(r.receipt.id.as_str()))
            {
                body["jev_receipt"] = serde_json::to_value(receipt).map_err(|e| e.to_string())?;
            }
            Ok(body)
        }
        // Retired: spec lock no longer needs vacuity probes. Accepted so older clients don't error.
        "record_probe" => Ok(json!({
            "ignored": true,
            "reason": "vacuity probes are no longer required; spec lock needs reviewer approval only"
        })),
        "approve_invariants" => {
            let spec_id = args
                .get("spec_id")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing 'spec_id'".to_owned())?;
            // Interactive sign-off is the human owner's, recorded only via the Hub's
            // `/api/pdd/approve`; an agent cannot claim it. Any caller-supplied `approver` is
            // ignored: the approver is always the authenticated caller.
            if args.get("mode").and_then(Value::as_str) == Some("interactive") {
                return Err("interactive (human owner) sign-off can only be recorded by the owner in the Hub; agents approve as themselves".to_owned());
            }
            let spec = broker
                .approve_invariants_as_member(actor, spec_id)
                .map_err(|e| e.to_string())?;
            serde_json::to_value(spec).map_err(|e| e.to_string())
        }
        "assign_builder" => {
            let spec_id = args
                .get("spec_id")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing 'spec_id'".to_owned())?;
            let builder = MemberName::parse_any(
                args.get("builder")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing 'builder'".to_owned())?,
            )
            .map_err(|e| e.to_string())?;
            let spec = broker
                .assign_pdd_builder(actor, spec_id, &builder)
                .map_err(|e| e.to_string())?;
            serde_json::to_value(spec).map_err(|e| e.to_string())
        }
        "lock_spec" => {
            let spec_id = args
                .get("spec_id")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing 'spec_id'".to_owned())?;
            let commit_sha = args
                .get("commit_sha")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            // Locking runs the spec's build and tests, which can take minutes.
            let report = off_the_async_threads(|| {
                broker.lock_pdd_spec_with_report(actor, spec_id, commit_sha)
            })
            .map_err(|e| e.to_string())?;
            serde_json::to_value(report).map_err(|e| e.to_string())
        }
        "withdraw_spec" => {
            let spec_id = req_str(args, "spec_id")?;
            let removed = broker
                .withdraw_pdd_spec(actor, spec_id)
                .map_err(|e| e.to_string())?;
            Ok(json!({ "status": "withdrawn", "spec_id": removed.spec_id, "spec": removed }))
        }
        "record_verification" => mcp_qa::handle_pdd_record_verification(broker, actor, args),
        "record_signoff" => mcp_qa::handle_pdd_record_signoff(broker, actor, args),
        other => Err(format!("unsupported PDD action '{other}'")),
    }
}

fn handle_impact_scan(
    broker: &SwarmBroker,
    actor: &MemberName,
    args: &Value,
) -> Result<Value, String> {
    let targets = string_array_arg(args, "targets");
    let max_results = args
        .get("max_results")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok());
    let target_dir = broker
        .member_workspace_path(actor)
        .unwrap_or_else(|_| broker.repo_root().to_path_buf());
    let report = crate::adapters::impact::run_impact_scan(
        &target_dir,
        broker.project_config(),
        &targets,
        max_results,
    );
    serde_json::to_value(report).map_err(|e| e.to_string())
}

fn string_array_arg(args: &Value, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// The list of strings under `key`; absent is empty. Any other shape is refused: dropping a bad
/// `owned_paths` entry would give a worker a different fence than the one asked for.
fn strict_string_array(args: &Value, key: &str) -> Result<Vec<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(value) => value
            .as_array()
            .and_then(|list| {
                list.iter()
                    .map(|v| v.as_str().map(ToOwned::to_owned))
                    .collect()
            })
            .ok_or_else(|| format!("'{key}' must be a list of strings")),
    }
}

fn string_or_array_arg(args: &Value, key: &str) -> Result<Vec<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::String(s)) => Ok(vec![s.clone()]),
        Some(Value::Array(list)) => list
            .iter()
            .map(|v| v.as_str().map(ToOwned::to_owned))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| format!("'{key}' must be a list of strings")),
        Some(_) => Err(format!("'{key}' must be a list of strings")),
    }
}

/// The tools `actor` is offered. A blind council member gets only what its guard allows: a
/// whole-run judge `council_submit` and `impact_scan`, a spec-council delegate `council_submit`.
fn tool_descriptors_for(actor: &MemberName) -> Vec<Value> {
    let name = actor.as_str();
    let blind_allowed: &[&str] = if crate::core::council::is_council_judge_identity(name) {
        &["council_submit", "impact_scan"]
    } else if crate::core::council::is_spec_challenger_name(name) {
        &["council_submit"]
    } else {
        return tool_descriptors_with_wait(actor.is_coordinator());
    };
    tool_descriptors_with_wait(false)
        .into_iter()
        .filter(|t| {
            t["name"]
                .as_str()
                .is_some_and(|n| blind_allowed.contains(&n))
        })
        .collect()
}

fn tool_descriptors() -> Vec<Value> {
    tool_descriptors_with_wait(true)
}

fn tool_descriptors_with_wait(include_swarm_wait: bool) -> Vec<Value> {
    let mut tools = vec![
        json!({
            "name": "swarm",
            "description": "Manage the swarm: add, kill, status, model, title, channel, plan, own, merge. Only the coordinator adds workers, except that a worker may add a `helper` where the mode allows one. `own` (coordinator only) adds to the owned_paths of a live worker that has some. `merge` (coordinator only) runs the merge queue: each live builder in its own worktree whose current commit has a standing approval, and whose ticket's dependencies are merged, is merged into the repository root's branch, one at a time; the result says for each builder whether it was merged, waits on other tickets, did not merge (and why), or is not approved at its current commit.",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["add", "kill", "status", "model", "title", "channel", "plan", "own", "merge"] },
                    "name": { "type": "string" },
                    "role": { "type": "string" },
                    "brief": { "type": "string" },
                    "model": { "type": "string" },
                    "workspace": { "type": "string", "enum": ["inherit", "share", "branch"], "description": "Defaults to share (own worktree) for a spec-author, inherit otherwise." },
                    "channels": { "type": "array", "items": { "type": "string" } },
                    "fork": { "type": "string" },
                    "owned_paths": { "type": "array", "items": { "type": "string" } },
                    "ticket": { "type": "string", "description": "add (coordinator only): ticket id (t1..tn) the builder or verifier works on; a verifier on a ticket signs off only its builders. Defaults to the only ticket; omit for a verifier who reviews the whole run." },
                    "start_parked": { "type": "boolean", "description": "add: when true, register the worker in Waiting state without launching an upfront idle turn; wakes cleanly on its first @mention." },
                    "title": { "type": "string" },
                    "op": { "type": "string", "enum": ["create", "archive", "list"] },
                    "channel": { "type": "string" },
                    "topic": { "type": "string" },
                    "plan": swarm_plan_schema()
                }
            }
        }),
        json!({
            "name": "post_message",
            "description": "Post a message to the shared board. A line that starts with `@name` wakes that member; refer to earlier posts as `#seq`.",
            "inputSchema": {
                "type": "object",
                "required": ["text"],
                "properties": {
                    "text": { "type": "string" },
                    "channel": { "type": "string" },
                    "override_gate_reason": { "type": "string", "description": "Coordinator only, at least 10 characters: lets a final `[done]` through a finish check that cannot apply to this run. The reason is recorded and shown to the owner." }
                }
            }
        }),
        json!({
            "name": "read_board",
            "description": "Read board posts after `since`, or pass `status: true` to see each member's state and any stalls.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "since": { "type": "integer" },
                    "channel": { "type": "string" },
                    "limit": { "type": "integer" },
                    "status": { "type": "boolean" }
                }
            }
        }),
    ];
    if include_swarm_wait {
        tools.push(json!({
            "name": "swarm_wait",
            "description": "Wait until a post after `since` addresses you (with `mentions_only: false`, any post in a channel you see), or until `timeout_ms` passes (default 15000, at most 60000).",
            "inputSchema": {
                "type": "object",
                "required": ["since"],
                "properties": {
                    "since": { "type": "integer" },
                    "mentions_only": { "type": "boolean" },
                    "timeout_ms": { "type": "integer" }
                }
            }
        }));
    }
    tools.extend([
        mcp_qa::pdd_tool_descriptor(),
        mcp_verify::verify_tool_descriptor(),
        mcp_qa::run_check_tool_descriptor(),
        impact_scan_tool_descriptor(),
        mcp_qa::run_visual_qa_tool_descriptor(),
        mcp_verify::run_verification_pack_tool_descriptor(),
        mcp_verify::run_formal_check_tool_descriptor(),
        mcp_verify::run_benchmark_tool_descriptor(),
        mcp_council::council_submit_tool_descriptor(),
        mcp_escalate::escalate_tool_descriptor(),
        mcp_escalate::request_design_check_tool_descriptor(),
        json!({
            "name": "write_notes",
            "description": "Write your notes file (markdown, at most 64 KB). The harness picks the path from your name, replaces any earlier notes, and posts one line saying where they are. Put detail here; keep board posts short.",
            "inputSchema": {
                "type": "object",
                "required": ["text"],
                "properties": { "text": { "type": "string" } }
            }
        }),
    ]);
    tools
}

/// Names of the tools this server offers members, for drivers that gate tool calls by name.
pub fn member_tool_names() -> Vec<String> {
    tool_descriptors()
        .iter()
        .filter_map(|t| t["name"].as_str().map(ToOwned::to_owned))
        .collect()
}

fn impact_scan_tool_descriptor() -> Value {
    json!({
        "name": "impact_scan",
        "description": "List the reverse importers, dispatch sites and HTTP/IPC/UI/MCP callers of the target files, symbols or routes, as a review checklist grouped by surface.",
        "inputSchema": {
            "type": "object",
            "required": ["targets"],
            "properties": {
                "targets": { "type": "array", "items": { "type": "string" } },
                "max_results": { "type": "integer" }
            }
        }
    })
}

fn swarm_plan_schema() -> Value {
    json!({
        "type": "object",
        "required": ["goal", "tasks", "threads"],
        "properties": {
            "goal": {
                "type": "object",
                "required": ["title", "line"],
                "properties": {
                    "title": { "type": "string" },
                    "line": { "type": "string" }
                }
            },
            "tasks": {
                "type": "object",
                "additionalProperties": { "type": "string" }
            },
            "threads": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["id", "title", "goal", "tasks"],
                    "properties": {
                        "id": { "type": "string" },
                        "title": { "type": "string" },
                        "goal": { "type": "string" },
                        "tasks": { "type": "array", "items": { "type": "string" } }
                    }
                }
            },
            "tracks": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["ticket_id", "brief_id", "title", "channel", "status", "workers"],
                    "properties": {
                        "ticket_id": { "type": "string" },
                        "brief_id": { "type": "string" },
                        "title": { "type": "string" },
                        "channel": { "type": "string" },
                        "status": {
                            "type": "string",
                            "enum": ["spec", "signoff", "building", "reviewing", "merged", "blocked"]
                        },
                        "workers": { "type": "array", "items": { "type": "string" } },
                        "spec_id": { "type": "string" },
                        "depends_on": { "type": "array", "items": { "type": "string" } }
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod schema_tests {
    use super::tool_descriptors;

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn long_tool_call_does_not_hold_up_the_only_async_thread() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        let other_ran = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&other_ran);
        // Blocks its thread until another task has run, or gives up.
        let long_call = tokio::spawn(async move {
            super::off_the_async_threads(|| {
                let start = Instant::now();
                while !seen.load(Ordering::SeqCst) && start.elapsed() < Duration::from_secs(5) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                seen.load(Ordering::SeqCst)
            })
        });
        let flag = Arc::clone(&other_ran);
        tokio::spawn(async move { flag.store(true, Ordering::SeqCst) });
        assert!(
            matches!(long_call.await, Ok(true)),
            "another task ran while the tool call was blocking"
        );
    }

    #[test]
    fn pdd_and_verify_schemas_expose_expected_fields() {
        let tools = tool_descriptors();
        let props =
            tools
                .iter()
                .find(|t| t["name"] == "pdd")
                .map_or(
                    &serde_json::Value::Null,
                    |t| &t["inputSchema"]["properties"],
                );
        for key in [
            "builder",
            "commit_sha",
            "invariants",
            "supersedes",
            "test_command",
            "build_command",
        ] {
            assert!(props.get(key).is_some(), "pdd schema missing {key}");
        }
        let actions = props["action"]["enum"].as_array();
        assert!(
            actions.is_some_and(|list| list.iter().any(|v| v == "withdraw_spec")),
            "pdd action enum missing withdraw_spec"
        );
        // Agents approve as themselves; they cannot name an approver or claim the owner's mode.
        for key in ["mode", "approver"] {
            assert!(props.get(key).is_none(), "pdd schema must not offer {key}");
        }

        let verify_props =
            tools
                .iter()
                .find(|t| t["name"] == "verify")
                .map_or(
                    &serde_json::Value::Null,
                    |t| &t["inputSchema"]["properties"],
                );
        for key in [
            "action",
            "spec_id",
            "member",
            "mutation_kill_rate_pct",
            "whole_run",
            "proofs",
            "safety_proofs",
            "approved",
            "summary",
            "evidence",
            "checks_run",
        ] {
            assert!(
                verify_props.get(key).is_some(),
                "verify schema missing {key}"
            );
        }
        let verify_actions = verify_props["action"]["enum"].as_array();
        for action in [
            "status",
            "run_spec_tests",
            "record_blast_radius",
            "record_signoff",
        ] {
            assert!(
                verify_actions.is_some_and(|list| list.iter().any(|v| v == action)),
                "verify action enum missing {action}"
            );
        }
    }

    #[test]
    fn verification_pack_and_formal_check_schemas_registered() {
        let tools = tool_descriptors();
        let pack = tools
            .iter()
            .find(|t| t["name"] == "run_verification_pack")
            .map_or(
                &serde_json::Value::Null,
                |t| &t["inputSchema"]["properties"],
            );
        for key in ["pack", "pack_name", "target", "seed"] {
            assert!(
                pack.get(key).is_some(),
                "run_verification_pack schema missing {key}"
            );
        }
        let formal = tools
            .iter()
            .find(|t| t["name"] == "run_formal_check")
            .map_or(
                &serde_json::Value::Null,
                |t| &t["inputSchema"]["properties"],
            );
        for key in [
            "spec_path",
            "cfg_path",
            "view_path",
            "broken_spec_path",
            "broken_spec_content",
            "broken_cfg_path",
            "sync_commit_sha",
        ] {
            assert!(
                formal.get(key).is_some(),
                "run_formal_check schema missing {key}"
            );
        }
        let bench = tools.iter().find(|t| t["name"] == "run_benchmark").map_or(
            &serde_json::Value::Null,
            |t| &t["inputSchema"]["properties"],
        );
        for key in [
            "bench",
            "bench_name",
            "trials",
            "baseline_path",
            "max_regression_pct",
        ] {
            assert!(
                bench.get(key).is_some(),
                "run_benchmark schema missing {key}"
            );
        }
    }

    #[test]
    fn swarm_plan_schema_exposes_campaign_tracks() {
        let tools = tool_descriptors();
        let tracks = tools
            .iter()
            .find(|t| t["name"] == "swarm")
            .and_then(|t| t["inputSchema"]["properties"]["plan"]["properties"].get("tracks"));
        assert!(tracks.is_some(), "swarm plan schema missing 'tracks'");
        if let Some(tracks_schema) = tracks {
            assert_eq!(tracks_schema["type"], "array");
            let item_props = &tracks_schema["items"]["properties"];
            for key in [
                "ticket_id",
                "brief_id",
                "title",
                "channel",
                "status",
                "workers",
                "spec_id",
                "depends_on",
            ] {
                assert!(
                    item_props.get(key).is_some(),
                    "tracks item schema missing {key}"
                );
            }
            let statuses = item_props["status"]["enum"].as_array();
            assert!(statuses.is_some(), "tracks status enum missing");
            if let Some(enum_vals) = statuses {
                assert_eq!(enum_vals.len(), 6);
                for variant in [
                    "spec",
                    "signoff",
                    "building",
                    "reviewing",
                    "merged",
                    "blocked",
                ] {
                    assert!(
                        enum_vals.iter().any(|v| v == variant),
                        "tracks status enum missing {variant}"
                    );
                }
            }
        }
    }

    #[test]
    fn worker_tool_descriptors_omit_swarm_wait_and_expose_start_parked() {
        let coord = crate::core::types::MemberName::coordinator();
        let coord_tools = super::tool_descriptors_for(&coord);
        assert!(coord_tools.iter().any(|t| t["name"] == "swarm_wait"));
        let start_parked = coord_tools
            .iter()
            .find(|t| t["name"] == "swarm")
            .and_then(|t| t["inputSchema"]["properties"].get("start_parked"));
        assert_eq!(
            start_parked.and_then(|v| v.get("type")),
            Some(&serde_json::json!("boolean"))
        );

        let Ok(worker) = crate::core::types::MemberName::parse_worker("rev-1") else {
            return;
        };
        let worker_tools = super::tool_descriptors_for(&worker);
        assert!(!worker_tools.iter().any(|t| t["name"] == "swarm_wait"));
        assert!(worker_tools.iter().any(|t| t["name"] == "post_message"));
        assert!(worker_tools.iter().any(|t| t["name"] == "read_board"));

        let council_props = coord_tools
            .iter()
            .find(|t| t["name"] == "council_submit")
            .map(|t| &t["inputSchema"]["properties"]);
        let council_stages = council_props.and_then(|p| p["stage"]["enum"].as_array());
        for stage in [
            "start",
            "downgrade",
            "judge",
            "trace_audit",
            "appeal",
            "start_fix_round",
            "fix_verify",
        ] {
            assert!(
                council_stages.is_some_and(|list| list.iter().any(|v| v == stage)),
                "council_submit schema missing stage '{stage}'"
            );
        }
        assert!(
            council_props
                .and_then(|p| p.get("healthy_providers"))
                .is_none(),
            "council_submit MCP schema must not let callers bypass live provider discovery"
        );
    }
}
