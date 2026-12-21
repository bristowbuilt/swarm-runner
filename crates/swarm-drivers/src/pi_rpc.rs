//! Pi coding agent driver: a persistent `pi --mode rpc` process per worker on
//! [`StdioRpcPool`](crate::pool::StdioRpcPool), driven over NDJSON stdio.

use std::time::Duration;

use serde_json::{Value, json};
use swarm_core::ports::{TurnOutcome, TurnRequest};
use tokio::time::Instant;

use crate::BoxFuture;
use crate::claude_cli::is_shell_denied;
use crate::error::DriverError;
use crate::pi_wire::{apply_event, continues_agent_loop, is_completed_reply_event, session_id};
use crate::pool::{WireProtocol, WorkerIo};
use crate::stream::{TurnAccumulator, split_command};

/// Default executable.
pub const DEFAULT_PROGRAM: &str = "pi";

/// Grace window after a completed final assistant reply (`turn_end` or `message_end` with
/// `stopReason: "stop" | "end_turn"`) for `agent_end` to arrive before finishing cleanly with
/// the captured output instead of hanging until stall/timeout.
const POST_REPLY_GRACE: Duration = Duration::from_secs(5);

/// The Pi RPC wire protocol.
#[derive(Debug, Clone, Copy, Default)]
pub struct PiProtocol;

