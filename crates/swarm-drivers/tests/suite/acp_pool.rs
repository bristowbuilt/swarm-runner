//! ACP on the warm `StdioRpcPool`: handshake, warm reuse, `session/load`, MCP passthrough on
//! blind turns, permission answers, per-turn cost, and cancellation.

use std::time::Duration;

use swarm_core::ports::{DriverKind, TurnStatus};
use swarm_drivers::acp_wire::{REFUSED_TOOL_ERROR_PREFIX, is_refused_tool_error};
use swarm_drivers::mcp::MCP_CONFIG_ENV;
use swarm_drivers::recovery::{FailureClass, classify_turn_failure};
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
    // Warm the pooled worker first so OS first-exec script startup cannot eat the 2s timeout.
    let warm = scene.request(DriverKind::Acp, &fake, "warm")?;
    let warm_out = exec.execute_turn(&warm, TURN, idle()).await?;
    assert_eq!(warm_out.status, TurnStatus::Completed, "{warm_out:?}");
    assert_eq!(exec.acp_pool().warm_count().await, 1);

    let mut req = scene.request(DriverKind::Acp, &fake, "slow forever")?;
    req.session_id = warm_out.session_id;
    let out = exec
        .execute_turn(&req, Duration::from_secs(2), idle())
        .await?;
    assert_eq!(out.status, TurnStatus::TimedOut);
    assert!(out.session_id.is_some());
    assert_eq!(exec.acp_pool().warm_count().await, 0);
    Ok(())
}

#[tokio::test]
async fn an_acp_crash_charges_only_the_increase_and_the_resumed_session_stays_right() -> R {
    let scene = Scene::new()?;
    let fake = scene.script("agy", FAKE_ACP)?;
    let exec = LiveDriverExecutor::default();
    let first = exec
        .execute_turn(
            &scene.request(DriverKind::Acp, &fake, "hello")?,
            TURN,
            idle(),
        )
        .await?;
    assert_eq!(first.usage.cost_usd, Some(0.5));
    let session = first.session_id.clone().ok_or("no session")?;

    // The warm session's running total moves 0.5 → 1.25, then the agent dies.
    let mut crash = scene.request(DriverKind::Acp, &fake, "crash")?;
    crash.session_id = Some(session.clone());
    let died = exec.execute_turn(&crash, TURN, idle()).await?;
    assert!(matches!(died.status, TurnStatus::Failed(_)), "{died:?}");
    assert_eq!(died.final_text, "half");
    assert_eq!(died.usage.cost_usd, Some(0.75), "only this turn's increase");
    assert_eq!(died.session_id.as_deref(), Some(session.as_str()));

    // A fresh worker loads the session; the Hub has charged 0.5 + 0.75 for it so far.
    let mut next = scene.request(DriverKind::Acp, &fake, "again")?;
    next.session_id = Some(session);
    next.prior_session_cost_micros = Some(1_250_000);
    let after = exec.execute_turn(&next, TURN, idle()).await?;
    assert_eq!(field(&after.final_text, "loaded"), Some("yes"));
    assert_eq!(after.usage.cost_usd, Some(0.75), "running total 1.25 → 2");
    exec.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn a_silent_acp_handshake_stalls_on_the_inactivity_limit() -> R {
    let scene = Scene::new()?;
    let fake = scene.script("agy", "sleep 30\n")?;
    let exec = LiveDriverExecutor::default();
    let mut req = scene.request(DriverKind::Acp, &fake, "hello")?;
    req.inactivity_timeout = Some(Duration::from_secs(1));
    let started = std::time::Instant::now();
    let out = exec.execute_turn(&req, TURN, idle()).await?;
    assert_eq!(out.status, TurnStatus::Stalled, "{out:?}");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "watchdog, not the turn timer"
    );
    Ok(())
}

#[tokio::test]
async fn acp_turns_that_cannot_start_stay_spawn_failures() -> R {
    let scene = Scene::new()?;
    let auth = scene.script(
        "agy-auth",
        r#"while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"authMethods":[{"id":"oauth"}]}}\n' "$id" ;;
    *'"method":"authenticate"'*)
      printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32000,"message":"not signed in"}}\n' "$id" ;;
  esac
