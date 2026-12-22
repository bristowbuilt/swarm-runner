//! Real fake-CLI subprocess tests for the one-shot Claude and Codex drivers.

use std::time::{Duration, Instant};

use swarm_core::ports::{DriverKind, TurnStatus};
use swarm_core::types::SandboxMode;
use swarm_drivers::{DriverExecutor, LiveDriverExecutor, TurnLimiter};
use tokio::sync::watch;

use crate::support::{FAKE_CLAUDE, FAKE_CODEX, R, Scene, path_str, sandbox_usable};

const TURN: Duration = Duration::from_secs(20);

fn idle() -> watch::Receiver<bool> {
    watch::channel(false).1
}

#[tokio::test]
async fn claude_reports_session_usage_cost_then_resumes() -> R {
    let scene = Scene::new()?;
    let fake = scene.script("claude", FAKE_CLAUDE)?;
    let exec = LiveDriverExecutor::new(TurnLimiter::new(2));
    let req = scene.request(DriverKind::ClaudeCli, &fake, "hello")?;
    let first = exec.execute_turn(&req, TURN, idle()).await?;
    assert_eq!(first.status, TurnStatus::Completed, "{first:?}");
    assert_eq!(first.session_id.as_deref(), Some("claude-sess-1"));
    assert!(
        first.final_text.starts_with("resume= prompt=hello"),
        "{first:?}"
    );
    assert_eq!(first.usage.input_tokens, 120);
    assert_eq!(first.usage.output_tokens, 50);
    assert_eq!(first.usage.cache_read_tokens, 30);
    assert_eq!(first.usage.cost_usd, Some(0.25));

    let mut second = scene.request(DriverKind::ClaudeCli, &fake, "again")?;
    second.session_id = first.session_id;
    let resumed = exec.execute_turn(&second, TURN, idle()).await?;
    assert!(
        resumed
            .final_text
            .starts_with("resume=claude-sess-1 prompt=again"),
        "{resumed:?}"
    );
    assert_eq!(resumed.session_id.as_deref(), Some("claude-sess-1"));
    Ok(())
}

#[tokio::test]
async fn claude_quota_exit_is_quota_exhausted() -> R {
    let scene = Scene::new()?;
    let fake = scene.script("claude", FAKE_CLAUDE)?;
    let req = scene.request(DriverKind::ClaudeCli, &fake, "quota please")?;
    let out = LiveDriverExecutor::default()
        .execute_turn(&req, TURN, idle())
        .await?;
    assert_eq!(out.status, TurnStatus::QuotaExhausted, "{out:?}");
    Ok(())
}

#[tokio::test]
async fn a_clean_exit_whose_reply_is_a_quota_notice_is_quota_exhausted() -> R {
    let scene = Scene::new()?;
    let fake = scene.script("claude", FAKE_CLAUDE)?;
    let exec = LiveDriverExecutor::default();
    let notice = scene.request(DriverKind::ClaudeCli, &fake, "notice")?;
    let out = exec.execute_turn(&notice, TURN, idle()).await?;
    assert_eq!(out.status, TurnStatus::QuotaExhausted, "{out:?}");
    assert!(
        out.final_text.contains("Individual quota reached"),
        "{out:?}"
    );
    let mention = scene.request(DriverKind::ClaudeCli, &fake, "mention")?;
    let out = exec.execute_turn(&mention, TURN, idle()).await?;
    assert_eq!(out.status, TurnStatus::Completed, "{out:?}");
    Ok(())
}

#[tokio::test]
async fn a_silent_cli_turn_stalls_on_the_inactivity_limit() -> R {
    let scene = Scene::new()?;
    let fake = scene.script("claude", FAKE_CLAUDE)?;
    let mut req = scene.request(DriverKind::ClaudeCli, &fake, "sleep")?;
    req.inactivity_timeout = Some(Duration::from_secs(1));
    let exec = std::sync::Arc::new(LiveDriverExecutor::default());
    let started_marker = scene.wt().join("started");
    let (touch_exec, run_id, member) = (
        std::sync::Arc::clone(&exec),
        req.run_id.clone(),
        req.member.clone(),
    );
    // Keep the inactivity clock alive until the fake has printed its init line and created
    // `started`, so startup jitter under heavy load never trips the 1 s limit early.
    let startup_keepalive = tokio::spawn(async move {
        while !started_marker.exists() {
            touch_exec.touch_activity(&run_id, &member);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });
    let started = Instant::now();
    let out = exec.execute_turn(&req, TURN, idle()).await?;
    startup_keepalive.abort();
    assert_eq!(out.status, TurnStatus::Stalled, "{out:?}");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "watchdog, not the turn timer"
    );
    assert_eq!(out.session_id.as_deref(), Some("claude-sess-1"));
    Ok(())
}

