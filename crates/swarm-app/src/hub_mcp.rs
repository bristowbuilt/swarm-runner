//! `hub-mcp`: a JSON-RPC 2.0 MCP server on stdio (one message per line) exposing the Hub to
//! an agent as flat-schema tools. The gate waiver and CLI override reason are not exposed, and
//! unknown arguments are rejected so they cannot be smuggled in.

use serde::Serialize;
use serde_json::{Map, Value, json};
use swarm_core::error::CoreError;
use swarm_core::ids::{DecisionCardId, RepoId, RunId, TicketId};
use swarm_core::types::Rigour;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};

use crate::dto::{
    DEFAULT_MAX_FIX_ROUNDS, GcRequest, LaunchRunRequest, PrLandRequest, RegisterRepoRequest,
    ResolveDecisionRequest, StartBabysitterRequest, SteerRequest,
};
use crate::error::AppError;
use crate::hub_target::HubMcpTarget;

/// MCP revision answered when the client does not name one.
pub const MCP_PROTOCOL_VERSION: &str = "2025-06-18";

/// `(name, JSON type, required, description)` of one tool argument.
type Param = (&'static str, &'static str, bool, &'static str);

const RUN: Param = ("run_id", "string", true, "Run id");
const REPO_OPT: Param = ("repo_id", "string", false, "Only this repo");
const BASE: Param = ("baseline", "boolean", false, "Run baseline check");
const SITTER: Param = ("id", "string", true, "Babysitter id (<repo-id>-pr-<n>)");

/// `(name, description, arguments)` of every tool.
const TOOLS: &[(&str, &str, &[Param])] = &[
    ("list_repos", "List registered repositories.", &[]),
    (
        "register_repo",
        "Register a local git checkout (absolute path).",
        &[
            ("path", "string", true, "Absolute path of the checkout"),
            ("name", "string", false, "Display name"),
        ],
    ),
    ("list_runs", "List runs, newest last.", &[REPO_OPT]),
    (
        "launch_run",
        "Launch a run on a registered repo.",
        &[
            ("repo_id", "string", true, "Repo id"),
            ("goal", "string", true, "What the run should achieve"),
            ("title", "string", false, "Short title (default: from goal)"),
            (
                "rigour",
                "string",
                false,
                "tweak | fast | standard | formal",
            ),
            ("max_cost_usd", "number", false, "Cost cap in USD"),
            (
                "opt_in_flags",
                "string",
                false,
                "Comma-separated check flags",
            ),
        ],
    ),
    (
        "run_snapshot",
        "A run's full state, members, board and usage.",
        &[RUN],
    ),
    (
        "inspect_steps",
        "A run's check runs and agent turns; with step_id, that step's full output.",
        &[RUN, ("step_id", "string", false, "Step id, e.g. proof-3")],
    ),
    ("pause_run", "Pause a run.", &[RUN]),
    ("resume_run", "Resume an owner-paused run.", &[RUN]),
    ("cancel_run", "Cancel a run.", &[RUN]),
    (
        "steer_run",
        "Post an owner message to a run's board.",
        &[
            RUN,
            (
                "channel",
                "string",
                false,
                "`all` (default) or a member name",
            ),
            ("message", "string", true, "The message"),
        ],
    ),
    (
        "retry_ticket",
        "Retry a failed ticket.",
        &[RUN, ("ticket_id", "string", true, "Ticket id")],
    ),
    (
        "cancel_ticket",
        "Cancel a ticket.",
        &[RUN, ("ticket_id", "string", true, "Ticket id")],
    ),
    (
        "list_decisions",
        "List owner decision cards.",
        &[("run_id", "string", false, "Only this run")],
    ),
    (
        "resolve_decision",
        "Approve or reject a decision card.",
        &[
            RUN,
            ("card_id", "string", true, "Decision card id"),
            (
                "approved",
                "boolean",
                true,
                "Approve (true) or reject (false)",
            ),
            ("choice", "string", false, "Chosen option"),
            ("note", "string", false, "Note for the record"),
            (
                "new_max_cost_usd",
                "number",
                false,
                "Budget pauses: raised cost cap",
            ),
            (
                "new_max_turns_per_worker",
                "integer",
                false,
                "Budget pauses: raised turn cap",
            ),
        ],
    ),
    (
        "apply_run",
        "Apply a completed run onto its base branch.",
        &[RUN],
    ),
    (
        "land_pr",
        "Push a completed run and open or refresh its GitHub PR.",
        &[RUN, ("draft", "boolean", false, "Open as draft")],
    ),
    ("list_pr_babysitters", "List PR babysitters.", &[REPO_OPT]),
    (
        "start_pr_babysitter",
        "Watch a PR until it is ready, repairing CI, reviews and conflicts.",
        &[
            ("repo_id", "string", true, "Repo id"),
            ("pr_number", "integer", true, "PR number"),
            ("run_id", "string", false, "Run the PR came from"),
            (
                "max_fix_rounds",
                "integer",
                false,
                "Fix round budget (default 3)",
            ),
        ],
    ),
    (
        "step_pr_babysitter",
        "Poll a PR babysitter once.",
        &[SITTER],
    ),
    ("stop_pr_babysitter", "Stop a PR babysitter.", &[SITTER]),
    (
        "gc_workspaces",
        "Remove workspaces of finished runs.",
        &[
            REPO_OPT,
            (
                "older_than_days",
                "integer",
                false,
                "Only untouched for this long",
            ),
            ("dry_run", "boolean", false, "Only report (default true)"),
        ],
    ),
    (
        "doctor",
        "git, CLI, sandbox, PATH and baseline.",
        &[REPO_OPT, BASE],
    ),
];

/// Serves MCP on this process's stdin/stdout until stdin closes.
pub async fn run_hub_mcp_stdio(target: HubMcpTarget) -> Result<(), AppError> {
    let stdin = BufReader::new(tokio::io::stdin());
    serve_hub_mcp(&target, stdin, tokio::io::stdout()).await
}

/// Serves MCP over any line stream.
pub async fn serve_hub_mcp<R, W>(
    target: &HubMcpTarget,
    reader: R,
    mut writer: W,
) -> Result<(), AppError>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut lines = reader.lines();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => handle_hub_mcp_message(target, &msg).await,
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

/// Every tool with its flat JSON schema.
pub fn tool_list() -> Vec<Value> {
    TOOLS
        .iter()
        .map(|(name, description, params)| {
            let properties: Map<String, Value> = params
                .iter()
                .map(|(arg, ty, _, desc)| {
                    (
                        (*arg).to_owned(),
                        json!({ "type": ty, "description": desc }),
                    )
                })
                .collect();
            let required: Vec<&str> = params.iter().filter(|p| p.2).map(|p| p.0).collect();
            json!({
                "name": name,
                "description": description,
                "inputSchema": {
                    "type": "object",
                    "properties": properties,
                    "required": required,
                    "additionalProperties": false,
                },
            })
        })
        .collect()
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
    let (text, is_error) = match dispatch(target, name, &Args(args)).await {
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

async fn dispatch(t: &HubMcpTarget, name: &str, a: &Args<'_>) -> Result<Value, AppError> {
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
            out(t.register_repo(req).await?)
        }
        "list_runs" => out(t.list_runs(repo_opt()?.as_ref()).await?),
        "launch_run" => out(t.launch_run(launch_request(a)?).await?),
        "run_snapshot" => out(t.run_snapshot(&run()?).await?),
        "inspect_steps" => out(t
            .inspect_steps(&run()?, a.opt_str("step_id")?.as_deref())
            .await?),
        "pause_run" => out(t.pause_run(&run()?).await?),
        "resume_run" => out(t.resume_run(&run()?).await?),
        "cancel_run" => out(t.cancel_run(&run()?).await?),
        "steer_run" => {
            let channel = a.opt_str("channel")?.unwrap_or_else(|| "all".to_owned());
            let req = SteerRequest {
                channel,
                message: a.str("message")?,
            };
            out(t.steer_run(&run()?, req).await?)
        }
        "retry_ticket" => out(t.retry_ticket(&run()?, &ticket()?).await?),
        "cancel_ticket" => out(t.cancel_ticket(&run()?, &ticket()?).await?),
        "list_decisions" => out(t
            .list_decisions(a.opt_id("run_id", RunId::parse)?.as_ref())
            .await?),
        "resolve_decision" => {
            let card = a.id("card_id", DecisionCardId::parse)?;
            let req = ResolveDecisionRequest {
                approved: a.opt_bool("approved")?.unwrap_or_default(),
                choice: a.opt_str("choice")?,
                note: a.opt_str("note")?,
                new_max_cost_usd: a.opt_f64("new_max_cost_usd")?,
                new_max_turns_per_worker: a.opt_u32("new_max_turns_per_worker")?,
            };
            out(t.resolve_decision_as_agent(&run()?, &card, req).await?)
        }
        "apply_run" => out(t.apply_run(&run()?).await?),
        "land_pr" => {
            let req = PrLandRequest {
                draft: a.opt_bool("draft")?.unwrap_or_default(),
            };
            out(t.land_pr(&run()?, req).await?)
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
            out(t.start_pr_babysitter(req).await?)
        }
        "step_pr_babysitter" => out(t.step_pr_babysitter(&a.str("id")?).await?),
        "stop_pr_babysitter" => out(t.stop_pr_babysitter(&a.str("id")?).await?),
        "gc_workspaces" => out(t.gc(gc_request(a)?).await?),
        "doctor" => out(t
            .doctor(
                repo_opt()?.as_ref(),
                a.opt_bool("baseline")?.unwrap_or(false),
            )
            .await?),
        _ => Err(AppError::InvalidInput(format!("unknown tool '{name}'"))),
    }
}

fn gc_request(a: &Args<'_>) -> Result<GcRequest, AppError> {
    Ok(GcRequest {
        repo_id: a.opt_id("repo_id", RepoId::parse)?,
        older_than_days: a.opt_u32("older_than_days")?,
        dry_run: a.opt_bool("dry_run")?.unwrap_or(true),
    })
}

fn launch_request(a: &Args<'_>) -> Result<LaunchRunRequest, AppError> {
    let rigour = match a.opt_str("rigour")? {
        Some(raw) => serde_json::from_value::<Rigour>(Value::String(raw.clone()))
            .map_err(|e| AppError::InvalidInput(format!("unknown rigour '{raw}': {e}")))?,
        None => Rigour::default(),
    };
    Ok(LaunchRunRequest {
        repo_id: a.id("repo_id", RepoId::parse)?,
        title: a.opt_str("title")?.unwrap_or_default(),
        goal: a.str("goal")?,
        rigour,
        max_cost_usd: a.opt_f64("max_cost_usd")?,
        opt_in_flags: a
            .opt_str("opt_in_flags")?
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|f| !f.is_empty())
            .map(str::to_owned)
            .collect(),
    })
}

/// Typed access to a tool call's arguments.
struct Args<'a>(&'a Map<String, Value>);

impl Args<'_> {
    /// `key` when present and not null, else `None`; `pick` rejects the wrong type.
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
