//! Integration tests for blind-judge no-shell prompt/brief guidance, single targeted corrective
//! retry on refused-tool aborts, escalation on repeated refusal, and accepted MCP submission
//! rescue.

use std::io::{Read as _, Write as _};
use std::net::TcpStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use swarm_checks::ProjectCheckRegistry;
use swarm_core::controls::Actor;
use swarm_core::ports::{TurnOutcome, TurnRequest, TurnStatus};
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, UsageMetrics, VerifierLens};
use swarm_drivers::DriverError;
use swarm_drivers::acp_wire::REFUSED_TOOL_ERROR_PREFIX;
use swarm_drivers::mcp::MCP_CONFIG_ENV;

use crate::common::{Harness, Res, Script, WAIT, respond, spec};
use crate::support::{clean_judge_reply, manifest_review_files, wait_env_card};

fn refused_tool_outcome(tool: &str) -> TurnOutcome {
    let reason = format!("{REFUSED_TOOL_ERROR_PREFIX}{tool}");
    TurnOutcome {
        session_id: None,
        final_text: String::new(),
        status: TurnStatus::Failed(reason.clone()),
        usage: UsageMetrics::default(),
        error: Some(reason),
    }
}

fn post_mcp_submit_blind_findings(
    req: &TurnRequest,
    reviewed_files: &[String],
) -> Result<(), DriverError> {
    let cfg_path = req
        .env
        .get(MCP_CONFIG_ENV)
        .ok_or_else(|| DriverError::Protocol("missing SWARM_MCP_CONFIG".to_owned()))?;
    let cfg_str = std::fs::read_to_string(cfg_path)
        .map_err(|e| DriverError::Protocol(format!("read mcp config: {e}")))?;
    let cfg: serde_json::Value = serde_json::from_str(&cfg_str)
        .map_err(|e| DriverError::Protocol(format!("parse mcp config: {e}")))?;
    let env = &cfg["mcpServers"]["swarm"]["env"];
    let url = env["SWARM_MCP_URL"]
        .as_str()
        .ok_or_else(|| DriverError::Protocol("missing SWARM_MCP_URL".to_owned()))?;
    let token = env["SWARM_MCP_TOKEN"]
        .as_str()
        .ok_or_else(|| DriverError::Protocol("missing SWARM_MCP_TOKEN".to_owned()))?;
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| DriverError::Protocol(format!("unexpected mcp url: {url}")))?;
    let (host_port, path) = match rest.split_once('/') {
        Some((hp, p)) => (hp, format!("/{p}")),
        None => (rest, "/".to_owned()),
    };
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "submit_blind_findings",
            "arguments": {
                "findings": [],
                "reviewed_files": reviewed_files,
            }
        }
    })
    .to_string();
    let http_req = format!(
        "POST {path} HTTP/1.1\r\n\
         Host: {host_port}\r\n\
         Authorization: Bearer {token}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n\
         {body}",
        body.len()
    );
    let http_reply = tokio::task::block_in_place(|| {
        let mut s = TcpStream::connect(host_port)
            .map_err(|e| DriverError::Protocol(format!("connect mcp {host_port}: {e}")))?;
        let timeout = Some(std::time::Duration::from_secs(5));
        s.set_read_timeout(timeout)
            .map_err(|e| DriverError::Protocol(format!("set mcp read timeout: {e}")))?;
        s.set_write_timeout(timeout)
            .map_err(|e| DriverError::Protocol(format!("set mcp write timeout: {e}")))?;
        s.write_all(http_req.as_bytes())
            .map_err(|e| DriverError::Protocol(format!("write mcp req: {e}")))?;
        let mut reply = String::new();
        s.read_to_string(&mut reply)
            .map_err(|e| DriverError::Protocol(format!("read mcp resp: {e}")))?;
        Ok::<_, DriverError>(reply)
    })?;
    if !http_reply.starts_with("HTTP/1.1 200") {
        return Err(DriverError::Protocol(format!("mcp non-200: {http_reply}")));
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn blind_judge_prompt_and_brief_warn_against_shell_and_name_read_only_tools() -> Res<()> {
    let h = Harness::new(true, Script::default()).await?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "judge-prompt",
                "tickets: jp1",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );

    let judges: Vec<_> = h
        .mock
        .requests()
        .into_iter()
        .filter(|r| r.lens == Some(VerifierLens::BlindJudge))
        .collect();
    assert_eq!(judges.len(), 2);
    for judge in &judges {
        let (role_part, task_part) = judge
            .prompt
            .split_once("\n# Task\n")
            .ok_or("missing # Task section in blind judge prompt")?;
        for section in [role_part, task_part] {
            let normalized = section.split_whitespace().collect::<Vec<_>>().join(" ");
            for needle in [
                "run_command",
                "bash",
                "immediately aborts the turn",
                "read_file",
                "Read",
                "search_export",
                "list_export_files",
                "Glob",
                "Grep",
            ] {
                assert!(
                    normalized.contains(needle),
                    "blind judge prompt section missing `{needle}`:\n{section}"
                );
            }
        }
    }
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refused_tool_abort_triggers_single_corrective_retry_and_recovers() -> Res<()> {
    let judge_attempts = Arc::new(AtomicUsize::new(0));
    let seen_prompts = Arc::new(Mutex::new(Vec::<String>::new()));
    let attempts_cl = Arc::clone(&judge_attempts);
    let prompts_cl = Arc::clone(&seen_prompts);
    let script = Script::default();

    let h = Harness::with_handler(
        true,
        ProjectCheckRegistry::new(),
        move |req| {
            if req.lens == Some(VerifierLens::BlindJudge) && req.member.as_str() == "judge-1-1" {
                let n = attempts_cl.fetch_add(1, Ordering::SeqCst);
                prompts_cl
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(req.prompt.clone());
                if n == 0 {
                    return Ok(refused_tool_outcome("execute: run_command"));
                }
                return Ok(clean_judge_reply(req));
            }
            respond(req, &script)
        },
        |_| {},
    )
    .await?;

    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "refused-retry-ok",
                "tickets: rr1",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    assert_eq!(
        judge_attempts.load(Ordering::SeqCst),
        2,
        "judge-1-1 should run initial attempt + exactly one corrective retry"
    );

    let prompts = seen_prompts
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(prompts.len(), 2);
    assert!(
        !prompts[0].contains("Corrective retry: refused tool call"),
        "initial attempt should not carry corrective retry section"
    );
    for needle in [
        "Corrective retry: refused tool call",
        "execute: run_command",
        "run_command",
        "bash",
        "read_file",
        "search_export",
        "list_export_files",
        "submit_blind_findings",
        "raw JSON",
    ] {
        assert!(
            prompts[1].contains(needle),
            "corrective retry prompt missing `{needle}`"
        );
    }

    let turns = h.engine.list_turn_usage(&run, false).await?;
    let judge_turns: Vec<_> = turns
        .iter()
        .filter(|t| t.member.as_str() == "judge-1-1")
        .collect();
    assert_eq!(judge_turns.len(), 2);
    assert!(
        judge_turns[0]
            .error_message
            .as_deref()
            .is_some_and(|e| e.contains(REFUSED_TOOL_ERROR_PREFIX)
                && !e.contains("agent reply has no JSON object:")),
        "first attempt should record refused-tool error, got {:?}",
        judge_turns[0].error_message
    );
    assert_eq!(judge_turns[1].outcome, TurnStatus::Completed);

    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn repeated_refused_tool_abort_escalates_with_clear_error_without_json_misreport() -> Res<()>
{
    let judge_attempts = Arc::new(AtomicUsize::new(0));
    let attempts_cl = Arc::clone(&judge_attempts);
    let script = Script::default();

    let h = Harness::with_handler(
        true,
        ProjectCheckRegistry::new(),
        move |req| {
            if req.lens == Some(VerifierLens::BlindJudge) && req.member.as_str() == "judge-1-1" {
                attempts_cl.fetch_add(1, Ordering::SeqCst);
                return Ok(refused_tool_outcome("execute: bash grep billing"));
            }
            respond(req, &script)
        },
        |_| {},
    )
    .await?;

    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "refused-retry-escalate",
                "tickets: rr2",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    let card = wait_env_card(&h, &run).await?;
    assert_eq!(
        judge_attempts.load(Ordering::SeqCst),
        2,
        "must stop after initial attempt + 1 corrective retry (no RecoveryPolicy retries)"
    );
    assert!(card.title.contains("tool request was denied"));
    let card_text = format!("{}\n{}", card.title, card.body);
    assert!(
        card_text.contains(REFUSED_TOOL_ERROR_PREFIX) && card_text.contains("execute: bash"),
        "expected refused-tool error on escalation card, got:\n{card_text}"
    );
    assert!(
        !card_text.contains("agent reply has no JSON object:"),
        "must not misreport refused-tool abort as missing JSON:\n{card_text}"
    );

    let turns = h.engine.list_turn_usage(&run, false).await?;
    let judge_turns: Vec<_> = turns
        .iter()
        .filter(|t| t.member.as_str() == "judge-1-1")
        .collect();
    assert_eq!(judge_turns.len(), 2);
    for t in &judge_turns {
        let err = t.error_message.as_deref().unwrap_or("");
        assert!(err.contains(REFUSED_TOOL_ERROR_PREFIX));
        assert!(!err.contains("agent reply has no JSON object:"));
    }

    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn accepted_mcp_submission_rescues_turn_before_refused_tool_retry() -> Res<()> {
    let judge_attempts = Arc::new(AtomicUsize::new(0));
    let attempts_cl = Arc::clone(&judge_attempts);
    let script = Script::default();

    let h = Harness::with_handler(
        true,
        ProjectCheckRegistry::new(),
        move |req| {
            if req.lens == Some(VerifierLens::BlindJudge) && req.member.as_str() == "judge-1-1" {
                attempts_cl.fetch_add(1, Ordering::SeqCst);
                let reviewed = manifest_review_files(&req.prompt);
                post_mcp_submit_blind_findings(req, &reviewed)?;
                return Ok(refused_tool_outcome("execute: run_command"));
            }
            respond(req, &script)
        },
        |_| {},
    )
    .await?;

    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "refused-mcp-rescue",
                "tickets: rr3",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    assert_eq!(
        judge_attempts.load(Ordering::SeqCst),
        1,
        "accepted MCP submission must rescue the turn without triggering a corrective retry"
    );

    let turns = h.engine.list_turn_usage(&run, false).await?;
    let judge_turns: Vec<_> = turns
        .iter()
        .filter(|t| t.member.as_str() == "judge-1-1")
        .collect();
    assert_eq!(judge_turns.len(), 1);
    assert_eq!(judge_turns[0].outcome, TurnStatus::Completed);

    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn non_blind_refused_tool_retry_omits_blind_only_tool_hints() -> Res<()> {
    let review_attempts = Arc::new(AtomicUsize::new(0));
    let seen_retry_prompt = Arc::new(Mutex::new(None::<String>));
    let attempts_cl = Arc::clone(&review_attempts);
    let prompt_cl = Arc::clone(&seen_retry_prompt);
    let script = Script::default();

    let h = Harness::with_handler(
        true,
        ProjectCheckRegistry::new(),
        move |req| {
            if req.lens == Some(VerifierLens::PlanReview) {
                let n = attempts_cl.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    return Ok(refused_tool_outcome("edit: write_file src/lib.rs"));
                }
                *prompt_cl
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(req.prompt.clone());
            }
            respond(req, &script)
        },
        |_| {},
    )
    .await?;

    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "non-blind-refused-retry",
                "tickets: rr4",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    assert_eq!(review_attempts.load(Ordering::SeqCst), 2);

    let retry_prompt = seen_retry_prompt
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .ok_or("expected non-blind corrective retry prompt")?;
    let (_, retry_section) = retry_prompt
        .split_once("## Corrective retry: refused tool call")
        .ok_or("missing corrective retry section")?;
    let retry_section = retry_section
        .split_once("\n# Reply\n")
        .map_or(retry_section, |(body, _)| body);
    assert!(
        retry_section.contains("edit: write_file src/lib.rs"),
        "{retry_section}"
    );
    for blind_only in [
        "search_export",
        "list_export_files",
        "submit_blind_findings",
    ] {
        assert!(
            !retry_section.contains(blind_only),
            "non-blind retry must not reference blind-only tool `{blind_only}`:\n{retry_section}"
        );
    }

    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn empty_and_malformed_judge_replies_share_one_correction() -> Res<()> {
    for (first, second) in [("  ", ""), ("invalid", ""), ("", "invalid")] {
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&attempts);
        let script = Script::default();
        let h = Harness::with_handler(
            true,
            ProjectCheckRegistry::new(),
            move |req| {
                if req.lens == Some(VerifierLens::BlindJudge) && req.member.as_str() == "judge-1-1"
                {
                    let n = counter.fetch_add(1, Ordering::SeqCst);
                    let mut outcome = clean_judge_reply(req);
                    outcome.final_text = if n == 0 { first } else { second }.to_owned();
                    return Ok(outcome);
                }
                respond(req, &script)
            },
            |_| {},
        )
        .await?;
        let run = h
            .engine
            .launch_run(
                spec(
                    &h.repo_entry.id,
                    "empty-judge",
                    "tickets: rr5",
                    Rigour::Standard,
                    None,
                ),
                Actor::Owner,
            )
            .await?;
        let card = wait_env_card(&h, &run).await?;
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert_eq!(card.body.contains("Empty response"), second.is_empty());
        assert_eq!(
            card.title.contains("returned no text or MCP submission"),
            second.is_empty()
        );
        let turns = h.engine.list_turn_usage(&run, false).await?;
        let judge: Vec<_> = turns
            .iter()
            .filter(|t| t.member.as_str() == "judge-1-1")
            .collect();
        assert_eq!(judge.len(), 2);
        for (turn, text) in judge.iter().zip([first, second]) {
            if text.trim().is_empty() {
                assert!(
                    matches!(&turn.outcome, TurnStatus::Failed(reason) if reason.contains("Empty response"))
                );
            }
        }
        h.engine.shutdown().await;
    }
    Ok(())
}
