//! Agent Client Protocol driver: a persistent ACP agent per worker on
//! [`StdioRpcPool`](crate::pool::StdioRpcPool) (`initialize` → `session/new` | `session/load` →
//! `session/prompt`, with `session/cancel` on cancellation).

use std::time::Duration;

use serde_json::{Value, json};
use swarm_core::ports::{TurnOutcome, TurnRequest};

use crate::BoxFuture;
use crate::acp_wire::{
    apply_update, finish_prompt, mcp_servers_json, method_not_found, notification,
    permission_reply, request, tool_allowed,
};
use crate::error::DriverError;
use crate::executor::micros_to_usd;
use crate::mcp::load_mcp_servers;
use crate::pool::{WireProtocol, WorkerIo};
use crate::stream::{TurnAccumulator, split_command};

/// Default ACP agent command (Antigravity's `agy acp`).
pub const DEFAULT_COMMAND: [&str; 2] = ["agy", "acp"];
/// Flag disabling default user customizations on blinded ACP turns.
const NO_DEFAULT_CUSTOMIZATIONS: &str = "--include-default-customizations=false";
/// How long a cancelled prompt may take to settle before its worker is killed.
const CANCEL_GRACE: Duration = Duration::from_secs(3);

/// The ACP wire protocol.
#[derive(Debug, Clone, Copy, Default)]
pub struct AcpProtocol;

/// Conversation state of one ACP worker.
#[derive(Debug, Default)]
pub struct AcpSession {
    session_id: Option<String>,
    load_session: bool,
    next_id: u64,
    pending_prompt: Option<u64>,
    /// Cumulative session cost already attributed to earlier turns.
    cost_seen: f64,
    used: bool,
}

impl AcpSession {
    fn next_id(&mut self) -> u64 {
        self.next_id = self.next_id.saturating_add(1);
        self.next_id
    }
}

/// Reads until the response to `id`, streaming updates into `acc`, answering permission requests
/// for `req` (all rejected when `req` is `None`) and refusing other agent requests.
async fn read_until(
    io: &mut WorkerIo,
    id: u64,
    req: Option<&TurnRequest>,
    mut acc: Option<&mut TurnAccumulator>,
) -> Result<Value, DriverError> {
    loop {
        let message = io.recv().await?;
        match message.get("method").and_then(Value::as_str) {
            Some("session/update") => {
                if let Some(acc) = acc.as_deref_mut() {
                    apply_update(acc, &message);
                    io.set_tools_in_flight(acc.tools_in_flight());
                }
            }
            Some("session/request_permission") => {
                let kind = message
                    .pointer("/params/toolCall/kind")
                    .and_then(Value::as_str);
                let title = message
                    .pointer("/params/toolCall/title")
                    .and_then(Value::as_str);
                let allow = req.is_some_and(|r| tool_allowed(r, kind, title));
                if !allow {
                    tracing::warn!(?kind, ?title, "refused an ACP tool call");
                    if let Some(acc) = acc.as_deref_mut() {
                        acc.record_refused_tool(kind, title);
                    }
                }
                io.send(&permission_reply(&message, allow)).await?;
            }
            Some(_) if message.get("id").is_some() => {
                io.send(&method_not_found(&message)).await?;
            }
            None if message.get("id").and_then(Value::as_u64) == Some(id) => return Ok(message),
            Some(_) | None => {}
        }
    }
}

async fn call(
    io: &mut WorkerIo,
    session: &mut AcpSession,
    req: &TurnRequest,
    method: &str,
    params: Value,
) -> Result<Value, DriverError> {
    let id = session.next_id();
    io.send(&request(id, method, &params)).await?;
    read_until(io, id, Some(req), None).await
}

async fn handshake(io: &mut WorkerIo, req: &TurnRequest) -> Result<AcpSession, DriverError> {
    let mut session = AcpSession::default();
    let params = json!({
        "protocolVersion": 1,
        "clientCapabilities": {},
        "clientInfo": { "name": "swarm-runner", "version": env!("CARGO_PKG_VERSION") }
    });
    let init = call(io, &mut session, req, "initialize", params).await?;
    if let Some(error) = init.get("error") {
        return Err(DriverError::SpawnFailed(format!(
            "ACP initialize failed: {error}"
        )));
    }
    session.load_session = init
        .pointer("/result/agentCapabilities/loadSession")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let method_id = init
        .pointer("/result/authMethods")
        .and_then(Value::as_array)
        .and_then(|methods| {
            methods
                .iter()
                .find_map(|m| m.get("id").and_then(Value::as_str).map(str::trim))
                .filter(|m| !m.is_empty())
        })
        .map(str::to_owned);
    if let Some(method_id) = method_id {
        let auth = call(
            io,
            &mut session,
            req,
            "authenticate",
            json!({ "methodId": method_id }),
        )
        .await?;
        if let Some(error) = auth.get("error")
            && error.get("code").and_then(Value::as_i64) != Some(-32601)
        {
            return Err(DriverError::SpawnFailed(format!(
                "ACP authentication with `{method_id}` failed: {error}"
            )));
        }
    }
    Ok(session)
}

