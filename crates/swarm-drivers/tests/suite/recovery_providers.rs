//! Failure classification, recovery decisions, provider probes, and the mock executor.

use std::time::Duration;

use swarm_core::ports::{DriverKind, TurnStatus};
use swarm_core::types::UsageMetrics;
use swarm_drivers::acp_wire::{REFUSED_TOOL_ERROR_PREFIX, is_refused_tool_error};
use swarm_drivers::recovery::{
    FailureClass, RecoveryDecision, RecoveryPolicy, classify_turn_failure, looks_like_quota_error,
    looks_like_quota_reply, looks_like_rate_limit,
};
use swarm_drivers::{DriverError, DriverExecutor, MockDriverExecutor};
use tokio::sync::watch;

use crate::support::{R, Scene};

fn failed(reason: &str) -> Result<swarm_core::ports::TurnOutcome, DriverError> {
    Ok(MockDriverExecutor::completed(
        "s",
        "",
        UsageMetrics::default(),
    ))
    .map(|mut o| {
        o.status = TurnStatus::Failed(reason.to_owned());
        o
    })
}

#[test]
fn failures_classify_by_status_error_and_text() {
    let ok = Ok(MockDriverExecutor::completed(
        "s",
        "done",
        UsageMetrics::default(),
    ));
    assert_eq!(classify_turn_failure(&ok), None);
    assert_eq!(
        classify_turn_failure(&Ok(MockDriverExecutor::quota_exhausted())),
        Some(FailureClass::QuotaExhausted)
    );
    assert_eq!(
        classify_turn_failure(&failed("HTTP 429 Too Many Requests")),
        Some(FailureClass::RateLimited)
    );
    assert_eq!(
        classify_turn_failure(&failed("insufficient_quota")),
        Some(FailureClass::QuotaExhausted)
    );
    assert_eq!(
        classify_turn_failure(&failed("stream closed")),
        Some(FailureClass::Transient)
    );
    let spawn = Err(DriverError::Sandbox(
        swarm_sandbox::SandboxError::ExecutableNotFound("x".into()),
    ));
    assert_eq!(
        classify_turn_failure(&spawn),
        Some(FailureClass::SpawnFailure)
    );
    let interrupted = |status| {
        failed("").map(|mut o| {
            o.status = status;
            o
        })
    };
    assert_eq!(
        classify_turn_failure(&interrupted(TurnStatus::TimedOut)),
        Some(FailureClass::TimedOut)
    );
    assert_eq!(
        classify_turn_failure(&interrupted(TurnStatus::Cancelled)),
        Some(FailureClass::Cancelled)
    );
}

#[test]
fn quota_backs_off_then_fails_over_and_transient_retries_once() {
    let policy = RecoveryPolicy::default();
    let retry = |secs| RecoveryDecision::Retry {
        delay: Duration::from_secs(secs),
    };
    assert_eq!(policy.decide(FailureClass::QuotaExhausted, 0), retry(15));
    assert_eq!(policy.decide(FailureClass::QuotaExhausted, 2), retry(60));
    assert_eq!(
        policy.decide(FailureClass::QuotaExhausted, 3),
        RecoveryDecision::FailOver
    );
    assert_eq!(policy.decide(FailureClass::RateLimited, 1), retry(30));
    assert_eq!(
        policy.decide(FailureClass::RateLimited, 3),
        RecoveryDecision::Escalate
    );
    assert_eq!(policy.decide(FailureClass::Transient, 0), retry(2));
    assert_eq!(
        policy.decide(FailureClass::Transient, 1),
        RecoveryDecision::Escalate
    );
    assert_eq!(
        policy.decide(FailureClass::SpawnFailure, 0),
        RecoveryDecision::FailOver
    );
    assert_eq!(
        policy.decide(FailureClass::TimedOut, 0),
        RecoveryDecision::Escalate
    );
    assert_eq!(
        policy.decide(FailureClass::Cancelled, 0),
        RecoveryDecision::Abort
    );
}

