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
        "--verify-sandbox",
        "enforced",
    ],
    &[
        "run",
        "--repo",
        "r",
        "--goal",
        "g",
        "--verify-sandbox",
        "off",
    ],
    &["status"],
    &["status", "--run", "r1", "--repo", "x"],
    &["steps", "r1"],
    &["steps", "r1", "proof-1"],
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
    &[
        "check",
        "--repo",
        ".",
        "--mode",
        "fast",
        "--verify-sandbox",
        "off",
    ],
    &[
        "check",
        "--repo",
        ".",
        "--mode",
        "full",
        "--verify-sandbox",
        "enforced",
    ],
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
        &[
            "run",
            "--repo",
            "r",
            "--goal",
            "g",
            "--verify-sandbox",
            "maybe",
        ],
        &["check", "--repo", ".", "--verify-sandbox", "maybe"],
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn check_runs_configured_repo_checks_and_honors_verify_sandbox_flag() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("hub");
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo)?;
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.name", "Owner"],
        &["config", "user.email", "owner@example.com"],
        &["config", "commit.gpgsign", "false"],
    ] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .status()?
                .success()
        );
    }
    std::fs::write(
        repo.join(".swarm.toml"),
        "[checks]\nfast = [[\"/bin/echo\", \"fast-head={base_sha}\"]]\n",
    )?;
    assert!(
        std::process::Command::new("git")
            .args(["add", "-A"])
            .current_dir(&repo)
            .status()?
            .success()
    );
    assert!(
        std::process::Command::new("git")
            .args(["commit", "-q", "-m", "init"])
            .current_dir(&repo)
            .status()?
            .success()
    );
    let (h, r) = (home_arg(&home)?, home_arg(&repo)?);
    let res = json(&[
        "--hub-home",
        h,
        "--json",
        "check",
        "--repo",
        r,
        "--mode",
        "fast",
        "--verify-sandbox",
        "off",
    ])
    .await?;
    assert_eq!(res["status"], "passed", "{res}");

    let err = run_cli_output(argv(&[
        "--hub-home",
        h,
        "--hub-url",
        "http://127.0.0.1:1",
        "run",
        "--repo",
        r,
        "--goal",
        "g",
        "--verify-sandbox",
        "off",
    ]))
    .await
    .err()
    .ok_or("accepted verify-sandbox over hub-url")?;
    assert!(err.contains("--verify-sandbox"), "{err}");

    let err = run_cli_output(argv(&[
        "--hub-home",
        h,
        "--hub-url",
        "http://127.0.0.1:7742",
        "run",
        "--repo",
        r,
        "--goal",
        "g",
        "--allow-override-reason",
        "why",
    ]))
    .await
    .err()
    .ok_or("accepted allow-override-reason over hub-url")?;
    assert!(
        err.contains("invalid input") && err.contains("--allow-override-reason"),
        "{err}"
    );
    Ok(())
}

