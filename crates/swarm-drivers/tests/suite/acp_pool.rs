//! ACP on the warm `StdioRpcPool`: handshake, warm reuse, `session/load`, MCP passthrough on
//! blind turns, permission answers, per-turn cost, and cancellation.

use std::time::Duration;

use swarm_core::ports::{DriverKind, TurnStatus};
use swarm_drivers::mcp::MCP_CONFIG_ENV;
use swarm_drivers::{DriverExecutor, LiveDriverExecutor};
use tokio::sync::watch;

use crate::support::{FAKE_ACP, R, Scene, path_str};

const TURN: Duration = Duration::from_secs(20);

fn idle() -> watch::Receiver<bool> {
    watch::channel(false).1
}

fn field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.split_whitespace()
        .find_map(|kv| kv.strip_prefix(key)?.strip_prefix('='))
}

#[tokio::test]
async fn acp_new_session_then_warm_reuse_then_load() -> R {
    let scene = Scene::new()?;
    let fake = scene.script("agy", FAKE_ACP)?;
    let exec = LiveDriverExecutor::default();
    let req = scene.request(DriverKind::Acp, &fake, "hello")?;

    let first = exec.execute_turn(&req, TURN, idle()).await?;
    assert_eq!(first.status, TurnStatus::Completed, "{first:?}");
    let pid = field(&first.final_text, "pid").ok_or("no pid")?.to_owned();
    let session = first.session_id.clone().ok_or("no session")?;
    assert_eq!(session, format!("acp-{pid}-1"));
    assert_eq!(field(&first.final_text, "session"), Some(session.as_str()));
    assert_eq!(field(&first.final_text, "loaded"), Some("no"));
    assert_eq!(
        (
            first.usage.input_tokens,
            first.usage.output_tokens,
            first.usage.cache_read_tokens
        ),
        (7, 3, 2)
    );
    assert_eq!(first.usage.cost_usd, Some(0.5));

    let mut warm = scene.request(DriverKind::Acp, &fake, "again")?;
    warm.session_id = Some(session.clone());
    let second = exec.execute_turn(&warm, TURN, idle()).await?;
    assert_eq!(
        field(&second.final_text, "pid"),
        Some(pid.as_str()),
        "warm reuse"
    );
    assert_eq!(second.session_id.as_deref(), Some(session.as_str()));
    assert_eq!(
        second.usage.cost_usd,
        Some(0.75),
        "only this turn's cost increase"
    );

    // A cold worker resumes the conversation through `session/load`.
    exec.shutdown().await;
    let third = exec.execute_turn(&warm, TURN, idle()).await?;
    assert_ne!(field(&third.final_text, "pid"), Some(pid.as_str()));
    assert_eq!(field(&third.final_text, "loaded"), Some("yes"));
    assert_eq!(third.session_id.as_deref(), Some(session.as_str()));
    assert!(
        !third.final_text.contains("old history"),
        "replayed history is not this turn's text"
    );
    assert_eq!(
        third.usage.cost_usd,
        Some(0.75),
        "the replayed running cost belongs to earlier turns"
    );
    exec.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn acp_resume_after_a_hub_restart_charges_the_unrecorded_cost() -> R {
    let scene = Scene::new()?;
    let fake = scene.script("agy", FAKE_ACP)?;
    let exec = LiveDriverExecutor::default();
    let mut req = scene.request(DriverKind::Acp, &fake, "resume")?;
    req.session_id = Some("acp-old-1".to_owned());
    // The Hub recorded $1.00 for this session; the replayed history reached $1.25 (a turn cut
    // off by a restart never reported its $0.25).
    req.prior_session_cost_micros = Some(1_000_000);
    let out = exec.execute_turn(&req, TURN, idle()).await?;
    assert_eq!(field(&out.final_text, "loaded"), Some("yes"));
    assert_eq!(
        out.usage.cost_usd,
        Some(1.0),
        "this turn's $0.75 plus the lost turn's $0.25"
    );
    exec.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn acp_blind_turn_keeps_mcp_and_refuses_shell() -> R {
    let scene = Scene::new()?;
    let fake = scene.script("agy", FAKE_ACP)?;
    let config = scene.base.join("mcp.json");
    std::fs::write(
        &config,
        r#"{"mcpServers":{"swarm":{"command":"mcp-bridge","args":["--token","t"],"env":{"K":"V"}}}}"#,
    )?;
    let mut req = scene.request(DriverKind::Acp, &fake, "perm check")?;
    req.blinded = true;
    req.env.insert(MCP_CONFIG_ENV.into(), path_str(&config)?);
    let out = LiveDriverExecutor::default()
        .execute_turn(&req, TURN, idle())
        .await?;
    assert_eq!(out.status, TurnStatus::Completed, "{out:?}");
    assert_eq!(field(&out.final_text, "mcp"), Some("yes"));
    assert_eq!(field(&out.final_text, "perm"), Some("no"));

    req.blinded = false;
    let open = LiveDriverExecutor::default()
        .execute_turn(&req, TURN, idle())
        .await?;
    assert_eq!(field(&open.final_text, "perm"), Some("yes"));
    Ok(())
}

#[tokio::test]
async fn acp_cancel_sends_session_cancel_and_keeps_the_worker() -> R {
    let scene = Scene::new()?;
    let fake = scene.script("agy", FAKE_ACP)?;
    let exec = LiveDriverExecutor::default();
    let first = exec
        .execute_turn(
            &scene.request(DriverKind::Acp, &fake, "warm up")?,
            TURN,
            idle(),
        )
        .await?;
    let pid = field(&first.final_text, "pid").ok_or("no pid")?.to_owned();

    let mut slow = scene.request(DriverKind::Acp, &fake, "slow work")?;
    slow.session_id.clone_from(&first.session_id);
    let (tx, rx) = watch::channel(false);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let _ = tx.send(true);
    });
    let cancelled = exec.execute_turn(&slow, TURN, rx).await?;
    assert_eq!(cancelled.status, TurnStatus::Cancelled);
    assert_eq!(cancelled.session_id, first.session_id);
    assert_eq!(
        exec.acp_pool().warm_count().await,
        1,
        "settled worker parked"
    );

    let mut next = scene.request(DriverKind::Acp, &fake, "after")?;
    next.session_id.clone_from(&first.session_id);
    let after = exec.execute_turn(&next, TURN, idle()).await?;
    assert_eq!(field(&after.final_text, "pid"), Some(pid.as_str()));
    exec.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn acp_timeout_evicts_the_worker() -> R {
    let scene = Scene::new()?;
    let fake = scene.script("agy", FAKE_ACP)?;
    let exec = LiveDriverExecutor::default();
    let req = scene.request(DriverKind::Acp, &fake, "slow forever")?;
    let out = exec
        .execute_turn(&req, Duration::from_secs(2), idle())
        .await?;
    assert_eq!(out.status, TurnStatus::TimedOut);
    assert!(out.session_id.is_some());
    assert_eq!(exec.acp_pool().warm_count().await, 0);
    Ok(())
}
