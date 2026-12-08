#[path = "advisor_mcp_escalations.rs"]
mod advisor_mcp_escalations;
#[path = "advisor_mcp_github.rs"]
mod advisor_mcp_github;
#[path = "advisor_mcp_integrations.rs"]
mod advisor_mcp_integrations;
#[path = "advisor_mcp_linear.rs"]
mod advisor_mcp_linear;
#[path = "advisor_mcp_mechanic.rs"]
mod advisor_mcp_mechanic;

use std::path::Path as FsPath;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use serde_json::{Value, json};

use crate::adapters::config::load_or_detect_project_config;
use crate::adapters::drivers::TurnExecutor;
use crate::adapters::hub::{HubError, SwarmHub};
use crate::adapters::impact::run_impact_scan;
use crate::adapters::mcp::{JsonRpcError, JsonRpcRequest, JsonRpcResponse};
use crate::core::advisor::{InterviewOption, InterviewQuestion};
use crate::core::types::{MemberName, ProofTier, Seq};

pub async fn advisor_mcp_handler<E: TurnExecutor + 'static>(
    State(hub): State<Arc<SwarmHub<E>>>,
    Path(repo_id): Path<String>,
    headers: HeaderMap,
    Json(req): Json<JsonRpcRequest>,
) -> Result<Json<JsonRpcResponse>, StatusCode> {
    let token = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .ok_or(StatusCode::UNAUTHORIZED)?;

    if !hub.verify_advisor_token(&repo_id, token) {
        return Err(StatusCode::UNAUTHORIZED);
    }

    let id = req.id.clone().unwrap_or(Value::Null);
    let resp = match req.method.as_str() {
        "initialize" => ok_resp(
            id,
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": "swarm-runner-advisor",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        ),
        "notifications/initialized" => ok_resp(id, json!({})),
        "tools/list" => ok_resp(id, json!({ "tools": advisor_tool_definitions() })),
        "tools/call" => handle_advisor_tool_call(&hub, &repo_id, id, &req.params).await,
        other => err_resp(id, -32601, format!("method '{other}' not found")),
    };
    Ok(Json(resp))
}

fn ok_resp(id: Value, result: Value) -> JsonRpcResponse {
    JsonRpcResponse {
        jsonrpc: "2.0",
        id,
        result: Some(result),
        error: None,
    }
}

fn err_resp(id: Value, code: i32, message: String) -> JsonRpcResponse {
    JsonRpcResponse {
        jsonrpc: "2.0",
        id,
        result: None,
        error: Some(JsonRpcError { code, message }),
    }
}

async fn handle_advisor_tool_call<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    id: Value,
    params: &Value,
) -> JsonRpcResponse {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return err_resp(id, -32602, "missing tool 'name'".to_owned());
    };
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    let outcome = match name {
        "advisor_memory" => tool_advisor_memory(hub, repo_id, &args),
        "read_other_repo_memory" => tool_read_other_repo_memory(hub, &args),
        "ask_interview" => tool_ask_interview(hub, repo_id, &args),
        "propose_swarm_brief" => tool_propose_swarm_brief(hub, repo_id, &args),
        "dismiss_card" => tool_dismiss_card(hub, repo_id, &args),
        "update_swarm_brief" => tool_update_swarm_brief(hub, repo_id, &args),
        "resolve_escalation" => {
            advisor_mcp_escalations::tool_resolve_escalation(hub, repo_id, &args)
        }
        "escalate_to_user" => advisor_mcp_escalations::tool_escalate_to_user(hub, repo_id, &args),
        "raise_decision" => advisor_mcp_escalations::tool_raise_decision(hub, repo_id, &args),
        "swarm_control" => tool_swarm_control(hub, repo_id, &args),
        "add_ticket_to_batch" => tool_add_ticket_to_batch(hub, repo_id, &args),
        "impact_scan" => tool_impact_scan(hub, repo_id, &args),
        "dispatch_mechanic" => {
            advisor_mcp_mechanic::tool_dispatch_mechanic(hub, repo_id, &args).await
        }
        "revert_mechanic" => advisor_mcp_mechanic::tool_revert_mechanic(hub, repo_id, &args),
        "integrations_status" => {
            advisor_mcp_integrations::tool_integrations_status(hub, repo_id).await
        }
        "github_list_issues" | "github_get_issue" | "github_list_pulls" | "github_get_pull" => {
            advisor_mcp_github::handle_github_tool(hub, repo_id, name, &args).await
        }
        "linear_list_issues" | "linear_get_issue" | "linear_list_cycles" => {
            advisor_mcp_linear::dispatch_linear_tool(hub, repo_id, name, &args).await
        }
        other => Err(HubError::InvalidPath(format!(
            "unknown advisor tool '{other}'"
        ))),
    };

    match outcome {
        Ok(val) => ok_resp(
            id,
            json!({
                "content": [{ "type": "text", "text": serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string()) }],
                "isError": false
            }),
        ),
        Err(err) => ok_resp(
            id,
            json!({
                "content": [{ "type": "text", "text": err.to_string() }],
                "isError": true
            }),
        ),
    }
}

