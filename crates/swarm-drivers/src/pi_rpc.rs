//! Pi coding agent driver: a persistent `pi --mode rpc` process per worker on
//! [`StdioRpcPool`](crate::pool::StdioRpcPool), driven over NDJSON stdio.

use serde_json::{Value, json};
use swarm_core::ports::{TurnOutcome, TurnRequest};

use crate::BoxFuture;
use crate::claude_cli::is_shell_denied;
use crate::error::DriverError;
use crate::pi_wire::{apply_event, session_id};
use crate::pool::{WireProtocol, WorkerIo};
use crate::stream::{TurnAccumulator, split_command};

/// Default executable.
pub const DEFAULT_PROGRAM: &str = "pi";

/// The Pi RPC wire protocol.
#[derive(Debug, Clone, Copy, Default)]
pub struct PiProtocol;

/// Conversation state of one pi worker.
#[derive(Debug, Default)]
pub struct PiSession {
    session_id: Option<String>,
    next_id: u64,
    used: bool,
}

impl PiSession {
    fn next_id(&mut self, kind: &str) -> String {
        self.next_id = self.next_id.saturating_add(1);
        format!("{kind}-{}", self.next_id)
    }
}

/// `--mode rpc` plus model, session and tool flags. A `provider/model` model selects pi's
/// provider too.
pub fn build_args(req: &TurnRequest) -> Vec<String> {
    let mut args = vec!["--mode".to_owned(), "rpc".to_owned()];
    let model = req.model.trim();
    match model.split_once('/') {
        Some((provider, name)) if !provider.trim().is_empty() && !name.trim().is_empty() => {
            args.extend(["--provider".to_owned(), provider.trim().to_owned()]);
            args.extend(["--model".to_owned(), name.trim().to_owned()]);
        }
        _ if !model.is_empty() => args.extend(["--model".to_owned(), model.to_owned()]),
        _ => {}
    }
    if let Some(session) = req.session_id.as_deref().map(str::trim)
        && !session.is_empty()
    {
        args.extend(["--session".to_owned(), session.to_owned()]);
    }
    if req.sandbox.read_only || is_shell_denied(req) {
        args.extend(["--tools".to_owned(), "read,grep,find,ls".to_owned()]);
    }
    if is_shell_denied(req) {
        args.push("--no-extensions".to_owned());
    }
    if req.blinded {
        args.extend([
            "--no-session".to_owned(),
            "--no-mcp".to_owned(),
            "--no-skills".to_owned(),
            "--no-prompt-templates".to_owned(),
        ]);
    }
    args
}

/// Drops any `--mode rpc` already present in a command override.
fn strip_mode(prefix: Vec<String>) -> Vec<String> {
    let mut out = Vec::with_capacity(prefix.len());
    let mut iter = prefix.into_iter().peekable();
    while let Some(arg) = iter.next() {
        if arg == "--mode" && iter.peek().is_some_and(|v| v == "rpc") {
            iter.next();
        } else {
            out.push(arg);
        }
    }
    out
}

/// Sends `message` (with `id`) and returns pi's `response` to it, ignoring other events.
async fn request(io: &mut WorkerIo, id: &str, mut message: Value) -> Result<Value, DriverError> {
    if let Some(fields) = message.as_object_mut() {
        fields.insert("id".to_owned(), Value::String(id.to_owned()));
    }
    io.send(&message).await?;
    loop {
        let reply = io.recv().await?;
        if reply.get("type").and_then(Value::as_str) == Some("response")
            && reply.get("id").and_then(Value::as_str) == Some(id)
        {
            return Ok(reply);
        }
    }
}

async fn refresh_session(io: &mut WorkerIo, session: &mut PiSession) -> Result<(), DriverError> {
    let id = session.next_id("state");
    let reply = request(io, &id, json!({ "type": "get_state" })).await?;
    if let Some(sid) = session_id(&reply) {
        session.session_id = Some(sid);
    }
    Ok(())
}

/// Moves a warm worker to the session the request asks for: the requested one, or a fresh one
/// when the request starts a new conversation on a worker that already ran a turn.
async fn align_session(
    io: &mut WorkerIo,
    session: &mut PiSession,
    req: &TurnRequest,
) -> Result<(), DriverError> {
    let wanted = req
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let command = match wanted {
        Some(want) if session.session_id.as_deref() != Some(want) => {
            json!({ "type": "switch_session", "sessionPath": want })
        }
        None if session.used => json!({ "type": "new_session" }),
        _ => return Ok(()),
    };
    let id = session.next_id("session");
    let reply = request(io, &id, command).await?;
    if reply.get("success").and_then(Value::as_bool) == Some(false) {
        if req.blinded || wanted.is_none() {
            return Err(DriverError::Protocol(format!(
                "pi failed to align session: {reply}"
            )));
        }
        tracing::warn!(
            ?reply,
            "pi could not switch session; continuing in the current one"
        );
    }
    refresh_session(io, session).await
}

async fn run_prompt(
    io: &mut WorkerIo,
    session: &mut PiSession,
    req: &TurnRequest,
    acc: &mut TurnAccumulator,
) -> Result<TurnOutcome, DriverError> {
    align_session(io, session, req).await?;
    let prompt_id = session.next_id("prompt");
    io.send(&json!({ "id": prompt_id, "type": "prompt", "message": req.prompt }))
        .await?;
    *acc = TurnAccumulator::resuming(session.session_id.as_deref());
    while !acc.done {
        let event = io.recv().await?;
        let is_other_response = event.get("type").and_then(Value::as_str) == Some("response")
            && event.get("id").and_then(Value::as_str) != Some(prompt_id.as_str());
        if !is_other_response {
            apply_event(acc, &event);
            io.set_tools_in_flight(acc.tools_in_flight());
        }
    }
    session.used = true;
    if acc.session_id.is_some() {
        session.session_id.clone_from(&acc.session_id);
    }
    Ok(std::mem::take(acc).finish(true, &io.stderr_tail()))
}

impl WireProtocol for PiProtocol {
    type Session = PiSession;

    fn command(&self, req: &TurnRequest) -> Result<(String, Vec<String>), DriverError> {
        let (program, prefix) = split_command(req, DEFAULT_PROGRAM, &[])?;
        let mut args = strip_mode(prefix);
        args.extend(build_args(req));
        Ok((program, args))
    }

    fn initialize<'a>(
        &'a self,
        io: &'a mut WorkerIo,
        req: &'a TurnRequest,
    ) -> BoxFuture<'a, Result<PiSession, DriverError>> {
        Box::pin(async move {
            let mut session = PiSession {
                session_id: req.session_id.clone(),
                ..PiSession::default()
            };
            refresh_session(io, &mut session).await?;
            Ok(session)
        })
    }

    fn run_turn<'a>(
        &'a self,
        io: &'a mut WorkerIo,
        session: &'a mut PiSession,
        req: &'a TurnRequest,
        acc: &'a mut TurnAccumulator,
    ) -> BoxFuture<'a, Result<TurnOutcome, DriverError>> {
        Box::pin(run_prompt(io, session, req, acc))
    }

    fn session_id(session: &PiSession) -> Option<String> {
        session.session_id.clone()
    }
}