#[tokio::test]
async fn claude_runs_under_enforced_sandbox() -> R {
    if !sandbox_usable() {
        eprintln!("skipping enforced driver test: no usable sandbox backend");
        return Ok(());
    }
    let scene = Scene::new()?;
    let fake = scene.script("claude", FAKE_CLAUDE)?;
    let mut req = scene.request(DriverKind::ClaudeCli, &fake, "write")?;
    req.sandbox.mode = SandboxMode::Enforced;
    req.env
        .insert("OUTSIDE".into(), path_str(&scene.base.join("outside"))?);
    let out = LiveDriverExecutor::default()
        .execute_turn(&req, TURN, idle())
        .await?;
    assert_eq!(out.status, TurnStatus::Completed, "{out:?}");
    assert!(out.final_text.ends_with("inside=yes outside=no"), "{out:?}");
    assert!(scene.wt().join("inside.txt").exists());
    assert!(!scene.base.join("outside/escape.txt").exists());
    Ok(())
}

#[tokio::test]
async fn codex_reports_thread_usage_then_resumes() -> R {
    let scene = Scene::new()?;
    let fake = scene.script("codex", FAKE_CODEX)?;
    let exec = LiveDriverExecutor::default();
    let req = scene.request(DriverKind::CodexCli, &fake, "hello")?;
    let first = exec.execute_turn(&req, TURN, idle()).await?;
    assert_eq!(first.status, TurnStatus::Completed, "{first:?}");
    assert_eq!(first.final_text, "mode=new");
    assert_eq!(first.session_id.as_deref(), Some("codex-thread-1"));
    assert_eq!(
        (first.usage.input_tokens, first.usage.cache_read_tokens),
        (100, 20)
    );
    assert_eq!(first.usage.output_tokens, 40);

    let mut second = scene.request(DriverKind::CodexCli, &fake, "again")?;
    second.session_id = first.session_id;
    let resumed = exec.execute_turn(&second, TURN, idle()).await?;
    assert_eq!(resumed.final_text, "mode=resume");
    assert_eq!(resumed.session_id.as_deref(), Some("codex-thread-1"));
    Ok(())
}

#[tokio::test]
async fn codex_gets_a_private_home_that_shares_only_login_and_sessions() -> R {
    if !sandbox_usable() {
        eprintln!("skipping enforced driver test: no usable sandbox backend");
        return Ok(());
    }
    let scene = Scene::new()?;
    let real = scene.base.join("codex");
    for file in ["auth.json", "config.toml", "AGENTS.md"] {
        std::fs::write(real.join(file), "old")?;
    }
    let fake = scene.script(
        "codex",
        r#"
cat >/dev/null
printf new > "$CODEX_HOME/auth.json"; touch "$CODEX_HOME/state.sqlite"
touch "$CODEX_HOME/sessions/s.jsonl" 2>/dev/null
printf hacked 2>/dev/null > "$REAL/config.toml"
printf '{"type":"item.completed","item":{"type":"agent_message","text":"%s"}}\n' "$(ls "$CODEX_HOME" | tr '\n' ' ')"
printf '{"type":"turn.completed","usage":{}}\n'
"#,
    )?;
    for (blinded, seen) in [
        (false, "auth.json auth.lock sessions state.sqlite"),
        (true, "auth.json auth.lock state.sqlite"),
    ] {
        std::fs::write(real.join("auth.json"), "old")?;
        let mut req = scene.request(DriverKind::CodexCli, &fake, "x")?;
        req.blinded = blinded;
        req.sandbox.mode = SandboxMode::Enforced;
        req.env.insert("REAL".into(), path_str(&real)?);
        let out = LiveDriverExecutor::default()
            .execute_turn(&req, TURN, idle())
            .await?;
        assert_eq!(out.final_text.trim(), seen, "{out:?}");
        // A refreshed login reaches the owner's file; nothing else there is writable.
        assert_eq!(std::fs::read_to_string(real.join("auth.json"))?, "new");
        assert_eq!(std::fs::read_to_string(real.join("config.toml"))?, "old");
        assert!(!real.join("state.sqlite").exists());
    }
    assert!(real.join("sessions/s.jsonl").exists());
    Ok(())
}