fn tool_advisor_memory<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    args: &Value,
) -> Result<Value, HubError> {
    let action = args.get("action").and_then(Value::as_str).unwrap_or("read");
    let scope = args.get("scope").and_then(Value::as_str).unwrap_or("repo");
    match (action, scope) {
        ("read", "repo") => {
            Ok(json!({ "scope": "repo", "content": hub.read_repo_memory(repo_id)? }))
        }
        ("read", "user") => Ok(json!({ "scope": "user", "content": hub.read_user_memory()? })),
        ("write", "repo" | "user") => {
            let content = args
                .get("content")
                .and_then(Value::as_str)
                .ok_or_else(|| HubError::InvalidPath("missing 'content' for write".to_owned()))?;
            let saved = if scope == "repo" {
                hub.write_repo_memory(repo_id, content)?
            } else {
                hub.write_user_memory(content)?
            };
            Ok(json!({ "scope": scope, "saved": true, "lines": saved.lines().count() }))
        }
        _ => Err(HubError::InvalidPath(format!(
            "invalid advisor_memory action='{action}' scope='{scope}'"
        ))),
    }
}

fn tool_read_other_repo_memory<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    args: &Value,
) -> Result<Value, HubError> {
    let query = args
        .get("repo")
        .and_then(Value::as_str)
        .ok_or_else(|| HubError::InvalidPath("missing 'repo' argument".to_owned()))?;
    let target = hub.find_repo_by_name_or_id(query)?;
    let memory = hub.read_repo_memory(&target.id)?;
    let (_r, store) = hub.open_store(&target.id)?;
    let recent_runs = store.recent_run_digests(3)?;
    Ok(json!({
        "repo_id": target.id,
        "name": target.name,
        "path": target.path,
        "advisor_memory": memory,
        "recent_runs": recent_runs,
    }))
}

