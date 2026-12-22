//! Headless Codex driver: `codex exec --json` (or `codex exec resume <session_id> --json`), one
//! process per turn, JSONL events on stdout.

use std::time::Duration;

use serde_json::Value;
use swarm_core::ports::{TurnOutcome, TurnRequest};
use swarm_core::types::SandboxMode;
use tokio::sync::watch;

use crate::activity::ActiveTurns;
use crate::claude_cli::is_shell_denied;
use crate::error::DriverError;
use crate::mcp::{McpServer, load_mcp_servers};
use crate::stream::{TurnAccumulator, run_cli_turn, split_command};

/// Default executable.
pub const DEFAULT_PROGRAM: &str = "codex";

fn json_str(raw: &str) -> String {
    Value::String(raw.to_owned()).to_string()
}

/// `-c mcp_servers.<name>.*` overrides for each MCP server.
fn mcp_overrides(servers: &[McpServer]) -> Vec<String> {
    let mut out = Vec::new();
    for server in servers {
        let name = &server.name;
        let args: Vec<Value> = server.args.iter().cloned().map(Value::String).collect();
        out.extend([
            "-c".to_owned(),
            format!("mcp_servers.{name}.command={}", json_str(&server.command)),
            "-c".to_owned(),
            format!("mcp_servers.{name}.args={}", Value::Array(args)),
        ]);
        if !server.env.is_empty() {
            let pairs: Vec<String> = server
                .env
                .iter()
                .map(|(k, v)| format!("{} = {}", json_str(k), json_str(v)))
                .collect();
            out.extend([
                "-c".to_owned(),
                format!("mcp_servers.{name}.env={{ {} }}", pairs.join(", ")),
            ]);
        }
    }
    out
}

/// Arguments after the program and any `request.command` prefix. The prompt is not on argv:
/// the trailing `-` (after the resumed session id) makes codex read it from stdin.
pub fn build_args(req: &TurnRequest, mcp: &[McpServer]) -> Vec<String> {
    let blind = is_shell_denied(req);
    let resume = req
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !blind && !s.is_empty());
    let mut args = vec!["exec".to_owned()];
    // Codex cannot nest its own Seatbelt/Landlock sandbox inside ours, so under an enforced OS
    // sandbox it runs unsandboxed and ours does the confining.
    let codex_sandbox = if blind {
        "read-only"
    } else {
        match (req.sandbox.mode, req.sandbox.read_only) {
            (SandboxMode::Enforced, _) => "danger-full-access",
            (SandboxMode::Off, true) => "read-only",
            (SandboxMode::Off, false) => "workspace-write",
        }
    };
    args.extend(
        [
            "--json",
            "--skip-git-repo-check",
            "-C",
            &req.workspace_path,
            "--sandbox",
            codex_sandbox,
            "-c",
            "approval_policy=\"never\"",
        ]
        .map(str::to_owned),
    );
    let model = req.model.trim();
    if !model.is_empty() {
        args.extend(["--model".to_owned(), model.to_owned()]);
    }
    args.extend(mcp_overrides(mcp));
    // Keep the owner's Codex add-ons (config, plugins, hooks, ChatGPT connectors) out of agents;
    // login still loads from CODEX_HOME, and an owner `command` can add `-c` overrides.
    args.push("--ignore-user-config".to_owned());
    let mut disabled = vec!["apps", "plugins", "hooks"];
    if blind {
        // A read-only shell could still inspect history, so a judge gets none: it reads the
        // export through the member bridge's search tools and leaves no session behind.
        args.extend(
            [
                "--ephemeral",
                "-c",
                "web_search=\"disabled\"",
                "-c",
                "agents.enabled=false",
                "-c",
                "project_doc_max_bytes=0",
            ]
            .map(str::to_owned),
        );
        disabled.extend([
            "shell_tool",
            "unified_exec",
            "view_image",
            "image_generation",
        ]);
    }
    for feature in disabled {
        args.extend(["--disable".to_owned(), feature.to_owned()]);
    }
    // -C and --sandbox belong to exec, not the resume subcommand.
    if resume.is_some() {
        args.push("resume".to_owned());
    }
    args.push("--".to_owned());
    if let Some(session) = resume {
        args.push(session.to_owned());
    }
    args.push("-".to_owned());
    args
}

