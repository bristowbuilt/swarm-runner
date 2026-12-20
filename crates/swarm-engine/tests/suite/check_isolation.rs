//! Real-path drills for:
//! 1. Check worktree isolation: checks run in detached throwaway worktrees sharing a run-scoped
//!    `CARGO_TARGET_DIR`, never dirtying `run-root` or `builders/<ticket>` even when Cargo
//!    generates an untracked `Cargo.lock`.
//! 2. Rescued MCP submissions: elapsed duration is always recorded from `attempt_start` on both
//!    `Err` and `Ok` driver returns, and driver-reported token/cost usage is preserved on `Ok`.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use swarm_core::controls::Actor;

use swarm_checks::ProjectCheckRegistry;
#[cfg(unix)]
use swarm_core::gates::ProofKind;
use swarm_core::ports::{TurnOutcome, TurnRequest, TurnStatus};
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, RoleId, UsageMetrics, VerifierLens};
use swarm_drivers::{DriverError, DriverExecutor, MockDriverExecutor};
use swarm_engine::EngineManager;
use tokio::sync::watch;

#[cfg(unix)]
use crate::common::Harness;
use crate::common::{Res, Script, WAIT, commit_all, engine_options, git, respond, spec, write};
use crate::support::{is_spec_brief_turn, ok_json, spec_brief_json, spec_brief_reply};

/// A Rust repository with NO committed `Cargo.lock` (and `Cargo.lock` not gitignored):
/// 1. Baseline `full_check` runs `cargo` and creates `Cargo.lock` inside its detached check
///    worktree — `run-root` remains completely clean (`git status --porcelain == ""`).
/// 2. The builder edits `src/lib.rs` and generates/commits `Cargo.lock`.
/// 3. `fast_check` runs on the ticket commit without dirtying `builders/<ticket>`.
/// 4. Speculative `git merge --ff-only` into `run-root` succeeds (no untracked `Cargo.lock`
///    collision), final `full_check` passes, and `run-root` stays clean with a shared
///    `<run_dir>/check-target` directory.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn checks_leave_run_root_and_builder_worktrees_clean_when_cargo_generates_lockfile() -> Res<()>
{
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo)?;
    git(&repo, &["init", "-q", "-b", "main"])?;
    for (k, v) in [
        ("user.name", "Owner"),
        ("user.email", "owner@example.com"),
        ("commit.gpgsign", "false"),
    ] {
        git(&repo, &["config", k, v])?;
    }
    write(&repo, ".swarm.toml", "[project]\njigs = [\"rust\"]\n")?;
    write(&repo, ".gitignore", "target/\n")?;
    write(
        &repo,
        "Cargo.toml",
        "[package]\nname = \"nolock\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )?;
    write(
        &repo,
        "src/lib.rs",
        "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n\n\
         #[cfg(test)]\nmod tests {\n    #[test]\n    fn adds() {\n        assert_eq!(super::add(1, 2), 3);\n    }\n}\n",
    )?;
    commit_all(&repo, "initial rust crate without Cargo.lock")?;

    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home)?;
    let cfg = home.join("owner-config.toml");
    write(
        &home,
        "owner-config.toml",
        "[sandbox]\nmode = \"off\"\n\n\
         [models.default]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"claude-sonnet\"\n\n\
         [models.roles.verifier]\ndriver = \"claude_cli\"\nprovider = \"antigravity\"\nmodel = \"gemini-pro\"\n",
    )?;

    let script = Script::default();
    let mock = Arc::new(MockDriverExecutor::with_handler(
        move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
            let ws = Path::new(&req.workspace_path);
            match (req.role, req.lens) {
                (RoleId::Coordinator, _) if is_spec_brief_turn(req) => Ok(spec_brief_reply()),
                (RoleId::Coordinator, _) => Ok(ok_json(
                    "sess-coord",
                    &serde_json::json!({
                        "tickets": [{ "id": "sub", "title": "Add sub and lockfile", "goal": "add sub() and commit Cargo.lock", "owned_paths": ["src/**", "Cargo.lock"], "covers_requirements": ["R1"], "must_haves": ["add sub()", "commit Cargo.lock"], "acceptance_scenarios": ["s1", "s2", "s3"] }]
                    }),
                )),
                (RoleId::Builder, _) => {
                    write(
                        ws,
                        "src/lib.rs",
                        "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n\n\
                         pub fn sub(a: i32, b: i32) -> i32 {\n    a - b\n}\n\n\
                         #[cfg(test)]\nmod tests {\n    #[test]\n    fn adds() {\n        assert_eq!(super::add(1, 2), 3);\n    }\n\n    #[test]\n    fn subs() {\n        assert_eq!(super::sub(5, 2), 3);\n    }\n}\n",
                    )
                    .map_err(|e| DriverError::Protocol(e.to_string()))?;
                    // Simulate a builder running cargo, generating Cargo.lock inside its worktree.
                    write(
                        ws,
                        "Cargo.lock",
                        "# This file is automatically @generated by Cargo.\nversion = 4\n\n[[package]]\nname = \"nolock\"\nversion = \"0.1.0\"\n",
                    )
                    .map_err(|e| DriverError::Protocol(e.to_string()))?;
                    Ok(MockDriverExecutor::completed(
                        "sess-build",
                        r#"{"summary":"added sub and Cargo.lock"}"#,
                        UsageMetrics::default(),
                    ))
                }
                (RoleId::Verifier, Some(VerifierLens::DiffReview)) => {
                    Ok(MockDriverExecutor::completed(
                        "sess-diff",
                        r#"{"approved":true,"summary":"looks good","reviewed_files":["src/lib.rs"]}"#,
                        UsageMetrics::default(),
                    ))
                }
                _ => respond(req, &script),
            }
        },
    ));

    let engine = EngineManager::open(
        engine_options(&home, &cfg),
        mock,
        ProjectCheckRegistry::new(),
    )
    .await?;
    let repo_entry = engine.register_repo(&repo, None).await?;
    let run = engine
        .launch_run(
            spec(&repo_entry.id, "lock-iso", "add sub", Rigour::Fast, None),
            Actor::Owner,
        )
        .await?;
    let state = engine.wait_for_run(&run, Duration::from_secs(120)).await?;
    if state != RunState::Completed {
        let snap = engine.snapshot(&run).await?;
        return Err(format!(
            "expected Completed, got {state:?}; decisions={:?}; proofs={:?}",
            snap.decisions, snap.proofs
        )
        .into());
    }

    let run_dir = home
        .join("workspaces")
        .join(repo_entry.id.as_str())
        .join(run.as_str());
    let run_root = run_dir.join("run-root");
    let status = std::process::Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(&run_root)
        .output()?;
    assert!(status.status.success());
    assert_eq!(
        String::from_utf8_lossy(&status.stdout).trim(),
        "",
        "run-root must stay completely clean after baseline, merge, and final checks"
    );
    assert!(
        run_root.join("Cargo.lock").is_file(),
        "builder's committed Cargo.lock landed cleanly in run-root"
    );
    assert!(
        !run_dir.join("check-target").exists(),
        "checks use per-worktree isolated target dirs, never a shared check-target"
    );
    let checks_dir = run_dir.join("checks");
    if checks_dir.exists() {
        assert_eq!(
            std::fs::read_dir(&checks_dir)?.count(),
            0,
            "detached check worktrees must be cleaned up after each check"
        );
    }
    engine.shutdown().await;
    Ok(())
}

