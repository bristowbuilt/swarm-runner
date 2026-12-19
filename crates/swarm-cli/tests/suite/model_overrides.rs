//! CLI parsing, conflict enforcement, and HTTP payload forwarding tests for
//! `--models-json`, `--lens`, and `--target-lens`.

use std::ffi::OsString;
use std::path::Path;
use std::sync::{Arc, Mutex};

use clap::Parser;
use serde_json::{Value, json};
use swarm_app::HUB_SERVICE;
use swarm_cli::{Cli, Command, DecisionsCommand, run_cli_output};
use swarm_core::types::{ModelFamily, VerifierLens};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
    let mut full = vec!["swarm-runner"];
    full.extend_from_slice(args);
    Cli::try_parse_from(full)
}

fn os(args: &[&str]) -> Vec<OsString> {
    std::iter::once("swarm-runner")
        .chain(args.iter().copied())
        .map(OsString::from)
        .collect()
}

#[test]
fn run_accepts_models_json_flag() -> Res<()> {
    let raw = r#"{"default":{"driver":"acp","provider":"antigravity","model":"gemini-pro"}}"#;
    let cli = parse(&["run", "--repo", "r1", "--goal", "g", "--models-json", raw])?;
    match cli.command {
        Command::Run(a) => assert_eq!(a.models_json.as_deref(), Some(raw)),
        other => return Err(format!("expected Run, got {other:?}").into()),
    }
    Ok(())
}

#[test]
fn reassign_lens_parses_and_conflicts_with_role_and_member() -> Res<()> {
    let cli = parse(&[
        "reassign",
        "run-1",
        "--lens",
        "diff-review",
        "--provider",
        "openai",
        "--model",
        "gpt-5",
    ])?;
    match cli.command {
        Command::Reassign(a) => {
            assert!(a.role.is_none());
            assert!(a.member.is_none());
            let lens: VerifierLens = a.lens.ok_or("no lens")?.into();
            assert_eq!(lens, VerifierLens::DiffReview);
        }
        other => return Err(format!("expected Reassign, got {other:?}").into()),
    }

    for conflict in [
        &[
            "reassign",
            "run-1",
            "--role",
            "verifier",
            "--lens",
            "diff-review",
            "--provider",
            "openai",
            "--model",
            "gpt-5",
        ][..],
        &[
            "reassign",
            "run-1",
            "--lens",
            "blind-judge",
            "--member",
            "judge-1-1",
            "--provider",
            "openai",
            "--model",
            "gpt-5",
        ][..],
        &[
            "reassign",
            "run-1",
            "--role",
            "verifier",
            "--member",
            "judge-1-1",
            "--provider",
            "openai",
            "--model",
            "gpt-5",
        ][..],
        &[
            "reassign",
            "run-1",
            "--role",
            "verifier",
            "--lens",
            "plan-review",
            "--member",
            "judge-1-1",
            "--provider",
            "openai",
            "--model",
            "gpt-5",
        ][..],
    ] {
        assert!(
            parse(conflict).is_err(),
            "expected conflict for {conflict:?}"
        );
    }
    Ok(())
}

#[test]
fn decisions_approve_target_lens_parses_and_conflicts() -> Res<()> {
    let cli = parse(&[
        "decisions",
        "approve",
        "run-1",
        "card-1",
        "--provider",
        "openai",
        "--model",
        "gpt-5",
        "--target-lens",
        "spec-review",
    ])?;
    match cli.command {
        Command::Decisions(DecisionsCommand::Approve {
            provider, model, ..
        }) => {
            assert_eq!(provider.as_deref(), Some("openai"));
            assert_eq!(model.as_deref(), Some("gpt-5"));
        }
        other => return Err(format!("expected Approve, got {other:?}").into()),
    }

    for conflict in [
        &[
            "decisions",
            "approve",
            "run-1",
            "card-1",
            "--target-role",
            "verifier",
            "--target-lens",
            "plan-review",
        ][..],
        &[
            "decisions",
            "approve",
            "run-1",
            "card-1",
            "--target-lens",
            "blind-judge",
            "--target-member",
            "judge-1-1",
        ][..],
        &[
            "decisions",
            "approve",
            "run-1",
            "card-1",
            "--target-role",
            "verifier",
            "--target-member",
            "judge-1-1",
        ][..],
        &[
            "decisions",
            "approve",
            "run-1",
            "card-1",
            "--target-role",
            "verifier",
            "--target-lens",
            "trace-audit",
            "--target-member",
            "judge-1-1",
        ][..],
    ] {
        assert!(
            parse(conflict).is_err(),
            "expected conflict for {conflict:?}"
        );
    }
    Ok(())
}