#[test]
fn throttle_heuristics_ignore_incidental_numbers() {
    assert!(looks_like_rate_limit("HTTP/1.1 429 Too Many Requests"));
    assert!(looks_like_rate_limit("529 Overloaded"));
    assert!(!looks_like_rate_limit("panicked at src/foo.rs:429:7"));
    assert!(!looks_like_rate_limit("transport error for builder-429"));
    assert!(looks_like_quota_error("Your credit balance is too low"));
    assert!(!looks_like_rate_limit(
        "429 RESOURCE_EXHAUSTED (check quota)"
    ));
}

#[test]
fn quota_error_ignores_field_names_and_matches_real_errors() {
    for benign in [
        "I1220 22:21:24.167248 26 server_oauth.go:385] applyAuthResult: email=user@example.com, authMethod=consumer, quotaProject=",
        "quotaProject=my-project",
        "quota_project=my-project",
        "quota-project=my-project",
        "quotaUser=alice",
        "quota_user=alice",
        "quota-user=alice",
    ] {
        assert!(!looks_like_quota_error(benign), "should ignore {benign:?}");
    }
    for quota in [
        "RESOURCE_EXHAUSTED: check quota",
        "429 RESOURCE_EXHAUSTED (check quota)",
        "insufficient_quota",
        "quota_exceeded",
        "out of quota",
        "Your credit balance is too low",
        "You exceeded your current quota",
        "Individual quota reached. Please upgrade.",
        "diff followup quota 429",
        "Claude AI usage limit reached",
    ] {
        assert!(looks_like_quota_error(quota), "should match {quota:?}");
    }
}

