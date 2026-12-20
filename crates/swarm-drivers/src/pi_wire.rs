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
        // turn goes on until the run that is not retried ends. Only honour `willRetry` when the
        // preceding run actually failed; otherwise finish immediately so a stray `willRetry`
        // after a completed reply never hangs the turn.
        "agent_end"
            if event.get("willRetry").and_then(Value::as_bool) == Some(true) && acc.failed =>
        {
            acc.clear_tools();
        }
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

/// True when `event` delivers a finished, non-tool, non-error assistant reply that should be
/// followed immediately by `agent_end`. Used by `pi_rpc` to arm a post-reply grace window so a
/// silent hang before `agent_end` never discards completed output.
pub fn is_completed_reply_event(event: &Value, acc: &TurnAccumulator) -> bool {
    if acc.failed || acc.done || acc.tools_in_flight() > 0 || acc.text.trim().is_empty() {
        return false;
    }
    let Some(message) = event.get("message").filter(|m| is_assistant(m)) else {
        return false;
    };
    if has_tool_call(message) {
        return false;
    }
    let stop_reason = message.get("stopReason").and_then(Value::as_str);
    match event.get("type").and_then(Value::as_str) {
        Some("turn_end") => !matches!(stop_reason, Some("toolUse" | "error")),
        Some("message_end") => matches!(stop_reason, Some("stop" | "end_turn")),
        _ => false,
    }
}

/// True when `event` starts a new turn, retry, message, or tool execution, cancelling any
/// armed post-reply grace window.
pub fn continues_agent_loop(event: &Value) -> bool {
    matches!(
        event.get("type").and_then(Value::as_str),
        Some(
            "agent_start"
                | "turn_start"
                | "auto_retry_start"
                | "tool_execution_start"
                | "message_start"
                | "message_update"
        )
    )
}

fn is_assistant(message: &Value) -> bool {
    message.get("role").and_then(Value::as_str) == Some("assistant")
}

fn has_tool_call(message: &Value) -> bool {
    message
        .get("content")
        .and_then(Value::as_array)
        .is_some_and(|blocks| {
            blocks
                .iter()
                .any(|b| b.get("type").and_then(Value::as_str) == Some("toolCall"))
        })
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{apply_event, continues_agent_loop, is_completed_reply_event};
    use crate::stream::TurnAccumulator;

    #[test]
    fn will_retry_only_defers_agent_end_when_turn_failed() {
        let mut ok_acc = TurnAccumulator::default();
        let msg = json!({
            "type": "message_end",
            "message": {
                "role": "assistant",
                "stopReason": "stop",
                "content": [{"type": "text", "text": "{\"approved\": true}"}]
            }
        });
        apply_event(&mut ok_acc, &msg);
        assert!(is_completed_reply_event(&msg, &ok_acc));
        apply_event(
            &mut ok_acc,
            &json!({"type": "agent_end", "messages": [], "willRetry": true}),
        );
        assert!(
            ok_acc.done,
            "stray willRetry after non-failed assistant reply must not hang"
        );

        let mut failed_acc = TurnAccumulator::default();
        failed_acc.tool_started(Some("t1"));
        apply_event(
            &mut failed_acc,
            &json!({
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [],
                    "stopReason": "error",
                    "errorMessage": "socket hang up"
                }
            }),
        );
        apply_event(
            &mut failed_acc,
            &json!({"type": "agent_end", "messages": [], "willRetry": true}),
        );
        assert!(
            !failed_acc.done,
            "failed turn with willRetry waits for retry"
        );
        assert_eq!(
            failed_acc.tools_in_flight(),
            0,
            "willRetry clears stale in-flight tools"
        );
    }

    #[test]
    fn completed_reply_detection_excludes_tool_use_and_incomplete_messages() {
        let mut acc = TurnAccumulator::default();
        let partial = json!({
            "type": "message_end",
            "message": {
                "role": "assistant",
                "content": [{"type": "text", "text": "half"}]
            }
        });
        apply_event(&mut acc, &partial);
        assert!(!is_completed_reply_event(&partial, &acc));

        let tool_turn = json!({
            "type": "turn_end",
            "message": {
                "role": "assistant",
                "stopReason": "toolUse",
                "content": [{"type": "text", "text": "calling"}, {"type": "toolCall", "id": "t1"}]
            }
        });
        apply_event(&mut acc, &tool_turn);
        assert!(!is_completed_reply_event(&tool_turn, &acc));

        let final_turn = json!({
            "type": "turn_end",
            "message": {
                "role": "assistant",
                "stopReason": "stop",
                "content": [{"type": "text", "text": "done"}]
            }
        });
        apply_event(&mut acc, &final_turn);
        assert!(is_completed_reply_event(&final_turn, &acc));
        assert!(continues_agent_loop(&json!({"type": "turn_start"})));
        assert!(!continues_agent_loop(&json!({"type": "turn_end"})));
    }
}
