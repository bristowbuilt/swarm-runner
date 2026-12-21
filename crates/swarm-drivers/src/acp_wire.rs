//! Agent Client Protocol (JSON-RPC 2.0 over NDJSON) message builders and parsers.

use serde_json::{Value, json};
use swarm_core::ports::{TurnOutcome, TurnRequest, TurnStatus};

use crate::mcp::McpServer;
use crate::stream::TurnAccumulator;

/// Canonical error prefix for an ACP turn that ended with empty output after one or more
/// permission requests were refused.
pub const REFUSED_TOOL_ERROR_PREFIX: &str =
    "ACP turn produced no output after refused tool call(s): ";

/// Returns `true` when `msg` is a refused-tool abort error produced by [`TurnAccumulator::finish`].
pub fn is_refused_tool_error(msg: &str) -> bool {
    msg.trim_start().starts_with(REFUSED_TOOL_ERROR_PREFIX)
}

/// A JSON-RPC request.
pub fn request(id: u64, method: &str, params: &Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

/// A JSON-RPC notification (no id, no reply).
pub fn notification(method: &str, params: &Value) -> Value {
    json!({ "jsonrpc": "2.0", "method": method, "params": params })
}

/// ACP `mcpServers` entries for `session/new` / `session/load`.
pub fn mcp_servers_json(servers: &[McpServer]) -> Value {
    Value::Array(
        servers
            .iter()
            .map(|s| {
                let env: Vec<Value> = s
                    .env
                    .iter()
                    .map(|(name, value)| json!({ "name": name, "value": value }))
                    .collect();
                json!({ "name": s.name, "command": s.command, "args": s.args, "env": env })
            })
            .collect(),
    )
}

/// Feeds a `session/update` notification into `acc`: assistant text chunks and the agent's
/// cumulative session cost (`usage_update`).
pub fn apply_update(acc: &mut TurnAccumulator, message: &Value) {
    let Some(update) = message.pointer("/params/update") else {
        return;
    };
    match update.get("sessionUpdate").and_then(Value::as_str) {
        Some("agent_message_chunk") => {
            if let Some(text) = update.pointer("/content/text").and_then(Value::as_str) {
                acc.text.push_str(text);
            }
        }
        Some("usage_update") => {
            let usd = update
                .pointer("/cost/currency")
                .and_then(Value::as_str)
                .is_none_or(|c| c.eq_ignore_ascii_case("usd"));
            if let Some(amount) = update.pointer("/cost/amount").and_then(Value::as_f64)
                && usd
            {
                acc.usage.cost_usd = Some(amount);
            }
        }
        Some(kind @ ("tool_call" | "tool_call_update")) => {
            let id = update.get("toolCallId").and_then(Value::as_str);
            let status =
                update
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or(if kind == "tool_call" {
                        "in_progress"
                    } else {
                        ""
                    });
            if matches!(status, "completed" | "failed" | "cancelled" | "error") {
                acc.tool_finished(id);
            } else if matches!(status, "pending" | "in_progress") {
                acc.tool_started(id);
            }
        }
        _ => {}
    }
}

/// Turns the `session/prompt` response into the turn outcome.
pub fn finish_prompt(mut acc: TurnAccumulator, response: &Value, stderr: &str) -> TurnOutcome {
    if let Some(error) = response.get("error") {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .map_or_else(|| error.to_string(), str::to_owned);
        acc.record_failure(&message);
        return acc.finish(true, stderr);
    }
    let num = |key: &str| {
        response
            .pointer(&format!("/result/usage/{key}"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    acc.usage.input_tokens = num("inputTokens").saturating_add(num("cachedWriteTokens"));
    acc.usage.output_tokens = num("outputTokens");
    acc.usage.cache_read_tokens = num("cachedReadTokens");
    match response
        .pointer("/result/stopReason")
        .and_then(Value::as_str)
    {
        Some("cancelled") => acc.into_outcome(TurnStatus::Cancelled),
        Some("refusal") => acc.into_outcome(TurnStatus::Failed("agent refused the prompt".into())),
        _ => acc.finish(true, stderr),
    }
}

fn strip_run_prefix(title: &str) -> &str {
    title.strip_prefix("run ").map_or(title, str::trim_start)
}

fn is_clean_tool_id(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'/' | b':'))
}

fn has_shell_metachar(s: &str) -> bool {
    s.chars().any(|c| {
        c.is_control()
            || matches!(
                c,
                ';' | '|' | '&' | '$' | '`' | '(' | ')' | '<' | '>' | '\\'
            )
    })
}

const BLIND_MCP_TOOLS: [&str; 3] = [
    "submit_blind_findings",
    "search_export",
    "list_export_files",
];

fn is_blind_tool_name(name: &str) -> bool {
    BLIND_MCP_TOOLS.contains(&name)
}

/// Whether a lowercased, trimmed tool title refers to a swarm / blind-review MCP tool.
fn is_blind_mcp_tool(title: &str) -> bool {
    let title = strip_run_prefix(title);
    if let Some(rest) = title.strip_prefix("mcp tool ") {
        let rest = rest.trim_start();
        if let Some((tool, args)) = rest.split_once(' ')
            && is_blind_tool_name(tool)
        {
            return !has_shell_metachar(args);
        }
        return is_clean_tool_id(rest)
            && (rest.strip_prefix("swarm/").is_some_and(|s| !s.is_empty())
                || rest.strip_prefix("swarm:").is_some_and(|s| !s.is_empty())
                || rest.strip_prefix("swarm__").is_some_and(|s| !s.is_empty())
                || is_blind_tool_name(rest));
    }
    if !is_clean_tool_id(title) {
        return false;
    }
    if let Some(rest) = title.strip_prefix("mcp__") {
        return rest.strip_prefix("swarm__").is_some_and(|s| !s.is_empty())
            || is_blind_tool_name(rest);
    }
    title
        .strip_prefix("mcp_swarm_")
        .is_some_and(|s| !s.is_empty())
        || is_blind_tool_name(title)
        || title.strip_prefix("swarm/").is_some_and(is_blind_tool_name)
}

/// Whether a turn may run a tool the agent asks permission for. Blind turns may only run
/// `read`, `search`, `think`, and `swarm`/`submit_blind_findings`/`search_export`/`list_export_files`
/// MCP tools (never `fetch`, shell, edits, or unrelated MCP tools). Non-blind turns keep `read`,
/// `search`, `think`, `fetch`, and all MCP tools; a read-only turn keeps its shell but no edits
/// (the OS sandbox still blocks writes).
pub fn tool_allowed(req: &TurnRequest, kind: Option<&str>, title: Option<&str>) -> bool {
    let kind = kind.unwrap_or("").trim().to_ascii_lowercase();
    let title = title.unwrap_or("").trim().to_ascii_lowercase();
    if req.blinded {
        return matches!(kind.as_str(), "read" | "search" | "think") || is_blind_mcp_tool(&title);
    }
    let mcp_title = strip_run_prefix(&title);
    if matches!(kind.as_str(), "read" | "search" | "think" | "fetch")
        || mcp_title.starts_with("mcp tool ")
        || mcp_title.starts_with("mcp__")
    {
        return true;
    }
    !(req.sandbox.read_only && matches!(kind.as_str(), "edit" | "delete" | "move"))
}

/// The reply to `session/request_permission`: the first allow (or reject) option offered.
pub fn permission_reply(message: &Value, allow: bool) -> Value {
    let wanted: &[&str] = if allow {
        &["allow_once", "allow_always"]
    } else {
        &["reject_once", "reject_always"]
    };
    let options = message.pointer("/params/options").and_then(Value::as_array);
    let chosen = options
        .and_then(|opts| {
            opts.iter()
                .find(|o| {
                    o.get("kind")
                        .and_then(Value::as_str)
                        .is_some_and(|k| wanted.contains(&k))
                })
                .and_then(|o| o.get("optionId").and_then(Value::as_str))
        })
        .unwrap_or(wanted.first().copied().unwrap_or("reject_once"));
    json!({
        "jsonrpc": "2.0",
        "id": message.get("id").cloned().unwrap_or(Value::Null),
        "result": { "outcome": { "outcome": "selected", "optionId": chosen } }
    })
}

/// A `method not found` error reply for agent requests this client does not serve.
pub fn method_not_found(message: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": message.get("id").cloned().unwrap_or(Value::Null),
        "error": { "code": -32601, "message": "method not supported by swarm-runner" }
    })
}