/// `hub.db` says `running`, but `run.db` says the run was cancelled: a resume would reconcile
/// (touch) the run, and a live one would start agent turns.
async fn seed_stale_running_run(home: &Path) -> Res<()> {
    use swarm_core::ids::{CommitSha, RepoId, RunId, TreeOid};
    use swarm_core::scheduler::{RunSnapshot, RunState};
    use swarm_core::types::{BudgetConfig, Rigour};
    use swarm_store::{HubRepoEntry, HubRunEntry, HubStore, RunStore};
    let (repo, run) = (RepoId::parse("repo-1")?, RunId::parse("run-1")?);
    let sha = CommitSha::parse(&"a".repeat(40))?;
    let at = "2026-01-01T00:00:00Z".to_owned();
    let hub = HubStore::open(home.join("hub.db")).await?;
    hub.register_repo(&HubRepoEntry {
        id: repo.clone(),
        name: "repo".to_owned(),
        path: home.join("repo").to_string_lossy().into_owned(),
        default_base_branch: "main".to_owned(),
        github_enabled: false,
        created_at_utc: at.clone(),
    })
    .await?;
    hub.create_run(&HubRunEntry {
        id: run.clone(),
        repo_id: repo.clone(),
        title: "t".to_owned(),
        goal: "g".to_owned(),
        rigour: Rigour::Fast,
        state: RunState::Running,
        base_branch: "main".to_owned(),
        base_sha: sha.clone(),
        run_branch: "swarm/run-1".to_owned(),
        run_root_path: home.join("wt").to_string_lossy().into_owned(),
        max_cost_usd: None,
        max_turns_per_worker: 40,
        total_input_tokens: 0,
        total_output_tokens: 0,
        total_cost_usd: None,
        created_at_utc: at.clone(),
        updated_at_utc: at,
        finished_at_utc: None,
        applied_at_utc: None,
    })
    .await?;
    let dir = home.join("runs").join("run-1");
    std::fs::create_dir_all(&dir)?;
    let tree = TreeOid::parse(&"b".repeat(40))?;
    let mut snap = RunSnapshot::new(
        repo,
        run,
        Rigour::Fast,
        sha,
        tree,
        Vec::new(),
        Vec::new(),
        BudgetConfig::default(),
    )?;
    snap.state = RunState::Cancelled;
    snap.proofs.push(swarm_core::gates::ProofRecord {
        ticket_id: None,
        kind: swarm_core::gates::ProofKind::FullCheck,
        commit_sha: snap.run_root_head.clone().ok_or("no head")?,
        code_tree_oid: snap.code_tree_oid.clone().ok_or("no tree")?,
        actor: swarm_core::ids::MemberName::parse("coordinator")?,
        passed: false,
        status: swarm_core::ports::CheckStatus::Failed,
        summary: "full check failed".to_owned(),
        output: Some("error: test boom failed".to_owned()),
        duration_ms: 1200,
        env_keys: Vec::new(),
        inherited_from_baseline: false,
        created_at_utc: "2026-01-01T00:00:01Z".to_owned(),
    });
    RunStore::open(dir.join("run.db"))
        .await?
        .save_snapshot(&snap)
        .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn read_only_commands_never_resume_unfinished_runs() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("hub");
    std::fs::create_dir_all(&home)?;
    seed_stale_running_run(&home).await?;
    let h = home_arg(&home)?;
    let doctor = json(&["--hub-home", h, "--json", "doctor"]).await?;
    assert_eq!(doctor["live_runs"], 0, "{doctor}");
    let status = json(&["--hub-home", h, "--json", "status"]).await?;
    assert_eq!(status["runs"][0]["state"], "running", "untouched: {status}");
    assert!(!home.join("hub.token").exists(), "token removed on exit");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn steps_lists_briefly_and_shows_one_step_in_full() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("hub");
    std::fs::create_dir_all(&home)?;
    seed_stale_running_run(&home).await?;
    let h = home_arg(&home)?;
    let list = json(&["--hub-home", h, "--json", "steps", "run-1"]).await?;
    assert_eq!(list["steps"][0]["id"], "proof-1", "{list}");
    assert_eq!(list["steps"][0]["proof"]["output"], Value::Null, "{list}");
    let one = json(&["--hub-home", h, "--json", "steps", "run-1", "proof-1"]).await?;
    assert_eq!(
        one["steps"][0]["proof"]["output"],
        "error: test boom failed"
    );
    let missing = run_cli_output(argv(&["--hub-home", h, "steps", "run-1", "turn-9"])).await;
    assert!(missing.err().is_some_and(|e| e.contains("turn-9")));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hub_exits_cleanly_when_its_home_is_already_served() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("hub");
    let service = Arc::new(AppService::open_live(EngineOptions::new(&home)).await?);
    let listener = bind_loopback(0).await?;
    let port = listener.local_addr()?.port().to_string();
    let server = tokio::spawn(serve_loopback(Arc::clone(&service), listener));
    let h = home_arg(&home)?;
    let out = run_cli_output(argv(&["--hub-home", h, "hub", "--port", &port])).await?;
    assert_eq!(out, None, "a second Hub for the same home exits 0");
    // Another home on that port is a real conflict.
    let other = tmp.path().join("other");
    let other = home_arg(&other)?;
    let err = run_cli_output(argv(&["--hub-home", other, "hub", "--port", &port])).await;
    assert!(err.is_err(), "{err:?}");
    server.abort();
    service.shutdown().await;
    Ok(())
}
