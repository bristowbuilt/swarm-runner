use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::RwLock;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::adapters::config::default_hub_home;
use crate::adapters::drivers::{
    ActivityEvent, TurnAttachment, TurnOutcome, TurnRequest, looks_like_quota_error,
};
use crate::adapters::platform::background_tokio_command;
use crate::adapters::provider::ProviderError;
use crate::adapters::secrets::{apply_vault_env_tokio, redact_with_vault_secrets};
use crate::adapters::worktree_cache;
use crate::core::advisor::{AttachmentPromptMeta, format_attachment_context};
use crate::core::providers::Billing;

/// Headless `OpenAI` Codex CLI driver (`codex exec --json`).
/// Supports read-only vs workspace-write sandboxing, session resume (`codex exec resume`),
/// scoped board MCP injection via `-c mcp_servers.swarm.*`, attachment context propagation,
/// and live JSONL activity streaming.
#[derive(Debug, Default)]
pub struct CodexCliDriver {
    hub_home: RwLock<Option<PathBuf>>,
}

/// Structured data extracted from a single `codex exec --json` JSONL output line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodexParsedEvent {
    pub session_id: Option<String>,
    pub activity: Option<ActivityEvent>,
    pub text_delta: Option<String>,
    pub is_streaming_delta: bool,
    pub error_message: Option<String>,
    pub quota_exhausted: bool,
}

impl CodexCliDriver {
    pub fn with_hub_home(hub_home: PathBuf) -> Self {
        Self {
            hub_home: RwLock::new(Some(hub_home)),
        }
    }

    pub fn bind_hub_home(&self, hub_home: &Path) {
        if let Ok(mut guard) = self.hub_home.write() {
            if guard.is_none() {
                *guard = Some(hub_home.to_path_buf());
            }
        }
    }

    fn effective_hub_home(&self) -> PathBuf {
        self.hub_home
            .read()
            .ok()
            .and_then(|g| g.clone())
            .unwrap_or_else(default_hub_home)
    }

    pub async fn run_turn(&self, req: TurnRequest) -> Result<TurnOutcome, ProviderError> {
        let hub_home = self.effective_hub_home();
        let is_resume = active_resume_session_id(&req).is_some();
        let prompt = compose_codex_prompt(
            &req.system_prompt,
            &req.user_message,
            &req.attachments,
            is_resume,
        );

        let swarm_exe = if req.mcp_url.trim().is_empty() {
            None
        } else {
            let exe = std::env::current_exe().map_err(|err| ProviderError::SpawnFailed {
                member: req.member.to_string(),
                reason: format!("cannot locate swarm-runner binary for Codex MCP bridge: {err}"),
            })?;
            Some(exe)
        };

        let (program, prefix_args) = resolve_codex_binary(&req.acp_command);
        let exec_args = build_codex_exec_args(&req, swarm_exe.as_deref(), &prompt);

        let mut cmd = background_tokio_command(&program);
        cmd.args(prefix_args)
            .args(exec_args)
            .current_dir(&req.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        apply_vault_env_tokio(&mut cmd, &hub_home);
        strip_keys_for_subscription(&mut cmd, req.billing);
        worktree_cache::apply_build_cache_env_tokio(&mut cmd, None, &req.cwd);

        let mut child = cmd.spawn().map_err(|err| ProviderError::SpawnFailed {
            member: req.member.to_string(),
            reason: format!("failed to spawn `{program}`: {err}"),
        })?;

        let stdin = child.stdin.take().ok_or_else(|| ProviderError::Transport {
            member: req.member.to_string(),
            reason: "codex stdin pipe unavailable".to_owned(),
        })?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ProviderError::Transport {
                member: req.member.to_string(),
                reason: "codex stdout pipe unavailable".to_owned(),
            })?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| ProviderError::Transport {
                member: req.member.to_string(),
                reason: "codex stderr pipe unavailable".to_owned(),
            })?;

        let stdin_task = tokio::spawn(super::claude_cli::write_and_close_stdin(stdin, prompt));
        let stderr_task = tokio::spawn(read_all_lines(stderr));
        let stream = consume_codex_stream(
            stdout,
            active_resume_session_id(&req).map(ToOwned::to_owned),
            req.activity_tx.as_ref(),
        )
        .await;

        let status = child.wait().await.map_err(|err| ProviderError::Transport {
            member: req.member.to_string(),
            reason: format!("error awaiting codex process: {err}"),
        })?;
        let stdin_res = stdin_task.await.unwrap_or(Ok(()));
        let stderr_text = stderr_task.await.unwrap_or_default();

