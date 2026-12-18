//! Real-path drill for Part 2c: authenticated MCP calls to the run's Hub MCP server count as
//! activity for the live inactivity watchdog.

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::Duration;

use swarm_checks::ProjectCheckRegistry;
use swarm_core::ports::TurnStatus;
use swarm_core::scheduler::RunState;
use swarm_core::types::Rigour;
use swarm_drivers::{DriverExecutor, LiveDriverExecutor};
use swarm_engine::EngineManager;

use crate::common::{Res, WAIT, commit_all, engine_options, git, spec, write};

/// A live stand-in CLI writes nothing to stdout or stderr for longer than
/// `turn_inactivity_timeout`, only making authenticated MCP `ping` calls to the run's real
/// `AgentMcpServer`. Those MCP calls count as activity so the turn completes instead of stalling.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hub_mcp_calls_keep_a_quiet_agent_alive_past_inactivity_limit() -> Res<()> {
    let _ = swarm_sandbox::platform::login_shell_path();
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
    let agent = tmp.path().join("mcp-quiet-agent.sh");
    std::fs::write(
        &agent,
        r##"#!/bin/sh
exec python3 -c '
import json, os, sys, time, urllib.request
prompt = sys.stdin.read()
cfg_path = os.environ["SWARM_MCP_CONFIG"]
cfg = json.load(open(cfg_path))
env = cfg["mcpServers"]["swarm"]["env"]
url, token = env["SWARM_MCP_URL"], env["SWARM_MCP_TOKEN"]
if "# Kickoff" in prompt:
    for _ in range(7):
        time.sleep(0.11)
        req = urllib.request.Request(
            url,
            data=json.dumps({"jsonrpc": "2.0", "id": 1, "method": "ping"}).encode(),
            headers={"Authorization": f"Bearer {token}", "Content-Type": "application/json"},
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=2) as resp:
            assert resp.status == 200
    reply = json.dumps({"tickets": [{"id": "m1", "title": "M1", "goal": "build m1", "owned_paths": ["src/**"]}]})
elif "Commit under review" in prompt:
    reply = json.dumps({"approved": True, "summary": "ok", "reviewed_files": ["src/m1.txt"]})
else:
    os.makedirs("src", exist_ok=True)
    open("src/m1.txt", "w").write("done\n")
    reply = json.dumps({"summary": "built"})
print(json.dumps({"type": "result", "subtype": "success", "is_error": False, "result": reply, "session_id": "mcp-s1"}), flush=True)
'
"##,
    )?;
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755))?;

    let cfg_path = home.join("owner-config.toml");
    write(
        &home,
        "owner-config.toml",
        &format!(
            "[sandbox]\nmode = \"off\"\n\n\
             [models.default]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"claude-sonnet\"\ncommand = [\"/bin/sh\", \"{}\"]\n\n\
             [models.roles.verifier]\ndriver = \"claude_cli\"\nprovider = \"other\"\nmodel = \"other-model\"\ncommand = [\"/bin/sh\", \"{}\"]\n",
            agent.display(),
            agent.display(),
        ),
    )?;

    let mut opts = engine_options(&home, &cfg_path);
    opts.turn_inactivity_timeout = Duration::from_millis(350);
    let live: Arc<dyn DriverExecutor> = Arc::new(LiveDriverExecutor::default());
    let engine = EngineManager::open(opts, live, ProjectCheckRegistry::new()).await?;
    let repo_entry = engine.register_repo(&repo, None).await?;
    let run = engine
        .launch_run(spec(
            &repo_entry.id,
            "mcp-act",
            "mcp activity",
            Rigour::Fast,
            None,
        ))
        .await?;
    let state = engine.wait_for_run(&run, WAIT).await?;
    if state != RunState::Completed {
        let snap = engine.snapshot(&run).await?;
        let turns = engine.list_turn_usage(&run, false).await?;
        return Err(format!(
            "expected Completed, got {state:?}; decisions={:?}; turns={turns:?}",
            snap.decisions
        )
        .into());
    }

    let turns = engine.list_turn_usage(&run, false).await?;
    let coord = turns
        .iter()
        .find(|t| t.member.as_str() == "coordinator")
        .ok_or("no coordinator turn")?;
    assert_eq!(coord.outcome, TurnStatus::Completed);
    assert!(
        coord.usage.duration_ms >= 650,
        "coordinator should have stayed alive past 350ms inactivity via MCP pings: {}ms",
        coord.usage.duration_ms
    );
    engine.shutdown().await;
    Ok(())
}