fn tool_ask_interview<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    args: &Value,
) -> Result<Value, HubError> {
    let title = args
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("Clarifying Questions");
    let raw_questions = args
        .get("questions")
        .and_then(Value::as_array)
        .ok_or_else(|| HubError::InvalidPath("missing 'questions' array".to_owned()))?;
    let mut questions = Vec::with_capacity(raw_questions.len());
    for (idx, q) in raw_questions.iter().enumerate() {
        let id = q
            .get("id")
            .and_then(Value::as_str)
            .map_or_else(|| format!("q{}", idx + 1), ToOwned::to_owned);
        let prompt = q
            .get("prompt")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let multi_select = q
            .get("multi_select")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let options = q
            .get("options")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|o| {
                        if let Some(s) = o.as_str() {
                            Some(InterviewOption {
                                label: s.to_owned(),
                                recommended: false,
                            })
                        } else {
                            let label = o.get("label").and_then(Value::as_str)?.to_owned();
                            let recommended = o
                                .get("recommended")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            Some(InterviewOption { label, recommended })
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        questions.push(InterviewQuestion {
            id,
            prompt,
            multi_select,
            options,
        });
    }
    let card = hub.create_interview_card(repo_id, title, &questions)?;
    Ok(json!({
        "status": "awaiting_user_answers",
        "card_id": card.id,
        "note": "Interview card shown to the user. End your turn now and wait for their answers."
    }))
}

fn tool_propose_swarm_brief<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    args: &Value,
) -> Result<Value, HubError> {
    let title = args
        .get("title")
        .and_then(Value::as_str)
        .ok_or_else(|| HubError::InvalidPath("missing 'title'".to_owned()))?;
    let goal = args
        .get("goal")
        .and_then(Value::as_str)
        .ok_or_else(|| HubError::InvalidPath("missing 'goal'".to_owned()))?;
    let locked_decisions: Vec<String> = args
        .get("locked_decisions")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let proof_tier = parse_proof_tier_arg(args)?.unwrap_or(ProofTier::Stateful);
    let workflow_mode = advisor_mcp_mechanic::parse_workflow_mode_arg(args)?;
    let mut brief =
        hub.create_brief_proposal(repo_id, title, goal, &locked_decisions, proof_tier)?;
    if let Some(mode) = workflow_mode {
        brief = hub.set_brief_workflow_mode(repo_id, &brief.id, mode)?;
    }
    Ok(json!({
        "status": "awaiting_user_launch",
        "brief_id": brief.id,
        "workflow_mode": brief.workflow_mode,
        "note": "Brief Preview card shown to the user with a 1-click Launch Swarm button. Propose any other brief the user asked for, then end your turn cleanly."
    }))
}

fn tool_dismiss_card<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    args: &Value,
) -> Result<Value, HubError> {
    let card_type = args
        .get("card_type")
        .and_then(Value::as_str)
        .map(str::trim)
        .ok_or_else(|| HubError::InvalidPath("missing 'card_type' argument".to_owned()))?;
    let card_id = args
        .get("card_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HubError::InvalidPath("missing 'card_id' argument".to_owned()))?;

    let (id, status) = match card_type {
        "interview" => {
            let card = hub.dismiss_interview(repo_id, card_id)?;
            (card.id, serde_json::to_value(card.status)?)
        }
        "brief" => {
            let brief = hub.dismiss_brief(repo_id, card_id)?;
            (brief.id, serde_json::to_value(brief.status)?)
        }
        other => {
            return Err(HubError::InvalidPath(format!(
                "invalid card_type '{other}'; expected 'interview' or 'brief'"
            )));
        }
    };
    Ok(json!({ "dismissed": true, "card_type": card_type, "card_id": id, "status": status }))
}

fn opt_str_arg<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>, HubError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(HubError::InvalidPath(format!("'{key}' must be a string"))),
    }
}

fn parse_proof_tier_arg(args: &Value) -> Result<Option<ProofTier>, HubError> {
    opt_str_arg(args, "proof_tier")?
        .map(|raw| match raw.trim().to_ascii_lowercase().as_str() {
            "stateful" => Ok(ProofTier::Stateful),
            "formal" => Ok(ProofTier::Formal),
            "contract" => Ok(ProofTier::Contract),
            "none" => Ok(ProofTier::None),
            other => Err(HubError::InvalidPath(format!(
                "invalid proof_tier '{other}'; expected stateful, formal, contract, or none"
            ))),
        })
        .transpose()
}

fn tool_update_swarm_brief<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    args: &Value,
) -> Result<Value, HubError> {
    let brief_id = args
        .get("brief_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HubError::InvalidPath("missing 'brief_id'".to_owned()))?;
    let title = opt_str_arg(args, "title")?;
    let goal = opt_str_arg(args, "goal")?;
    let locked_decisions: Option<Vec<String>> = match args.get("locked_decisions") {
        None | Some(Value::Null) => None,
        Some(Value::Array(arr)) => {
            let mut items = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(s) = item.as_str() else {
                    return Err(HubError::InvalidPath(
                        "'locked_decisions' entries must be strings".to_owned(),
                    ));
                };
                items.push(s.to_owned());
            }
            Some(items)
        }
        Some(_) => {
            return Err(HubError::InvalidPath(
                "'locked_decisions' must be an array of strings".to_owned(),
            ));
        }
    };
    let proof_tier = parse_proof_tier_arg(args)?;
    let workflow_mode = advisor_mcp_mechanic::parse_workflow_mode_arg(args)?;
    let mut brief = hub.patch_brief_proposal(
        repo_id,
        brief_id,
        title,
        goal,
        locked_decisions.as_deref(),
        proof_tier,
    )?;
    if let Some(mode) = workflow_mode {
        brief = hub.set_brief_workflow_mode(repo_id, &brief.id, mode)?;
    }
    Ok(json!({
        "status": "updated",
        "brief_id": brief.id,
        "workflow_mode": brief.workflow_mode,
        "note": "Brief updated in place on the Kanban board. End your turn cleanly."
    }))
}