#[tokio::test]
async fn codex_timeout_kills_the_turn() -> R {
    let scene = Scene::new()?;
    let fake = scene.script("codex", FAKE_CODEX)?;
    let req = scene.request(DriverKind::CodexCli, &fake, "sleep")?;
    let started = Instant::now();
    let out = LiveDriverExecutor::default()
        .execute_turn(&req, Duration::from_millis(400), idle())
        .await?;
    assert_eq!(out.status, TurnStatus::TimedOut);
    assert!(started.elapsed() < Duration::from_secs(10));
    Ok(())
}

#[tokio::test]
async fn claude_cancel_keeps_session_and_stops_fast() -> R {
    let scene = Scene::new()?;
    let fake = scene.script("claude", FAKE_CLAUDE)?;
    let req = scene.request(DriverKind::ClaudeCli, &fake, "sleep")?;
    let (tx, rx) = watch::channel(false);
    let started_marker = scene.wt().join("started");
    tokio::spawn(async move {
        // Cancel only once the fake has printed its session line and is sleeping.
        while !started_marker.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        let _ = tx.send(true);
    });
    let started = Instant::now();
    let out = LiveDriverExecutor::default()
        .execute_turn(&req, TURN, rx)
        .await?;
    assert_eq!(out.status, TurnStatus::Cancelled);
    assert_eq!(out.session_id.as_deref(), Some("claude-sess-1"));
    assert!(started.elapsed() < Duration::from_secs(10));
    Ok(())
}

#[tokio::test]
async fn missing_binary_is_a_sandbox_error() -> R {
    let scene = Scene::new()?;
    let req = scene.request(DriverKind::ClaudeCli, "/nonexistent/claude", "x")?;
    let err = LiveDriverExecutor::default()
        .execute_turn(&req, TURN, idle())
        .await;
    assert!(
        matches!(err, Err(swarm_drivers::DriverError::Sandbox(_))),
        "{err:?}"
    );
    Ok(())
}