done
"#,
    )?;
    let exec = LiveDriverExecutor::default();
    let result = exec
        .execute_turn(&scene.request(DriverKind::Acp, &auth, "hi")?, TURN, idle())
        .await;
    assert_eq!(
        classify_turn_failure(&result),
        Some(FailureClass::SpawnFailure),
        "{result:?}"
    );

    // A bad MCP config is found inside the turn, after the handshake: still a spawn failure.
    let fake = scene.script("agy", FAKE_ACP)?;
    let mut req = scene.request(DriverKind::Acp, &fake, "hi")?;
    req.env.insert(
        MCP_CONFIG_ENV.into(),
        path_str(&scene.base.join("missing.json"))?,
    );
    let result = exec.execute_turn(&req, TURN, idle()).await;
    assert_eq!(
        classify_turn_failure(&result),
        Some(FailureClass::SpawnFailure),
        "{result:?}"
    );
    Ok(())
}

#[tokio::test]
async fn acp_blind_turns_never_park_workers_on_completion_or_cancel() -> R {
    let scene = Scene::new()?;
    let fake = scene.script("agy", FAKE_ACP)?;
    let exec = LiveDriverExecutor::default();

    let mut req = scene.request(DriverKind::Acp, &fake, "blind-1")?;
    req.blinded = true;
    let first = exec.execute_turn(&req, TURN, idle()).await?;
    assert_eq!(first.status, TurnStatus::Completed, "{first:?}");
    assert_eq!(
        exec.acp_pool().warm_count().await,
        0,
        "blind worker must not park after completion"
    );
    let pid1 = field(&first.final_text, "pid").ok_or("no pid")?.to_owned();

    let second = exec.execute_turn(&req, TURN, idle()).await?;
    assert_eq!(second.status, TurnStatus::Completed, "{second:?}");
    assert_ne!(
        field(&second.final_text, "pid"),
        Some(pid1.as_str()),
        "second blind turn must spawn a fresh worker"
    );
    assert_eq!(exec.acp_pool().warm_count().await, 0);

    // A cancelled-settled blind turn must also close immediately instead of parking.
    let mut slow = scene.request(DriverKind::Acp, &fake, "slow blind")?;
    slow.blinded = true;
    let (tx, rx) = watch::channel(false);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let _ = tx.send(true);
    });
    let cancelled = exec.execute_turn(&slow, TURN, rx).await?;
    assert_eq!(cancelled.status, TurnStatus::Cancelled, "{cancelled:?}");
    assert_eq!(
        exec.acp_pool().warm_count().await,
        0,
        "blind worker must not park after settled cancel"
    );
    Ok(())
}

