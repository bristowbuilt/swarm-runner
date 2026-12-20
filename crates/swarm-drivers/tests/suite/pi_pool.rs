//! Pi RPC on the warm `StdioRpcPool`: worker reuse, crash eviction and respawn.

use std::time::Duration;

use swarm_core::ports::{DriverKind, TurnStatus};
use swarm_drivers::{DriverExecutor, LiveDriverExecutor};
use tokio::sync::watch;

use crate::support::{FAKE_PI, R, Scene};

const TURN: Duration = Duration::from_secs(20);

fn idle() -> watch::Receiver<bool> {
    watch::channel(false).1
}

fn pid(text: &str) -> Option<&str> {
    text.strip_prefix("pid=")?.split_whitespace().next()
}

#[tokio::test]
async fn pi_reuses_one_worker_then_respawns_after_a_crash() -> R {
    let scene = Scene::new()?;
    let fake = scene.script("pi", FAKE_PI)?;
    let exec = LiveDriverExecutor::default();
    let req = scene.request(DriverKind::PiRpc, &fake, "first")?;

    let first = exec.execute_turn(&req, TURN, idle()).await?;
    assert_eq!(first.status, TurnStatus::Completed, "{first:?}");
    assert!(first.final_text.ends_with("turn=1"), "{first:?}");
    let first_pid = pid(&first.final_text).ok_or("no pid")?.to_owned();
    assert_eq!(first.session_id, Some(format!("pi-sess-{first_pid}")));
    assert_eq!(
        (
            first.usage.input_tokens,
            first.usage.output_tokens,
            first.usage.cache_read_tokens
        ),
        (12, 5, 3),
        "usage counted once per assistant message"
    );
    assert_eq!(first.usage.cost_usd, Some(0.01));
    assert_eq!(exec.pi_pool().warm_count().await, 1);

    let mut again = scene.request(DriverKind::PiRpc, &fake, "second")?;
    again.session_id.clone_from(&first.session_id);
    let second = exec.execute_turn(&again, TURN, idle()).await?;
    assert_eq!(
        pid(&second.final_text),
        Some(first_pid.as_str()),
        "warm worker reused"
    );
    assert!(second.final_text.ends_with("turn=2"), "{second:?}");

    let crash = scene.request(DriverKind::PiRpc, &fake, "die now")?;
    let died = exec.execute_turn(&crash, TURN, idle()).await?;
    assert!(matches!(died.status, TurnStatus::Failed(_)), "{died:?}");
    assert_eq!(
        exec.pi_pool().warm_count().await,
        0,
        "crashed worker evicted"
    );

    let after = exec.execute_turn(&req, TURN, idle()).await?;
    assert_eq!(after.status, TurnStatus::Completed, "{after:?}");
    let new_pid = pid(&after.final_text).ok_or("no pid")?;
    assert_ne!(new_pid, first_pid, "respawned");
    assert!(after.final_text.ends_with("turn=1"));

    exec.shutdown().await;
    assert_eq!(exec.pi_pool().warm_count().await, 0);
    Ok(())
}

#[tokio::test]
async fn pi_workers_are_keyed_per_member() -> R {
    let scene = Scene::new()?;
    let fake = scene.script("pi", FAKE_PI)?;
    let exec = LiveDriverExecutor::default();
    let a = scene.request(DriverKind::PiRpc, &fake, "a")?;
    let mut b = scene.request(DriverKind::PiRpc, &fake, "b")?;
    b.member = swarm_core::ids::MemberName::parse("builder-2")?;
    let out_a = exec.execute_turn(&a, TURN, idle()).await?;
    let out_b = exec.execute_turn(&b, TURN, idle()).await?;
    assert_ne!(pid(&out_a.final_text), pid(&out_b.final_text));
    assert_eq!(exec.pi_pool().warm_count().await, 2);
    exec.release_run(&a.run_id).await;
    assert_eq!(exec.pi_pool().warm_count().await, 0);
    Ok(())
}