/// Helper that sends an authenticated MCP `tools/call` to the run's live `AgentMcpServer`.
async fn call_mcp_from_config(
    config_path: &str,
    tool: &str,
    arguments: serde_json::Value,
) -> Result<(), DriverError> {
    let raw = std::fs::read_to_string(config_path)
        .map_err(|e| DriverError::Protocol(format!("read mcp config: {e}")))?;
    let cfg: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| DriverError::Protocol(format!("parse mcp config: {e}")))?;
    let env = &cfg["mcpServers"]["swarm"]["env"];
    let url = env["SWARM_MCP_URL"]
        .as_str()
        .ok_or_else(|| DriverError::Protocol("missing SWARM_MCP_URL".into()))?;
    let token = env["SWARM_MCP_TOKEN"]
        .as_str()
        .ok_or_else(|| DriverError::Protocol("missing SWARM_MCP_TOKEN".into()))?;
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": tool, "arguments": arguments }
    })
    .to_string();
    let without_scheme = url
        .strip_prefix("http://")
        .ok_or_else(|| DriverError::Protocol(format!("bad mcp url: {url}")))?;
    let (host_port, path) = without_scheme
        .split_once('/')
        .map(|(h, p)| (h, format!("/{p}")))
        .unwrap_or((without_scheme, "/mcp".to_owned()));
    let mut stream = tokio::net::TcpStream::connect(host_port)
        .await
        .map_err(|e| DriverError::Protocol(format!("mcp connect: {e}")))?;
    let req_bytes = format!(
        "POST {path} HTTP/1.1\r\nHost: {host_port}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    tokio::io::AsyncWriteExt::write_all(&mut stream, req_bytes.as_bytes())
        .await
        .map_err(|e| DriverError::Protocol(format!("mcp write: {e}")))?;
    let mut raw_resp = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut raw_resp)
        .await
        .map_err(|e| DriverError::Protocol(format!("mcp read: {e}")))?;
    let resp_str = String::from_utf8_lossy(&raw_resp);
    let text = resp_str
        .split_once("\r\n\r\n")
        .map_or(&*resp_str, |(_, b)| b);
    let reply: serde_json::Value = serde_json::from_str(text)
        .map_err(|e| DriverError::Protocol(format!("mcp reply json: {e}: {text}")))?;
    if !reply["error"].is_null() {
        return Err(DriverError::Protocol(format!(
            "mcp tool {tool} rejected: {reply}"
        )));
    }
    Ok(())
}

