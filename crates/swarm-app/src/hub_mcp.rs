//! `hub-mcp`: a JSON-RPC 2.0 MCP server on stdio (one message per line) exposing the Hub to
//! an agent as flat-schema tools. Owner-only waivers and family-rule overrides are not exposed,
//! and unknown arguments are rejected so they cannot be smuggled in.

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use swarm_core::config::RunModelsConfig;
use swarm_core::controls::{Actor, ModelTarget};
use swarm_core::error::CoreError;
use swarm_core::ids::{DecisionCardId, MemberName, RepoId, RunId, TicketId};
use swarm_core::ports::DriverKind;
use swarm_core::types::{Rigour, RoleId, VerifierLens};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};

use crate::dto::{
    DEFAULT_MAX_FIX_ROUNDS, GcRequest, LaunchRunRequest, PrLandRequest, ReassignModelRequest,
    RegisterRepoRequest, ResolveDecisionRequest, StartBabysitterRequest, SteerRequest,
};
use crate::error::AppError;
use crate::hub_mcp_compact::{compact_runs, compact_snapshot};
use crate::hub_mcp_schema::TOOLS;
use crate::hub_target::HubMcpTarget;

pub use crate::hub_mcp_schema::tool_list;
pub(crate) mod project;

/// MCP revision answered when the client does not name one.
pub const MCP_PROTOCOL_VERSION: &str = "2025-06-18";

/// Serves MCP on this process's stdin/stdout until stdin closes.
pub async fn run_hub_mcp_stdio(target: HubMcpTarget) -> Result<(), AppError> {
    let stdin = BufReader::new(tokio::io::stdin());
    serve_hub_mcp(&target, stdin, tokio::io::stdout()).await
}

/// Serves MCP over any line stream.
pub async fn serve_hub_mcp<R, W>(
    target: &HubMcpTarget,
    reader: R,
    writer: W,
) -> Result<(), AppError>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    serve_hub_session(target, reader, writer, HubMcpTarget::execution_session()?).await
}
/// Serve a single fixed credential over an MCP stream. The Hub verifies each operation.
pub async fn serve_hub_session<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
    target: &HubMcpTarget,
    reader: R,
    mut writer: W,
    session: Option<axum::http::HeaderMap>,
) -> Result<(), AppError> {
    let mut lines = reader.lines();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => handle_session(target, &msg, session.as_ref()).await,
            Err(err) => Some(rpc_error(
                &Value::Null,
                -32700,
                &format!("parse error: {err}"),
            )),
        };
        if let Some(reply) = reply {
            writer.write_all(format!("{reply}\n").as_bytes()).await?;
            writer.flush().await?;
        }
    }
    Ok(())
}

/// The reply to one JSON-RPC message (`None` for notifications).
pub async fn handle_hub_mcp_message(target: &HubMcpTarget, msg: &Value) -> Option<Value> {
    handle_session(target, msg, None).await
}
async fn handle_session(
    target: &HubMcpTarget,
    msg: &Value,
    session: Option<&axum::http::HeaderMap>,
) -> Option<Value> {
    let id = msg.get("id").filter(|id| !id.is_null())?.clone();
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let result = match msg
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default()
    {
        "initialize" => Ok(json!({
            "protocolVersion": params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(MCP_PROTOCOL_VERSION),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "swarm-runner-hub", "version": env!("CARGO_PKG_VERSION") },
        })),
        "ping" => Ok(json!({})),
        "tools/list" | "tools/call" if session.is_some() => {
            let headers = session?;
            let list = msg["method"] == "tools/list";
            if project::selected(headers) {
                project::message(target, headers, list, &params).await
            } else {
                crate::execution::message(target, headers, list, &params).await
            }
        }
        "tools/list" => Ok(json!({ "tools": tool_list() })),
        "tools/call" => Ok(call_tool(target, &params).await),
        other => Err(format!("method not found: {other}")),
    };
    Some(match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err(message) => rpc_error(&id, -32601, &message),
    })
}

fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

async fn call_tool(target: &HubMcpTarget, params: &Value) -> Value {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let empty = Map::new();
    let args = params
        .get("arguments")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let (text, is_error) = match dispatch(target, name, &Args(args), Actor::Agent).await {
        Ok(value) => (
            serde_json::to_string_pretty(&value).unwrap_or_default(),
            false,
        ),
        Err(err) => (err.to_string(), true),
    };
    json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
}

fn out(value: impl Serialize) -> Result<Value, AppError> {
    serde_json::to_value(value).map_err(|e| AppError::Io(std::io::Error::other(e)))
}