/// Feeds one `codex exec --json` line into `acc`.
pub fn apply_line(acc: &mut TurnAccumulator, line: &str) {
    let Ok(event) = serde_json::from_str::<Value>(line.trim()) else {
        return;
    };
    if let Some(sid) = event
        .get("thread_id")
        .or_else(|| event.get("session_id"))
        .or_else(|| event.pointer("/thread/id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        acc.session_id = Some(sid.to_owned());
    }
    match event.get("type").and_then(Value::as_str).unwrap_or("") {
        "item.started" => apply_item_started(acc, event.get("item").unwrap_or(&Value::Null)),
        "item.completed" => apply_item(acc, event.get("item").unwrap_or(&Value::Null)),
        "turn.completed" => {
            acc.clear_tools();
            acc.done = true;
            let num = |key: &str| {
                event
                    .pointer(&format!("/usage/{key}"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
            };
            let cached = num("cached_input_tokens");
            // OpenAI counts cached tokens inside input_tokens; keep them apart like Claude does.
            acc.usage.input_tokens = acc
                .usage
                .input_tokens
                .saturating_add(num("input_tokens").saturating_sub(cached));
            acc.usage.cache_read_tokens = acc.usage.cache_read_tokens.saturating_add(cached);
            acc.usage.output_tokens = acc.usage.output_tokens.saturating_add(num("output_tokens"));
        }
        // `error` events include recovered ones (`Reconnecting... 1/5`); `turn.failed` ends the
        // turn whatever text came before it.
        kind @ ("turn.failed" | "error") => {
            let message = event
                .pointer("/error/message")
                .or_else(|| event.get("message"))
                .or_else(|| event.get("error"))
                .and_then(Value::as_str)
                .unwrap_or("codex turn failed");
            if kind == "turn.failed" {
                acc.clear_tools();
                acc.record_failure(message);
            } else {
                acc.record_error(message);
            }
        }
        _ => {}
    }
}

fn is_codex_tool_item(kind: &str) -> bool {
    !kind.is_empty()
        && !matches!(
            kind,
            "reasoning" | "agent_message" | "assistant_message" | "message" | "error"
        )
}

fn apply_item_started(acc: &mut TurnAccumulator, item: &Value) {
    let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
    if is_codex_tool_item(kind) {
        acc.tool_started(item.get("id").and_then(Value::as_str));
    }
}

fn apply_item(acc: &mut TurnAccumulator, item: &Value) {
    let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
    if is_codex_tool_item(kind) {
        acc.tool_finished(item.get("id").and_then(Value::as_str));
    }
    match kind {
        "agent_message" | "assistant_message" | "message" => {
            acc.clear_tools();
            let text = item.get("text").and_then(Value::as_str).map_or_else(
                || {
                    item.get("content")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(|b| b.get("text").and_then(Value::as_str))
                        .collect()
                },
                str::to_owned,
            );
            if !text.trim().is_empty() {
                acc.text = text;
            }
        }
        "error" => {
            if let Some(message) = item
                .get("message")
                .or_else(|| item.get("text"))
                .and_then(Value::as_str)
            {
                acc.record_error(message);
            }
        }
        _ => {}
    }
}

/// Runs one Codex CLI turn.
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
    #[cfg(unix)]
    let (isolated, _home) = isolated_request(req)
        .map_err(|err| DriverError::SpawnFailed(format!("prepare Codex home: {err}")))?;
    #[cfg(unix)]
    let req = &isolated;
    let (program, mut args) = split_command(req, DEFAULT_PROGRAM, &[])?;
    args.extend(build_args(req, &load_mcp_servers(req)?));
    let mut outcome =
        run_cli_turn(req, &program, &args, apply_line, timeout, cancel, active).await?;
    if req.blinded {
        outcome.session_id = None;
    }
    Ok(outcome)
}

/// Gives the turn a throwaway `CODEX_HOME`: Codex needs writable databases and locks there even
/// for ephemeral turns, and agents must never write the owner's whole Codex home. Only the login
/// and its lock (writable, or a token refreshed mid-turn would be lost and sign the owner out) and, unless
/// blind, the session store (for `resume`) link back to the real one.
#[cfg(unix)]
fn isolated_request(req: &TurnRequest) -> std::io::Result<(TurnRequest, tempfile::TempDir)> {
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    let root = req
        .env
        .get("CODEX_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("CODEX_HOME").map(PathBuf::from))
        .filter(|p| p.is_absolute())
        .or_else(|| swarm_sandbox::platform::user_home_dir().map(|p| p.join(".codex")))
        .ok_or_else(|| std::io::Error::other("no Codex home"))?;
    let home = tempfile::Builder::new()
        .prefix("swarm-codex-")
        .tempdir_in(swarm_sandbox::platform::durable_temp_dir())?;
    let path = home.path().canonicalize()?;
    let mut writable = vec![path.clone()];
    if root.join("auth.json").is_file() {
        // Codex locks `auth.lock` while it refreshes, so parallel turns must share that too.
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(root.join("auth.lock"))?;
        for file in ["auth.json", "auth.lock"] {
            symlink(root.join(file), path.join(file))?;
            writable.push(root.join(file).canonicalize()?);
        }
    }
    if !req.blinded {
        let sessions = root.join("sessions");
        std::fs::create_dir_all(&sessions)?;
        symlink(&sessions, path.join("sessions"))?;
        writable.push(sessions.canonicalize()?);
    }
    let mut turn = req.clone();
    turn.sandbox
        .writable_session_dirs
        .extend(writable.iter().map(|p| p.to_string_lossy().into_owned()));
    turn.env
        .insert("CODEX_HOME".to_owned(), path.to_string_lossy().into_owned());
    Ok((turn, home))
}