struct McpRescueDriver {
    coord_calls: AtomicUsize,
}

impl DriverExecutor for McpRescueDriver {
    fn execute_turn<'a>(
        &'a self,
        request: &'a TurnRequest,
        _timeout: Duration,
        _cancel: watch::Receiver<bool>,
    ) -> swarm_drivers::BoxFuture<'a, Result<TurnOutcome, DriverError>> {
        Box::pin(async move {
            let mcp = request
                .env
                .get("SWARM_MCP_CONFIG")
                .map(String::as_str)
                .ok_or_else(|| DriverError::Protocol("missing SWARM_MCP_CONFIG".into()))?;
            let ws = Path::new(&request.workspace_path);
            match (request.role, request.lens) {
                (RoleId::Coordinator, _) => {
                    self.coord_calls.fetch_add(1, Ordering::SeqCst);
                    if is_spec_brief_turn(request) {
                        let brief = serde_json::from_str(&spec_brief_json()).unwrap_or_default();
                        call_mcp_from_config(mcp, "submit_spec_brief", brief).await?;
                        return Ok(MockDriverExecutor::completed(
                            "sess-brief",
                            "",
                            UsageMetrics::default(),
                        ));
                    }
                    call_mcp_from_config(mcp, "submit_plan", serde_json::json!({
                        "tickets": [{ "id": "r1", "title": "Rescue drill", "goal": "write src/r1.txt", "owned_paths": ["src/**"], "covers_requirements": ["R1"], "must_haves": ["write src/r1.txt", "clean diff"], "acceptance_scenarios": ["s1", "s2", "s3"] }]
                    })).await?;
                    tokio::time::sleep(Duration::from_millis(45)).await;
                    // Return Ok with driver-reported tokens & cost (and duration_ms = 0).
                    Ok(TurnOutcome {
                        session_id: Some("sess-coord-ok".to_owned()),
                        final_text: "done via mcp".to_owned(),
                        status: TurnStatus::Completed,
                        usage: UsageMetrics {
                            input_tokens: 321,
                            output_tokens: 65,
                            cost_usd: Some(0.042),
                            duration_ms: 0,
                            ..UsageMetrics::default()
                        },
                        error: None,
                    })
                }
                (RoleId::Builder, _) => {
                    write(ws, "src/r1.txt", "rescued\n")
                        .map_err(|e| DriverError::Protocol(e.to_string()))?;
                    call_mcp_from_config(
                        mcp,
                        "submit_build",
                        serde_json::json!({ "summary": "built before crash" }),
                    )
                    .await?;
                    tokio::time::sleep(Duration::from_millis(45)).await;
                    // Simulate driver error AFTER accepted MCP submission.
                    Err(DriverError::Protocol("driver died after mcp submit".into()))
                }
                (RoleId::Verifier, Some(VerifierLens::DiffReview)) => {
                    call_mcp_from_config(
                        mcp,
                        "submit_diff_signoff",
                        serde_json::json!({
                            "approved": true,
                            "summary": "reviewed",
                            "reviewed_files": ["src/r1.txt"]
                        }),
                    )
                    .await?;
                    Ok(MockDriverExecutor::completed(
                        "sess-diff",
                        "",
                        UsageMetrics::default(),
                    ))
                }
                _ => Ok(MockDriverExecutor::completed(
                    "sess-other",
                    r#"{"approved":true,"summary":"ok","reviewed_files":[]}"#,
                    UsageMetrics::default(),
                )),
            }
        })
    }
}

