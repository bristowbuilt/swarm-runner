use std::fs;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use crate::adapters::config::default_hub_home;
use crate::adapters::drivers::{
    ActivityEvent, TurnAttachment, TurnOutcome, TurnRequest, looks_like_quota_error,
};
use crate::adapters::provider::ProviderError;
use crate::adapters::secrets::redact_with_vault_secrets;
use crate::core::advisor::{AttachmentPromptMeta, format_attachment_context};
use crate::core::types::MemberName;

#[path = "pi_pool.rs"]
mod pi_pool;

/// Headless Pi coding agent RPC driver (`pi --mode rpc` over stdio NDJSON).
/// Dynamically writes a self-contained ESM extension bridging the scoped HTTP MCP board
/// (`POST req.mcp_url` with `Bearer <req.mcp_token>`) into Pi's `pi.registerTool()` API,
/// enforces read-only tool gating (`--tools read,grep,find,ls`), and supports warm worker reuse.
#[derive(Debug, Default)]
pub struct PiRpcDriver {
    hub_home: RwLock<Option<PathBuf>>,
    pool: pi_pool::PiWorkerPool,
}

/// Structured data extracted from a single `pi --mode rpc` NDJSON stdout event.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PiParsedEvent {
    pub session_id: Option<String>,
    pub activity: Option<ActivityEvent>,
    pub text_delta: Option<String>,
    pub final_text: Option<String>,
    pub done: bool,
    pub error_message: Option<String>,
    pub quota_exhausted: bool,
    /// The request id a `response` line answers.
    pub response_id: Option<String>,
}

impl PiRpcDriver {
    pub fn with_hub_home(hub_home: PathBuf) -> Self {
        Self {
            hub_home: RwLock::new(Some(hub_home)),
            pool: pi_pool::PiWorkerPool::default(),
        }
    }

    pub fn bind_hub_home(&self, hub_home: &Path) {
        if let Ok(mut guard) = self.hub_home.write()
            && guard.is_none()
        {
            *guard = Some(hub_home.to_path_buf());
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
        self.pool.run_turn(req, &hub_home).await
    }

    pub async fn release_worker(&self, run_dir: &Path, member: &MemberName) {
        self.pool.release_worker(run_dir, member).await;
    }

    pub async fn shutdown_run(&self, run_dir: &Path) {
        self.pool.shutdown_run(run_dir).await;
    }
}

pub(super) async fn maybe_query_pi_session_id(
    stdin: &mut tokio::process::ChildStdin,
    lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    member: &crate::core::types::MemberName,
    stream: &mut PiStreamResult,
) {
    if stream.session_id.is_some() || stream.error_message.is_some() {
        return;
    }
    let state_cmd = json!({ "id": "state-1", "type": "get_state" });
    if send_pi_command(stdin, &state_cmd, member).await.is_err() {
        return;
    }
    if let Ok(Ok(Some(line))) =
        tokio::time::timeout(std::time::Duration::from_millis(400), lines.next_line()).await
    {
        if let Some(ev) = parse_pi_rpc_event(&line) {
            if ev.session_id.is_some() {
                stream.session_id = ev.session_id;
            }
        }
    }
}

/// Asks a freshly spawned pi process which session it opened, before the first prompt. Returns
/// `None` when pi does not answer within a short window, which callers treat as a new session.
pub(super) async fn probe_pi_session_id(
    stdin: &mut tokio::process::ChildStdin,
    lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    member: &crate::core::types::MemberName,
) -> Option<String> {
    let state_cmd = json!({ "id": "state-0", "type": "get_state" });
    send_pi_command(stdin, &state_cmd, member).await.ok()?;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let line = tokio::time::timeout_at(deadline, lines.next_line())
            .await
            .ok()?
            .ok()??;
        let Ok(val) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        if val.get("id").and_then(Value::as_str) == Some("state-0") {
            return extract_pi_session_id(&val);
        }
    }
}

pub(super) fn finish_pi_turn(
    stream: PiStreamResult,
    process_failed: bool,
    member: &crate::core::types::MemberName,
    model: String,
    stderr_text: &str,
    hub_home: &Path,
) -> Result<TurnOutcome, ProviderError> {
    let failed_or_empty = process_failed || stream.final_text.trim().is_empty();

    if failed_or_empty
        && (stream.quota_exhausted
            || looks_like_quota_error(stderr_text)
            || stream
                .error_message
                .as_deref()
                .is_some_and(looks_like_quota_error)
            || looks_like_quota_error(&stream.final_text))
    {
        return Err(ProviderError::QuotaExhausted {
            member: member.to_string(),
            model,
        });
    }

    if let Some(err_msg) = stream.error_message {
        if failed_or_empty {
            let scrubbed = redact_with_vault_secrets(hub_home, &err_msg);
            return Err(ProviderError::Transport {
                member: member.to_string(),
                reason: format!("pi rpc error: {scrubbed}"),
            });
        }
    }

    if process_failed {
        let detail = if stderr_text.trim().is_empty() {
            stream.final_text.trim()
        } else {
            stderr_text.trim()
        };
        let scrubbed = redact_with_vault_secrets(hub_home, detail);
        return Err(ProviderError::Transport {
            member: member.to_string(),
            reason: format!("pi rpc process failed: {scrubbed}"),
        });
    }

    if stream.final_text.trim().is_empty() && !stderr_text.trim().is_empty() {
        let scrubbed = redact_with_vault_secrets(hub_home, stderr_text.trim());
        return Err(ProviderError::Transport {
            member: member.to_string(),
            reason: format!("pi rpc produced no output (stderr: {scrubbed})"),
        });
    }

    Ok(TurnOutcome {
        session_id: stream.session_id,
        final_text: stream.final_text.trim().to_owned(),
        quota_exhausted: false,
    })
}

