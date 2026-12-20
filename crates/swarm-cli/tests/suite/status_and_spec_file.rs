//! CLI tests for positional `status <run_id>`, top-level `run_state` on `steps <run_id>`,
//! and `run --spec-file` (alias `--goal-file`) across HTTP and local in-process paths.

use std::ffi::OsString;
use std::path::Path;
use std::sync::{Arc, Mutex};

use clap::Parser;
use serde_json::{Value, json};
use swarm_app::{AppService, HUB_SERVICE, bind_loopback, serve_loopback};
use swarm_cli::{Cli, Command, run_cli_output};
use swarm_core::ids::{CommitSha, RepoId, RunId, TreeOid};
use swarm_core::scheduler::{RunSnapshot, RunState};
use swarm_core::types::{BudgetConfig, Rigour};
use swarm_engine::EngineOptions;
use swarm_store::{HubRepoEntry, HubRunEntry, HubStore, RunStore};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn argv(args: &[&str]) -> Vec<OsString> {
    std::iter::once("swarm-runner")
        .chain(args.iter().copied())
        .map(OsString::from)
        .collect()
}

fn path_str(path: &Path) -> Res<&str> {
    path.to_str().ok_or_else(|| "non-UTF-8 temp path".into())
}

async fn json_out(args: &[&str]) -> Res<Value> {
    let text = run_cli_output(argv(args)).await?.ok_or("no output")?;
    Ok(serde_json::from_str(&text)?)
}