/// Real-path drill: when a reviewer's MCP submission (`submit_diff_signoff` or
/// `submit_blind_findings`) was already accepted by the Hub, a subsequent non-cancelled turn
/// failure (`Failed` / crash or `Stalled` / inactivity) still keeps the submission as the
/// completed turn result with its step record and `review_coverage` intact (no re-run).
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn accepted_mcp_submission_survives_failed_and_stalled_turn_endings() -> Res<()> {
    let _ = swarm_sandbox::platform::login_shell_path();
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
    let agent = tmp.path().join("mcp-submit-crash.sh");
    std::fs::write(
        &agent,
        r##"#!/bin/sh
exec python3 -c '
import json, os, sys, time, urllib.request
prompt = sys.stdin.read()
cfg = json.load(open(os.environ["SWARM_MCP_CONFIG"]))
env = cfg["mcpServers"]["swarm"]["env"]
url, token = env["SWARM_MCP_URL"], env["SWARM_MCP_TOKEN"]
def mcp_call(name, args):
    body = {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": args}}
    req = urllib.request.Request(
        url, data=json.dumps(body).encode(),
        headers={"Authorization": f"Bearer {token}", "Content-Type": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=5) as resp:
        assert resp.status == 200
if "acting through the `plan_review` lens" in prompt:
    reply = json.dumps({"verdict": "approve"})
elif "# Kickoff" in prompt:
    reply = json.dumps({"tickets": [{"id": "m1", "title": "M1", "goal": "build m1", "owned_paths": ["src/**"]}]})
elif "acting through the `diff_review` lens" in prompt:
    mcp_call("submit_diff_signoff", {"approved": True, "summary": "ok via mcp", "reviewed_files": ["src/m1.txt"]})
    sys.stderr.write("crash after accepted diff signoff\n")
    sys.exit(1)
elif "acting through the `blind_judge` lens" in prompt:
    mcp_call("submit_blind_findings", {"findings": [], "reviewed_files": ["src/m1.txt"]})
    # Sleep past inactivity_timeout so the driver terminates the turn as Stalled.
    time.sleep(5)
    sys.exit(0)
else:
    os.makedirs("src", exist_ok=True)
    open("src/m1.txt", "w").write("done\n")
    reply = json.dumps({"summary": "built"})
print(json.dumps({"type": "result", "subtype": "success", "is_error": False, "result": reply, "session_id": "mcp-s2"}), flush=True)
'
"##,
    )?;
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755))?;

    let cfg_path = home.join("owner-config.toml");
    write(
        &home,
        "owner-config.toml",
        &format!(
            "[sandbox]\nmode = \"off\"\n\n\
             [models.default]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"claude-sonnet\"\ncommand = [\"/bin/sh\", \"{}\"]\n\n\
             [models.roles.verifier]\ndriver = \"claude_cli\"\nprovider = \"other\"\nmodel = \"other-model\"\ncommand = [\"/bin/sh\", \"{}\"]\n",
            agent.display(),
            agent.display(),
        ),
    )?;
    let mut opts = engine_options(&home, &cfg_path);
    opts.turn_inactivity_timeout = Duration::from_millis(500);
    let live: Arc<dyn DriverExecutor> = Arc::new(LiveDriverExecutor::default());
    let engine = EngineManager::open(opts, live, ProjectCheckRegistry::new()).await?;
    let repo_entry = engine.register_repo(&repo, None).await?;

    // Fast rigour exercises DiffReview -> crash after MCP submit_diff_signoff.
    let fast_run = engine
        .launch_run(spec(
            &repo_entry.id,
            "mcp-diff",
            "diff rescue",
            Rigour::Fast,
            None,
        ))
        .await?;
    assert_eq!(
        engine.wait_for_run(&fast_run, WAIT).await?,
        RunState::Completed
    );
    let fast_turns = engine.list_turn_usage(&fast_run, false).await?;
    let diff_turns: Vec<_> = fast_turns
        .iter()
        .filter(|t| t.member.as_str().starts_with("review-"))
        .collect();
    assert_eq!(
        diff_turns.len(),
        1,
        "diff reviewer must not be re-run: {diff_turns:?}"
    );
    assert_eq!(diff_turns[0].outcome, TurnStatus::Completed);
    assert_eq!(
        diff_turns[0]
            .review_coverage
            .as_ref()
            .map(|c| &c.reviewed_files),
        Some(&vec!["src/m1.txt".to_owned()])
    );

    // Standard rigour exercises BlindJudge -> Stall after MCP submit_blind_findings.
    let std_run = engine
        .launch_run(spec(
            &repo_entry.id,
            "mcp-judge",
            "judge rescue",
            Rigour::Standard,
            None,
        ))
        .await?;
    assert_eq!(
        engine.wait_for_run(&std_run, WAIT).await?,
        RunState::Completed
    );
    let std_snap = engine.snapshot(&std_run).await?;
    assert!(
        std_snap.decisions.is_empty(),
        "no fault cards expected: {:?}",
        std_snap.decisions
    );
    let std_turns = engine.list_turn_usage(&std_run, false).await?;
    let judge_turns: Vec<_> = std_turns
        .iter()
        .filter(|t| t.member.as_str().starts_with("judge-"))
        .collect();
    assert_eq!(
        judge_turns.len(),
        2,
        "each judge must run once (no rerun): {judge_turns:?}"
    );
    for jt in judge_turns {
        assert_eq!(jt.outcome, TurnStatus::Completed);
        assert_eq!(
            jt.review_coverage.as_ref().map(|c| &c.reviewed_files),
            Some(&vec!["src/m1.txt".to_owned()])
        );
    }
    engine.shutdown().await;
    Ok(())
}