#[cfg(unix)]
#[test]
fn provider_probe_reports_version_and_failures() -> R {
    use swarm_drivers::providers::{discover_provider, discover_providers};
    let scene = Scene::new()?;
    let ok = scene.script("claude", "echo 'fake-claude 1.2.3'\necho extra\n")?;
    let health = discover_provider(DriverKind::ClaudeCli, Some(&ok));
    assert!(health.available, "{health:?}");
    assert_eq!(health.version.as_deref(), Some("fake-claude 1.2.3"));
    assert!(health.path.is_some());

    let broken = scene.script("codex", "exit 2\n")?;
    let health = discover_provider(DriverKind::CodexCli, Some(&broken));
    assert!(!health.available);
    assert!(health.detail.contains("exited"), "{health:?}");

    let missing = discover_provider(DriverKind::PiRpc, Some("/nonexistent/pi"));
    assert!(!missing.available && missing.path.is_none());
    assert!(missing.detail.contains("not found"));

    let all = discover_providers();
    let drivers: Vec<DriverKind> = all.iter().map(|h| h.driver).collect();
    assert_eq!(
        drivers,
        [
            DriverKind::ClaudeCli,
            DriverKind::CodexCli,
            DriverKind::PiRpc,
            DriverKind::Acp
        ]
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn discover_provider_with_env_uses_declared_path_and_passthrough() -> R {
    use swarm_core::config::EnvConfig;
    use swarm_drivers::providers::discover_provider_with_env;
    let scene = Scene::new()?;
    let bin = scene.script(
        "claude",
        "printf 'fake-claude %s\\n' \"${CARGO_MANIFEST_DIR:-missing}\"\n",
    )?;
    let bin_dir = std::path::Path::new(&bin)
        .parent()
        .ok_or("no parent")?
        .to_string_lossy()
        .into_owned();
    let cfg = EnvConfig {
        path: vec![bin_dir],
        passthrough: vec!["CARGO_MANIFEST_DIR".to_owned()],
    };
    let health = discover_provider_with_env(DriverKind::ClaudeCli, None, &cfg);
    assert!(health.available, "{health:?}");
    let want_dir = std::env::var("CARGO_MANIFEST_DIR")?;
    assert_eq!(
        health.version.as_deref(),
        Some(format!("fake-claude {want_dir}").as_str())
    );
    Ok(())
}

#[tokio::test]
async fn mock_scripts_handlers_records_and_cancels() -> R {
    let scene = Scene::new()?;
    let req = scene.request(DriverKind::ClaudeCli, "claude", "do it")?;
    let usage = UsageMetrics {
        input_tokens: 5,
        output_tokens: 6,
        cache_read_tokens: 1,
        cost_usd: Some(0.1),
        duration_ms: 0,
    };
    let mock = MockDriverExecutor::new();
    mock.push_outcome(MockDriverExecutor::completed(
        "s-1",
        "scripted",
        usage.clone(),
    ))
    .push_outcome(MockDriverExecutor::quota_exhausted())
    .push_error(DriverError::Protocol("boom".into()));
    let idle = || watch::channel(false).1;
    let first = mock
        .execute_turn(&req, Duration::from_secs(1), idle())
        .await?;
    assert_eq!(
        (first.final_text.as_str(), first.usage),
        ("scripted", usage)
    );
    let second = mock
        .execute_turn(&req, Duration::from_secs(1), idle())
        .await?;
    assert_eq!(second.status, TurnStatus::QuotaExhausted);
    assert!(
        mock.execute_turn(&req, Duration::from_secs(1), idle())
            .await
            .is_err()
    );
    let echo = mock
        .execute_turn(&req, Duration::from_secs(1), idle())
        .await?;
    assert_eq!(echo.final_text, "mock builder-1: do it");
    let (tx, rx) = watch::channel(true);
    let cancelled = mock.execute_turn(&req, Duration::from_secs(1), rx).await?;
    drop(tx);
    assert_eq!(cancelled.status, TurnStatus::Cancelled);
    assert_eq!(mock.requests().len(), 5);

    let handled = MockDriverExecutor::with_handler(|r| {
        Ok(MockDriverExecutor::completed(
            "h",
            &r.prompt.to_uppercase(),
            UsageMetrics::default(),
        ))
    });
    let dyn_exec: &dyn DriverExecutor = &handled;
    let out = dyn_exec
        .execute_turn(&req, Duration::from_secs(1), idle())
        .await?;
    assert_eq!(out.final_text, "DO IT");
    Ok(())
}

#[test]
fn only_a_reply_that_is_a_quota_notice_counts_as_quota() {
    for notice in [
        "\u{26a0} Individual quota reached. Please upgrade your subscription to increase your \
         limits. Resets in 6h18m17s.",
        "Claude AI usage limit reached. Your limit will reset at 5pm.",
        "You exceeded your current quota, please check your plan and billing details.",
        "Claude AI usage limit reached|1741234567",
        "5-hour limit reached \u{2219} resets 3pm",
        "Weekly limit reached",
        "Opus weekly limit reached \u{2219} resets Mon 9am",
        "Out of extra usage",
        "You're out of extra usage \u{b7} resets 3pm",
    ] {
        assert!(looks_like_quota_reply(notice), "{notice}");
    }
    for work in [
        "",
        r#"{"verdict":"pass","note":"quota reached handling looks right; try again path ok"}"#,
        "Added a retry when the API says quota reached; the UI now says try again later.",
        "Fixed `quota exceeded` handling so users can upgrade.",
        "Weekly limit reached is now shown in the settings page, see the diff",
        "Out of extra usage handling is done; the banner shows it.",
        "Weekly limit reached|see src/limits.rs",
        &format!(
            "Quota reached. Please upgrade. {}",
            "More detail. ".repeat(40)
        ),
    ] {
        assert!(!looks_like_quota_reply(work), "{work}");
    }
}

#[test]
fn refused_tool_errors_never_classify_as_quota_or_rate_limit() {
    for title in [
        r#"execute: rg -n "quota" crates/"#,
        "execute: rg -n 'HTTP 429 Too Many Requests' crates/",
        "execute: rg -n 'rate limit' crates/",
        "execute: rg -n 'credit balance' crates/",
    ] {
        let reason = format!("{REFUSED_TOOL_ERROR_PREFIX}{title}");
        assert!(is_refused_tool_error(&reason));
        assert_eq!(
            classify_turn_failure(&failed(&reason)),
            Some(FailureClass::Transient),
            "refused-tool abort must classify as Transient, not quota/rate-limit: {reason}"
        );
    }
    assert!(!is_refused_tool_error("RESOURCE_EXHAUSTED: check quota"));
    assert!(!is_refused_tool_error("HTTP 429 Too Many Requests"));
}