#[tokio::test]
async fn claude_result_ends_the_turn_even_if_the_cli_lingers() -> R {
    let scene = Scene::new()?;
    let fake = scene.script("claude", FAKE_CLAUDE)?;
    let req = scene.request(DriverKind::ClaudeCli, &fake, "linger")?;
    let started = Instant::now();
    let out = LiveDriverExecutor::default()
        .execute_turn(&req, TURN, idle())
        .await?;
    assert_eq!(out.status, TurnStatus::Completed, "{out:?}");
    assert!(
        out.final_text.starts_with("resume= prompt=linger"),
        "{out:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(10));
    Ok(())
}

#[tokio::test]
async fn codex_blind_turns_never_resume_or_return_a_session() -> R {
    let scene = Scene::new()?;
    let fake = scene.script("codex", FAKE_CODEX)?;
    let mut blind = scene.request(DriverKind::CodexCli, &fake, "judge")?;
    blind.blinded = true;
    let exec = LiveDriverExecutor::default();
    blind.session_id = Some("private".to_owned());
    let out = exec.execute_turn(&blind, TURN, idle()).await?;
    assert_eq!(out.status, TurnStatus::Completed);
    assert_eq!(out.final_text, "mode=new");
    assert_eq!(out.session_id, None);
    Ok(())
}

#[tokio::test]
async fn claude_deduplicates_cumulative_session_cost_across_turns_and_restarts() -> R {
    let scene = Scene::new()?;
    let fake = scene.script(
        "claude-cum",
        r#"
prompt=$(cat)
sid=$(printf '%s' "$prompt" | cut -d: -f1)
cost=$(printf '%s' "$prompt" | cut -d: -f2)
printf '{"type":"system","subtype":"init","session_id":"%s"}\n' "$sid"
printf '{"type":"result","subtype":"success","is_error":false,"result":"ok","session_id":"%s","total_cost_usd":%s,"usage":{"input_tokens":10,"output_tokens":5}}\n' "$sid" "$cost"
"#,
    )?;
    let approx = |got: Option<f64>, want: f64| {
        assert!(
            got.is_some_and(|v| (v - want).abs() < 1e-9),
            "got {got:?}, want {want}"
        );
    };

    let exec = LiveDriverExecutor::default();
    let t1 = scene.request(DriverKind::ClaudeCli, &fake, "sess-1:0.25")?;
    let o1 = exec.execute_turn(&t1, TURN, idle()).await?;
    approx(o1.usage.cost_usd, 0.25);

    // In-process resumed turn emits cumulative 0.60 -> charged only the 0.35 delta.
    let mut t2 = scene.request(DriverKind::ClaudeCli, &fake, "sess-1:0.60")?;
    t2.session_id = Some("sess-1".to_owned());
    t2.prior_session_cost_micros = Some(250_000);
    let o2 = exec.execute_turn(&t2, TURN, idle()).await?;
    approx(o2.usage.cost_usd, 0.35);

    // Session counter restart (`0.20 < 0.60`) charges 0.20 and resets the in-memory baseline;
    // the next turn (`0.35`) prefers the in-memory 0.20 over RunStore's accumulated 0.80.
    let mut t2b = scene.request(DriverKind::ClaudeCli, &fake, "sess-1:0.20")?;
    t2b.session_id = Some("sess-1".to_owned());
    t2b.prior_session_cost_micros = Some(600_000);
    let o2b = exec.execute_turn(&t2b, TURN, idle()).await?;
    approx(o2b.usage.cost_usd, 0.20);

    let mut t2c = scene.request(DriverKind::ClaudeCli, &fake, "sess-1:0.35")?;
    t2c.session_id = Some("sess-1".to_owned());
    t2c.prior_session_cost_micros = Some(800_000);
    let o2c = exec.execute_turn(&t2c, TURN, idle()).await?;
    approx(o2c.usage.cost_usd, 0.15);

    // Simulated Hub restart: fresh executor has empty in-memory map, uses `prior_session_cost_micros`.
    let restarted = LiveDriverExecutor::default();
    let mut t3 = scene.request(DriverKind::ClaudeCli, &fake, "sess-1:1.00")?;
    t3.session_id = Some("sess-1".to_owned());
    t3.prior_session_cost_micros = Some(600_000);
    let o3 = restarted.execute_turn(&t3, TURN, idle()).await?;
    approx(o3.usage.cost_usd, 0.40);

    // Brand-new session_id distinct from request.session_id must not subtract old session's spend.
    let mut t4 = scene.request(DriverKind::ClaudeCli, &fake, "sess-2:0.15")?;
    t4.session_id = Some("sess-1".to_owned());
    t4.prior_session_cost_micros = Some(1_000_000);
    let o4 = restarted.execute_turn(&t4, TURN, idle()).await?;
    approx(o4.usage.cost_usd, 0.15);

    restarted.release_run(&t4.run_id).await;
    Ok(())
}

/// Writing a large prompt over stdin touches the inactivity clock as chunks drain and on EOF,
/// so a quiet CLI that takes part of the window to consume stdin does not stall prematurely.
#[tokio::test]
async fn stdin_prompt_completion_touches_inactivity_clock() -> R {
    let scene = Scene::new()?;
    let big_prompt = "P".repeat(256 * 1024);
    let mut req = scene.request(DriverKind::ClaudeCli, "/bin/sh", &big_prompt)?;
    req.command = Some(vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        "sleep 0.6; cat >/dev/null; sleep 0.6; printf '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"consumed\",\"session_id\":\"s-stdin\"}\\n'"
            .to_owned(),
        "slow-stdin".to_owned(),
    ]);
    // Total silence (1.2s) exceeds the 1.0s inactivity limit, but stdin EOF happens at ~0.6s
    // and touches the inactivity clock so the remaining 0.6s completes cleanly.
    req.inactivity_timeout = Some(Duration::from_secs(1));
    let out = LiveDriverExecutor::default()
        .execute_turn(&req, TURN, idle())
        .await?;
    assert_eq!(out.status, TurnStatus::Completed, "{out:?}");
    assert_eq!(out.final_text, "consumed");
    assert!(
        swarm_sandbox::env::is_login_shell_path_warm(),
        "login_shell_path must be warmed before turn clocks start"
    );
    Ok(())
}
