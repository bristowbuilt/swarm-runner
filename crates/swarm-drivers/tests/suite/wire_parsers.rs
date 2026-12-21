//! Pure wire-parser tests: session id, final text, status and usage for all four drivers.

use serde_json::json;
use swarm_core::ports::{DriverKind, TurnStatus};
use swarm_drivers::acp_wire::{
    REFUSED_TOOL_ERROR_PREFIX, apply_update, finish_prompt, is_refused_tool_error,
    permission_reply, tool_allowed,
};
use swarm_drivers::{TurnAccumulator, claude_cli, codex_cli, pi_wire};

use crate::support::{R, Scene};

fn feed(apply: fn(&mut TurnAccumulator, &str), lines: &[&str]) -> TurnAccumulator {
    let mut acc = TurnAccumulator::default();
    for line in lines {
        apply(&mut acc, line);
    }
    acc
}

#[test]
fn claude_stream_json_yields_session_text_usage_and_cost() {
    let out = feed(
        claude_cli::apply_line,
        &[
            r#"{"type":"system","subtype":"init","session_id":"s-1"}"#,
            "not json",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"draft"}]}}"#,
            r#"{"type":"result","is_error":false,"result":"done","session_id":"s-1","total_cost_usd":0.5,"usage":{"input_tokens":10,"cache_creation_input_tokens":5,"output_tokens":7,"cache_read_input_tokens":3}}"#,
        ],
    )
    .finish(true, "");
    assert_eq!(out.session_id.as_deref(), Some("s-1"));
    assert_eq!(out.final_text, "done");
    assert_eq!(out.status, TurnStatus::Completed);
    assert_eq!(
        (
            out.usage.input_tokens,
            out.usage.output_tokens,
            out.usage.cache_read_tokens
        ),
        (15, 7, 3)
    );
    assert_eq!(out.usage.cost_usd, Some(0.5));
}

#[test]
fn claude_usage_limit_is_quota_and_other_errors_fail() {
    let quota = feed(
        claude_cli::apply_line,
        &[r#"{"type":"result","is_error":true,"result":"Claude AI usage limit reached|1700000000"}"#],
    )
    .finish(false, "");
    assert_eq!(quota.status, TurnStatus::QuotaExhausted);
    let failed = feed(
        claude_cli::apply_line,
        &[r#"{"type":"result","is_error":true,"subtype":"error_during_execution","result":""}"#],
    )
    .finish(true, "");
    assert_eq!(
        failed.status,
        TurnStatus::Failed("error_during_execution".into())
    );
    // Text before the error result is kept, and the error still decides the status.
    let partial = feed(
        claude_cli::apply_line,
        &[
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Let me edit src/a.rs"}]}}"#,
            r#"{"type":"result","is_error":true,"result":"Claude AI usage limit reached|1700000000"}"#,
        ],
    )
    .finish(true, "");
    assert_eq!(partial.status, TurnStatus::QuotaExhausted);
    assert_eq!(partial.final_text, "Let me edit src/a.rs");
    let crashed = TurnAccumulator::default().finish(false, "segfault");
    assert_eq!(crashed.status, TurnStatus::Failed("segfault".into()));
}

#[test]
fn codex_jsonl_yields_thread_text_and_split_cached_usage() {
    let out = feed(
        codex_cli::apply_line,
        &[
            r#"{"type":"thread.started","thread_id":"t-9"}"#,
            r#"{"type":"error","message":"Reconnecting... 1/5"}"#,
            r#"{"type":"item.completed","item":{"type":"reasoning","text":"hmm"}}"#,
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"answer"}}"#,
            r#"{"type":"turn.completed","usage":{"input_tokens":100,"cached_input_tokens":40,"output_tokens":9}}"#,
        ],
    )
    .finish(true, "");
    assert_eq!(out.session_id.as_deref(), Some("t-9"));
    assert_eq!(out.final_text, "answer");
    assert_eq!(
        out.status,
        TurnStatus::Completed,
        "recovered errors do not fail a turn"
    );
    assert_eq!(
        (
            out.usage.input_tokens,
            out.usage.cache_read_tokens,
            out.usage.output_tokens
        ),
        (60, 40, 9)
    );
    assert_eq!(out.usage.cost_usd, None);
}

