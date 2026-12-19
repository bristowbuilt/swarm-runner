//! Real-process drills for Part 2:
//! - (a) Backstop timer starts after `TurnLimiter::acquire`, so queued turns never time out
//!   while waiting for a slot.
//! - (b) Text-then-quota turns preserve earlier text AND carry the bounded provider error on
//!   `TurnOutcome::error`.
//! - (c) Inactivity watchdog counts in-flight tool calls (up to the hard turn timeout) and
//!   external `touch_activity` signals (MCP calls) as activity, while stalling silent agents
//!   that have no tool call in progress.

use std::sync::Arc;
use std::time::Duration;

use swarm_core::ids::MemberName;
use swarm_core::ports::{DETAIL_OUTPUT_BYTES, DriverKind, TurnStatus};
use swarm_drivers::{DriverExecutor, LiveDriverExecutor, TurnLimiter};
use tokio::sync::watch;

use crate::support::{R, Scene};

fn warm_scene() -> R<Scene> {
    // Warm the process-wide login-shell PATH cache before starting short millisecond timers.
    let _ = swarm_sandbox::platform::login_shell_path();
    Scene::new()
}

fn sh_request(
    scene: &Scene,
    driver: DriverKind,
    script: &str,
    prompt: &str,
) -> R<swarm_core::ports::TurnRequest> {
    let mut req = scene.request(driver, "/bin/sh", prompt)?;
    req.command = Some(vec!["/bin/sh".to_owned(), script.to_owned()]);
    Ok(req)
}

/// Part 2a: with a limiter of 1 and 2 concurrent turns (each taking 500ms, turn timeout 800ms,
/// watchdog grace 100ms), the queued second turn waits ~500ms before starting and finishes at
/// ~1000ms (> 800ms + 100ms) without timing out.
#[tokio::test]
async fn queued_turn_does_not_time_out_while_waiting_for_slot() -> R {
    let scene = warm_scene()?;
    let script = scene.script(
        "slow-ok-claude",
        r#"
IFS= read -r prompt
sleep 0.50
printf '{"type":"system","subtype":"init","session_id":"s-q"}\n'
printf '{"type":"result","subtype":"success","is_error":false,"result":"done:%s","session_id":"s-q","usage":{"input_tokens":5,"output_tokens":3}}\n' "$prompt"
"#,
    )?;
    let exec = Arc::new(
        LiveDriverExecutor::new(TurnLimiter::new(1))
            .with_watchdog_grace(Duration::from_millis(100)),
    );
    let mut r1 = sh_request(&scene, DriverKind::ClaudeCli, &script, "first\n")?;
    r1.member = MemberName::parse("judge-1-1")?;
    let mut r2 = sh_request(&scene, DriverKind::ClaudeCli, &script, "second\n")?;
    r2.member = MemberName::parse("judge-1-2")?;

    let (_tx, rx) = watch::channel(false);
    let timeout = Duration::from_millis(800);
    let (e1, e2) = (Arc::clone(&exec), Arc::clone(&exec));
    let (rx1, rx2) = (rx.clone(), rx);
    let (o1, o2) = tokio::join!(
        async move { e1.execute_turn(&r1, timeout, rx1).await },
        async move { e2.execute_turn(&r2, timeout, rx2).await },
    );
    let (o1, o2) = (o1?, o2?);
    assert_eq!(o1.status, TurnStatus::Completed, "{o1:?}");
    assert_eq!(o2.status, TurnStatus::Completed, "{o2:?}");
    assert_eq!(o1.final_text, "done:first");
    assert_eq!(o2.final_text, "done:second");
    assert!(o1.usage.input_tokens > 0 && o2.usage.input_tokens > 0);
    Ok(())
}

/// Part 2a (negative case): a turn that hangs *after* acquiring its slot still times out.
#[tokio::test]
async fn hung_turn_after_acquiring_slot_still_times_out() -> R {
    let scene = warm_scene()?;
    let script = scene.script("hang-claude", "cat >/dev/null\nsleep 30\n")?;
    let exec =
        LiveDriverExecutor::new(TurnLimiter::new(1)).with_watchdog_grace(Duration::from_millis(50));
    let req = sh_request(&scene, DriverKind::ClaudeCli, &script, "hang\n")?;
    let (_tx, rx) = watch::channel(false);
    let out = exec
        .execute_turn(&req, Duration::from_millis(200), rx)
        .await?;
    assert_eq!(out.status, TurnStatus::TimedOut, "{out:?}");
    Ok(())
}