/// Resolves the Pi executable and any extra prefix arguments from `req.acp_command`,
/// stripping redundant `--mode rpc` pairs so `build_pi_rpc_args` stays canonical.
pub fn resolve_pi_binary(acp_command: &[String]) -> (String, Vec<String>) {
    let Some((first, rest)) = acp_command.split_first() else {
        return ("pi".to_owned(), Vec::new());
    };
    let trimmed = first.trim();
    if trimmed.is_empty() {
        return ("pi".to_owned(), Vec::new());
    }
    let mut extra = Vec::new();
    let mut idx = 0;
    while idx < rest.len() {
        if rest[idx] == "--mode" && rest.get(idx + 1).is_some_and(|v| v == "rpc") {
            idx += 2;
            continue;
        }
        extra.push(rest[idx].clone());
        idx += 1;
    }
    (trimmed.to_owned(), extra)
}

pub(super) fn active_resume_session_id(req: &TurnRequest) -> Option<&str> {
    if req.fork_session {
        return None;
    }
    req.resume_session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Splits an optional `provider/model` identifier into `(provider, model)`.
/// Plain model names without `/` return `(None, Some(model))`.
pub fn split_pi_provider_model(raw_model: &str) -> (Option<String>, Option<String>) {
    let trimmed = raw_model.trim();
    if trimmed.is_empty() {
        return (None, None);
    }
    if let Some((provider, model)) = trimmed.split_once('/') {
        let p = provider.trim();
        let m = model.trim();
        match (p.is_empty(), m.is_empty()) {
            (false, false) => (Some(p.to_owned()), Some(m.to_owned())),
            (true, false) => (None, Some(m.to_owned())),
            (false, true) => (Some(p.to_owned()), None),
            (true, true) => (None, None),
        }
    } else {
        (None, Some(trimmed.to_owned()))
    }
}

/// Renders a self-contained ESM Pi extension (`swarm-board-ext.mjs`) that discovers and
/// exposes the scoped MCP server tools (`tools/list` + `tools/call`) over HTTP JSON-RPC
/// authenticated with `Authorization: Bearer <mcp_token>`.
pub fn render_pi_mcp_extension(mcp_url: &str, mcp_token: &str) -> String {
    let url_json = serde_json::to_string(mcp_url).unwrap_or_else(|_| "\"\"".to_owned());
    let token_json = serde_json::to_string(mcp_token).unwrap_or_else(|_| "\"\"".to_owned());
    format!(
        r#"// Auto-generated by swarm-runner: scoped HTTP JSON-RPC MCP bridge for Pi RPC.
const MCP_URL = {url_json};
const MCP_TOKEN = {token_json};

const FALLBACK_TOOLS = [
  {{ name: "swarm", description: "Manage swarm lifecycle and workers", inputSchema: {{ type: "object", properties: {{ action: {{ type: "string" }} }}, required: ["action"] }} }},
  {{ name: "post_message", description: "Post a message to the swarm board", inputSchema: {{ type: "object", properties: {{ channel: {{ type: "string" }}, text: {{ type: "string" }} }}, required: ["text"] }} }},
  {{ name: "read_board", description: "Read posts from the swarm board", inputSchema: {{ type: "object", properties: {{ since: {{ type: "number" }}, channel: {{ type: "string" }}, limit: {{ type: "number" }}, status: {{ type: "boolean" }} }} }} }},
  {{ name: "swarm_wait", description: "Wait for a matching board post", inputSchema: {{ type: "object", properties: {{ since: {{ type: "number" }}, mentions_only: {{ type: "boolean" }}, timeout_ms: {{ type: "number" }} }}, required: ["since"] }} }},
  {{ name: "pdd", description: "Proof-Driven Development spec lifecycle tracker", inputSchema: {{ type: "object", properties: {{ action: {{ type: "string" }} }}, required: ["action"] }} }},
  {{ name: "verify", description: "Inspect verification obligations and record spec tests, blast-radius proofs, and QA sign-offs", inputSchema: {{ type: "object", properties: {{ action: {{ type: "string" }} }}, required: ["action"] }} }},
  {{ name: "run_check", description: "Run native static checks and active jigs", inputSchema: {{ type: "object", properties: {{ base_sha: {{ type: "string" }}, run_jigs: {{ type: "boolean" }} }} }} }},
  {{ name: "write_notes", description: "Write (replacing) your notes file and post where it is", inputSchema: {{ type: "object", properties: {{ text: {{ type: "string" }} }}, required: ["text"] }} }}
];

let nextRpcId = 0;

async function mcpRpc(method, params = {{}}) {{
  const id = ++nextRpcId;
  const resp = await fetch(MCP_URL, {{
    method: "POST",
    headers: {{
      "content-type": "application/json",
      "authorization": `Bearer ${{MCP_TOKEN}}`
    }},
    body: JSON.stringify({{ jsonrpc: "2.0", id, method, params }})
  }});
  if (!resp.ok) {{
    throw new Error(`MCP HTTP ${{resp.status}} ${{resp.statusText}}`);
  }}
  const payload = await resp.json();
  if (payload && payload.error) {{
    const msg = payload.error.message || JSON.stringify(payload.error);
    throw new Error(`MCP RPC error: ${{msg}}`);
  }}
  return payload ? payload.result : {{}};
}}

function registerMcpTool(pi, tool) {{
  const schema = tool.inputSchema && typeof tool.inputSchema === "object"
    ? tool.inputSchema
    : {{ type: "object", properties: {{}} }};
  pi.registerTool({{
    name: tool.name,
    label: tool.name,
    description: tool.description || tool.name,
    parameters: schema,
    async execute(firstArg, secondArg) {{
      const args = (typeof firstArg === "string" ? secondArg : firstArg) ?? {{}};
      const result = await mcpRpc("tools/call", {{ name: tool.name, arguments: args }});
      const content = Array.isArray(result && result.content)
        ? result.content
        : [{{ type: "text", text: JSON.stringify(result ?? {{}}) }}];
      return {{
        content,
        details: result ?? {{}},
        isError: Boolean(result && result.isError)
      }};
    }}
  }});
}}

export default async function swarmBoardExtension(pi) {{
  let tools = FALLBACK_TOOLS;
  try {{
    const listed = await mcpRpc("tools/list", {{}});
    if (listed && Array.isArray(listed.tools) && listed.tools.length > 0) {{
      tools = listed.tools;
    }}
  }} catch (_err) {{
    // Fall back to core swarm board tool descriptors if startup discovery fails.
  }}
  for (const tool of tools) {{
    if (tool && typeof tool.name === "string" && tool.name.length > 0) {{
      registerMcpTool(pi, tool);
    }}
  }}
}}
"#
    )
}

/// Persists a per-member Pi MCP extension under `<run_dir>/mcp/<member>/swarm-board-ext.mjs`
/// so concurrent workers never collide on scoped bearer tokens.
pub fn write_pi_mcp_extension(
    run_dir: &Path,
    member: &crate::core::types::MemberName,
    mcp_url: &str,
    mcp_token: &str,
) -> std::io::Result<PathBuf> {
    let dir = run_dir.join("mcp").join(member.as_str());
    fs::create_dir_all(&dir)?;
    let abs_dir = crate::adapters::platform::canonicalize(&dir)?;
    let path = abs_dir.join("swarm-board-ext.mjs");
    fs::write(&path, render_pi_mcp_extension(mcp_url, mcp_token))?;
    Ok(path)
}

/// Composes the prompt sent over Pi RPC `prompt` command, prepending system instructions on
/// initial turns and appending persisted attachment disk-path context via `format_attachment_context`.
pub fn compose_pi_prompt(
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

/// Builds the CLI argument vector for `pi --mode rpc`.
///
/// A read-only turn gets `--tools read,grep,find,ls`. A scout and a blind council member
/// ([`crate::core::council::is_blind_council_member`] of `req.member`) also get
/// `--no-extensions`, so no discovered extension can add a tool; the explicit `-e` board bridge
/// still loads.
///
/// Slice A outline: only scouts get `--no-extensions` until implemented.
pub fn build_pi_rpc_args(req: &TurnRequest, extension_path: Option<&Path>) -> Vec<String> {
    let mut args = vec!["--mode".to_owned(), "rpc".to_owned()];

    let (provider, model) = split_pi_provider_model(&req.model);
    if let Some(p) = provider {
        args.push("--provider".to_owned());
        args.push(p);
    }
    if let Some(m) = model {
        args.push("--model".to_owned());
        args.push(m);
    }
    if let Some(effort) = req.reasoning_effort {
        args.push("--thinking".to_owned());
        args.push(effort.pi_thinking_value().to_owned());
    }

    if req.read_only {
        args.push("--tools".to_owned());
        args.push("read,grep,find,ls".to_owned());
    }
    if req.role == crate::core::types::RoleId::Scout {
        // No discovered extensions, so none can add tools; the explicit `-e` board bridge still loads.
        args.push("--no-extensions".to_owned());
    }

    if let Some(sid) = active_resume_session_id(req) {
        args.push("--session".to_owned());
        args.push(sid.to_owned());
    } else if req.mcp_url.trim().is_empty() {
        args.push("--no-session".to_owned());
    }

    if let Some(ext) = extension_path {
        args.push("-e".to_owned());
        args.push(ext.to_string_lossy().into_owned());
    }

    args
}

/// Parses a single NDJSON stdout line from `pi --mode rpc` into structured session,
/// activity, assistant text, completion, and error/quota signals.
pub fn parse_pi_rpc_event(line: &str) -> Option<PiParsedEvent> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let val: Value = serde_json::from_str(trimmed).ok()?;
    let mut parsed = PiParsedEvent {
        session_id: extract_pi_session_id(&val),
        ..Default::default()
    };
    let event_type = val.get("type").and_then(Value::as_str).unwrap_or("");

    match event_type {
        "response" => {
            parsed.response_id = val.get("id").and_then(Value::as_str).map(ToOwned::to_owned);
            if val.get("success").and_then(Value::as_bool) == Some(false) {
                let msg = val
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("pi rpc command failed")
                    .to_owned();
                parsed.quota_exhausted = looks_like_quota_error(&msg);
                parsed.error_message = Some(msg);
                parsed.done = true;
            }
        }
        "message_update" => {
            if let Some(inner) = val.get("assistantMessageEvent") {
                parse_pi_assistant_message_event(inner, &mut parsed);
            }
        }
        "tool_execution_start" | "tool_execution_update" | "tool_execution_end" => {
            let tool_name = val
                .get("toolName")
                .or_else(|| val.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("tool");
            let status = match event_type {
                "tool_execution_start" => "running",
                "tool_execution_end" => "completed",
                _ => "updating",
            };
            parsed.activity = Some(ActivityEvent {
                kind: "tool".to_owned(),
                summary: format!("{tool_name} ({status})"),
            });
        }
        "message_end" => {
            if let Some(message) = val.get("message") {
                extract_pi_message_outcome(message, &mut parsed);
            }
        }
        "turn_end" => {
            if let Some(message) = val.get("message") {
                extract_pi_message_outcome(message, &mut parsed);
            }
            if parsed.error_message.is_some() || is_terminal_turn_end(&val) {
                parsed.done = true;
            }
        }
        "agent_end" | "agent_settled" => {
            if let Some(messages) = val.get("messages").and_then(Value::as_array) {
                for msg in messages.iter().rev() {
                    if msg.get("role").and_then(Value::as_str) == Some("assistant") {
                        extract_pi_message_outcome(msg, &mut parsed);
                        break;
                    }
                }
            }
            parsed.done = true;
        }
        "error" => {
            let msg = val
                .get("message")
                .or_else(|| val.get("error"))
                .and_then(Value::as_str)
                .unwrap_or("pi rpc error")
                .to_owned();
            parsed.quota_exhausted = looks_like_quota_error(&msg);
            parsed.error_message = Some(msg);
            parsed.done = true;
        }
        _ => {}
    }

    if parsed.session_id.is_none()
        && parsed.activity.is_none()
        && parsed.text_delta.is_none()
        && parsed.final_text.is_none()
        && !parsed.done
        && parsed.error_message.is_none()
        && !parsed.quota_exhausted
    {
        None
    } else {
        Some(parsed)
    }
}

fn extract_pi_session_id(val: &Value) -> Option<String> {
    val.get("sessionId")
        .or_else(|| val.get("session_id"))
        .or_else(|| val.get("sessionFile"))
        .or_else(|| val.pointer("/data/sessionId"))
        .or_else(|| val.pointer("/data/session_id"))
        .or_else(|| val.pointer("/data/sessionFile"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn parse_pi_assistant_message_event(inner: &Value, parsed: &mut PiParsedEvent) {
    let kind = inner.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "text_delta" => {
            if let Some(delta) = inner.get("delta").and_then(Value::as_str) {
                if !delta.is_empty() {
                    parsed.text_delta = Some(delta.to_owned());
                    parsed.activity = Some(ActivityEvent {
                        kind: "text_delta".to_owned(),
                        summary: delta.to_owned(),
                    });
                }
            }
        }
        "thinking_start" | "thinking_delta" => {
            parsed.activity = Some(ActivityEvent {
                kind: "thinking".to_owned(),
                summary: "reasoning...".to_owned(),
            });
        }
        "toolcall_start" | "toolcall_end" => {
            let name = inner
                .pointer("/toolCall/name")
                .or_else(|| inner.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("tool");
            let status = if kind == "toolcall_start" {
                "running"
            } else {
                "ready"
            };
            parsed.activity = Some(ActivityEvent {
                kind: "tool".to_owned(),
                summary: format!("{name} ({status})"),
            });
        }
        "error" => {
            let msg = inner
                .pointer("/error/errorMessage")
                .or_else(|| inner.get("reason"))
                .or_else(|| inner.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("pi assistant error")
                .to_owned();
            parsed.quota_exhausted = looks_like_quota_error(&msg);
            parsed.error_message = Some(msg);
            parsed.done = true;
        }
        _ => {}
    }
}

fn extract_pi_message_outcome(message: &Value, parsed: &mut PiParsedEvent) {
    if let Some(err_msg) = message
        .get("errorMessage")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parsed.quota_exhausted = looks_like_quota_error(err_msg);
        parsed.error_message = Some(err_msg.to_owned());
    }
    if message.get("role").and_then(Value::as_str) == Some("assistant") {
        if let Some(text) = extract_assistant_content_text(message) {
            parsed.final_text = Some(text);
        }
    }
}

fn extract_assistant_content_text(message: &Value) -> Option<String> {
    if let Some(text) = message.get("content").and_then(Value::as_str) {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    let blocks = message.get("content").and_then(Value::as_array)?;
    let mut out = String::new();
    for block in blocks {
        if block.get("type").and_then(Value::as_str) == Some("text") {
            if let Some(text) = block.get("text").and_then(Value::as_str) {
                out.push_str(text);
            }
        }
    }
    if out.trim().is_empty() {
        None
    } else {
        Some(out)
    }
}

fn is_terminal_turn_end(val: &Value) -> bool {
    let has_tool_results = val
        .get("toolResults")
        .and_then(Value::as_array)
        .is_some_and(|arr| !arr.is_empty());
    if has_tool_results {
        return false;
    }
    let stop_reason = val.pointer("/message/stopReason").and_then(Value::as_str);
    if matches!(stop_reason, Some("toolUse" | "tool_use")) {
        return false;
    }
    let has_tool_call_block = val
        .pointer("/message/content")
        .and_then(Value::as_array)
        .is_some_and(|blocks| {
            blocks.iter().any(|b| {
                matches!(
                    b.get("type").and_then(Value::as_str),
                    Some("toolCall" | "tool_use")
                )
            })
        });
    !has_tool_call_block
}

pub(super) async fn send_pi_command(
    stdin: &mut tokio::process::ChildStdin,
    payload: &Value,
    member: &crate::core::types::MemberName,
) -> Result<(), ProviderError> {
    let encoded = serde_json::to_string(payload).map_err(|err| ProviderError::Transport {
        member: member.to_string(),
        reason: err.to_string(),
    })?;
    stdin
        .write_all(format!("{encoded}\n").as_bytes())
        .await
        .map_err(|err| ProviderError::Transport {
            member: member.to_string(),
            reason: err.to_string(),
        })?;
    stdin.flush().await.map_err(|err| ProviderError::Transport {
        member: member.to_string(),
        reason: err.to_string(),
    })
}

pub(super) struct PiStreamResult {
    pub(super) session_id: Option<String>,
    pub(super) final_text: String,
    pub(super) error_message: Option<String>,
    pub(super) quota_exhausted: bool,
    pub(super) completed: bool,
}

/// Reads one prompt turn. Only the response to `prompt_id` can end it: a late answer to an
/// earlier `get_state` probe still updates the session id but never fails or ends the turn.
pub(super) async fn consume_pi_stream(
    lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    prompt_id: &str,
    initial_session: Option<String>,
    activity_tx: Option<&mpsc::UnboundedSender<ActivityEvent>>,
) -> PiStreamResult {
    let mut session_id = initial_session;
    let mut streamed_text = String::new();
    let mut last_final_text: Option<String> = None;
    let mut error_message = None;
    let mut quota_exhausted = false;
    let mut completed = false;

    while let Ok(Some(line)) = lines.next_line().await {
        if let Some(ev) = parse_pi_rpc_event(&line) {
            if let Some(sid) = ev.session_id {
                session_id = Some(sid);
            }
            if ev.response_id.as_deref().is_some_and(|id| id != prompt_id) {
                continue;
            }
            if let Some(tx) = activity_tx {
                if let Some(act) = ev.activity {
                    let _ = tx.send(act);
                }
            }
            if let Some(delta) = ev.text_delta {
                streamed_text.push_str(&delta);
                if ev.error_message.is_none() {
                    error_message = None;
                    quota_exhausted = false;
                }
            }
            if let Some(text) = ev.final_text {
                last_final_text = Some(text);
                if ev.error_message.is_none() {
                    error_message = None;
                    quota_exhausted = false;
                }
            }
            if ev.quota_exhausted {
                quota_exhausted = true;
            }
            if let Some(err) = ev.error_message {
                error_message = Some(err);
            }
            if ev.done {
                completed = true;
                break;
            }
        }
    }

    let final_text = if streamed_text.trim().is_empty() {
        last_final_text.unwrap_or_default()
    } else {
        streamed_text
    };

    PiStreamResult {
        session_id,
        final_text,
        error_message,
        quota_exhausted,
        completed,
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{
        build_pi_rpc_args, compose_pi_prompt, parse_pi_rpc_event, render_pi_mcp_extension,
        resolve_pi_binary, split_pi_provider_model,
    };
    use crate::adapters::drivers::{ActivityEvent, TurnAttachment, TurnRequest};
    use crate::core::types::{MemberName, RoleId};

    fn sample_req() -> TurnRequest {
        TurnRequest {
            member: MemberName::coordinator(),
            role: RoleId::Coordinator,
            driver: "pi".to_owned(),
            model: "anthropic/claude-sonnet-4".to_owned(),
            acp_command: Vec::new(),
            billing: None,
            cwd: PathBuf::from("/tmp/repo"),
            run_dir: PathBuf::from("/tmp/run"),
            system_prompt: "You are an advisor.".to_owned(),
            user_message: "Summarize src/lib.rs".to_owned(),
            attachments: Vec::new(),
            mcp_url: "http://127.0.0.1:9100/mcp".to_owned(),
            mcp_token: "tok-pi-123".to_owned(),
            resume_session_id: None,
            fork_session: false,
            read_only: false,
            keep_warm: false,
            reasoning_effort: None,
            activity_tx: None,
        }
    }

    #[test]
    fn render_pi_mcp_extension_escapes_url_and_token_safely() {
        let url = "http://127.0.0.1:9100/mcp?x=\"quoted\"&y=a\\b";
        let token = "tok\"with\\quotes\nand-newline";
        let rendered = render_pi_mcp_extension(url, token);

        assert!(
            rendered.contains(
                "const MCP_URL = \"http://127.0.0.1:9100/mcp?x=\\\"quoted\\\"&y=a\\\\b\";"
            )
        );
        assert!(rendered.contains("const MCP_TOKEN = \"tok\\\"with\\\\quotes\\nand-newline\";"));
        assert!(rendered.contains("Authorization") || rendered.contains("authorization"));
        assert!(rendered.contains("Bearer ${MCP_TOKEN}"));
        assert!(rendered.contains("tools/list"));
        assert!(rendered.contains("tools/call"));
        assert!(rendered.contains("pi.registerTool"));
    }

    #[test]
    fn scout_turn_skips_discovered_extensions_but_keeps_the_board_bridge() {
        let mut req = sample_req();
        req.read_only = true;
        let ext = Path::new("/tmp/ext.mjs");
        assert!(!build_pi_rpc_args(&req, Some(ext)).contains(&"--no-extensions".to_owned()));
        req.role = RoleId::Scout;
        let args = build_pi_rpc_args(&req, Some(ext));
        assert!(args.contains(&"--no-extensions".to_owned()));
        assert!(args.windows(2).any(|w| w == ["-e", "/tmp/ext.mjs"]));
        assert!(render_pi_mcp_extension("http://x", "t").contains("name: \"write_notes\""));
    }

    #[test]
    fn build_pi_rpc_args_covers_provider_model_read_only_resume_and_extension() {
        let mut req = sample_req();
        req.read_only = true;
        let ext = Path::new("/tmp/run/mcp/coordinator/swarm-board-ext.mjs");
        let ro_args = build_pi_rpc_args(&req, Some(ext));

        assert_eq!(ro_args[0], "--mode");
        assert_eq!(ro_args[1], "rpc");
        assert!(ro_args.windows(2).any(|w| w == ["--provider", "anthropic"]));
        assert!(
            ro_args
                .windows(2)
                .any(|w| w == ["--model", "claude-sonnet-4"])
        );
        assert!(
            ro_args
                .windows(2)
                .any(|w| w == ["--tools", "read,grep,find,ls"])
        );
        assert!(
            ro_args
                .windows(2)
                .any(|w| w == ["-e", "/tmp/run/mcp/coordinator/swarm-board-ext.mjs"])
        );
        assert!(!ro_args.contains(&"--no-session".to_owned()));

        req.read_only = false;
        req.model = "gpt-5".to_owned();
        req.resume_session_id = Some("sess-pi-42".to_owned());
        let rw_args = build_pi_rpc_args(&req, None);
        assert!(!rw_args.contains(&"--tools".to_owned()));
        assert!(!rw_args.contains(&"--provider".to_owned()));
        assert!(rw_args.windows(2).any(|w| w == ["--model", "gpt-5"]));
        assert!(rw_args.windows(2).any(|w| w == ["--session", "sess-pi-42"]));
        assert!(!rw_args.contains(&"-e".to_owned()));

        // Smoke test with empty mcp_url and no resume uses --no-session.
        req.resume_session_id = None;
        req.mcp_url.clear();
        let smoke_args = build_pi_rpc_args(&req, None);
        assert!(smoke_args.contains(&"--no-session".to_owned()));
    }

    #[test]
    fn split_pi_provider_model_and_resolve_binary_handle_edge_cases() {
        assert_eq!(
            split_pi_provider_model("openai/gpt-5"),
            (Some("openai".to_owned()), Some("gpt-5".to_owned()))
        );
        assert_eq!(
            split_pi_provider_model("claude-opus-4"),
            (None, Some("claude-opus-4".to_owned()))
        );
        assert_eq!(split_pi_provider_model("   "), (None, None));

        assert_eq!(resolve_pi_binary(&[]), ("pi".to_owned(), Vec::new()));
        assert_eq!(
            resolve_pi_binary(&[
                "pi".to_owned(),
                "--mode".to_owned(),
                "rpc".to_owned(),
                "--thinking".to_owned(),
                "low".to_owned()
            ]),
            (
                "pi".to_owned(),
                vec!["--thinking".to_owned(), "low".to_owned()]
            )
        );
    }

    #[test]
    fn compose_pi_prompt_includes_attachments_and_respects_resume() {
        let att = TurnAttachment {
            filename: "mock.webp".to_owned(),
            mime_type: "image/webp".to_owned(),
            path: PathBuf::from("/tmp/mock.webp"),
            size_bytes: 512,
        };
        let initial = compose_pi_prompt("Rules", "Review image", std::slice::from_ref(&att), false);
        assert!(initial.contains("Rules"));
        assert!(initial.contains("Review image"));
        assert!(initial.contains("mock.webp"));
        assert!(initial.contains("/tmp/mock.webp"));

        let resumed = compose_pi_prompt("Rules", "Next question", &[att], true);
        assert!(!resumed.contains("Rules"));
        assert!(resumed.contains("Next question"));
        assert!(resumed.contains("mock.webp"));
    }

    #[test]
    fn parse_pi_rpc_event_handles_deltas_tools_sessions_completion_and_quota() {
        let delta = parse_pi_rpc_event(
            r#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"Hello Pi"}}"#,
        );
        assert_eq!(
            delta.as_ref().and_then(|e| e.text_delta.as_deref()),
            Some("Hello Pi")
        );
        assert_eq!(
            delta.and_then(|e| e.activity),
            Some(ActivityEvent {
                kind: "text_delta".to_owned(),
                summary: "Hello Pi".to_owned(),
            })
        );

        let tool = parse_pi_rpc_event(r#"{"type":"tool_execution_start","toolName":"read_board"}"#);
        assert_eq!(
            tool.and_then(|e| e.activity),
            Some(ActivityEvent {
                kind: "tool".to_owned(),
                summary: "read_board (running)".to_owned(),
            })
        );

        let state = parse_pi_rpc_event(
            r#"{"id":"state-1","type":"response","command":"get_state","success":true,"data":{"sessionId":"pi-sess-99"}}"#,
        );
        assert_eq!(
            state.as_ref().and_then(|e| e.session_id.as_deref()),
            Some("pi-sess-99")
        );

        // Mid-loop turn_end with toolResults must NOT mark done.
        let mid_turn = parse_pi_rpc_event(
            r#"{"type":"turn_end","message":{"role":"assistant","stopReason":"toolUse"},"toolResults":[{"toolName":"read"}]}"#,
        );
        assert_eq!(mid_turn.as_ref().map(|e| e.done), None);

        // Terminal turn_end without tool calls marks done and captures assistant text.
        let final_turn = parse_pi_rpc_event(
            r#"{"type":"turn_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"Done!"}]},"toolResults":[]}"#,
        );
        assert_eq!(final_turn.as_ref().map(|e| e.done), Some(true));
        assert_eq!(
            final_turn.as_ref().and_then(|e| e.final_text.as_deref()),
            Some("Done!")
        );

        // agent_end marks done and captures final assistant message.
        let end = parse_pi_rpc_event(
            r#"{"type":"agent_end","messages":[{"role":"user","content":"hi"},{"role":"assistant","content":[{"type":"text","text":"Final answer"}]}]}"#,
        );
        assert_eq!(end.as_ref().map(|e| e.done), Some(true));
        assert_eq!(
            end.as_ref().and_then(|e| e.final_text.as_deref()),
            Some("Final answer")
        );

        // Quota exhaustion via response error.
        let quota = parse_pi_rpc_event(
            r#"{"id":"prompt-1","type":"response","command":"prompt","success":false,"error":"Error 429: credit balance exhausted"}"#,
        );
        assert_eq!(quota.as_ref().map(|e| e.quota_exhausted), Some(true));
        assert_eq!(quota.as_ref().map(|e| e.done), Some(true));

        assert_eq!(parse_pi_rpc_event("not-json"), None);
        assert_eq!(parse_pi_rpc_event(""), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pi_run_turn_writes_extension_and_streams_ndjson_rpc() {
        use super::PiRpcDriver;

        let tmp_res = tempfile::TempDir::new();
        assert!(tmp_res.is_ok(), "failed to create TempDir: {tmp_res:?}");
        let Ok(tmp) = tmp_res else {
            return;
        };
        let script = r#"
IFS= read -r first_cmd
printf '{"id":"prompt-1","type":"response","command":"prompt","success":true,"data":{"sessionId":"pi-sess-55"}}\n'
printf '{"type":"tool_execution_start","toolName":"read_board"}\n'
printf '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"Pi "}}\n'
printf '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"ready!"}}\n'
printf '{"type":"agent_end","messages":[]}\n'
"#;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut req = sample_req();
        req.cwd = tmp.path().to_path_buf();
        req.run_dir = tmp.path().to_path_buf();
        req.acp_command = vec!["sh".to_owned(), "-c".to_owned(), script.to_owned()];
        req.activity_tx = Some(tx);

        let outcome = PiRpcDriver::with_hub_home(tmp.path().join("hub"))
            .run_turn(req)
            .await;
        assert!(outcome.is_ok(), "pi mock turn failed: {outcome:?}");
        if let Ok(ok) = outcome {
            assert_eq!(ok.session_id.as_deref(), Some("pi-sess-55"));
            assert_eq!(ok.final_text, "Pi ready!");
        }

        let ext_file = tmp.path().join("mcp/coordinator/swarm-board-ext.mjs");
        assert!(
            ext_file.is_file(),
            "expected Pi MCP extension file at {}",
            ext_file.display()
        );

        let mut seen_tool = false;
        while let Ok(ev) = rx.try_recv() {
            if ev.kind == "tool" && ev.summary.contains("read_board") {
                seen_tool = true;
            }
        }
        assert!(seen_tool, "expected live tool ActivityEvent from pi NDJSON");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pi_run_turn_ignores_stderr_429_and_recovers_from_midstream_error_on_exit_zero() {
        use super::PiRpcDriver;
        use crate::adapters::provider::ProviderError;

        let tmp_res = tempfile::TempDir::new();
        assert!(tmp_res.is_ok(), "failed to create TempDir: {tmp_res:?}");
        let Ok(tmp) = tmp_res else {
            return;
        };

        // Exit 0 + stderr containing "429" + mid-stream transient error + recovered text -> Ok!
        let ok_script = r#"
IFS= read -r first_cmd
printf 'trace-id=42900 transient retry\n' >&2
printf '{"id":"prompt-1","type":"response","command":"prompt","success":true,"data":{"sessionId":"pi-sess-429"}}\n'
printf '{"type":"message_end","message":{"role":"assistant","errorMessage":"HTTP 429 retrying"}}\n'
printf '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"Recovered Pi answer."}}\n'
printf '{"type":"agent_end","messages":[]}\n'
"#;
        let mut req = sample_req();
        req.cwd = tmp.path().to_path_buf();
        req.run_dir = tmp.path().to_path_buf();
        req.mcp_url.clear();
        req.acp_command = vec!["sh".to_owned(), "-c".to_owned(), ok_script.to_owned()];

        let outcome = PiRpcDriver::with_hub_home(tmp.path().join("hub"))
            .run_turn(req)
            .await;
        assert!(
            outcome.is_ok(),
            "exit 0 with recovered text must not false-positive quota error: {outcome:?}"
        );
        if let Ok(ok) = outcome {
            assert_eq!(ok.final_text, "Recovered Pi answer.");
            assert!(!ok.quota_exhausted);
        }

        // Empty output with a rate limit is a transient transport error, not quota exhaustion.
        let rate_limited_script = r#"
IFS= read -r first_cmd
printf 'HTTP 429 rate limit exceeded\n' >&2
printf '{"id":"prompt-1","type":"response","command":"prompt","success":false,"error":"HTTP 429 rate limit exceeded"}\n'
"#;
        let mut rate_limited_req = sample_req();
        rate_limited_req.cwd = tmp.path().to_path_buf();
        rate_limited_req.run_dir = tmp.path().to_path_buf();
        rate_limited_req.mcp_url.clear();
        rate_limited_req.acp_command = vec![
            "sh".to_owned(),
            "-c".to_owned(),
            rate_limited_script.to_owned(),
        ];
        let err = PiRpcDriver::with_hub_home(tmp.path().join("hub"))
            .run_turn(rate_limited_req)
            .await;
        assert!(
            matches!(err, Err(ProviderError::Transport { .. })),
            "expected Transport on failed 429 turn, got {err:?}"
        );

        // Empty output with a quota error MUST report QuotaExhausted.
        let fail_script = r#"
IFS= read -r first_cmd
printf '{"id":"prompt-1","type":"response","command":"prompt","success":false,"error":"Quota exceeded for model"}\n'
"#;
        let mut fail_req = sample_req();
        fail_req.cwd = tmp.path().to_path_buf();
        fail_req.run_dir = tmp.path().to_path_buf();
        fail_req.mcp_url.clear();
        fail_req.acp_command = vec!["sh".to_owned(), "-c".to_owned(), fail_script.to_owned()];

        let err = PiRpcDriver::with_hub_home(tmp.path().join("hub"))
            .run_turn(fail_req)
            .await;
        assert!(
            matches!(err, Err(ProviderError::QuotaExhausted { .. })),
            "expected QuotaExhausted on failed quota turn, got {err:?}"
        );
    }
}