async fn seed_two_runs(home: &Path) -> Res<()> {
    let hub = HubStore::open(home.join("hub.db")).await?;
    let repo = RepoId::parse("repo-1")?;
    let at = "2026-01-01T00:00:00Z".to_owned();
    hub.register_repo(&HubRepoEntry {
        id: repo.clone(),
        name: "repo".to_owned(),
        path: home.join("repo").to_string_lossy().into_owned(),
        default_base_branch: "main".to_owned(),
        github_enabled: false,
        auto_land_pr: false,
        auto_babysit_pr: false,
        created_at_utc: at.clone(),
    })
    .await?;

    for (id, state) in [("run-1", RunState::Paused), ("run-2", RunState::Completed)] {
        let run = RunId::parse(id)?;
        let (sha, tree) = (
            CommitSha::parse(&"a".repeat(40))?,
            TreeOid::parse(&"b".repeat(40))?,
        );
        hub.create_run(&HubRunEntry {
            id: run.clone(),
            repo_id: repo.clone(),
            title: format!("title-{id}"),
            goal: format!("goal-{id}"),
            rigour: Rigour::Fast,
            state,
            base_branch: "main".to_owned(),
            base_sha: sha.clone(),
            run_branch: format!("swarm/{id}"),
            run_root_path: home.join(format!("wt-{id}")).to_string_lossy().into_owned(),
            max_cost_usd: None,
            max_turns_per_worker: 40,
            total_input_tokens: 0,
            total_output_tokens: 0,
            total_cost_usd: None,
            unreported_cost_turns: 0,
            created_at_utc: at.clone(),
            updated_at_utc: at.clone(),
            finished_at_utc: None,
            applied_at_utc: None,
        })
        .await?;
        let dir = home.join("runs").join(id);
        std::fs::create_dir_all(&dir)?;
        let mut snap = RunSnapshot::new(
            repo.clone(),
            run,
            Rigour::Fast,
            sha,
            tree,
            Vec::new(),
            Vec::new(),
            BudgetConfig::default(),
        )?;
        snap.state = state;
        RunStore::open(dir.join("run.db"))
            .await?
            .save_snapshot(&snap)
            .await?;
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
                json!({
                    "ok": true,
                    "service": HUB_SERVICE,
                    "version": "0.0.0",
                    "hub_home": home_str,
                    "active_runs": 0
                })
            } else if path == "/api/runs" {
                json!({ "run_id": "run-captured" })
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

#[test]
fn status_and_spec_file_clap_grammar() -> Res<()> {
    let cli = Cli::try_parse_from(argv(&["status", "run-1", "--json"]))?;
    assert!(cli.global.json);
    assert!(matches!(
        cli.command,
        Command::Status {
            run_id: Some(ref id),
            run: None,
            repo: None
        } if id == "run-1"
    ));

    let cli_flag = Cli::try_parse_from(argv(&["status", "--run", "run-1", "--json"]))?;
    assert!(matches!(
        cli_flag.command,
        Command::Status {
            run_id: None,
            run: Some(ref id),
            repo: None
        } if id == "run-1"
    ));

    // Positional run_id and --run conflict cleanly.
    assert!(Cli::try_parse_from(argv(&["status", "run-1", "--run", "run-2"])).is_err());

    // --spec-file and its visible alias --goal-file both populate spec_file.
    for flag in ["--spec-file", "--goal-file"] {
        let cli = Cli::try_parse_from(argv(&["run", "--repo", "r1", flag, "spec.md"]))?;
        match cli.command {
            Command::Run(a) => {
                assert!(a.goal.is_none());
                assert_eq!(a.spec_file.as_deref(), Some(Path::new("spec.md")));
            }
            other => return Err(format!("expected Run, got {other:?}").into()),
        }
    }

    // --goal remains backwards-compatible.
    let cli_goal = Cli::try_parse_from(argv(&["run", "--repo", "r1", "--goal", "ship it"]))?;
    match cli_goal.command {
        Command::Run(a) => {
            assert_eq!(a.goal.as_deref(), Some("ship it"));
            assert!(a.spec_file.is_none());
        }
        other => return Err(format!("expected Run, got {other:?}").into()),
    }

    // Mutual exclusivity and requirement of one of --goal or --spec-file.
    for bad in [
        &["run", "--repo", "r1"][..],
        &["run", "--repo", "r1", "--goal", "g", "--spec-file", "s.md"],
        &["run", "--repo", "r1", "--goal", "g", "--goal-file", "s.md"],
    ] {
        assert!(Cli::try_parse_from(argv(bad)).is_err(), "{bad:?}");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn status_positional_and_steps_run_state_work_in_process_and_over_http() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("hub");
    std::fs::create_dir_all(&home)?;
    seed_two_runs(&home).await?;
    let h = path_str(&home)?;

    // In-process: `status <run_id> --json` matches `status --run <run_id> --json`.
    let by_pos = json_out(&["--hub-home", h, "status", "run-1", "--json"]).await?;
    let by_flag = json_out(&["--hub-home", h, "status", "--run", "run-1", "--json"]).await?;
    assert_eq!(by_pos, by_flag);
    assert_eq!(by_pos["run"]["id"], "run-1", "{by_pos}");
    assert_eq!(by_pos["snapshot"]["state"], "paused", "{by_pos}");

    // In-process: `status --json` without a run_id continues to list runs.
    let list = json_out(&["--hub-home", h, "status", "--json"]).await?;
    assert_eq!(list["runs"].as_array().map(Vec::len), Some(2), "{list}");

    // In-process: `steps <run_id> --json` returns top-level `run_state`, `steps`, and `controls`.
    let steps_paused = json_out(&["--hub-home", h, "steps", "run-1", "--json"]).await?;
    assert_eq!(steps_paused["run_state"], "paused", "{steps_paused}");
    assert!(steps_paused["steps"].is_array(), "{steps_paused}");
    assert!(steps_paused["controls"].is_object(), "{steps_paused}");

    let steps_done = json_out(&["--hub-home", h, "steps", "run-2", "--json"]).await?;
    assert_eq!(steps_done["run_state"], "completed", "{steps_done}");

    // Error paths for invalid and unknown run ids on positional status.
    let missing = run_cli_output(argv(&["--hub-home", h, "status", "missing-run", "--json"])).await;
    assert!(missing.is_err(), "expected error for missing run");
    let invalid = run_cli_output(argv(&["--hub-home", h, "status", "INVALID", "--json"])).await;
    assert!(invalid.is_err(), "expected error for invalid run id");

    // Over HTTP against a live Hub.
    let mut opts = EngineOptions::new(&home);
    opts.resume_runs = false;
    let service = Arc::new(AppService::open_live(opts).await?);
    let listener = bind_loopback(0).await?;
    let url = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    let server = tokio::spawn(serve_loopback(Arc::clone(&service), listener));

    let http_pos = json_out(&[
        "--hub-url",
        &url,
        "--hub-home",
        h,
        "status",
        "run-1",
        "--json",
    ])
    .await?;
    assert_eq!(http_pos["run"]["id"], "run-1", "{http_pos}");
    assert_eq!(http_pos["snapshot"]["state"], "paused", "{http_pos}");

    let http_list = json_out(&["--hub-url", &url, "--hub-home", h, "status", "--json"]).await?;
    assert_eq!(
        http_list["runs"].as_array().map(Vec::len),
        Some(2),
        "{http_list}"
    );

    let http_steps = json_out(&[
        "--hub-url",
        &url,
        "--hub-home",
        h,
        "steps",
        "run-1",
        "--json",
    ])
    .await?;
    assert_eq!(http_steps["run_state"], "paused", "{http_steps}");
    assert!(http_steps["steps"].is_array(), "{http_steps}");
    assert!(http_steps["controls"].is_object(), "{http_steps}");

    server.abort();
    service.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spec_file_and_goal_file_match_goal_over_http_and_reject_invalid_files() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (url, captured, server) = spawn_capture_hub(tmp.path()).await?;
    let home = path_str(tmp.path())?;

    let goal_text = "Build feature X\n\n- Support UTF-8: café 🚀\n- Keep it clean\n";
    let spec_path = tmp.path().join("spec.md");
    std::fs::write(&spec_path, goal_text)?;
    let spec_str = path_str(&spec_path)?;

    // Launch via --goal, --spec-file, and --goal-file and verify identical POST /api/runs payloads.
    for args in [
        vec![
            "--hub-home",
            home,
            "--hub-url",
            &url,
            "--json",
            "run",
            "--repo",
            "repo-1",
            "--title",
            "Parity",
            "--goal",
            goal_text,
        ],
        vec![
            "--hub-home",
            home,
            "--hub-url",
            &url,
            "--json",
            "run",
            "--repo",
            "repo-1",
            "--title",
            "Parity",
            "--spec-file",
            spec_str,
        ],
        vec![
            "--hub-home",
            home,
            "--hub-url",
            &url,
            "--json",
            "run",
            "--repo",
            "repo-1",
            "--title",
            "Parity",
            "--goal-file",
            spec_str,
        ],
    ] {
        let out = json_out(&args).await?;
        assert_eq!(out["run_id"], "run-captured");
    }

    let log = captured.lock().map(|g| g.clone()).unwrap_or_default();
    assert_eq!(log.len(), 3, "{log:?}");
    assert_eq!(log[0].0, "/api/runs");
    assert_eq!(log[0].1["goal"], goal_text);
    assert_eq!(
        log[0].1, log[1].1,
        "--spec-file payload must match --goal payload"
    );
    assert_eq!(
        log[0].1, log[2].1,
        "--goal-file payload must match --goal payload"
    );

    // Reject empty, whitespace-only, missing, and non-UTF-8 files before sending POST /api/runs.
    assert_rejected_spec_files(tmp.path(), home, &url).await?;

    // No extra POST /api/runs requests were sent for any rejected spec file.
    let final_len = captured.lock().map_or(0, |g| g.len());
    assert_eq!(final_len, 3);

    server.abort();
    Ok(())
}

async fn assert_rejected_spec_files(dir: &Path, home: &str, url: &str) -> Res<()> {
    let empty_path = dir.join("empty.md");
    std::fs::write(&empty_path, "")?;
    let ws_path = dir.join("ws.md");
    std::fs::write(&ws_path, "   \n\t\r\n  ")?;
    let non_utf8_path = dir.join("bad.bin");
    std::fs::write(&non_utf8_path, [0xff_u8, 0xfe, 0x00])?;
    let missing_path = dir.join("does-not-exist.md");

    for (path, expected_substr) in [
        (&empty_path, "empty or whitespace-only"),
        (&ws_path, "empty or whitespace-only"),
        (&non_utf8_path, "failed to read --spec-file"),
        (&missing_path, "failed to read --spec-file"),
    ] {
        let p = path_str(path)?;
        let err = run_cli_output(argv(&[
            "--hub-home",
            home,
            "--hub-url",
            url,
            "run",
            "--repo",
            "repo-1",
            "--spec-file",
            p,
        ]))
        .await
        .err()
        .ok_or_else(|| format!("expected error for {p}"))?;
        assert!(
            err.contains(expected_substr),
            "expected '{expected_substr}' in '{err}'"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn local_in_process_run_uses_shared_spec_file_validation() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("hub");
    let h = path_str(&home)?;

    let empty_path = tmp.path().join("empty.md");
    std::fs::write(&empty_path, " \n\t ")?;
    let missing_path = tmp.path().join("missing.md");

    for (flag, path, want) in [
        ("--spec-file", &empty_path, "empty or whitespace-only"),
        ("--goal-file", &empty_path, "empty or whitespace-only"),
        ("--spec-file", &missing_path, "failed to read --spec-file"),
    ] {
        let p = path_str(path)?;
        let err = run_cli_output(argv(&[
            "--hub-home",
            h,
            "run",
            "--repo",
            "repo-1",
            flag,
            p,
            "--allow-override-reason",
            "urgent fix",
        ]))
        .await
        .err()
        .ok_or_else(|| format!("expected in-process error for {flag} {p}"))?;
        assert!(err.contains(want), "expected '{want}' in '{err}'");
        assert!(
            !home.join("hub.lock").exists(),
            "hub.lock released after error"
        );
    }
    Ok(())
}