/// Conversation state of one pi worker.
#[derive(Debug, Default)]
pub struct PiSession {
    session_id: Option<String>,
    next_id: u64,
    used: bool,
    /// Set when a turn finishes without a clean `agent_end` boundary (e.g. post-reply grace
    /// timeout, stdout EOF, or mid-stream error); tells the pool to close instead of parking.
    tainted: bool,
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
    if !req.blinded
        && let Some(session) = req.session_id.as_deref().map(str::trim)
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
    let wanted = (!req.blinded)
        .then(|| {
            req.session_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .flatten();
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
    run_prompt_with_grace(io, session, req, acc, POST_REPLY_GRACE).await
}

async fn run_prompt_with_grace(
    io: &mut WorkerIo,
    session: &mut PiSession,
    req: &TurnRequest,
    acc: &mut TurnAccumulator,
    post_reply_grace: Duration,
) -> Result<TurnOutcome, DriverError> {
    align_session(io, session, req).await?;
    let prompt_id = session.next_id("prompt");
    io.send(&json!({ "id": prompt_id, "type": "prompt", "message": req.prompt }))
        .await?;
    *acc = TurnAccumulator::resuming(session.session_id.as_deref());
    let mut post_reply_deadline: Option<Instant> = None;
    while !acc.done {
        let next = if let Some(deadline) = post_reply_deadline {
            tokio::select! {
                ev = io.recv() => Some(ev),
                () = tokio::time::sleep_until(deadline) => None,
            }
        } else {
            Some(io.recv().await)
        };
        let event = match next {
            Some(Ok(event)) => event,
            Some(Err(_)) if post_reply_deadline.is_some() => {
                tracing::warn!(
                    member = %req.member,
                    "pi rpc closed stdout after completed assistant reply; keeping captured output"
                );
                session.tainted = true;
                acc.done = true;
                break;
            }
            Some(Err(err)) => return Err(err),
            None => {
                tracing::warn!(
                    member = %req.member,
                    "pi rpc hung after completed assistant reply without agent_end; keeping captured output and evicting worker"
                );
                session.tainted = true;
                acc.done = true;
                break;
            }
        };
        let is_other_response = event.get("type").and_then(Value::as_str) == Some("response")
            && event.get("id").and_then(Value::as_str) != Some(prompt_id.as_str());
        if !is_other_response {
            apply_event(acc, &event);
            io.set_tools_in_flight(acc.tools_in_flight());
            if acc.done {
                let clean_end = matches!(
                    event.get("type").and_then(Value::as_str),
                    Some("agent_end" | "response")
                );
                if !clean_end {
                    session.tainted = true;
                }
                break;
            }
            if is_completed_reply_event(&event, acc) {
                post_reply_deadline = Some(Instant::now() + post_reply_grace);
            } else if continues_agent_loop(&event) {
                post_reply_deadline = None;
            }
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
                session_id: if req.blinded {
                    None
                } else {
                    req.session_id.clone()
                },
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

    fn reusable(&self, session: &PiSession) -> bool {
        !session.tainted
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    use swarm_core::ids::{MemberName, RunId};
    use swarm_core::ports::{DriverKind, TurnOutcome, TurnRequest, TurnStatus};
    use swarm_core::types::{RoleId, SandboxPolicy};
    use tokio::sync::watch;

    use super::{PiProtocol, PiSession, run_prompt_with_grace};
    use crate::BoxFuture;
    use crate::error::DriverError;
    use crate::pool::{StdioRpcPool, WireProtocol, WorkerIo};
    use crate::stream::TurnAccumulator;

    struct FastPi(Duration);

    impl WireProtocol for FastPi {
        type Session = PiSession;

        fn command(&self, req: &TurnRequest) -> Result<(String, Vec<String>), DriverError> {
            PiProtocol.command(req)
        }

        fn initialize<'a>(
            &'a self,
            io: &'a mut WorkerIo,
            req: &'a TurnRequest,
        ) -> BoxFuture<'a, Result<PiSession, DriverError>> {
            PiProtocol.initialize(io, req)
        }

        fn run_turn<'a>(
            &'a self,
            io: &'a mut WorkerIo,
            session: &'a mut PiSession,
            req: &'a TurnRequest,
            acc: &'a mut TurnAccumulator,
        ) -> BoxFuture<'a, Result<TurnOutcome, DriverError>> {
            let grace = self.0;
            Box::pin(run_prompt_with_grace(io, session, req, acc, grace))
        }

        fn session_id(session: &PiSession) -> Option<String> {
            PiProtocol::session_id(session)
        }

        fn reusable(&self, session: &PiSession) -> bool {
            PiProtocol.reusable(session)
        }
    }

    #[tokio::test]
    async fn post_reply_hang_preserves_completed_output_without_stalling()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let script = dir.path().join("fake-pi-hang");
        std::fs::write(
            &script,
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"type":"get_state"'*)
      printf '{"type":"response","id":"%s","command":"get_state","success":true,"data":{"sessionId":"pi-hang-1"}}\n' "$id" ;;
    *'"type":"prompt"'*)
      printf '{"type":"response","id":"%s","command":"prompt","success":true}\n' "$id"
      printf '%s\n' '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"{\"findings\":[],\"reviewed_files\":[\"src/a.rs\"]}"}],"usage":{"input":10,"output":5}}}'
      printf '%s\n' '{"type":"turn_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"{\"findings\":[],\"reviewed_files\":[\"src/a.rs\"]}"}]}}'
      sleep 30 ;;
  esac
done
"#,
        )?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
        let ws = dir.path().to_string_lossy().into_owned();
        let req = TurnRequest {
            run_id: RunId::parse("run-pi-hang")?,
            member: MemberName::parse("judge-1-1")?,
            role: RoleId::Verifier,
            lens: None,
            blinded: true,
            driver: DriverKind::PiRpc,
            provider: "pi".to_owned(),
            model: "test".to_owned(),
            workspace_path: ws.clone(),
            command: Some(vec![script.to_string_lossy().into_owned()]),
            env: BTreeMap::new(),
            prompt: "review".to_owned(),
            session_id: None,
            prior_session_cost_micros: None,
            sandbox: SandboxPolicy::off(ws),
            inactivity_timeout: Some(Duration::from_secs(5)),
        };
        let pool = StdioRpcPool::new(FastPi(Duration::from_millis(80)), 1);
        let (_tx, cancel) = watch::channel(false);
        let out = pool.run_turn(&req, Duration::from_secs(10), cancel).await?;
        assert_eq!(out.status, TurnStatus::Completed, "{out:?}");
        assert_eq!(
            out.final_text,
            r#"{"findings":[],"reviewed_files":["src/a.rs"]}"#
        );
        assert_eq!((out.usage.input_tokens, out.usage.output_tokens), (10, 5));
        pool.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn non_blinded_post_reply_hang_evicts_worker_and_next_turn_gets_fresh_reply()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let script = dir.path().join("fake-pi-non-blind-hang");
        std::fs::write(
            &script,
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"type":"get_state"'*)
      printf '{"type":"response","id":"%s","command":"get_state","success":true,"data":{"sessionId":"pi-hang-sess"}}\n' "$id" ;;
    *'"type":"prompt"'*)
      printf '{"type":"response","id":"%s","command":"prompt","success":true}\n' "$id"
      case "$line" in
        *turn-1*)
          printf '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"reply-1 pid=%s"}],"usage":{"input":10,"output":5}}}\n' "$$"
          printf '{"type":"turn_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"reply-1 pid=%s"}]}}\n' "$$"
          sleep 0.15
          printf '{"type":"agent_end","messages":[{"role":"assistant","content":[{"type":"text","text":"reply-1 pid=%s"}]}]}\n' "$$" ;;
        *turn-2*)
          printf '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"reply-2 pid=%s"}],"usage":{"input":3,"output":2}}}\n' "$$"
          printf '{"type":"turn_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"reply-2 pid=%s"}]}}\n' "$$"
          printf '{"type":"agent_end","messages":[]}\n' ;;
      esac ;;
  esac