#[test]
fn codex_failures_classify_as_quota_or_failed() {
    // `turn.failed` after text on a clean exit still fails the turn; the text is kept.
    let after_text = feed(
        codex_cli::apply_line,
        &[
            r#"{"type":"error","message":"Reconnecting... 1/5"}"#,
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"Let me edit src/a.rs"}}"#,
            r#"{"type":"turn.failed","error":{"message":"stream disconnected"}}"#,
        ],
    )
    .finish(true, "");
    assert_eq!(
        after_text.status,
        TurnStatus::Failed("stream disconnected".into())
    );
    assert_eq!(after_text.final_text, "Let me edit src/a.rs");
    let quota = feed(
        codex_cli::apply_line,
        &[r#"{"type":"turn.failed","error":{"message":"You've hit your usage limit."}}"#],
    )
    .finish(false, "");
    assert_eq!(quota.status, TurnStatus::QuotaExhausted);
    let failed = feed(
        codex_cli::apply_line,
        &[r#"{"type":"turn.failed","error":{"message":"stream disconnected"}}"#],
    )
    .finish(true, "");
    assert_eq!(
        failed.status,
        TurnStatus::Failed("stream disconnected".into())
    );
}

#[test]
fn pi_events_yield_session_text_and_usage_counted_once() {
    let mut acc = TurnAccumulator::default();
    for event in [
        json!({"type":"response","id":"s","success":true,"data":{"sessionId":"pi-1"}}),
        json!({"type":"message_end","message":{"role":"user","content":"hi"}}),
        json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"ok"}],
            "usage":{"input":10,"output":4,"cacheRead":6,"cacheWrite":2,"cost":{"total":0.02}}}}),
        json!({"type":"turn_end","message":{"role":"assistant","content":[{"type":"text","text":"ok"}],
            "usage":{"input":10,"output":4}}}),
        json!({"type":"agent_end","messages":[]}),
    ] {
        pi_wire::apply_event(&mut acc, &event);
    }
    assert!(acc.done);
    let out = acc.finish(true, "");
    assert_eq!(out.session_id.as_deref(), Some("pi-1"));
    assert_eq!(out.final_text, "ok");
    assert_eq!(out.status, TurnStatus::Completed);
    assert_eq!(
        (
            out.usage.input_tokens,
            out.usage.output_tokens,
            out.usage.cache_read_tokens
        ),
        (12, 4, 6)
    );
    assert_eq!(out.usage.cost_usd, Some(0.02));
}

#[test]
fn pi_errors_classify_as_quota_or_failed() {
    let mut quota = TurnAccumulator::default();
    pi_wire::apply_event(
        &mut quota,
        &json!({"type":"message_update","assistantMessageEvent":{"type":"error","reason":"429 insufficient_quota"}}),
    );
    assert!(quota.done);
    assert_eq!(quota.finish(true, "").status, TurnStatus::QuotaExhausted);
    let mut failed = TurnAccumulator::default();
    pi_wire::apply_event(
        &mut failed,
        &json!({"type":"response","success":false,"error":"bad model"}),
    );
    assert_eq!(
        failed.finish(true, "").status,
        TurnStatus::Failed("bad model".into())
    );
}