/// Part 2b: a turn that prints assistant text and then hits a provider quota error keeps BOTH
/// the earlier text (`final_text`) AND the bounded provider message (`error`).
#[tokio::test]
async fn text_then_quota_preserves_text_and_carries_bounded_provider_error() -> R {
    let scene = warm_scene()?;
    let script = scene.script(
        "text-then-quota",
        r#"
prompt=$(cat)
printf '{"type":"assistant","message":{"content":[{"type":"text","text":"Already inspected src/lib.rs"}]},"session_id":"s-1"}\n'
case "$prompt" in
  *huge*)
    pad=$(awk 'BEGIN { for (i=0; i<6000; i++) printf "x"; }')
    printf '{"type":"result","subtype":"error","is_error":true,"result":"%s Claude AI usage limit reached|1700000000","session_id":"s-1"}\n' "$pad" ;;
  *)
    printf '{"type":"result","subtype":"error","is_error":true,"result":"Claude AI usage limit reached|1700000000","session_id":"s-1"}\n' ;;
esac
"#,
    )?;
    let exec = LiveDriverExecutor::default();
    let (_tx, rx) = watch::channel(false);

    let req = sh_request(&scene, DriverKind::ClaudeCli, &script, "normal\n")?;
    let out = exec
        .execute_turn(&req, Duration::from_secs(5), rx.clone())
        .await?;
    assert_eq!(out.status, TurnStatus::QuotaExhausted);
    assert_eq!(out.final_text, "Already inspected src/lib.rs");
    assert_eq!(
        out.error.as_deref(),
        Some("Claude AI usage limit reached|1700000000")
    );

    let huge_req = sh_request(&scene, DriverKind::ClaudeCli, &script, "huge\n")?;
    let huge = exec
        .execute_turn(&huge_req, Duration::from_secs(5), rx)
        .await?;
    assert_eq!(huge.status, TurnStatus::QuotaExhausted);
    let err = huge.error.as_deref().ok_or("missing error on huge quota")?;
    assert!(
        err.len() <= DETAIL_OUTPUT_BYTES,
        "error must be bounded: {} bytes",
        err.len()
    );
    assert!(err.contains("Claude AI usage limit reached"));
    Ok(())
}

/// Part 2c: Claude stand-in starts a tool call and stays completely silent past
/// `inactivity_timeout`, then finishes -> NOT stalled; without a tool call -> Stalled; silent
/// AFTER the tool finishes -> Stalled.
#[tokio::test]
async fn claude_in_flight_tool_call_prevents_inactivity_stall_and_idle_silence_stalls() -> R {
    let scene = warm_scene()?;
    let script = scene.script(
        "claude-tool-watchdog",
        r#"
IFS= read -r prompt
printf '{"type":"system","subtype":"init","session_id":"s-w"}\n'
case "$prompt" in
  *tool-quiet*)
    printf '{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"cargo build"}}]}}\n'
    sleep 0.7
    printf '{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"ok"}]}}\n'
    printf '{"type":"result","subtype":"success","is_error":false,"result":"build finished","session_id":"s-w"}\n' ;;
  *stall-after-tool*)
    printf '{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_2","name":"Bash","input":{}}]}}\n'
    printf '{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_2","content":"ok"}]}}\n'
    sleep 5 ;;
  *)
    printf '{"type":"assistant","message":{"content":[{"type":"text","text":"thinking..."}]}}\n'
    sleep 5 ;;
esac
"#,
    )?;
    let exec = LiveDriverExecutor::default();
    let (_tx, rx) = watch::channel(false);

    let mut req = sh_request(&scene, DriverKind::ClaudeCli, &script, "tool-quiet\n")?;
    req.inactivity_timeout = Some(Duration::from_millis(250));
    let out = exec
        .execute_turn(&req, Duration::from_secs(5), rx.clone())
        .await?;
    assert_eq!(out.status, TurnStatus::Completed, "{out:?}");
    assert_eq!(out.final_text, "build finished");

    let mut idle_req = sh_request(&scene, DriverKind::ClaudeCli, &script, "silent-no-tool\n")?;
    idle_req.inactivity_timeout = Some(Duration::from_millis(250));
    let stalled = exec
        .execute_turn(&idle_req, Duration::from_secs(5), rx.clone())
        .await?;
    assert_eq!(stalled.status, TurnStatus::Stalled, "{stalled:?}");

    let mut post_req = sh_request(&scene, DriverKind::ClaudeCli, &script, "stall-after-tool\n")?;
    post_req.inactivity_timeout = Some(Duration::from_millis(250));
    let post_stalled = exec
        .execute_turn(&post_req, Duration::from_secs(5), rx)
        .await?;
    assert_eq!(post_stalled.status, TurnStatus::Stalled, "{post_stalled:?}");
    Ok(())
}

