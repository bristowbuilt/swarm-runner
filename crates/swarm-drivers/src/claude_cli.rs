//! Headless Claude Code driver: `claude -p --output-format stream-json --verbose`, one process
//! per turn, conversation continuity via `--resume <session_id>`.

use std::time::Duration;

use serde_json::Value;
use swarm_core::ports::{TurnOutcome, TurnRequest};
use swarm_core::types::{RoleId, SandboxMode};
use tokio::sync::watch;

use crate::error::DriverError;
use crate::mcp::mcp_config_path;
use crate::stream::{TurnAccumulator, run_cli_turn, split_command};

/// Default executable.
pub const DEFAULT_PROGRAM: &str = "claude";

/// A scout or blind member gets only built-in read/search tools (MCP tools stay available).
pub(crate) fn is_shell_denied(req: &TurnRequest) -> bool {
    req.blinded || req.role == RoleId::Scout
}

/// Arguments after the program and any `request.command` prefix. The prompt is not on argv
/// (other local users could read it there): `-p` reads it from stdin.
pub fn build_args(req: &TurnRequest) -> Vec<String> {
    let mut args: Vec<String> = [
        "-p",
        "--output-format",
        "stream-json",
        "--verbose",
        "--permission-mode",
        "bypassPermissions",
    ]
    .map(str::to_owned)
    .to_vec();
    let model = req.model.trim();
    if !model.is_empty() {
        args.extend(["--model".to_owned(), model.to_owned()]);
    }
    if let Some(session) = req.session_id.as_deref().map(str::trim)
        && !session.is_empty()
    {
        args.extend(["--resume".to_owned(), session.to_owned()]);
    }
    if let Some(path) = mcp_config_path(req) {
        args.extend([
            "--strict-mcp-config".to_owned(),
            "--mcp-config".to_owned(),
            path.to_owned(),
        ]);
    }
    if req.blinded {
        args.push("--no-session-persistence".to_owned());
    }
    if is_shell_denied(req) {
        args.extend(["--tools".to_owned(), "Read,Glob,Grep".to_owned()]);
    } else if req.sandbox.read_only {
        // Without an OS sandbox nothing else stops a read-only turn's shell from writing.
        let denied = if req.sandbox.mode == SandboxMode::Off {
            "Bash,Write,Edit,MultiEdit,NotebookEdit"
        } else {
            "Write,Edit,MultiEdit,NotebookEdit"
        };
        args.extend(["--disallowedTools".to_owned(), denied.to_owned()]);
    }
    args
}

/// Feeds one stream-json line into `acc`.
pub fn apply_line(acc: &mut TurnAccumulator, line: &str) {
    let Ok(event) = serde_json::from_str::<Value>(line.trim()) else {
        return;
    };
    if let Some(sid) = event.get("session_id").and_then(Value::as_str)
        && !sid.trim().is_empty()
    {
        acc.session_id = Some(sid.trim().to_owned());
    }
    match event.get("type").and_then(Value::as_str) {
        Some("assistant") => {
            let text = assistant_text(&event);
            if !text.trim().is_empty() {
                acc.text = text;
            }
        }
        Some("result") => apply_result(acc, &event),
        _ => {}
    }
}

fn assistant_text(event: &Value) -> String {
    event
        .pointer("/message/content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .collect()
}

fn apply_result(acc: &mut TurnAccumulator, event: &Value) {
    acc.done = true;
    let result = event.get("result").and_then(Value::as_str).unwrap_or("");
    if event.get("is_error").and_then(Value::as_bool) == Some(true) {
        let subtype = event
            .get("subtype")
            .and_then(Value::as_str)
            .unwrap_or("error");
        acc.record_error(if result.trim().is_empty() {
            subtype
        } else {
            result
        });
        acc.text.clear();
    } else if !result.trim().is_empty() {
        result.clone_into(&mut acc.text);
    }
    let num = |key: &str| {
        event
            .pointer(&format!("/usage/{key}"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    acc.usage.input_tokens = num("input_tokens").saturating_add(num("cache_creation_input_tokens"));
    acc.usage.output_tokens = num("output_tokens");
    acc.usage.cache_read_tokens = num("cache_read_input_tokens");
    acc.usage.cost_usd = event
        .get("total_cost_usd")
        .or_else(|| event.get("cost_usd"))
        .and_then(Value::as_f64)
        .filter(|c| c.is_finite() && *c >= 0.0);
}

/// Runs one Claude CLI turn.
pub async fn run_turn(
    req: &TurnRequest,
    timeout: Duration,
    cancel: watch::Receiver<bool>,
) -> Result<TurnOutcome, DriverError> {
    let (program, mut args) = split_command(req, DEFAULT_PROGRAM, &[])?;
    args.extend(build_args(req));
    run_cli_turn(req, &program, &args, apply_line, timeout, cancel).await
}
