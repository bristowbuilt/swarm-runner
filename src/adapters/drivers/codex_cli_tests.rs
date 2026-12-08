#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "unit tests assert invariants directly"
)]

use std::path::{Path, PathBuf};

use super::{
    build_codex_exec_args, compose_codex_prompt, parse_codex_jsonl_line, resolve_codex_binary,
};
use crate::adapters::drivers::{ActivityEvent, TurnAttachment, TurnRequest};
use crate::core::types::{MemberName, RoleId};

fn sample_req() -> TurnRequest {
    TurnRequest {
        member: MemberName::coordinator(),
        role: RoleId::Coordinator,
        driver: "codex".to_owned(),
        model: "gpt-5".to_owned(),
        acp_command: Vec::new(),
        billing: None,
        cwd: PathBuf::from("/tmp/repo"),
        run_dir: PathBuf::from("/tmp/run"),
        system_prompt: "You are an advisor.".to_owned(),
        user_message: "Inspect main.rs".to_owned(),
        attachments: Vec::new(),
        mcp_url: "http://127.0.0.1:9000/mcp".to_owned(),
        mcp_token: "secret-tok".to_owned(),
        resume_session_id: None,
        fork_session: false,
        read_only: false,
        keep_warm: false,
        reasoning_effort: None,
        activity_tx: None,
    }
}

#[test]
fn build_codex_args_read_only_vs_workspace_write_and_mcp_injection() {
    let mut req = sample_req();
    req.read_only = true;
    let ro_args = build_codex_exec_args(&req, Some(Path::new("/usr/local/bin/swarm-runner")), "hi");
    assert_eq!(ro_args[0], "exec");
    assert!(ro_args.contains(&"--json".to_owned()));
    assert!(ro_args.windows(2).any(|w| w == ["-C", "/tmp/repo"]));
    assert!(ro_args.windows(2).any(|w| w == ["--sandbox", "read-only"]));
    assert!(ro_args.windows(2).any(|w| w == ["--model", "gpt-5"]));
    assert!(
        ro_args
            .windows(2)
            .any(|w| w == ["-c", "approval_policy=\"never\""])
    );
    assert!(
        ro_args
            .iter()
            .any(|a| { a == "mcp_servers.swarm.command=\"/usr/local/bin/swarm-runner\"" })
    );
    assert!(ro_args.iter().any(|a| {
        a.starts_with("mcp_servers.swarm.args=")
            && a.contains("mcp-stdio")
            && a.contains("http://127.0.0.1:9000/mcp")
            && a.contains("secret-tok")
    }));
    assert_eq!(ro_args.last().map(String::as_str), Some("-"));

    req.read_only = false;
    let rw_args = build_codex_exec_args(&req, None, "build it");
    assert!(
        rw_args
            .windows(2)
            .any(|w| w == ["--sandbox", "workspace-write"])
    );
    assert!(
        rw_args
            .iter()
            .any(|a| a == "mcp_servers.swarm.command=\"swarm-runner\"")
    );
}

#[test]
fn build_codex_args_supports_resume_and_empty_mcp_smoke_turns() {
    let mut req = sample_req();
    req.mcp_url.clear();
    req.mcp_token.clear();
    req.model.clear();
    req.read_only = true;
    req.resume_session_id = Some("thread-abc-123".to_owned());

    let args = build_codex_exec_args(&req, None, "follow up");
    assert_eq!(args[0], "exec");
    assert_eq!(args[1], "resume");
    assert!(!args.contains(&"--model".to_owned()));
    assert!(!args.iter().any(|a| a.contains("mcp_servers.swarm")));
    let len = args.len();
    assert_eq!(args[len - 2], "thread-abc-123");
    assert_eq!(args[len - 1], "-");

    // Forked turns should start a fresh exec session rather than resuming in-place.
    req.fork_session = true;
    let fork_args = build_codex_exec_args(&req, None, "fork prompt");
    assert_eq!(fork_args[0], "exec");
    assert_ne!(fork_args[1], "resume");
    assert_eq!(fork_args.last().map(String::as_str), Some("-"));
}

#[test]
fn compose_codex_prompt_handles_system_prompt_resume_and_attachments() {
    let att = TurnAttachment {
        filename: "diagram.png".to_owned(),
        mime_type: "image/png".to_owned(),
        path: PathBuf::from("/tmp/att/diagram.png"),
        size_bytes: 2048,
    };

    let fresh = compose_codex_prompt(
        "System rules",
        "Check UI",
        std::slice::from_ref(&att),
        false,
    );
    assert!(fresh.contains("System rules"));
    assert!(fresh.contains("Check UI"));
    assert!(fresh.contains("diagram.png"));
    assert!(fresh.contains("/tmp/att/diagram.png"));
    assert!(fresh.contains("2048 bytes"));

    let resumed = compose_codex_prompt("System rules", "Follow up", &[att], true);
    assert!(!resumed.contains("System rules"));
    assert!(resumed.contains("Follow up"));
    assert!(resumed.contains("diagram.png"));

    let plain = compose_codex_prompt("", "Just text", &[], false);
    assert_eq!(plain, "Just text");
}