#[test]
fn acp_updates_and_prompt_result_yield_text_usage_and_status() {
    let mut acc = TurnAccumulator::resuming(Some("acp-1"));
    for text in ["hello ", "world"] {
        apply_update(
            &mut acc,
            &json!({"method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}}}}),
        );
    }
    apply_update(
        &mut acc,
        &json!({"method":"session/update","params":{"update":{"sessionUpdate":"usage_update","cost":{"amount":0.3,"currency":"USD"}}}}),
    );
    let response = json!({"id":5,"result":{"stopReason":"end_turn","usage":{"inputTokens":8,"cachedWriteTokens":1,"outputTokens":2,"cachedReadTokens":4}}});
    let out = finish_prompt(acc.clone(), &response, "");
    assert_eq!(out.session_id.as_deref(), Some("acp-1"));
    assert_eq!(out.final_text, "hello world");
    assert_eq!(out.status, TurnStatus::Completed);
    assert_eq!(
        (
            out.usage.input_tokens,
            out.usage.output_tokens,
            out.usage.cache_read_tokens
        ),
        (9, 2, 4)
    );
    assert_eq!(out.usage.cost_usd, Some(0.3));

    let cancelled = finish_prompt(
        acc.clone(),
        &json!({"id":5,"result":{"stopReason":"cancelled"}}),
        "",
    );
    assert_eq!(cancelled.status, TurnStatus::Cancelled);
    let quota = finish_prompt(
        acc.clone(),
        &json!({"id":5,"error":{"code":429,"message":"RESOURCE_EXHAUSTED: check quota"}}),
        "",
    );
    assert_eq!(quota.status, TurnStatus::QuotaExhausted);
    let failed = finish_prompt(
        acc,
        &json!({"id":5,"error":{"code":-32603,"message":"internal"}}),
        "",
    );
    assert_eq!(failed.status, TurnStatus::Failed("internal".into()));
}

#[test]
fn acp_permissions_follow_the_turn() -> R {
    let scene = Scene::new()?;
    let mut req = scene.request(DriverKind::Acp, "agy", "x")?;
    assert!(tool_allowed(&req, Some("execute"), Some("cargo test")));
    assert!(tool_allowed(
        &req,
        Some("fetch"),
        Some("https://example.com")
    ));
    assert!(tool_allowed(
        &req,
        Some("other"),
        Some("mcp__github__search")
    ));
    assert!(tool_allowed(
        &req,
        Some("other"),
        Some("mcp tool linear/list_issues")
    ));
    req.sandbox.read_only = true;
    assert!(tool_allowed(&req, Some("execute"), Some("git log")));
    assert!(!tool_allowed(&req, Some("edit"), Some("src/lib.rs")));
    assert!(tool_allowed(
        &req,
        Some("fetch"),
        Some("https://example.com")
    ));

    req.blinded = true;
    assert!(!tool_allowed(&req, Some("execute"), Some("git log")));
    assert!(!tool_allowed(
        &req,
        Some("fetch"),
        Some("https://example.com")
    ));
    assert!(!tool_allowed(&req, Some("edit"), Some("src/lib.rs")));
    assert!(!tool_allowed(&req, Some("delete"), Some("src/lib.rs")));
    assert!(!tool_allowed(&req, Some("move"), Some("src/a.rs src/b.rs")));
    assert!(!tool_allowed(
        &req,
        Some("other"),
        Some("mcp__github__search")
    ));
    assert!(!tool_allowed(
        &req,
        Some("other"),
        Some("mcp tool linear/list_issues")
    ));
    assert!(tool_allowed(&req, Some("read"), Some("src/lib.rs")));
    assert!(tool_allowed(&req, Some("search"), Some("rg foo")));
    assert!(tool_allowed(&req, Some("think"), Some("reasoning")));
    let ask = json!({"id":3,"params":{"options":[{"optionId":"y","kind":"allow_once"},{"optionId":"n","kind":"reject_once"}]}});
    assert_eq!(
        permission_reply(&ask, false).pointer("/result/outcome/optionId"),
        Some(&json!("n"))
    );
    assert_eq!(permission_reply(&ask, true).pointer("/id"), Some(&json!(3)));
    Ok(())
}

#[test]
fn acp_blind_allowlist_permits_export_tools_and_denies_shell_and_metachars() -> R {
    let scene = Scene::new()?;
    let mut req = scene.request(DriverKind::Acp, "agy", "x")?;
    req.blinded = true;
    for allowed_mcp in [
        "MCP Tool swarm/post",
        "MCP Tool swarm/submit_blind_findings",
        "MCP Tool swarm/search_export",
        "MCP Tool swarm/list_export_files",
        "mcp tool submit_blind_findings",
        "mcp tool submit_blind_findings --arg ok",
        "MCP Tool search_export query foo",
        "MCP Tool list_export_files crates/swarm-drivers",
        "mcp__swarm__submit_blind_findings",
        "mcp__swarm__search_export",
        "mcp__swarm__list_export_files",
        "mcp__swarm__post_message",
        "mcp__submit_blind_findings",
        "mcp__search_export",
        "mcp__list_export_files",
        "mcp_swarm_submit_blind_findings",
        "mcp_swarm_search_export",
        "mcp_swarm_list_export_files",
        "submit_blind_findings",
        "search_export",
        "list_export_files",
        "swarm/submit_blind_findings",
        "swarm/search_export",
        "swarm/list_export_files",
        "Run mcp_swarm_submit_blind_findings",
        "Run mcp_swarm_search_export",
        "Run mcp_swarm_list_export_files",
        "Run MCP Tool swarm/submit_blind_findings",
        "Run MCP Tool swarm/search_export",
        "Run MCP Tool swarm/list_export_files",
        "Run mcp__swarm__submit_blind_findings",
        "Run submit_blind_findings",
        "Run search_export",
        "Run list_export_files",
    ] {
        for kind in ["other", "execute"] {
            assert!(
                tool_allowed(&req, Some(kind), Some(allowed_mcp)),
                "blind turn must allow kind={kind:?} title={allowed_mcp:?}"
            );
        }
    }
    for denied_mcp in [
        "Run mcp_vorta-research_search_papers",
        "Run mcp__github__search",
        "Run git log",
        "Run mcp_swarm_submit_blind_findings; cat /etc/passwd",
        "Run mcp_swarm_search_export | cat",
        "Run mcp tool submit_blind_findings $(id)",
        "Run mcp tool search_export foo; rm -rf /",
        "Run mcp tool list_export_files `id`",
        "Run mcp tool swarm/post; rm -rf /",
        "mcp_swarm_",
        "mcp__swarm__",
    ] {
        for kind in ["other", "execute"] {
            assert!(
                !tool_allowed(&req, Some(kind), Some(denied_mcp)),
                "blind turn must deny kind={kind:?} title={denied_mcp:?}"
            );
        }
    }
    Ok(())
}

#[test]
fn acp_finish_prompt_ignores_benign_quota_project_stderr() {
    let benign_stderr = "I1220 22:21:24.167248 26 server_oauth.go:385] applyAuthResult: email=user@example.com, authMethod=consumer, quotaProject=";
    let end_turn = json!({"id": 5, "result": {"stopReason": "end_turn"}});
    let ok = finish_prompt(TurnAccumulator::default(), &end_turn, benign_stderr);
    assert_eq!(ok.status, TurnStatus::Completed);

    let stderr_quota = finish_prompt(
        TurnAccumulator::default(),
        &end_turn,
        "RESOURCE_EXHAUSTED: check quota",
    );
    assert_eq!(stderr_quota.status, TurnStatus::QuotaExhausted);

    let err_quota = finish_prompt(
        TurnAccumulator::default(),
        &json!({"id": 5, "error": {"code": 429, "message": "RESOURCE_EXHAUSTED: check quota"}}),
        "",
    );
    assert_eq!(err_quota.status, TurnStatus::QuotaExhausted);
}

#[test]
fn acp_refused_tool_accumulator_aborts_empty_recovers_with_text_and_guards_quota() -> R {
    // Empty output after a refused tool fails with REFUSED_TOOL_ERROR_PREFIX and strips newlines.
    let mut aborted = TurnAccumulator::default();
    aborted.record_refused_tool(Some("execute"), Some("rg -n foo\nsrc/"));
    let long_title = "x".repeat(300);
    aborted.record_refused_tool(Some("execute"), Some(&long_title));
    assert_eq!(aborted.refused_tools.len(), 2);
    assert!(!aborted.refused_tools[0].contains('\n'));
    assert!(aborted.refused_tools[1].len() <= 160);
    let out = aborted.finish(true, "");
    let TurnStatus::Failed(reason) = &out.status else {
        return Err(format!("expected Failed, got {:?}", out.status).into());
    };
    assert!(reason.starts_with(REFUSED_TOOL_ERROR_PREFIX), "{reason}");
    assert!(is_refused_tool_error(reason));
    assert!(reason.contains("rg -n foo src/"), "{reason}");

    // Recovery after refusal: non-empty assistant text + clean exit still completes.
    let mut recovered = TurnAccumulator::default();
    recovered.record_refused_tool(Some("execute"), Some("rg -n foo src/"));
    recovered.text.push_str("Completed using read-only tools.");
    let ok = recovered.finish(true, "");
    assert_eq!(ok.status, TurnStatus::Completed);

    // Terminal failure or non-zero exit keeps its own failure reason rather than refused-tool prefix.
    let mut failed = TurnAccumulator::default();
    failed.record_refused_tool(Some("execute"), Some("rg -n foo src/"));
    failed.record_failure("transport dropped");
    assert_eq!(
        failed.finish(true, "").status,
        TurnStatus::Failed("transport dropped".into())
    );

    // Command title containing quota / 429 / rate limit must stay Failed, never QuotaExhausted.
    let mut quota_title = TurnAccumulator::default();
    quota_title.record_refused_tool(
        Some("execute"),
        Some(r#"rg -n "quota|429|rate limit" crates/"#),
    );
    let guarded = quota_title.finish(true, "");
    let TurnStatus::Failed(reason) = &guarded.status else {
        return Err(format!(
            "expected Failed (not QuotaExhausted), got {:?}",
            guarded.status
        )
        .into());
    };
    assert!(is_refused_tool_error(reason), "{reason}");
    assert!(reason.contains("quota"), "{reason}");
    Ok(())
}