fn tool_swarm_control<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    args: &Value,
) -> Result<Value, HubError> {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("inspect");
    match action {
        "inspect" => {
            let Some(active) = hub.active_swarm(repo_id) else {
                return Ok(json!({ "active": false }));
            };
            let members = active.broker.list_members().unwrap_or_default();
            let posts = active
                .broker
                .read_board(&MemberName::coordinator(), Seq::ZERO, Some("*"), 15)
                .unwrap_or_default();
            let specs = active.broker.list_pdd_specs().unwrap_or_default();
            let stall = active.broker.check_stall().ok();
            Ok(json!({
                "active": true,
                "run_id": active.run_id,
                "title": active.title,
                "members": members,
                "recent_posts": posts.into_iter().rev().take(10).collect::<Vec<_>>(),
                "pdd_specs": specs,
                "stall": stall,
            }))
        }
        "steer" => {
            let message = args
                .get("message")
                .and_then(Value::as_str)
                .ok_or_else(|| HubError::InvalidPath("missing 'message' for steer".to_owned()))?;
            let seq = hub.steer_active_swarm(repo_id, message)?;
            Ok(json!({ "steered": true, "seq": seq }))
        }
        "stop" => {
            let run_id = hub.stop_active_swarm(repo_id)?;
            Ok(json!({ "stopping": true, "run_id": run_id }))
        }
        other => Err(HubError::InvalidPath(format!(
            "unknown swarm_control action '{other}'"
        ))),
    }
}

fn tool_add_ticket_to_batch<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    args: &Value,
) -> Result<Value, HubError> {
    let brief_id = args
        .get("brief_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HubError::BatchAddInvalid("missing 'brief_id' argument".to_owned()))?;
    let depends_on = match args.get("depends_on") {
        None | Some(Value::Null) => None,
        Some(Value::Array(arr)) => {
            let mut deps = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(s) = item.as_str() else {
                    return Err(HubError::BatchAddInvalid(
                        "'depends_on' entries must be strings".to_owned(),
                    ));
                };
                deps.push(s.to_owned());
            }
            Some(deps)
        }
        Some(_) => {
            return Err(HubError::BatchAddInvalid(
                "'depends_on' must be an array of strings".to_owned(),
            ));
        }
    };
    let Some(active) = hub.active_swarm(repo_id) else {
        return Err(HubError::BatchAddConflict(
            "No batch is currently running for this repository, so this brief cannot be added mid-run. You can queue it for the next run or launch it directly.".to_owned(),
        ));
    };
    let added = hub.add_ticket_to_running_batch(repo_id, &active.run_id, brief_id, depends_on)?;
    Ok(serde_json::to_value(added)?)
}

fn tool_impact_scan<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    args: &Value,
) -> Result<Value, HubError> {
    let raw_targets = args
        .get("targets")
        .and_then(Value::as_array)
        .ok_or_else(|| HubError::InvalidPath("missing 'targets' array".to_owned()))?;
    let targets: Vec<String> = raw_targets
        .iter()
        .filter_map(Value::as_str)
        .map(ToOwned::to_owned)
        .collect();
    let max_results = args
        .get("max_results")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok());

    let repo = hub.get_repo(repo_id)?;
    let repo_path = FsPath::new(&repo.path);
    if !repo_path.is_dir() {
        return Err(HubError::InvalidPath(format!(
            "repository path '{}' does not exist",
            repo.path
        )));
    }
    let config = load_or_detect_project_config(repo_path)?;
    let report = run_impact_scan(repo_path, &config, &targets, max_results);
    Ok(serde_json::to_value(report)?)
}

