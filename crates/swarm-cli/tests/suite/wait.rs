//! `swarm-runner wait <RUN>` parsing, output parity, polling, and error-handling tests.

use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use serde_json::{Value, json};
use swarm_app::{AppService, bind_loopback, serve_loopback};
use swarm_cli::{Cli, Command, run_cli_output};
use swarm_core::ids::{CommitSha, RepoId, RunId, TreeOid};
use swarm_core::scheduler::{RunSnapshot, RunState};
use swarm_core::types::{BudgetConfig, Rigour};
use swarm_engine::EngineOptions;
use swarm_store::{HubRepoEntry, HubRunEntry, HubStore, RunStore};

type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn argv(args: &[&str]) -> Vec<OsString> {
    std::iter::once("swarm-runner")
        .chain(args.iter().copied())
        .map(OsString::from)
        .collect()
}

fn home_arg(home: &Path) -> Res<&str> {
    home.to_str().ok_or_else(|| "non-UTF-8 temp path".into())
}

async fn json_out(args: &[&str]) -> Res<Value> {
    let text = run_cli_output(argv(args)).await?.ok_or("no output")?;
    Ok(serde_json::from_str(&text)?)
}

async fn seed_repo(hub: &HubStore, home: &Path) -> Res<RepoId> {
    let repo = RepoId::parse("repo-1")?;
    hub.register_repo(&HubRepoEntry {
        id: repo.clone(),
        name: "repo".to_owned(),
        path: home.join("repo").to_string_lossy().into_owned(),
        default_base_branch: "main".to_owned(),
        github_enabled: false,
        auto_land_pr: false,
        auto_babysit_pr: false,
        created_at_utc: "2026-01-01T00:00:00Z".to_owned(),
    })
    .await?;
    Ok(repo)
}