#[tokio::test]
async fn a_timed_out_pi_turn_keeps_the_usage_it_reported() -> R {
    let scene = Scene::new()?;
    let fake = scene.script("pi", FAKE_PI)?;
    let exec = LiveDriverExecutor::default();
    // Warm the pooled worker first so OS first-exec script startup cannot eat the 2s timeout.
    let warm = scene.request(DriverKind::PiRpc, &fake, "warm")?;
    let warm_out = exec.execute_turn(&warm, TURN, idle()).await?;
    assert_eq!(warm_out.status, TurnStatus::Completed, "{warm_out:?}");

    let req = scene.request(DriverKind::PiRpc, &fake, "stall")?;
    let out = exec
        .execute_turn(&req, Duration::from_secs(2), idle())
        .await?;
    assert_eq!(out.status, TurnStatus::TimedOut, "{out:?}");
    assert_eq!(
        (out.usage.input_tokens, out.usage.output_tokens),
        (7, 4),
        "{out:?}"
    );
    assert_eq!(out.usage.cost_usd, Some(0.02));
    assert_eq!(out.final_text, "half", "the partial text is kept too");
    exec.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn a_pi_crash_mid_turn_keeps_usage_and_partial_text() -> R {
    let scene = Scene::new()?;
    let fake = scene.script("pi", FAKE_PI)?;
    let exec = LiveDriverExecutor::default();
    let req = scene.request(DriverKind::PiRpc, &fake, "crash")?;
    let out = exec.execute_turn(&req, TURN, idle()).await?;
    assert!(matches!(out.status, TurnStatus::Failed(_)), "{out:?}");
    assert_eq!((out.usage.input_tokens, out.usage.output_tokens), (7, 4));
    assert_eq!(out.final_text, "half");
    assert_eq!(
        exec.pi_pool().warm_count().await,
        0,
        "crashed worker evicted"
    );
    Ok(())
}

#[tokio::test]
async fn a_silent_pi_turn_stalls_on_the_inactivity_limit_with_usage_kept() -> R {
    let scene = Scene::new()?;
    let fake = scene.script("pi", FAKE_PI)?;
    let exec = LiveDriverExecutor::default();
    // Warm the pooled worker first so OS first-exec script startup cannot eat the 1s limit.
    let warm = scene.request(DriverKind::PiRpc, &fake, "warm")?;
    let warm_out = exec.execute_turn(&warm, TURN, idle()).await?;
    assert_eq!(warm_out.status, TurnStatus::Completed, "{warm_out:?}");

    let mut req = scene.request(DriverKind::PiRpc, &fake, "stall")?;
    req.inactivity_timeout = Some(Duration::from_secs(1));
    let started = std::time::Instant::now();
    let out = exec.execute_turn(&req, TURN, idle()).await?;
    assert_eq!(out.status, TurnStatus::Stalled, "{out:?}");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "watchdog, not the turn timer"
    );
    assert_eq!((out.usage.input_tokens, out.usage.output_tokens), (7, 4));
    exec.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn a_terminal_pi_error_after_text_decides_the_status_and_keeps_the_text() -> R {
    let scene = Scene::new()?;
    let fake = scene.script("pi", FAKE_PI)?;
    let exec = LiveDriverExecutor::default();
    for (prompt, quota) in [("tool-quota", true), ("tool-error", false)] {
        let out = exec
            .execute_turn(
                &scene.request(DriverKind::PiRpc, &fake, prompt)?,
                TURN,
                idle(),
            )
            .await?;
        if quota {
            assert_eq!(out.status, TurnStatus::QuotaExhausted, "{out:?}");
        } else {
            assert_eq!(
                out.status,
                TurnStatus::Failed("terminated: socket hang up".into()),
                "{out:?}"
            );
        }
        assert_eq!(out.final_text, "Let me edit src/a.rs", "{out:?}");
        assert_eq!(out.usage.input_tokens, 7, "both messages counted");
    }

    let out = exec
        .execute_turn(
            &scene.request(DriverKind::PiRpc, &fake, "recover")?,
            TURN,
            idle(),
        )
        .await?;
    assert_eq!(out.status, TurnStatus::Completed, "pi retried: {out:?}");
    assert_eq!(out.final_text, "edited src/a.rs");
    exec.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn a_pi_worker_dying_with_a_quota_message_is_quota_exhausted() -> R {
    let scene = Scene::new()?;
    let fake = scene.script("pi", FAKE_PI)?;
    let exec = LiveDriverExecutor::default();
    let req = scene.request(DriverKind::PiRpc, &fake, "quota-die")?;
    let out = exec.execute_turn(&req, TURN, idle()).await?;
    assert_eq!(out.status, TurnStatus::QuotaExhausted, "{out:?}");
    assert!(
        out.final_text.contains("exceeded your current quota"),
        "{out:?}"
    );
    assert_eq!(exec.pi_pool().warm_count().await, 0, "dead worker evicted");
    Ok(())
}

#[tokio::test]
async fn pi_blind_turns_never_park_workers_and_release_member_evicts_selectively() -> R {
    let scene = Scene::new()?;
    let fake = scene.script("pi", FAKE_PI)?;
    let exec = LiveDriverExecutor::default();

    let mut blind = scene.request(DriverKind::PiRpc, &fake, "blind-1")?;
    blind.blinded = true;
    let b1 = exec.execute_turn(&blind, TURN, idle()).await?;
    assert_eq!(b1.status, TurnStatus::Completed, "{b1:?}");
    assert_eq!(
        exec.pi_pool().warm_count().await,
        0,
        "blind pi worker must not park"
    );
    let blind_pid1 = pid(&b1.final_text).ok_or("no pid")?.to_owned();
    let b2 = exec.execute_turn(&blind, TURN, idle()).await?;
    assert_eq!(b2.status, TurnStatus::Completed, "{b2:?}");
    assert_ne!(
        pid(&b2.final_text),
        Some(blind_pid1.as_str()),
        "second blind pi turn must spawn a fresh worker"
    );
    assert_eq!(exec.pi_pool().warm_count().await, 0);

    // Non-blind workers stay warm until selectively evicted via release_member.
    let alpha_req = scene.request(DriverKind::PiRpc, &fake, "a1")?;
    let mut beta_req = scene.request(DriverKind::PiRpc, &fake, "b1")?;
    beta_req.member = swarm_core::ids::MemberName::parse("builder-2")?;
    let alpha_first = exec.execute_turn(&alpha_req, TURN, idle()).await?;
    let beta_first = exec.execute_turn(&beta_req, TURN, idle()).await?;
    let alpha_pid = pid(&alpha_first.final_text).ok_or("no pid")?.to_owned();
    let beta_pid = pid(&beta_first.final_text).ok_or("no pid")?.to_owned();
    assert_eq!(exec.pi_pool().warm_count().await, 2);

    exec.release_member(&alpha_req.run_id, &alpha_req.member)
        .await;
    assert_eq!(exec.pi_pool().warm_count().await, 1);

    let mut beta_again = beta_req.clone();
    beta_again.session_id.clone_from(&beta_first.session_id);
    let beta_second = exec.execute_turn(&beta_again, TURN, idle()).await?;
    assert_eq!(pid(&beta_second.final_text), Some(beta_pid.as_str()));

    let alpha_second = exec.execute_turn(&alpha_req, TURN, idle()).await?;
    assert_ne!(pid(&alpha_second.final_text), Some(alpha_pid.as_str()));
    exec.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn pi_align_session_failure_aborts_unrequested_and_blind_turns() -> R {
    let scene = Scene::new()?;
    let fake = scene.script(
        "pi-align-fail",
        r#"
sid="pi-sess-$$"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"type":"get_state"'*)
      printf '{"type":"response","id":"%s","command":"get_state","success":true,"data":{"sessionId":"%s"}}\n' "$id" "$sid" ;;
    *'"type":"new_session"'*|*'"type":"switch_session"'*)
      printf '{"type":"response","id":"%s","success":false,"error":"cannot switch"}\n' "$id" ;;
    *'"type":"prompt"'*)
      printf '{"type":"response","id":"%s","command":"prompt","success":true}\n' "$id"
      printf '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"ran"}],"usage":{"input":1,"output":1}}}\n'
      printf '{"type":"agent_end","messages":[]}\n' ;;
  esac
done
"#,
    )?;
    let exec = LiveDriverExecutor::default();

    // Turn 1 warms the worker.
    let req = scene.request(DriverKind::PiRpc, &fake, "first")?;
    let first = exec.execute_turn(&req, TURN, idle()).await?;
    assert_eq!(first.status, TurnStatus::Completed, "{first:?}");
    assert_eq!(exec.pi_pool().warm_count().await, 1);

    // Turn 2 has session_id = None (unrequested session) on a used worker -> `new_session`
    // fails -> must return Failed and evict the worker instead of continuing in prior session.
    let second = exec.execute_turn(&req, TURN, idle()).await?;
    assert!(
        matches!(second.status, TurnStatus::Failed(ref msg) if msg.contains("align session")),
        "expected align_session failure, got {second:?}"
    );
    assert_eq!(exec.pi_pool().warm_count().await, 0);

    // Blinded turn with a leaked session_id ignores it: never calls `switch_session` and completes.
    let mut blind_switch = scene.request(DriverKind::PiRpc, &fake, "blind-switch")?;
    blind_switch.blinded = true;
    blind_switch.session_id = Some("other-session".to_owned());
    let third = exec.execute_turn(&blind_switch, TURN, idle()).await?;
    assert_eq!(third.status, TurnStatus::Completed, "{third:?}");
    assert_ne!(third.session_id.as_deref(), Some("other-session"));
    assert_eq!(exec.pi_pool().warm_count().await, 0);

    // Non-blind turn with an explicit session_id still warns and continues.
    let mut non_blind_switch = scene.request(DriverKind::PiRpc, &fake, "open-switch")?;
    non_blind_switch.session_id = Some("other-session".to_owned());
    let fourth = exec.execute_turn(&non_blind_switch, TURN, idle()).await?;
    assert_eq!(fourth.status, TurnStatus::Completed, "{fourth:?}");
    exec.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn pi_blind_turn_ignores_leaked_session_id_and_never_calls_switch_session() -> R {
    let scene = Scene::new()?;
    let switch_marker = scene.base.join("switch-called");
    let script = format!(
        r#"
sid="pi-sess-$$"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"type":"get_state"'*)
      printf '{{"type":"response","id":"%s","command":"get_state","success":true,"data":{{"sessionId":"%s"}}}}\n' "$id" "$sid" ;;
    *'"type":"switch_session"'*)
      touch '{}'
      printf '{{"type":"response","id":"%s","success":false,"error":"switch forbidden"}}\n' "$id" ;;
    *'"type":"prompt"'*)
      printf '{{"type":"response","id":"%s","command":"prompt","success":true}}\n' "$id"
      printf '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"pid=%s"}}],"usage":{{"input":1,"output":1}}}}}}\n' "$$"
      printf '{{"type":"agent_end","messages":[]}}\n' ;;
  esac
done
"#,
        switch_marker.display()
    );
    let fake = scene.script("pi-no-switch", &script)?;
    let exec = LiveDriverExecutor::default();

    let mut req = scene.request(DriverKind::PiRpc, &fake, "batch-1")?;
    req.blinded = true;
    req.session_id = Some("leaked-sess".to_owned());
    let first = exec.execute_turn(&req, TURN, idle()).await?;
    assert_eq!(first.status, TurnStatus::Completed, "{first:?}");
    let pid1 = pid(&first.final_text).ok_or("no pid")?.to_owned();
    assert_ne!(first.session_id.as_deref(), Some("leaked-sess"));
    assert_eq!(exec.pi_pool().warm_count().await, 0);

    req.prompt = "batch-2".to_owned();
    let second = exec.execute_turn(&req, TURN, idle()).await?;
    assert_eq!(second.status, TurnStatus::Completed, "{second:?}");
    let pid2 = pid(&second.final_text).ok_or("no pid")?.to_owned();
    assert_ne!(pid1, pid2, "second blind batch must spawn a fresh process");
    assert_ne!(second.session_id.as_deref(), Some("leaked-sess"));
    assert!(
        !switch_marker.exists(),
        "switch_session must never run on blind turn"
    );
    assert_eq!(exec.pi_pool().warm_count().await, 0);
    exec.shutdown().await;
    Ok(())
}