#[test]
fn parse_codex_jsonl_line_extracts_thread_items_deltas_and_quota_errors() {
    let started = parse_codex_jsonl_line(
        r#"{"type":"thread.started","thread_id":"0199a213-81c0-7800-8aa1-bbab2a035a53"}"#,
    );
    assert_eq!(
        started.as_ref().and_then(|e| e.session_id.as_deref()),
        Some("0199a213-81c0-7800-8aa1-bbab2a035a53")
    );

    let tool_ev = parse_codex_jsonl_line(
        r#"{"type":"item.started","item":{"id":"i1","type":"command_execution","command":"cargo test"}}"#,
    );
    assert_eq!(
        tool_ev.and_then(|e| e.activity),
        Some(ActivityEvent {
            kind: "tool".to_owned(),
            summary: "cargo test (running)".to_owned(),
        })
    );

    let msg_ev = parse_codex_jsonl_line(
        r#"{"type":"item.completed","item":{"id":"i2","type":"agent_message","text":"All checks green."}}"#,
    );
    assert_eq!(
        msg_ev.as_ref().and_then(|e| e.text_delta.as_deref()),
        Some("All checks green.")
    );
    assert_eq!(msg_ev.as_ref().map(|e| e.is_streaming_delta), Some(false));

    let delta_ev = parse_codex_jsonl_line(r#"{"type":"agent_message_delta","delta":"Hello "}"#);
    assert_eq!(
        delta_ev.as_ref().and_then(|e| e.text_delta.as_deref()),
        Some("Hello ")
    );
    assert_eq!(delta_ev.as_ref().map(|e| e.is_streaming_delta), Some(true));

    let rate_limited_ev = parse_codex_jsonl_line(
        r#"{"type":"turn.failed","error":{"message":"HTTP 429 rate limit exceeded"}}"#,
    );
    assert_eq!(
        rate_limited_ev.as_ref().map(|e| e.quota_exhausted),
        Some(false),
        "a rate limit is not quota exhaustion"
    );
    assert!(
        rate_limited_ev
            .and_then(|e| e.error_message)
            .is_some_and(|m| m.contains("429"))
    );

    let quota_ev = parse_codex_jsonl_line(
        r#"{"type":"turn.failed","error":{"message":"You exceeded your current quota"}}"#,
    );
    assert_eq!(quota_ev.as_ref().map(|e| e.quota_exhausted), Some(true));

    assert_eq!(parse_codex_jsonl_line("not json"), None);
    assert_eq!(parse_codex_jsonl_line("   "), None);
    assert_eq!(parse_codex_jsonl_line(r#"{"type":"turn.started"}"#), None);
}

#[test]
fn resolve_codex_binary_defaults_and_overrides() {
    assert_eq!(resolve_codex_binary(&[]), ("codex".to_owned(), Vec::new()));
    assert_eq!(
        resolve_codex_binary(&[
            "/opt/bin/codex".to_owned(),
            "--profile".to_owned(),
            "ci".to_owned()
        ]),
        (
            "/opt/bin/codex".to_owned(),
            vec!["--profile".to_owned(), "ci".to_owned()]
        )
    );
}

#[cfg(unix)]
#[tokio::test]
async fn codex_run_turn_streams_jsonl_and_returns_session_and_text() {
    use super::CodexCliDriver;

    let hub = tempfile::TempDir::new().expect("tempdir");
    let driver = CodexCliDriver::with_hub_home(hub.path().to_path_buf());

    let script = r#"
printf '{"type":"thread.started","thread_id":"codex-thread-77"}\n'
printf '{"type":"item.started","item":{"id":"i1","type":"command_execution","command":"rg foo"}}\n'
printf '{"type":"item.completed","item":{"id":"i2","type":"agent_message","text":"Codex turn done."}}\n'
"#;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut req = sample_req();
    req.cwd = PathBuf::from("/tmp");
    req.mcp_url.clear();
    req.acp_command = vec!["sh".to_owned(), "-c".to_owned(), script.to_owned()];
    req.activity_tx = Some(tx);

    let outcome = driver.run_turn(req).await;
    assert!(outcome.is_ok(), "codex mock turn failed: {outcome:?}");
    if let Ok(ok) = outcome {
        assert_eq!(ok.session_id.as_deref(), Some("codex-thread-77"));
        assert_eq!(ok.final_text, "Codex turn done.");
    }
    let mut seen_tool = false;
    while let Ok(ev) = rx.try_recv() {
        if ev.kind == "tool" && ev.summary.contains("rg foo") {
            seen_tool = true;
        }
    }
    assert!(
        seen_tool,
        "expected live tool ActivityEvent from codex JSONL"
    );
}

#[test]
fn build_codex_args_places_double_dash_before_stdin_dash_and_keeps_argv_tiny() {
    let mut req = sample_req();
    req.mcp_url.clear();
    let huge_prompt = format!("PROMPT_START\n{}\nPROMPT_END", "x".repeat(64 * 1024));
    let args = build_codex_exec_args(&req, None, &huge_prompt);
    let len = args.len();
    assert_eq!(args[len - 2], "--");
    assert_eq!(args[len - 1], "-");
    let argv_bytes: usize = args.iter().map(String::len).sum();
    assert!(argv_bytes < 512, "argv grew with prompt: {argv_bytes}");
    assert!(!args.iter().any(|a| a.contains("PROMPT_START")));

    req.resume_session_id = Some("thread-99".to_owned());
    let resume_args = build_codex_exec_args(&req, None, &huge_prompt);
    let rlen = resume_args.len();
    assert_eq!(resume_args[rlen - 3], "--");
    assert_eq!(resume_args[rlen - 2], "thread-99");
    assert_eq!(resume_args[rlen - 1], "-");
    let resume_bytes: usize = resume_args.iter().map(String::len).sum();
    assert!(
        resume_bytes < 512,
        "resume argv grew with prompt: {resume_bytes}"
    );
    assert!(!resume_args.iter().any(|a| a.contains("PROMPT_START")));
}

#[cfg(unix)]
#[tokio::test]
async fn codex_run_turn_ignores_stderr_429_and_warning_on_exit_zero_with_text() {
    use super::CodexCliDriver;
    use crate::adapters::provider::ProviderError;

    let hub = tempfile::TempDir::new().expect("tempdir");
    let driver = CodexCliDriver::with_hub_home(hub.path().to_path_buf());

    // Exit 0 + stderr containing "429" + transient stream warning + non-empty final_text -> Ok!
    let ok_script = r#"
printf 'session=0199a213-4290-7800 transient 429 retry\n' >&2
printf '{"type":"thread.started","thread_id":"codex-thread-429"}\n'
printf '{"type":"item.completed","item":{"id":"w1","type":"error","message":"HTTP 429 retrying once"}}\n'
printf '{"type":"item.completed","item":{"id":"m1","type":"agent_message","text":"Recovered answer."}}\n'
"#;
    let mut req = sample_req();
    req.cwd = PathBuf::from("/tmp");
    req.mcp_url.clear();
    req.acp_command = vec!["sh".to_owned(), "-c".to_owned(), ok_script.to_owned()];

    let outcome = driver.run_turn(req).await;
    assert!(
        outcome.is_ok(),
        "exit 0 with non-empty text must not false-positive quota error: {outcome:?}"
    );
    if let Ok(ok) = outcome {
        assert_eq!(ok.final_text, "Recovered answer.");
        assert!(!ok.quota_exhausted);
    }

    // Non-zero exit with a rate limit is a transient transport error, not quota exhaustion.
    let rate_limited_script = r"
printf 'HTTP 429 rate limit exceeded\n' >&2
exit 1
";
    let mut rate_limited_req = sample_req();
    rate_limited_req.cwd = PathBuf::from("/tmp");
    rate_limited_req.mcp_url.clear();
    rate_limited_req.acp_command = vec![
        "sh".to_owned(),
        "-c".to_owned(),
        rate_limited_script.to_owned(),
    ];
    let err = driver.run_turn(rate_limited_req).await;
    assert!(
        matches!(err, Err(ProviderError::Transport { .. })),
        "expected Transport on non-zero exit with 429, got {err:?}"
    );

    // Non-zero exit with a quota message MUST report QuotaExhausted.
    let fail_script = r"
printf 'You exceeded your current quota\n' >&2
exit 1
";
    let mut fail_req = sample_req();
    fail_req.cwd = PathBuf::from("/tmp");
    fail_req.mcp_url.clear();
    fail_req.acp_command = vec!["sh".to_owned(), "-c".to_owned(), fail_script.to_owned()];

    let err = driver.run_turn(fail_req).await;
    assert!(
        matches!(err, Err(ProviderError::QuotaExhausted { .. })),
        "expected QuotaExhausted on non-zero exit with quota message, got {err:?}"
    );
}