        finish_codex_turn(
            &req.member.to_string(),
            req.model,
            &hub_home,
            status,
            stdin_res,
            &stderr_text,
            stream,
        )
    }
}

fn finish_codex_turn(
    member_name: &str,
    model: String,
    hub_home: &Path,
    status: std::process::ExitStatus,
    stdin_res: std::io::Result<()>,
    stderr_text: &str,
    stream: CodexStreamResult,
) -> Result<TurnOutcome, ProviderError> {
    let transport_err = |reason: String| ProviderError::Transport {
        member: member_name.to_owned(),
        reason,
    };
    let failed_or_empty = !status.success() || stream.final_text.trim().is_empty();
    if failed_or_empty
        && (stream.quota_exhausted
            || looks_like_quota_error(stderr_text)
            || looks_like_quota_error(&stream.final_text))
    {
        return Err(ProviderError::QuotaExhausted {
            member: member_name.to_owned(),
            model,
        });
    }
    if let Some(err_msg) = stream.error_message
        && failed_or_empty
    {
        let scrubbed = redact_with_vault_secrets(hub_home, &err_msg);
        return Err(transport_err(format!("codex error: {scrubbed}")));
    }
    if !status.success() {
        let detail = if stderr_text.trim().is_empty() {
            stream.final_text.trim()
        } else {
            stderr_text.trim()
        };
        let scrubbed = redact_with_vault_secrets(hub_home, detail);
        return Err(transport_err(format!(
            "codex exited with {status}: {scrubbed}"
        )));
    }
    if let Err(err) = stdin_res {
        return Err(transport_err(format!(
            "failed writing prompt to codex stdin: {err}"
        )));
    }
    Ok(TurnOutcome {
        session_id: stream.session_id,
        final_text: stream.final_text.trim().to_owned(),
        quota_exhausted: false,
    })
}

/// A role on the subscription runs on the `ChatGPT` sign-in, never a saved `OpenAI` key. API key
/// and automatic keep the key, as before.
fn strip_keys_for_subscription(cmd: &mut Command, billing: Option<Billing>) {
    if billing == Some(Billing::Subscription) {
        cmd.env_remove("OPENAI_API_KEY").env_remove("CODEX_API_KEY");
    }
}

/// Resolves the Codex executable name and optional prefix arguments from `req.acp_command`.
/// Defaults to `("codex", [])` when no explicit override is configured.
pub fn resolve_codex_binary(acp_command: &[String]) -> (String, Vec<String>) {
    if let Some((first, rest)) = acp_command.split_first() {
        let trimmed = first.trim();
        if !trimmed.is_empty() {
            return (trimmed.to_owned(), rest.to_vec());
        }
    }
    ("codex".to_owned(), Vec::new())
}