async fn spawn_capture_hub(
    home: &Path,
) -> Res<(
    String,
    Arc<Mutex<Vec<(String, Value)>>>,
    tokio::task::JoinHandle<()>,
)> {
    std::fs::write(home.join("hub.token"), "test-token")?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    let home_str = home.to_string_lossy().into_owned();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let cap_c = Arc::clone(&captured);
    let task = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = vec![0_u8; 64 * 1024];
            let mut total = 0_usize;
            let header_end = loop {
                let Ok(n) = sock.read(&mut buf[total..]).await else {
                    break None;
                };
                if n == 0 {
                    break None;
                }
                total += n;
                if let Some(pos) = buf[..total].windows(4).position(|w| w == b"\r\n\r\n") {
                    break Some(pos + 4);
                }
            };
            let Some(body_start) = header_end else {
                continue;
            };
            let head = String::from_utf8_lossy(&buf[..body_start]).into_owned();
            let content_len = head
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0);
            while total < body_start + content_len {
                let Ok(n) = sock.read(&mut buf[total..]).await else {
                    break;
                };
                if n == 0 {
                    break;
                }
                total += n;
            }
            let first = head.lines().next().unwrap_or("");
            let path = first.split_whitespace().nth(1).unwrap_or("");
            let body_bytes = &buf[body_start..total.min(body_start + content_len)];
            if !body_bytes.is_empty()
                && let Ok(val) = serde_json::from_slice::<Value>(body_bytes)
                && let Ok(mut log) = cap_c.lock()
            {
                log.push((path.to_owned(), val));
            }
            let reply = if path == "/health" {
                json!({ "ok": true, "service": HUB_SERVICE, "version": "0.0.0", "hub_home": home_str, "active_runs": 0 })
            } else if path == "/api/runs" {
                json!({ "run_id": "run-123" })
            } else if path.ends_with("/models/reassign") {
                json!({
                    "target": { "kind": "lens", "name": "diff_review" },
                    "driver": "codex_cli",
                    "provider": "openai",
                    "model": "gpt-5",
                    "family": ModelFamily::OpenAi,
                    "actor": "owner",
                    "created_at_utc": "2026-01-01T00:00:00Z"
                })
            } else {
                json!({ "ok": true })
            };
            let payload = reply.to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
                payload.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });
    Ok((url, captured, task))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_validates_models_json_and_forwards_lens_targets_over_http() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (url, captured, server) = spawn_capture_hub(tmp.path()).await?;
    let home = tmp.path().to_string_lossy().into_owned();

    // Invalid JSON and unknown fields are rejected before sending POST /api/runs.
    for (bad, want) in [
        ("{not-json", "invalid --models-json"),
        (r#"{"unknown":1}"#, "unknown field"),
    ] {
        let err = run_cli_output(os(&[
            "--hub-home",
            &home,
            "--hub-url",
            &url,
            "run",
            "--repo",
            "r1",
            "--goal",
            "g",
            "--models-json",
            bad,
        ]))
        .await
        .err()
        .ok_or("expected models-json error")?;
        assert!(err.contains(want), "expected '{want}', got '{err}'");
    }
    assert!(captured.lock().is_ok_and(|g| g.is_empty()));

    // Valid --models-json forwards `models` on POST /api/runs.
    let models = json!({
        "default": { "driver": "acp", "provider": "antigravity", "model": "gemini-cli" },
        "lenses": { "blind_judge": { "driver": "acp", "provider": "antigravity", "model": "gemini-judge" } }
    })
    .to_string();
    run_cli_output(os(&[
        "--hub-home",
        &home,
        "--hub-url",
        &url,
        "--json",
        "run",
        "--repo",
        "r1",
        "--goal",
        "g",
        "--models-json",
        &models,
    ]))
    .await?;

    // --lens forwards ModelTarget::Lens on POST /api/runs/{id}/models/reassign.
    run_cli_output(os(&[
        "--hub-home",
        &home,
        "--hub-url",
        &url,
        "--json",
        "reassign",
        "run-123",
        "--lens",
        "diff-review",
        "--driver",
        "codex-cli",
        "--provider",
        "openai",
        "--model",
        "gpt-5",
    ]))
    .await?;

    // --target-lens forwards ModelTarget::Lens on POST /api/runs/{id}/decisions/{card}/resolve.
    run_cli_output(os(&[
        "--hub-home",
        &home,
        "--hub-url",
        &url,
        "--json",
        "decisions",
        "approve",
        "run-123",
        "card-1",
        "--provider",
        "openai",
        "--model",
        "gpt-5-spec",
        "--target-lens",
        "spec-review",
    ]))
    .await?;

    assert_captured_requests(&captured);
    server.abort();
    Ok(())
}

fn assert_captured_requests(captured: &Mutex<Vec<(String, Value)>>) {
    let log = captured.lock().map(|g| g.clone()).unwrap_or_default();
    assert_eq!(log.len(), 3, "{log:?}");
    assert_eq!(log[0].0, "/api/runs");
    assert_eq!(log[0].1["models"]["default"]["model"], "gemini-cli");
    assert_eq!(
        log[0].1["models"]["lenses"]["blind_judge"]["model"],
        "gemini-judge"
    );
    assert_eq!(log[1].0, "/api/runs/run-123/models/reassign");
    assert_eq!(
        log[1].1["target"],
        json!({ "kind": "lens", "name": "diff_review" })
    );
    assert_eq!(log[2].0, "/api/runs/run-123/decisions/card-1/resolve");
    assert_eq!(
        log[2].1["reassign"]["target"],
        json!({ "kind": "lens", "name": "spec_review" })
    );
}