async fn seed_run(
    home: &Path,
    hub: &HubStore,
    repo: &RepoId,
    id: &str,
    hub_state: RunState,
    snap_state: RunState,
    max_cost_usd: Option<f64>,
) -> Res<()> {
    let run = RunId::parse(id)?;
    let (sha, tree) = (
        CommitSha::parse(&"a".repeat(40))?,
        TreeOid::parse(&"b".repeat(40))?,
    );
    let at = "2026-01-01T00:00:00Z".to_owned();
    hub.create_run(&HubRunEntry {
        id: run.clone(),
        repo_id: repo.clone(),
        title: "t".to_owned(),
        goal: "g".to_owned(),
        rigour: Rigour::Fast,
        state: hub_state,
        base_branch: "main".to_owned(),
        base_sha: sha.clone(),
        run_branch: format!("swarm/{id}"),
        run_root_path: home.join(format!("wt-{id}")).to_string_lossy().into_owned(),
        max_cost_usd,
        max_turns_per_worker: 40,
        total_input_tokens: 0,
        total_output_tokens: 0,
        total_cost_usd: None,
        unreported_cost_turns: 0,
        created_at_utc: at.clone(),
        updated_at_utc: at,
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
    snap.state = snap_state;
    RunStore::open(dir.join("run.db"))
        .await?
        .save_snapshot(&snap)
        .await?;
    Ok(())
}

#[test]
fn wait_subcommand_parses_via_clap() -> Res<()> {
    let cli = Cli::try_parse_from(argv(&["wait", "run-42"]))?;
    assert!(
        matches!(cli.command, Command::Wait { ref run } if run == "run-42"),
        "expected Command::Wait, got {:?}",
        cli.command
    );
    let cli_json = Cli::try_parse_from(argv(&["--json", "wait", "run-42"]))?;
    assert!(cli_json.global.json);
    assert!(matches!(cli_json.command, Command::Wait { .. }));
    assert!(Cli::try_parse_from(argv(&["wait"])).is_err());
    assert!(Cli::try_parse_from(argv(&["wait", "run-1", "extra"])).is_err());
    Ok(())
}

/// The delivery status of a run without open findings.
fn delivery(execution: &str, state: &str) -> Value {
    json!({ "execution": execution, "state": state, "blockers": [] })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wait_returns_terminal_and_paused_json_without_resuming() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("hub");
    std::fs::create_dir_all(&home)?;
    let hub = HubStore::open(home.join("hub.db")).await?;
    let repo = seed_repo(&hub, &home).await?;
    seed_run(
        &home,
        &hub,
        &repo,
        "run-done",
        RunState::Completed,
        RunState::Completed,
        Some(4.5),
    )
    .await?;
    seed_run(
        &home,
        &hub,
        &repo,
        "run-paused",
        RunState::Paused,
        RunState::Paused,
        None,
    )
    .await?;
    // `hub.db` says running while `run.db` says cancelled: read-only wait must not touch `hub.db`.
    seed_run(
        &home,
        &hub,
        &repo,
        "run-stale",
        RunState::Running,
        RunState::Cancelled,
        Some(9.0),
    )
    .await?;
    drop(hub);

    let h = home_arg(&home)?;
    let done = json_out(&["--hub-home", h, "--json", "wait", "run-done"]).await?;
    assert_eq!(
        done,
        json!({ "run_id": "run-done", "state": "completed", "delivery": delivery("completed", "ready"), "max_cost_usd": 4.5 })
    );
    let paused = json_out(&["--hub-home", h, "--json", "wait", "run-paused"]).await?;
    assert_eq!(
        paused,
        json!({ "run_id": "run-paused", "state": "paused", "delivery": delivery("paused", "pending"), "max_cost_usd": Value::Null })
    );
    let stale = json_out(&["--hub-home", h, "--json", "wait", "run-stale"]).await?;
    assert_eq!(
        stale,
        json!({ "run_id": "run-stale", "state": "cancelled", "delivery": delivery("cancelled", "cancelled"), "max_cost_usd": 9.0 })
    );
    let status = json_out(&["--hub-home", h, "--json", "status"]).await?;
    let stale_row = status["runs"]
        .as_array()
        .ok_or("runs array")?
        .iter()
        .find(|r| r["id"] == "run-stale")
        .ok_or("missing run-stale")?;
    assert_eq!(stale_row["state"], "running", "hub.db untouched: {status}");
    assert!(!home.join("hub.lock").exists(), "hub lock released");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wait_polls_live_hub_over_http_until_paused() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("hub");
    std::fs::create_dir_all(&home)?;
    let hub = HubStore::open(home.join("hub.db")).await?;
    let repo = seed_repo(&hub, &home).await?;
    seed_run(
        &home,
        &hub,
        &repo,
        "run-poll",
        RunState::Running,
        RunState::Running,
        Some(12.25),
    )
    .await?;
    drop(hub);

    let mut opts = EngineOptions::new(&home);
    opts.resume_runs = false;
    let service = Arc::new(AppService::open_live(opts).await?);
    let listener = bind_loopback(0).await?;
    let url = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    let server = tokio::spawn(serve_loopback(Arc::clone(&service), listener));

    let h = home_arg(&home)?.to_owned();
    let url_arg = url.clone();
    let waiter = tokio::spawn(async move {
        run_cli_output(argv(&[
            "--hub-url",
            &url_arg,
            "--hub-home",
            &h,
            "--json",
            "wait",
            "run-poll",
        ]))
        .await
    });

    // Give wait_for time for the initial poll seeing `Running`, then flip run.db to `Paused`.
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(
        !waiter.is_finished(),
        "wait must keep polling while running"
    );
    let store = RunStore::open(home.join("runs").join("run-poll").join("run.db")).await?;
    let mut snap = store.load_snapshot().await?.ok_or("missing snapshot")?;
    snap.state = RunState::Paused;
    store.save_snapshot(&snap).await?;

    let text = tokio::time::timeout(Duration::from_secs(10), waiter)
        .await???
        .ok_or("no output")?;
    let out: Value = serde_json::from_str(&text)?;
    assert_eq!(
        out,
        json!({ "run_id": "run-poll", "state": "paused", "delivery": delivery("paused", "pending"), "max_cost_usd": 12.25 })
    );

    server.abort();
    service.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wait_rejects_invalid_and_unknown_run_ids() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("hub");
    std::fs::create_dir_all(&home)?;
    let h = home_arg(&home)?;

    for bad in ["", "INVALID", "../escape"] {
        let err = run_cli_output(argv(&["--hub-home", h, "wait", bad]))
            .await
            .err()
            .ok_or_else(|| format!("expected invalid run id error for {bad:?}"))?;
        assert!(
            err.to_lowercase().contains("run_id") || err.to_lowercase().contains("invalid"),
            "unexpected error for {bad:?}: {err}"
        );
    }

    let err = run_cli_output(argv(&["--hub-home", h, "wait", "missing-run"]))
        .await
        .err()
        .ok_or("expected unknown run error")?;
    assert!(
        err.to_lowercase().contains("not found") || err.contains("missing-run"),
        "unexpected error for missing run: {err}"
    );

    let mut opts = EngineOptions::new(&home);
    opts.resume_runs = false;
    let service = Arc::new(AppService::open_live(opts).await?);
    let listener = bind_loopback(0).await?;
    let url = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    let server = tokio::spawn(serve_loopback(Arc::clone(&service), listener));

    let err_http = run_cli_output(argv(&[
        "--hub-url",
        &url,
        "--hub-home",
        h,
        "wait",
        "missing-run",
    ]))
    .await
    .err()
    .ok_or("expected HTTP unknown run error")?;
    assert!(
        err_http.to_lowercase().contains("not found") || err_http.contains("missing-run"),
        "unexpected HTTP error: {err_http}"
    );

    server.abort();
    service.shutdown().await;
    Ok(())
}