fn active_resume_session_id(req: &TurnRequest) -> Option<&str> {
    if req.fork_session {
        return None;
    }
    req.resume_session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Composes the prompt passed to `codex exec`, prepending the system prompt on initial turns
/// and appending persisted attachment disk-path context via `format_attachment_context`.
pub fn compose_codex_prompt(
    system_prompt: &str,
    user_message: &str,
    attachments: &[TurnAttachment],
    is_resume: bool,
) -> String {
    let user_part = if attachments.is_empty() {
        user_message.to_owned()
    } else {
        let metas: Vec<AttachmentPromptMeta> = attachments
            .iter()
            .map(|att| AttachmentPromptMeta {
                filename: att.filename.clone(),
                mime_type: att.mime_type.clone(),
                size_bytes: att.size_bytes,
                abs_path: att.path.to_string_lossy().into_owned(),
            })
            .collect();
        let att_context = format_attachment_context(&metas);
        if user_message.trim().is_empty() {
            att_context
        } else {
            format!("{user_message}\n\n{att_context}")
        }
    };

    if is_resume || system_prompt.trim().is_empty() {
        user_part
    } else if user_part.trim().is_empty() {
        system_prompt.to_owned()
    } else {
        format!("{system_prompt}\n\n---\n\n{user_part}")
    }
}

/// Builds the full CLI argument vector for `codex exec --json` (or `codex exec resume --json`),
/// passing `-` as the prompt argument so the prompt payload is delivered over stdin with bounded
/// argv (avoiding Windows `os error 206` on long prompts).
pub fn build_codex_exec_args(
    req: &TurnRequest,
    swarm_runner_exe: Option<&Path>,
    _prompt: &str,
) -> Vec<String> {
    let resume_id = active_resume_session_id(req);
    let mut args = Vec::with_capacity(20);
    args.push("exec".to_owned());
    if resume_id.is_some() {
        args.push("resume".to_owned());
    }
    args.push("--json".to_owned());
    args.push("--skip-git-repo-check".to_owned());
    args.push("-C".to_owned());
    args.push(req.cwd.to_string_lossy().into_owned());
    args.push("--sandbox".to_owned());
    args.push(if req.read_only {
        "read-only".to_owned()
    } else {
        "workspace-write".to_owned()
    });
    args.push("-c".to_owned());
    args.push("approval_policy=\"never\"".to_owned());
    if let Some(effort) = req.reasoning_effort {
        args.push("-c".to_owned());
        args.push(format!(
            "model_reasoning_effort=\"{}\"",
            effort.codex_config_value()
        ));
    }
    let model = req.model.trim();
    if !model.is_empty() {
        args.push("--model".to_owned());
        args.push(model.to_owned());
    }
    let mcp_url = req.mcp_url.trim();
    if !mcp_url.is_empty() {
        let exe_str = swarm_runner_exe.map_or_else(
            || "swarm-runner".to_owned(),
            |p| p.to_string_lossy().into_owned(),
        );
        let cmd_toml =
            serde_json::to_string(&exe_str).unwrap_or_else(|_| "\"swarm-runner\"".to_owned());
        let bridge_args = [
            "mcp-stdio",
            "--url",
            mcp_url,
            "--token",
            req.mcp_token.as_str(),
        ];
        let args_toml = serde_json::to_string(&bridge_args).unwrap_or_else(|_| "[]".to_owned());
        args.push("-c".to_owned());
        args.push(format!("mcp_servers.swarm.command={cmd_toml}"));
        args.push("-c".to_owned());
        args.push(format!("mcp_servers.swarm.args={args_toml}"));
    }

    args.push("--".to_owned());
    if let Some(sid) = resume_id {
        args.push(sid.to_owned());
    }
    args.push("-".to_owned());
    args
}

/// Parses a single JSONL line from `codex exec --json` stdout into structured session,
/// activity, assistant text, and error/quota signals.
pub fn parse_codex_jsonl_line(line: &str) -> Option<CodexParsedEvent> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let val: Value = serde_json::from_str(trimmed).ok()?;
    let mut parsed = CodexParsedEvent {
        session_id: extract_codex_session_id(&val),
        ..Default::default()
    };
    let event_type = val.get("type").and_then(Value::as_str).unwrap_or("");

    match event_type {
        "item.started" | "item.updated" | "item.completed" => {
            if let Some(item) = val.get("item") {
                parse_codex_item_event(event_type, item, &mut parsed);
            }
        }
        "agent_message_delta" | "response.output_text.delta" => {
            if let Some(delta) = val.get("delta").and_then(Value::as_str) {
                if !delta.is_empty() {
                    parsed.text_delta = Some(delta.to_owned());
                    parsed.is_streaming_delta = true;
                    parsed.activity = Some(ActivityEvent {
                        kind: "text_delta".to_owned(),
                        summary: delta.to_owned(),
                    });
                }
            }
        }
        "turn.failed" | "error" => {
            let msg = extract_codex_error(&val).unwrap_or_else(|| "codex turn failed".to_owned());
            parsed.quota_exhausted = looks_like_quota_error(&msg);
            parsed.error_message = Some(msg);
        }
        _ => {}
    }

    if parsed.session_id.is_none()
        && parsed.activity.is_none()
        && parsed.text_delta.is_none()
        && parsed.error_message.is_none()
        && !parsed.quota_exhausted
    {
        None
    } else {
        Some(parsed)
    }
}