#[expect(clippy::too_many_lines, reason = "flat dispatch over MCP tool table")]
async fn dispatch(
    t: &HubMcpTarget,
    name: &str,
    a: &Args<'_>,
    actor: Actor,
) -> Result<Value, AppError> {
    let (_, _, params) = TOOLS
        .iter()
        .find(|(tool, _, _)| *tool == name)
        .ok_or_else(|| AppError::InvalidInput(format!("unknown tool '{name}'")))?;
    if let Some(extra) =
        a.0.keys()
            .find(|k| !params.iter().any(|p| p.0 == k.as_str()))
    {
        return Err(AppError::InvalidInput(format!(
            "unknown argument '{extra}' for {name}"
        )));
    }
    if let Some(missing) = params
        .iter()
        .find(|p| p.2 && a.0.get(p.0).is_none_or(Value::is_null))
    {
        return Err(AppError::InvalidInput(format!(
            "argument '{}' is required",
            missing.0
        )));
    }
    let run = || a.id("run_id", RunId::parse);
    let repo_opt = || a.opt_id("repo_id", RepoId::parse);
    let ticket = || a.id("ticket_id", TicketId::parse);
    match name {
        "list_repos" => out(t.list_repos().await?),
        "register_repo" => {
            let req = RegisterRepoRequest {
                path: a.str("path")?,
                name: a.opt_str("name")?,
            };
            out(t.register_repo(req, actor).await?)
        }
        "list_runs" => {
            let runs = t.list_runs(repo_opt()?.as_ref()).await?;
            if a.opt_bool("compact")?.unwrap_or(false) {
                out(compact_runs(&runs))
            } else {
                out(runs)
            }
        }
        "launch_run" => out(t.launch_run(launch_request(a)?, actor).await?),
        "run_snapshot" => {
            let snap = t.run_snapshot(&run()?).await?;
            if a.opt_bool("compact")?.unwrap_or(false) {
                out(compact_snapshot(&snap))
            } else {
                out(snap)
            }
        }
        "inspect_steps" => out(t
            .inspect_steps(&run()?, a.opt_str("step_id")?.as_deref())
            .await?),
        "rerun_step" => out(t.rerun_step(&run()?, &a.str("step_id")?, actor).await?),
        "reassign_model" => out(t
            .reassign_model(&run()?, reassign_request(a)?, actor)
            .await?),
        "pause_run" => out(t.pause_run(&run()?, actor).await?),
        "resume_run" => out(t.resume_run(&run()?, actor).await?),
        "cancel_run" => out(t.cancel_run(&run()?, actor).await?),
        "steer_run" => {
            let channel = a.opt_str("channel")?.unwrap_or_else(|| "all".to_owned());
            let req = SteerRequest {
                channel,
                message: a.str("message")?,
            };
            out(t.steer_run(&run()?, req, actor).await?)
        }
        "retry_ticket" => out(t.retry_ticket(&run()?, &ticket()?, actor).await?),
        "cancel_ticket" => out(t.cancel_ticket(&run()?, &ticket()?, actor).await?),
        "list_decisions" => out(t
            .list_decisions(a.opt_id("run_id", RunId::parse)?.as_ref())
            .await?),
        "resolve_decision" => {
            let card = a.id("card_id", DecisionCardId::parse)?;
            let req = ResolveDecisionRequest {
                approved: a.opt_bool("approved")?.unwrap_or_default(),
                choice: a.opt_str("choice")?,
                note: a.opt_str("note")?,
                new_max_cost_usd: None,
                new_max_turns_per_worker: a.opt_u32("new_max_turns_per_worker")?,
                reassign: None,
                drop_judge: None,
            };
            out(t.resolve_decision(&run()?, &card, req, actor).await?)
        }
        "apply_run" => out(t.apply_run(&run()?, actor).await?),
        "land_pr" => {
            let req = PrLandRequest {
                draft: a.opt_bool("draft")?.unwrap_or_default(),
            };
            out(t.land_pr(&run()?, req, actor).await?)
        }
        "list_pr_babysitters" => out(t.list_pr_babysitters(repo_opt()?.as_ref()).await?),
        "start_pr_babysitter" => {
            let req = StartBabysitterRequest {
                repo_id: a.id("repo_id", RepoId::parse)?,
                pr_number: a.opt_u64("pr_number")?.unwrap_or_default(),
                run_id: a.opt_id("run_id", RunId::parse)?,
                max_fix_rounds: a
                    .opt_u32("max_fix_rounds")?
                    .unwrap_or(DEFAULT_MAX_FIX_ROUNDS),
            };
            out(t.start_pr_babysitter(req, actor).await?)
        }
        "step_pr_babysitter" => out(t.step_pr_babysitter(&a.str("id")?, actor).await?),
        "stop_pr_babysitter" => out(t.stop_pr_babysitter(&a.str("id")?, actor).await?),
        "gc_workspaces" => out(t.gc(gc_request(a)?, actor).await?),
        "doctor" => out(t
            .doctor(
                repo_opt()?.as_ref(),
                a.opt_bool("baseline")?.unwrap_or(false),
            )
            .await?),
        _ => Err(AppError::InvalidInput(format!("unknown tool '{name}'"))),
    }
}