pub fn advisor_tool_definitions() -> Value {
    let base = advisor_mcp_escalations::append_escalation_tool_definitions(json!([
        {
            "name": "advisor_memory",
            "description": "Read or update curated Markdown memory: repo memory (.swarm/advisor.md, max 120 lines) or global user memory (~/.swarm-runner/user.md, max 80 lines). Distill and prune; never append raw logs.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["read", "write"] },
                    "scope": { "type": "string", "enum": ["repo", "user"] },
                    "content": { "type": "string", "description": "Full distilled Markdown content for write." }
                },
                "required": ["action", "scope"]
            }
        },
        {
            "name": "read_other_repo_memory",
            "description": "Read-only peek at another registered repository's .swarm/advisor.md and recent swarm summaries.",
            "inputSchema": {
                "type": "object",
                "properties": { "repo": { "type": "string", "description": "Repository name or id." } },
                "required": ["repo"]
            }
        },
        {
            "name": "ask_interview",
            "description": "Show a structured multiple-choice Interview Card (1-4 focused questions, recommended option marked) ONLY when repo inspection and memory do not already answer a material design fork. End your turn cleanly after calling this.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": { "type": "string" },
                    "questions": {
                        "type": "array", "minItems": 1, "maxItems": 4,
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": { "type": "string" },
                                "prompt": { "type": "string" },
                                "multi_select": { "type": "boolean" },
                                "options": {
                                    "type": "array", "minItems": 2, "maxItems": 6,
                                    "items": {
                                        "type": "object",
                                        "properties": { "label": { "type": "string" }, "recommended": { "type": "boolean" } },
                                        "required": ["label"]
                                    }
                                }
                            },
                            "required": ["id", "prompt", "options"]
                        }
                    }
                },
                "required": ["title", "questions"]
            }
        },
        {
            "name": "propose_swarm_brief",
            "description": "Render a Brief Preview + 1-click Launch Swarm card in the chat. The brief must be completely self-contained so a cold Coordinator never misses agreed decisions. Call it once per brief; end your turn cleanly once every brief the user asked for is proposed.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": { "type": "string" },
                    "goal": { "type": "string", "description": "Self-contained goal, scope, constraints, and acceptance criteria." },
                    "locked_decisions": { "type": "array", "items": { "type": "string" } },
                    "proof_tier": { "type": "string", "enum": ["stateful", "formal", "contract", "none"] },
                    "workflow_mode": { "type": "string", "enum": ["standard", "design_iteration", "quick_fix"] }
                },
                "required": ["title", "goal"]
            }
        },
        advisor_mcp_mechanic::dismiss_card_tool_definition(),
        advisor_mcp_mechanic::update_swarm_brief_tool_definition(),
        {
            "name": "swarm_control",
            "description": "Inspect, steer (post as @owner), or stop the currently active swarm for this repository.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["inspect", "steer", "stop"] },
                    "message": { "type": "string", "description": "Board post text when action='steer'." }
                },
                "required": ["action"]
            }
        },
        add_ticket_to_batch_tool_definition(),
        impact_scan_tool_definition(),
        advisor_mcp_integrations::integrations_status_tool_definition()
    ]));
    let with_mech = advisor_mcp_mechanic::append_mechanic_tool_definitions(base);
    let with_gh = advisor_mcp_github::append_github_tool_definitions(with_mech);
    advisor_mcp_linear::append_linear_tool_definitions(with_gh)
}

fn add_ticket_to_batch_tool_definition() -> Value {
    json!({
        "name": "add_ticket_to_batch",
        "description": "Append a compatible pending brief proposal as a new ticket to this repository's currently running Batch mid-run (or return a plain-words refusal offering to queue for the next run).",
        "inputSchema": {
            "type": "object",
            "properties": {
                "brief_id": { "type": "string", "description": "Pending brief proposal ID to append to the running Batch." },
                "depends_on": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional existing ticket IDs (e.g. 't1') or brief IDs in the running Batch that this ticket waits on before merging."
                }
            },
            "required": ["brief_id"]
        }
    })
}

fn impact_scan_tool_definition() -> Value {
    json!({
        "name": "impact_scan",
        "description": "Read-only blast-radius scan across this repository for target files, modules, symbols, or HTTP routes. Returns reverse importers, match/switch dispatch sites, HTTP/IPC/UI/MCP callers, and a surface-grouped checklist.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "targets": { "type": "array", "items": { "type": "string" }, "description": "Target file paths, modules, symbols, or HTTP routes to scan." },
                "max_results": { "type": "integer", "minimum": 1, "description": "Optional cap on returned impact hits." }
            },
            "required": ["targets"]
        }
    })
}