fn extract_codex_session_id(val: &Value) -> Option<String> {
    val.get("thread_id")
        .or_else(|| val.get("session_id"))
        .or_else(|| val.pointer("/thread/id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn extract_codex_error(val: &Value) -> Option<String> {
    val.pointer("/error/message")
        .or_else(|| val.get("message"))
        .or_else(|| val.get("error"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn extract_item_text(item: &Value) -> Option<String> {
    if let Some(text) = item.get("text").and_then(Value::as_str) {
        if !text.is_empty() {
            return Some(text.to_owned());
        }
    }
    if let Some(content) = item.get("content").and_then(Value::as_array) {
        let mut out = String::new();
        for block in content {
            if let Some(text) = block.get("text").and_then(Value::as_str) {
                out.push_str(text);
            }
        }
        if !out.is_empty() {
            return Some(out);
        }
    }
    None
}

fn parse_codex_item_event(event_type: &str, item: &Value, parsed: &mut CodexParsedEvent) {
    let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
    let default_status = match event_type {
        "item.started" => "running",
        "item.completed" => "completed",
        _ => "updating",
    };
    let status = item
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or(default_status);

    match item_type {
        "agent_message" | "message" => {
            if let Some(delta) = item.get("delta").and_then(Value::as_str) {
                if !delta.is_empty() {
                    parsed.text_delta = Some(delta.to_owned());
                    parsed.is_streaming_delta = true;
                    parsed.activity = Some(ActivityEvent {
                        kind: "text_delta".to_owned(),
                        summary: delta.to_owned(),
                    });
                    return;
                }
            }
            if event_type == "item.completed" {
                if let Some(text) = extract_item_text(item) {
                    let preview = preview_chars(&text, 80);
                    parsed.text_delta = Some(text);
                    parsed.is_streaming_delta = false;
                    if !preview.is_empty() {
                        parsed.activity = Some(ActivityEvent {
                            kind: "output".to_owned(),
                            summary: preview,
                        });
                    }
                }
            }
        }
        "reasoning" => {
            let summary = extract_item_text(item)
                .map(|t| preview_chars(&t, 80))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "reasoning...".to_owned());
            parsed.activity = Some(ActivityEvent {
                kind: "thinking".to_owned(),
                summary,
            });
        }
        "command_execution" => {
            let cmd = item
                .get("command")
                .and_then(Value::as_str)
                .map_or("command", str::trim);
            let cmd_label = preview_chars(cmd, 64);
            parsed.activity = Some(ActivityEvent {
                kind: "tool".to_owned(),
                summary: format!("{cmd_label} ({status})"),
            });
        }
        "mcp_tool_call" | "function_call" | "tool_call" => {
            let name = item
                .get("tool")
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("tool");
            parsed.activity = Some(ActivityEvent {
                kind: "tool".to_owned(),
                summary: format!("{name} ({status})"),
            });
        }
        "file_change" => {
            parsed.activity = Some(ActivityEvent {
                kind: "tool".to_owned(),
                summary: format!("file_change ({status})"),
            });
        }
        "error" => {
            if let Some(msg) = item
                .get("message")
                .or_else(|| item.get("text"))
                .and_then(Value::as_str)
            {
                parsed.quota_exhausted = looks_like_quota_error(msg);
                parsed.error_message = Some(msg.to_owned());
            }
        }
        _ => {}
    }
}

fn preview_chars(text: &str, max_chars: usize) -> String {
    text.trim().chars().take(max_chars).collect()
}

struct CodexStreamResult {
    session_id: Option<String>,
    final_text: String,
    error_message: Option<String>,
    quota_exhausted: bool,
}

async fn consume_codex_stream(
    stdout: tokio::process::ChildStdout,
    initial_session: Option<String>,
    activity_tx: Option<&mpsc::UnboundedSender<ActivityEvent>>,
) -> CodexStreamResult {
    let mut session_id = initial_session;
    let mut streamed_text = String::new();
    let mut completed_messages: Vec<String> = Vec::new();
    let mut error_message = None;
    let mut quota_exhausted = false;

    let mut lines = BufReader::new(stdout).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if let Some(ev) = parse_codex_jsonl_line(&line) {
            if let Some(sid) = ev.session_id {
                session_id = Some(sid);
            }
            if let Some(tx) = activity_tx {
                if let Some(act) = ev.activity {
                    let _ = tx.send(act);
                }
            }
            if let Some(text) = ev.text_delta {
                if ev.is_streaming_delta {
                    streamed_text.push_str(&text);
                } else {
                    completed_messages.push(text);
                }
            }
            if ev.quota_exhausted {
                quota_exhausted = true;
            }
            if let Some(err) = ev.error_message {
                error_message = Some(err);
            }
        }
    }

    let final_text = if completed_messages.is_empty() {
        streamed_text
    } else {
        completed_messages.join("\n\n")
    };

    CodexStreamResult {
        session_id,
        final_text,
        error_message,
        quota_exhausted,
    }
}

async fn read_all_lines(pipe: tokio::process::ChildStderr) -> String {
    let mut reader = BufReader::new(pipe).lines();
    let mut collected = String::new();
    while let Ok(Some(line)) = reader.next_line().await {
        if !collected.is_empty() {
            collected.push('\n');
        }
        collected.push_str(&line);
    }
    collected
}

#[cfg(test)]
#[path = "codex_cli_tests.rs"]
mod tests;