/// Puts the worker on the session the request wants: keeps the current one, loads the requested
/// one (when the agent supports `session/load`), or opens a new one; then applies the model.
async fn align_session(
    io: &mut WorkerIo,
    session: &mut AcpSession,
    req: &TurnRequest,
) -> Result<String, DriverError> {
    let wanted = (!req.blinded)
        .then(|| {
            req.session_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .flatten();
    if let Some(current) = session.session_id.clone()
        && (wanted == Some(current.as_str()) || (wanted.is_none() && !session.used))
    {
        return Ok(current);
    }
    let cwd = req.workspace_path.as_str();
    let mcp = mcp_servers_json(&load_mcp_servers(req)?);
    let mut opened = None;
    // A loaded session replays its history, including the running cost it had reached: that
    // cost belongs to earlier turns, so it seeds `cost_seen` instead of being charged again.
    let mut replayed_cost = 0.0;
    if let Some(want) = wanted.filter(|_| session.load_session) {
        let params = json!({ "sessionId": want, "cwd": cwd, "mcpServers": mcp });
        let id = session.next_id();
        io.send(&request(id, "session/load", &params)).await?;
        let mut history = TurnAccumulator::default();
        let reply = read_until(io, id, Some(req), Some(&mut history)).await?;
        if reply.get("error").is_none() {
            opened = Some(want.to_owned());
            replayed_cost = history.usage.cost_usd.unwrap_or(0.0);
        }
    }
    let loaded = opened.is_some();
    let id = if let Some(id) = opened {
        id
    } else {
        let params = json!({ "cwd": cwd, "mcpServers": mcp });
        let reply = call(io, session, req, "session/new", params).await?;
        reply
            .pointer("/result/sessionId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| {
                DriverError::Protocol(format!("ACP session/new returned no sessionId: {reply}"))
            })?
    };
    session.session_id = Some(id.clone());
    // What the Hub already charged this session wins over the replayed total, so a turn cut
    // off by a Hub restart is charged to the next turn instead of vanishing.
    session.cost_seen = req
        .prior_session_cost_micros
        .filter(|_| loaded)
        .map_or(replayed_cost, micros_to_usd);
    session.used = false;
    let model = req.model.trim();
    if !model.is_empty() {
        let params = json!({ "sessionId": id, "configId": "model", "value": model });
        let reply = call(io, session, req, "session/set_config_option", params).await?;
        if reply.get("error").is_some() {
            let params = json!({ "sessionId": id, "modelId": model });
            call(io, session, req, "session/set_model", params).await?;
        }
    }
    Ok(id)
}

async fn run_prompt(
    io: &mut WorkerIo,
    session: &mut AcpSession,
    req: &TurnRequest,
    acc: &mut TurnAccumulator,
) -> Result<TurnOutcome, DriverError> {
    let session_id = align_session(io, session, req).await?;
    let id = session.next_id();
    let params = json!({
        "sessionId": session_id,
        "prompt": [{ "type": "text", "text": req.prompt }]
    });
    io.send(&request(id, "session/prompt", &params)).await?;
    session.pending_prompt = Some(id);
    *acc = TurnAccumulator::resuming(Some(&session_id));
    let response = read_until(io, id, Some(req), Some(acc)).await?;
    session.pending_prompt = None;
    session.used = true;
    charge_increase(session, acc);
    Ok(finish_prompt(
        std::mem::take(acc),
        &response,
        &io.stderr_tail(),
    ))
}

/// Agents report the session's running cost; a turn is charged only its increase.
fn charge_increase(session: &mut AcpSession, acc: &mut TurnAccumulator) {
    if let Some(total) = acc.usage.cost_usd {
        acc.usage.cost_usd = Some((total - session.cost_seen).max(0.0));
        session.cost_seen = total;
    }
}

async fn cancel_prompt(io: &mut WorkerIo, session: &mut AcpSession) -> bool {
    let (Some(id), Some(session_id)) = (session.pending_prompt, session.session_id.clone()) else {
        return true;
    };
    let cancel = notification("session/cancel", &json!({ "sessionId": session_id }));
    if io.send(&cancel).await.is_err() {
        return false;
    }
    let settled = tokio::time::timeout(CANCEL_GRACE, read_until(io, id, None, None)).await;
    let ok = matches!(settled, Ok(Ok(_)));
    if ok {
        session.pending_prompt = None;
        session.used = true;
    }
    ok
}

impl WireProtocol for AcpProtocol {
    type Session = AcpSession;

    fn command(&self, req: &TurnRequest) -> Result<(String, Vec<String>), DriverError> {
        let [program, default_args @ ..] = DEFAULT_COMMAND;
        let (program, mut args) = split_command(req, program, &default_args)?;
        if req.blinded && !args.iter().any(|a| a == NO_DEFAULT_CUSTOMIZATIONS) {
            args.push(NO_DEFAULT_CUSTOMIZATIONS.to_owned());
        }
        Ok((program, args))
    }

    fn initialize<'a>(
        &'a self,
        io: &'a mut WorkerIo,
        req: &'a TurnRequest,
    ) -> BoxFuture<'a, Result<AcpSession, DriverError>> {
        Box::pin(handshake(io, req))
    }

    fn run_turn<'a>(
        &'a self,
        io: &'a mut WorkerIo,
        session: &'a mut AcpSession,
        req: &'a TurnRequest,
        acc: &'a mut TurnAccumulator,
    ) -> BoxFuture<'a, Result<TurnOutcome, DriverError>> {
        Box::pin(run_prompt(io, session, req, acc))
    }

    fn interrupted(&self, session: &mut AcpSession, acc: &mut TurnAccumulator) {
        charge_increase(session, acc);
    }

    fn session_id(session: &AcpSession) -> Option<String> {
        session.session_id.clone()
    }

    fn cancel<'a>(
        &'a self,
        io: &'a mut WorkerIo,
        session: &'a mut AcpSession,
    ) -> BoxFuture<'a, bool> {
        Box::pin(cancel_prompt(io, session))
    }
}