/// Part 2c across Codex, Pi, and ACP stand-in processes: an in-flight tool call keeps the turn
/// alive past `inactivity_timeout`, while silence without a tool call stalls.
#[tokio::test]
async fn codex_pi_and_acp_tool_calls_count_as_activity() -> R {
    let scene = warm_scene()?;
    let codex = scene.script(
        "codex-tool-watchdog",
        r#"
IFS= read -r prompt
printf '{"type":"thread.started","thread_id":"t-w"}\n'
case "$prompt" in
  *tool*)
    printf '{"type":"item.started","item":{"id":"cmd_1","type":"command_execution","command":"cargo test"}}\n'
    sleep 0.65
    printf '{"type":"item.completed","item":{"id":"cmd_1","type":"command_execution","exit_code":0}}\n'
    printf '{"type":"item.completed","item":{"id":"msg_1","type":"agent_message","text":"codex-ok"}}\n'
    printf '{"type":"turn.completed","usage":{"input_tokens":10,"output_tokens":5}}\n' ;;
  *) sleep 5 ;;
esac
"#,
    )?;
    let pi = scene.script(
        "pi-tool-watchdog",
        r#"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"type":"get_state"'*)
      printf '{"type":"response","id":"%s","command":"get_state","success":true,"data":{"sessionId":"pi-w"}}\n' "$id" ;;
    *'"type":"prompt"'*)
      printf '{"type":"response","id":"%s","command":"prompt","success":true}\n' "$id"
      case "$line" in
        *tool*)
          printf '{"type":"tool_execution_start","toolCallId":"tc-1","toolName":"bash"}\n'
          sleep 0.65
          printf '{"type":"tool_execution_end","toolCallId":"tc-1","toolName":"bash"}\n'
          printf '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"pi-ok"}],"usage":{"input":4,"output":2}}}\n'
          printf '{"type":"agent_end","messages":[]}\n' ;;
        *) sleep 5 ;;
      esac ;;
  esac
done
"#,
    )?;
    let acp = scene.script(
        "acp-tool-watchdog",
        r#"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":false},"authMethods":[]}}\n' "$id" ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"acp-w"}}\n' "$id" ;;
    *'"method":"session/set_config_option"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id" ;;
    *'"method":"session/prompt"'*)
      case "$line" in
        *tool*)
          printf '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call","toolCallId":"acp-tc-1","status":"in_progress"}}}\n'
          sleep 0.65
          printf '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call_update","toolCallId":"acp-tc-1","status":"completed"}}}\n'
          printf '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"acp-ok"}}}}\n'
          printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id" ;;
        *) sleep 5 ;;
      esac ;;
  esac
done
"#,
    )?;

    let exec = LiveDriverExecutor::default();
    let (_tx, rx) = watch::channel(false);
    for (driver, bin, want) in [
        (DriverKind::CodexCli, codex, "codex-ok"),
        (DriverKind::PiRpc, pi, "pi-ok"),
        (DriverKind::Acp, acp, "acp-ok"),
    ] {
        let mut req = sh_request(&scene, driver, &bin, "tool\n")?;
        req.inactivity_timeout = Some(Duration::from_millis(250));
        let ok = exec
            .execute_turn(&req, Duration::from_secs(5), rx.clone())
            .await?;
        assert_eq!(ok.status, TurnStatus::Completed, "{driver:?}: {ok:?}");
        assert_eq!(ok.final_text, want);

        let mut silent = sh_request(&scene, driver, &bin, "silent\n")?;
        silent.inactivity_timeout = Some(Duration::from_millis(250));
        let stalled = exec
            .execute_turn(&silent, Duration::from_secs(5), rx.clone())
            .await?;
        assert_eq!(
            stalled.status,
            TurnStatus::Stalled,
            "{driver:?}: {stalled:?}"
        );
    }
    exec.shutdown().await;
    Ok(())
}

/// Part 2c: `touch_activity` (invoked by the Hub MCP server on agent calls) keeps a silent turn
/// alive past `inactivity_timeout` without writing to stdout/stderr.
#[tokio::test]
async fn external_activity_touch_resets_inactivity_watchdog() -> R {
    let scene = warm_scene()?;
    let script = scene.script(
        "silent-mcp-claude",
        r#"
IFS= read -r _
sleep 0.7
printf '{"type":"result","subtype":"success","is_error":false,"result":"mcp-alive","session_id":"s-m"}\n'
"#,
    )?;
    let exec = Arc::new(LiveDriverExecutor::default());
    let mut req = sh_request(&scene, DriverKind::ClaudeCli, &script, "quiet\n")?;
    req.inactivity_timeout = Some(Duration::from_millis(250));
    let (run_id, member) = (req.run_id.clone(), req.member.clone());
    let toucher = Arc::clone(&exec);
    let pinger = tokio::spawn(async move {
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            toucher.touch_activity(&run_id, &member);
        }
    });
    let (_tx, rx) = watch::channel(false);
    let out = exec.execute_turn(&req, Duration::from_secs(5), rx).await?;
    pinger.abort();
    assert_eq!(out.status, TurnStatus::Completed, "{out:?}");
    assert_eq!(out.final_text, "mcp-alive");
    Ok(())
}