done
"#,
        )?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
        let ws = dir.path().to_string_lossy().into_owned();
        let mut req = TurnRequest {
            run_id: RunId::parse("run-pi-non-blind-hang")?,
            member: MemberName::parse("builder-1")?,
            role: RoleId::Builder,
            lens: None,
            blinded: false,
            driver: DriverKind::PiRpc,
            provider: "pi".to_owned(),
            model: "test".to_owned(),
            workspace_path: ws.clone(),
            command: Some(vec![script.to_string_lossy().into_owned()]),
            env: BTreeMap::new(),
            prompt: "turn-1".to_owned(),
            session_id: None,
            prior_session_cost_micros: None,
            sandbox: SandboxPolicy::off(ws),
            inactivity_timeout: Some(Duration::from_secs(5)),
        };
        let pool = StdioRpcPool::new(FastPi(Duration::from_millis(60)), 1);
        let (_tx, cancel) = watch::channel(false);

        let out1 = pool
            .run_turn(&req, Duration::from_secs(10), cancel.clone())
            .await?;
        assert_eq!(out1.status, TurnStatus::Completed, "{out1:?}");
        assert!(out1.final_text.starts_with("reply-1 pid="), "{out1:?}");
        assert_eq!(out1.session_id.as_deref(), Some("pi-hang-sess"));
        assert_eq!(
            pool.warm_count().await,
            0,
            "hung non-blinded worker must be evicted instead of parked"
        );

        req.prompt = "turn-2".to_owned();
        req.session_id = out1.session_id.clone();
        let out2 = pool.run_turn(&req, Duration::from_secs(10), cancel).await?;
        assert_eq!(out2.status, TurnStatus::Completed, "{out2:?}");
        assert!(out2.final_text.starts_with("reply-2 pid="), "{out2:?}");
        let pid1 = out1.final_text.split("pid=").nth(1);
        let pid2 = out2.final_text.split("pid=").nth(1);
        assert_ne!(pid1, pid2, "next turn must run on a freshly spawned worker");
        assert_eq!(
            pool.warm_count().await,
            1,
            "clean second turn parks its fresh worker"
        );
        pool.shutdown().await;
        Ok(())
    }
}