/// Rescued MCP submissions record real elapsed `duration_ms` on driver `Err` AND preserve
/// driver-reported token/cost usage alongside elapsed `duration_ms` on driver `Ok`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rescued_mcp_submission_records_elapsed_duration_and_preserves_driver_usage() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo)?;
    git(&repo, &["init", "-q", "-b", "main"])?;
    for (k, v) in [
        ("user.name", "Owner"),
        ("user.email", "owner@example.com"),
        ("commit.gpgsign", "false"),
    ] {
        git(&repo, &["config", k, v])?;
    }
    write(&repo, ".swarm.toml", "[project]\njigs = [\"sh\"]\n")?;
    write(&repo, ".swarm/jigs/sh/check", "#!/bin/sh\nexit 0\n")?;
    write(&repo, "src/base.txt", "base\n")?;
    commit_all(&repo, "initial")?;

    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home)?;
    let cfg = home.join("owner-config.toml");
    write(
        &home,
        "owner-config.toml",
        "[models.default]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"claude-sonnet\"\n\n\
         [models.roles.verifier]\ndriver = \"claude_cli\"\nprovider = \"antigravity\"\nmodel = \"gemini-pro\"\n",
    )?;

    let driver = Arc::new(McpRescueDriver {
        coord_calls: AtomicUsize::new(0),
    });
    let engine = EngineManager::open(
        engine_options(&home, &cfg),
        driver,
        ProjectCheckRegistry::new(),
    )
    .await?;
    let repo_entry = engine.register_repo(&repo, None).await?;
    let run = engine
        .launch_run(
            spec(&repo_entry.id, "rescue", "r1", Rigour::Fast, None),
            Actor::Owner,
        )
        .await?;
    assert_eq!(engine.wait_for_run(&run, WAIT).await?, RunState::Completed);

    let turns = engine.list_turn_usage(&run, false).await?;
    let coord = turns
        .iter()
        .find(|t| t.member.as_str() == "coordinator")
        .ok_or("missing coordinator turn")?;
    assert_eq!(coord.outcome, TurnStatus::Completed);
    assert_eq!(
        coord.usage.input_tokens, 321,
        "driver input tokens preserved"
    );
    assert_eq!(
        coord.usage.output_tokens, 65,
        "driver output tokens preserved"
    );
    assert_eq!(coord.usage.cost_usd, Some(0.042), "driver cost preserved");
    assert!(
        coord.usage.duration_ms >= 35,
        "elapsed duration must be recorded on Ok rescue: {:?}",
        coord.usage.duration_ms
    );

    let builder = turns
        .iter()
        .find(|t| t.member.as_str() == "build-r1")
        .ok_or("missing builder turn")?;
    assert_eq!(builder.outcome, TurnStatus::Completed);
    assert!(
        builder.usage.duration_ms >= 35,
        "elapsed duration must be non-zero on Err rescue (not 0): {:?}",
        builder.usage.duration_ms
    );

    engine.shutdown().await;
    Ok(())
}

/// A check-worktree cleanup failure (e.g. a non-writable directory left behind by a check)
/// must log and leave cleanup for end-of-run `cleanup_check_worktrees()`, never discarding the
/// completed check result or halting the run.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_check_worktree_cleanup_does_not_discard_check_result() -> Res<()> {
    let h = Harness::new(true, Script::default()).await?;
    write(
        &h.repo,
        ".swarm/jigs/sh/check",
        "#!/bin/sh\n\
         case \"$PWD\" in\n\
           */checks/*)\n\
             mkdir -p locked-artifact\n\
             echo ok > locked-artifact/out.txt\n\
             chmod 500 locked-artifact\n\
             ;;\n\
         esac\n\
         exit 0\n",
    )?;
    commit_all(
        &h.repo,
        "jig leaves non-writable artifact dir in check worktree",
    )?;

    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "cleanup-err",
                "tickets: c1",
                Rigour::Fast,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    let state = h.engine.wait_for_run(&run, WAIT).await?;
    let snap = h.engine.snapshot(&run).await?;
    // Restore write bits inside the temp workspaces before TempDir drops.
    let _ = std::process::Command::new("chmod")
        .args(["-R", "u+w"])
        .arg(h.home.join("workspaces"))
        .status();
    assert_eq!(
        state,
        RunState::Completed,
        "cleanup failure must not discard completed checks or halt the run: decisions={:?}",
        snap.decisions
    );
    assert!(
        snap.decisions.is_empty(),
        "no halt card expected: {:?}",
        snap.decisions
    );
    assert!(
        snap.proofs
            .iter()
            .any(|p| p.kind == ProofKind::FullCheck && p.passed),
        "passing final check must be recorded"
    );
    h.engine.shutdown().await;
    Ok(())
}
