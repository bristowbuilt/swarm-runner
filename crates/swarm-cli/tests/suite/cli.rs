//! Parsing of every subcommand, in-process commands on a temp Hub home, the override guard,
//! and commands routed over HTTP to a live loopback Hub.

use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;

use clap::Parser;
use serde_json::Value;
use swarm_app::{AppService, bind_loopback, serve_loopback};
use swarm_cli::{Cli, Command, run_cli_output};
use swarm_engine::EngineOptions;

type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn argv(args: &[&str]) -> Vec<OsString> {
    std::iter::once("swarm-runner")
        .chain(args.iter().copied())
        .map(OsString::from)
        .collect()
}

async fn json(args: &[&str]) -> Res<Value> {
    let text = run_cli_output(argv(args)).await?.ok_or("no output")?;
    Ok(serde_json::from_str(&text)?)
}

fn home_arg(home: &Path) -> Res<&str> {
    home.to_str().ok_or_else(|| "non-UTF-8 temp path".into())
}

/// Argument lists that must parse.
const PARSES: &[&[&str]] = &[
    &[
        "run",
        "--repo",
        ".",
        "--goal",
        "g",
        "--rigour",
        "tweak",
        "--max-cost-usd",
        "2.5",
    ],
    &[
        "run",
        "--repo",
        "r",
        "--goal",
        "g",
        "--benchmark",
        "--visual",
        "--wait",
    ],
    &[
        "run",
        "--repo",
        "r",
        "--goal",
        "g",
        "--allow-override-reason",
        "hotfix",
    ],
    &["status"],
    &["status", "--run", "r1", "--repo", "x"],
    &["pause", "r1"],
    &["resume", "r1"],
    &["cancel", "r1"],
    &["apply", "r1"],
    &["steer", "r1", "--channel", "build-a", "be brief"],
    &["ticket", "retry", "r1", "t1"],
    &["ticket", "cancel", "r1", "t1"],
    &["decisions", "list", "--run", "r1"],
    &[
        "decisions",
        "approve",
        "r1",
        "d1",
        "--choice",
        "Raise",
        "--max-cost-usd",
        "9",
        "--max-turns",
        "50",
    ],
    &["decisions", "reject", "r1", "d1", "--note", "no"],
    &["gc", "--prune", "--repo", "x", "--older-than-days", "7"],
    &["doctor", "--repo", "."],
    &["hub", "--port", "7800"],
    &["hub-mcp"],
    &["mcp-bridge"],
    &["pr-land", "r1", "--draft"],
    &["pr-babysit", "list", "--repo", "x"],
    &[
        "pr-babysit",
        "start",
        "--repo",
        "x",
        "--pr",
        "7",
        "--run",
        "r1",
        "--max-fix-rounds",
        "2",
    ],
    &["pr-babysit", "step", "x-pr-7"],
    &["pr-babysit", "stop", "x-pr-7"],
    &["pr-babysit", "restart", "x-pr-7"],
    &["service", "install", "--port", "7800"],
    &["service", "uninstall"],
    &["service", "restart", "--port", "7801"],
    &["service", "status"],
    &["check", "--repo", ".", "--mode", "full"],
    &["eval", "--suite", "smoke", "-v"],
    &[
        "--json",
        "--hub-home",
        "/tmp/h",
        "--hub-url",
        "http://127.0.0.1:1",
        "status",
    ],
    &["status", "--json"],
];

#[test]
fn every_subcommand_parses() -> Res<()> {
    for args in PARSES {
        if let Err(err) = Cli::try_parse_from(argv(args)) {
            return Err(format!("{args:?}: {err}").into());
        }
    }
    for bad in [
        &["run", "--goal", "g"][..],
        &["run", "--repo", "r", "--goal", "g", "--rigour", "max"],
        &["nope"],
    ] {
        assert!(Cli::try_parse_from(argv(bad)).is_err(), "{bad:?}");
    }
    let cli = Cli::try_parse_from(argv(&["gc"]))?;
    assert!(
        matches!(cli.command, Command::Gc { prune: false, .. }),
        "dry run by default"
    );
    let cli = Cli::try_parse_from(argv(&["hub"]))?;
    assert!(matches!(cli.command, Command::Hub { port: 7742 }));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn doctor_and_gc_run_in_process_on_a_temp_home() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("hub");
    let h = home_arg(&home)?;
    let doctor = json(&["--hub-home", h, "--json", "doctor"]).await?;
    assert_eq!(doctor["hub_home"], h);
    assert_eq!(doctor["live_runs"], 0);
    assert!(doctor["git_ok"].is_boolean() && doctor["providers"].is_array());
    let gc = json(&["--hub-home", h, "--json", "gc"]).await?;
    assert_eq!(gc["scanned_runs"], 0);
    assert!(home.join("hub.db").is_file());
    assert!(!home.join("hub.lock").exists(), "the Hub home was released");
    let help = run_cli_output(argv(&["--help"])).await?.ok_or("no help")?;
    assert!(help.contains("hub-mcp"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn empty_override_reason_is_rejected_before_anything_opens() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("hub");
    let h = home_arg(&home)?;
    for reason in ["", "   "] {
        let args = [
            "--hub-home",
            h,
            "run",
            "--repo",
            "r",
            "--goal",
            "g",
            "--allow-override-reason",
            reason,
        ];
        let err = run_cli_output(argv(&args)).await.err().ok_or("accepted")?;
        assert!(err.contains("non-empty reason"), "{err}");
    }
    assert!(!home.exists(), "the Hub home was never opened");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn commands_reach_a_live_hub_over_http() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("hub");
    let service = Arc::new(AppService::open_live(EngineOptions::new(&home)).await?);
    let listener = bind_loopback(0).await?;
    let url = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    let server = tokio::spawn(serve_loopback(Arc::clone(&service), listener));
    // The running Hub holds `hub.lock`: an in-process fallback would fail loudly.
    let h = home_arg(&home)?;
    let base = ["--hub-url", url.as_str(), "--hub-home", h, "--json"];
    let with = |extra: &[&'static str]| {
        base.iter()
            .copied()
            .chain(extra.iter().copied())
            .collect::<Vec<_>>()
    };

    let status = json(&with(&["status"])).await?;
    assert_eq!(status, serde_json::json!({ "runs": [] }));
    let doctor = json(&with(&["doctor"])).await?;
    assert_eq!(doctor["hub_home"], h);
    let gc = json(&with(&["gc", "--older-than-days", "3"])).await?;
    assert_eq!(gc["scanned_runs"], 0);
    let decisions = json(&with(&["decisions", "list"])).await?;
    assert_eq!(decisions["decisions"], serde_json::json!([]));
    let err = run_cli_output(argv(&with(&["pause", "missing"])))
        .await
        .err()
        .ok_or("paused?")?;
    assert!(
        err.contains("not active") || err.contains("not found"),
        "{err}"
    );

    server.abort();
    service.shutdown().await;
    Ok(())
}
