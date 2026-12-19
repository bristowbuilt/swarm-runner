//! Parser for `pi --mode rpc` NDJSON events.

use serde_json::Value;

use crate::stream::TurnAccumulator;

/// The session handle a pi message carries (`sessionId`, `sessionFile`, or under `data`).
pub fn session_id(event: &Value) -> Option<String> {
    [
        "/sessionId",
        "/session_id",
        "/sessionFile",
        "/data/sessionId",
        "/data/session_id",
        "/data/sessionFile",
    ]
    .iter()
    .find_map(|ptr| event.pointer(ptr).and_then(Value::as_str))
    .map(str::trim)
    .filter(|s| !s.is_empty())
    .map(str::to_owned)
}

/// Feeds one pi RPC event into `acc`; `acc.done` turns true at the end of the agent run.
pub fn apply_event(acc: &mut TurnAccumulator, event: &Value) {
    if let Some(sid) = session_id(event) {
        acc.session_id = Some(sid);
    }
    match event.get("type").and_then(Value::as_str).unwrap_or("") {
        "response" if event.get("success").and_then(Value::as_bool) == Some(false) => {
            let message = event.get("error").and_then(Value::as_str);
            acc.record_failure(message.unwrap_or("pi rpc command failed"));
            acc.done = true;
        }
        "message_update" => {
            let inner = event.get("assistantMessageEvent").unwrap_or(&Value::Null);
            if inner.get("type").and_then(Value::as_str) == Some("error") {
                let message = inner
                    .pointer("/error/errorMessage")
                    .or_else(|| inner.get("reason"))
                    .or_else(|| inner.get("message"))
                    .and_then(Value::as_str);
                acc.record_failure(message.unwrap_or("pi assistant error"));
                acc.done = true;
            }
        }
        "tool_execution_start" => {
            acc.tool_started(event.get("toolCallId").and_then(Value::as_str));
        }
        "tool_execution_end" => {
            acc.tool_finished(event.get("toolCallId").and_then(Value::as_str));
        }
        // Usage is counted once per assistant message, on `message_end` (`turn_end` repeats it).
        "message_end" => apply_message(acc, event.get("message"), true),
        "turn_end" => {
            acc.clear_tools();
            apply_message(acc, event.get("message"), false);
        }
        // pi announces an automatic retry of a failed run on its `agent_end` (`willRetry`): the
        // turn goes on until the run that is not retried ends.
        "agent_end" if event.get("willRetry").and_then(Value::as_bool) == Some(true) => {}
        "agent_end" => {
            acc.clear_tools();
            if acc.text.trim().is_empty() {
                let last = event
                    .get("messages")
                    .and_then(Value::as_array)
                    .and_then(|m| m.iter().rev().find(|m| is_assistant(m)));
                apply_message(acc, last, false);
            }
            acc.done = true;
        }
        "error" => {
            acc.clear_tools();
            let message = event
                .get("message")
                .or_else(|| event.get("error"))
                .and_then(Value::as_str);
            acc.record_failure(message.unwrap_or("pi rpc error"));
            acc.done = true;
        }
        _ => {}
    }
}

fn is_assistant(message: &Value) -> bool {
    message.get("role").and_then(Value::as_str) == Some("assistant")
}

fn apply_message(acc: &mut TurnAccumulator, message: Option<&Value>, count_usage: bool) {
    let Some(message) = message.filter(|m| is_assistant(m)) else {
        return;
    };
    // An assistant message that failed (`stopReason: "error"`) ends pi's run; a later one that
    // did not means pi retried and recovered.
    let failed = message.get("stopReason").and_then(Value::as_str) == Some("error");
    match message.get("errorMessage").and_then(Value::as_str) {
        Some(err) => acc.record_failure(err),
        None if failed => acc.record_failure("pi assistant error"),
        None => acc.failed = false,
    }
    let text: String = match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect(),
        _ => String::new(),
    };
    if !text.trim().is_empty() {
        acc.text = text;
    }
    if !count_usage {
        return;
    }
    let Some(usage) = message.get("usage") else {
        return;
    };
    let num = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
    let turn = swarm_core::types::UsageMetrics {
        input_tokens: num("input").saturating_add(num("cacheWrite")),
        output_tokens: num("output"),
        cache_read_tokens: num("cacheRead"),
        cost_usd: usage.pointer("/cost/total").and_then(Value::as_f64),
        duration_ms: 0,
    };
    acc.usage.accumulate(&turn);
}
