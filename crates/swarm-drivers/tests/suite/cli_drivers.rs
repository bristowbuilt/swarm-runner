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
async fn codex_refuses_blind_and_scout_turns() -> R {
    let scene = Scene::new()?;
    let fake = scene.script("codex", FAKE_CODEX)?;
    let mut blind = scene.request(DriverKind::CodexCli, &fake, "judge")?;
    blind.blinded = true;
    let mut scout = scene.request(DriverKind::CodexCli, &fake, "look")?;
    scout.role = swarm_core::types::RoleId::Scout;
    let exec = LiveDriverExecutor::default();
    for req in [blind, scout] {
        let err = exec.execute_turn(&req, TURN, idle()).await;
        assert!(
            matches!(err, Err(swarm_drivers::DriverError::Protocol(_))),
            "{err:?}"
        );
    }
    Ok(())
}