#[tokio::test]
async fn acp_release_member_evicts_only_the_target_member() -> R {
    let scene = Scene::new()?;
    let fake = scene.script("agy", FAKE_ACP)?;
    let exec = LiveDriverExecutor::default();

    let alpha_req = scene.request(DriverKind::Acp, &fake, "a1")?;
    let mut beta_req = scene.request(DriverKind::Acp, &fake, "b1")?;
    beta_req.member = swarm_core::ids::MemberName::parse("builder-2")?;

    let alpha_first = exec.execute_turn(&alpha_req, TURN, idle()).await?;
    let beta_first = exec.execute_turn(&beta_req, TURN, idle()).await?;
    let alpha_pid = field(&alpha_first.final_text, "pid")
        .ok_or("no pid")?
        .to_owned();
    let beta_pid = field(&beta_first.final_text, "pid")
        .ok_or("no pid")?
        .to_owned();
    assert_eq!(exec.acp_pool().warm_count().await, 2);

    // Evicting a different run_id leaves both workers warm.
    let other_run = swarm_core::ids::RunId::parse("run-other")?;
    exec.release_member(&other_run, &alpha_req.member).await;
    assert_eq!(exec.acp_pool().warm_count().await, 2);

    // Evicting builder-1 closes only builder-1; builder-2 stays warm.
    exec.release_member(&alpha_req.run_id, &alpha_req.member)
        .await;
    assert_eq!(exec.acp_pool().warm_count().await, 1);

    let mut beta_next = beta_req.clone();
    beta_next.session_id.clone_from(&beta_first.session_id);
    let beta_second = exec.execute_turn(&beta_next, TURN, idle()).await?;
    assert_eq!(
        field(&beta_second.final_text, "pid"),
        Some(beta_pid.as_str()),
        "builder-2 kept its warm worker"
    );

    let alpha_second = exec.execute_turn(&alpha_req, TURN, idle()).await?;
    assert_ne!(
        field(&alpha_second.final_text, "pid"),
        Some(alpha_pid.as_str()),
        "builder-1 respawned after release_member"
    );
    exec.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn acp_blind_turn_ignores_leaked_session_id_and_never_calls_session_load() -> R {
    let scene = Scene::new()?;
    let fake = scene.script("agy", FAKE_ACP)?;
    let exec = LiveDriverExecutor::default();

    let mut req = scene.request(DriverKind::Acp, &fake, "batch-1")?;
    req.blinded = true;
    req.session_id = Some("leaked-sess".to_owned());
    let first = exec.execute_turn(&req, TURN, idle()).await?;
    assert_eq!(first.status, TurnStatus::Completed, "{first:?}");
    let pid1 = field(&first.final_text, "pid").ok_or("no pid")?.to_owned();
    assert_eq!(field(&first.final_text, "loaded"), Some("no"));
    assert_ne!(first.session_id.as_deref(), Some("leaked-sess"));
    assert_eq!(exec.acp_pool().warm_count().await, 0);

    req.prompt = "batch-2".to_owned();
    let second = exec.execute_turn(&req, TURN, idle()).await?;
    assert_eq!(second.status, TurnStatus::Completed, "{second:?}");
    let pid2 = field(&second.final_text, "pid").ok_or("no pid")?.to_owned();
    assert_ne!(pid1, pid2, "second blind batch must spawn a fresh process");
    assert_eq!(field(&second.final_text, "loaded"), Some("no"));
    assert_ne!(second.session_id.as_deref(), Some("leaked-sess"));
    assert_ne!(second.session_id, first.session_id);
    assert_eq!(exec.acp_pool().warm_count().await, 0);
    exec.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn acp_refused_tool_empty_abort_fails_with_prefix_and_avoids_quota_classification() -> R {
    let scene = Scene::new()?;
    let fake = scene.script("agy", FAKE_ACP)?;
    let exec = LiveDriverExecutor::default();

    let mut req = scene.request(DriverKind::Acp, &fake, "refuse-abort")?;
    req.blinded = true;
    let res = exec.execute_turn(&req, TURN, idle()).await;
    let out = res.as_ref().map_err(|e| format!("unexpected err: {e}"))?;
    match &out.status {
        TurnStatus::Failed(reason) => {
            assert!(reason.starts_with(REFUSED_TOOL_ERROR_PREFIX), "{reason}");
            assert!(is_refused_tool_error(reason), "{reason}");
            assert!(reason.contains("rg -n foo src/"), "{reason}");
        }
        other => return Err(format!("expected Failed, got {other:?}").into()),
    }
    assert_eq!(classify_turn_failure(&res), Some(FailureClass::Transient));

    let mut quota_req = scene.request(DriverKind::Acp, &fake, "refuse-quota-abort")?;
    quota_req.blinded = true;
    let quota_turn = exec.execute_turn(&quota_req, TURN, idle()).await;
    let quota_out = quota_turn
        .as_ref()
        .map_err(|e| format!("unexpected err: {e}"))?;
    match &quota_out.status {
        TurnStatus::Failed(reason) => {
            assert!(reason.starts_with(REFUSED_TOOL_ERROR_PREFIX), "{reason}");
            assert!(is_refused_tool_error(reason), "{reason}");
            assert!(reason.contains("quota"), "{reason}");
        }
        other => {
            return Err(format!("expected Failed (not QuotaExhausted), got {other:?}").into());
        }
    }
    assert_eq!(
        classify_turn_failure(&quota_turn),
        Some(FailureClass::Transient)
    );
    exec.shutdown().await;
    Ok(())
}
