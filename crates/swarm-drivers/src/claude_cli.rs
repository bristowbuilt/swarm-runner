//! Headless Claude Code driver: `claude -p --output-format stream-json --verbose`, one process
//! per turn, conversation continuity via `--resume <session_id>`.

use std::time::Duration;

use serde_json::Value;
use swarm_core::ports::{TurnOutcome, TurnRequest};
use swarm_core::types::SandboxMode;
use tokio::sync::watch;

use crate::activity::ActiveTurns;
use crate::error::DriverError;
use crate::mcp::mcp_config_path;
use crate::stream::{TurnAccumulator, run_cli_turn, split_command};

/// Default executable.
pub const DEFAULT_PROGRAM: &str = "claude";

/// A blind member gets only built-in read/search tools (MCP tools stay available).
pub(crate) const fn is_shell_denied(req: &TurnRequest) -> bool {
    req.blinded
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
        // Keep the owner's ~/.claude add-ons (plugins, hooks, skills, CLAUDE.md) and
        // auto-memory out of agents; login, repo CLAUDE.md and project settings still load.
        "--setting-sources",
        "project,local",
        "--settings",
        r#"{"autoMemoryEnabled":false}"#,
    ]
    .map(str::to_owned)
    .to_vec();
    let model = req.model.trim();
    if !model.is_empty() {
        args.extend(["--model".to_owned(), model.to_owned()]);
    }
    if !req.blinded
        && let Some(session) = req.session_id.as_deref().map(str::trim)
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
            apply_assistant_tools(acc, &event);
        }
        Some("user") => apply_user_tool_results(acc, &event),
        Some("result") => {
            acc.clear_tools();
            apply_result(acc, &event);
        }
        _ => {}
    }
}

fn apply_assistant_tools(acc: &mut TurnAccumulator, event: &Value) {
    let blocks = event
        .pointer("/message/content")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut started = false;
    for block in blocks {
        if block.get("type").and_then(Value::as_str) == Some("tool_use") {
            acc.tool_started(block.get("id").and_then(Value::as_str));
            started = true;
        }
    }
    if !started {
        acc.clear_tools();
    }
}

fn apply_user_tool_results(acc: &mut TurnAccumulator, event: &Value) {
    let blocks = event
        .pointer("/message/content")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    for block in blocks {
        if block.get("type").and_then(Value::as_str) == Some("tool_result") {
            acc.tool_finished(block.get("tool_use_id").and_then(Value::as_str));
        }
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
        acc.record_failure(if result.trim().is_empty() {
            subtype
        } else {
            result
        });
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
    run_turn_with_activity(req, timeout, cancel, &ActiveTurns::default()).await
}

pub(crate) async fn run_turn_with_activity(
    req: &TurnRequest,
    timeout: Duration,
    cancel: watch::Receiver<bool>,
    active: &ActiveTurns,
) -> Result<TurnOutcome, DriverError> {
    let (program, mut args) = split_command(req, DEFAULT_PROGRAM, &[])?;
    args.extend(build_args(req));
    run_cli_turn(req, &program, &args, apply_line, timeout, cancel, active).await
}