fn reassign_request(a: &Args<'_>) -> Result<ReassignModelRequest, AppError> {
    let target = match (
        a.opt_enum::<RoleId>("role")?,
        a.opt_enum::<VerifierLens>("lens")?,
        a.opt_str("member")?,
    ) {
        (Some(role), None, None) => ModelTarget::Role(role),
        (None, Some(lens), None) => ModelTarget::Lens(lens),
        (None, None, Some(raw)) => ModelTarget::Member(MemberName::parse(&raw)?),
        (None, None, None) => {
            return Err(AppError::InvalidInput(
                "one of 'role', 'lens', or 'member' is required".to_owned(),
            ));
        }
        _ => {
            return Err(AppError::InvalidInput(
                "pass only one of 'role', 'lens', or 'member'".to_owned(),
            ));
        }
    };
    Ok(ReassignModelRequest {
        target,
        driver: a.opt_enum::<DriverKind>("driver")?,
        provider: a.str("provider")?,
        model: a.str("model")?,
        override_family_rule: false,
        reason: a.opt_str("reason")?,
        actor: Some("agent".to_owned()),
    })
}

fn gc_request(a: &Args<'_>) -> Result<GcRequest, AppError> {
    Ok(GcRequest {
        repo_id: a.opt_id("repo_id", RepoId::parse)?,
        older_than_days: a.opt_u32("older_than_days")?,
        dry_run: a.opt_bool("dry_run")?.unwrap_or(true),
    })
}

fn launch_request(a: &Args<'_>) -> Result<LaunchRunRequest, AppError> {
    let models = a
        .opt_str("models")?
        .filter(|raw| !raw.trim().is_empty())
        .map(|raw| {
            serde_json::from_str::<RunModelsConfig>(&raw)
                .map_err(|e| AppError::InvalidInput(format!("invalid 'models' JSON: {e}")))
        })
        .transpose()?;
    Ok(LaunchRunRequest {
        repo_id: a.id("repo_id", RepoId::parse)?,
        title: a.opt_str("title")?.unwrap_or_default(),
        goal: a.str("goal")?,
        rigour: a.opt_enum::<Rigour>("rigour")?.unwrap_or_default(),
        max_cost_usd: a.opt_f64("max_cost_usd")?,
        opt_in_flags: a
            .opt_str("opt_in_flags")?
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|f| !f.is_empty())
            .map(str::to_owned)
            .collect(),
        models,
    })
}

/// Typed access to a tool call's arguments.
struct Args<'a>(&'a Map<String, Value>);

impl Args<'_> {
    fn opt<T>(
        &self,
        key: &str,
        kind: &str,
        pick: impl Fn(&Value) -> Option<T>,
    ) -> Result<Option<T>, AppError> {
        match self.0.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => pick(value)
                .map(Some)
                .ok_or_else(|| AppError::InvalidInput(format!("argument '{key}' must be {kind}"))),
        }
    }

    fn opt_str(&self, key: &str) -> Result<Option<String>, AppError> {
        self.opt(key, "a string", |v| v.as_str().map(str::to_owned))
    }

    fn opt_enum<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>, AppError> {
        self.opt_str(key)?
            .map(|raw| {
                serde_json::from_value::<T>(Value::String(raw.clone()))
                    .map_err(|e| AppError::InvalidInput(format!("unknown {key} '{raw}': {e}")))
            })
            .transpose()
    }

    fn str(&self, key: &str) -> Result<String, AppError> {
        self.opt_str(key)?
            .ok_or_else(|| AppError::InvalidInput(format!("argument '{key}' is required")))
    }

    fn opt_id<T>(
        &self,
        key: &str,
        parse: fn(&str) -> Result<T, CoreError>,
    ) -> Result<Option<T>, AppError> {
        self.opt_str(key)?
            .map(|raw| parse(&raw))
            .transpose()
            .map_err(AppError::from)
    }

    fn id<T>(&self, key: &str, parse: fn(&str) -> Result<T, CoreError>) -> Result<T, AppError> {
        Ok(parse(&self.str(key)?)?)
    }

    fn opt_bool(&self, key: &str) -> Result<Option<bool>, AppError> {
        self.opt(key, "a boolean", Value::as_bool)
    }

    fn opt_u64(&self, key: &str) -> Result<Option<u64>, AppError> {
        self.opt(key, "a non-negative integer", Value::as_u64)
    }

    fn opt_u32(&self, key: &str) -> Result<Option<u32>, AppError> {
        self.opt(key, "a small non-negative integer", |v| {
            v.as_u64().and_then(|n| u32::try_from(n).ok())
        })
    }

    fn opt_f64(&self, key: &str) -> Result<Option<f64>, AppError> {
        self.opt(key, "a number", Value::as_f64)
    }
}
