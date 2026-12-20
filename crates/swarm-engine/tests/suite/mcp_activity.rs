//! Real-path drill for Part 2c: authenticated MCP calls to the run's Hub MCP server count as
//! activity for the live inactivity watchdog.

use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::Duration;
#[cfg(unix)]
use swarm_core::controls::Actor;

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
import http.client, json, os, sys, time, urllib.parse
prompt = sys.stdin.read()
cfg_path = os.environ["SWARM_MCP_CONFIG"]
cfg = json.load(open(cfg_path))
env = cfg["mcpServers"]["swarm"]["env"]
url, token = env["SWARM_MCP_URL"], env["SWARM_MCP_TOKEN"]
parsed = urllib.parse.urlsplit(url)
if "# Kickoff" in prompt:
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "ping"}).encode()
    headers = {"Authorization": f"Bearer {token}", "Content-Type": "application/json"}
    for _ in range(7):
        time.sleep(0.5)
        conn = http.client.HTTPConnection(parsed.hostname, parsed.port, timeout=2)
        conn.request("POST", parsed.path or "/", body=body, headers=headers)
        resp = conn.getresponse()
        resp.read()
        assert resp.status == 200
        conn.close()
    reply = json.dumps({"tickets": [{"id": "m1", "title": "M1", "goal": "build m1", "owned_paths": ["src/**"]}]})
elif "Commit under review" in prompt:
    reply = json.dumps({"approved": True, "summary": "ok", "reviewed_files": ["src/m1.txt"]})
else:
    os.makedirs("src", exist_ok=True)
    open("src/m1.txt", "w").write("done\ncheck() { grep -q base src/base.txt; }\ntest_s1() { check; }\ntest_s2() { check; }\ntest_s3() { check; }\n")
    reply = json.dumps({"summary": "built", "scenario_tests": [{"scenario": "s1", "test": "test_s1"}, {"scenario": "s2", "test": "test_s2"}, {"scenario": "s3", "test": "test_s3"}]})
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
    opts.turn_inactivity_timeout = Duration::from_millis(2500);
    let live: Arc<dyn DriverExecutor> = Arc::new(LiveDriverExecutor::default());
    let engine = EngineManager::open(opts, live, ProjectCheckRegistry::new()).await?;
    let repo_entry = engine.register_repo(&repo, None).await?;
    let run = engine
        .launch_run(
            spec(
                &repo_entry.id,
                "mcp-act",
                "mcp activity",
                Rigour::Fast,
                None,
            ),
            Actor::Owner,
        )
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
        coord.usage.duration_ms >= 2800,
        "coordinator should have stayed alive past 2500ms inactivity via MCP pings: {}ms",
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
import http.client, json, os, sys, time, urllib.parse
prompt = sys.stdin.read()
cfg = json.load(open(os.environ["SWARM_MCP_CONFIG"]))
env = cfg["mcpServers"]["swarm"]["env"]
url, token = env["SWARM_MCP_URL"], env["SWARM_MCP_TOKEN"]
parsed = urllib.parse.urlsplit(url)
def mcp_call(name, args):
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": args}}).encode()
    headers = {"Authorization": f"Bearer {token}", "Content-Type": "application/json"}
    conn = http.client.HTTPConnection(parsed.hostname, parsed.port, timeout=5)
    conn.request("POST", parsed.path or "/", body=body, headers=headers)
    resp = conn.getresponse()
    resp.read()
    assert resp.status == 200
    conn.close()
if "acting through the `plan_review` lens" in prompt:
    reply = json.dumps({"verdict": "approve"})
elif "tool `submit_spec_brief`" in prompt:
    reply = json.dumps({"requirements": [{"id": "R1", "summary": "Deliver task", "source": "goal"}], "invariants": [{"id": "I1", "rule": "Keep clean", "source": "goal"}], "existing_patterns": [{"existing_path": "src/base.txt", "pattern": "base"}], "non_goals": []})
elif "# Kickoff" in prompt:
    reply = json.dumps({"tickets": [{"id": "m1", "title": "M1", "goal": "build m1", "owned_paths": ["src/**"], "covers_requirements": ["R1"], "must_haves": ["m1", "m2"], "acceptance_scenarios": ["s1", "s2", "s3"]}]})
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
    open("src/m1.txt", "w").write("done\ncheck() { grep -q base src/base.txt; }\ntest_s1() { check; }\ntest_s2() { check; }\ntest_s3() { check; }\n")
    reply = json.dumps({"summary": "built", "scenario_tests": [{"scenario": "s1", "test": "test_s1"}, {"scenario": "s2", "test": "test_s2"}, {"scenario": "s3", "test": "test_s3"}]})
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
    opts.turn_inactivity_timeout = Duration::from_millis(2500);
    let live: Arc<dyn DriverExecutor> = Arc::new(LiveDriverExecutor::default());
    let engine = EngineManager::open(opts, live, ProjectCheckRegistry::new()).await?;
    let repo_entry = engine.register_repo(&repo, None).await?;

    // Fast rigour exercises DiffReview -> crash after MCP submit_diff_signoff.
    let fast_run = engine
        .launch_run(
            spec(
                &repo_entry.id,
                "mcp-diff",
                "diff rescue",
                Rigour::Fast,
                None,
            ),
            Actor::Owner,
        )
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
        .launch_run(
            spec(
                &repo_entry.id,
                "mcp-judge",
                "judge rescue",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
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

/// Seam 5: When `judge-1-1` submits via MCP and then crashes (rescued), while sibling
/// `judge-1-2` crashes without submitting, the environment-fault card carries ONLY `judge-1-2`
/// (never the rescued `judge-1-1`), and approving re-runs only `judge-1-2` and completes.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rescued_judge_submission_never_joins_sibling_fault_card() -> Res<()> {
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
    let flag = tmp.path().join("fail_j2");
    std::fs::write(&flag, "1")?;
    let agent = tmp.path().join("mcp-sibling-agent.sh");
    std::fs::write(
        &agent,
        format!(
            r##"#!/bin/sh
exec python3 -c '
import json, os, pathlib, sys, urllib.request
prompt = sys.stdin.read()
cfg = json.load(open(os.environ["SWARM_MCP_CONFIG"]))
env = cfg["mcpServers"]["swarm"]["env"]
url, token = env["SWARM_MCP_URL"], env["SWARM_MCP_TOKEN"]
flag = pathlib.Path({flag:?})
def call(tool, arguments):
    req = urllib.request.Request(
        url,
        data=json.dumps({{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":tool,"arguments":arguments}}}}).encode(),
        headers={{"Authorization": f"Bearer {{token}}", "Content-Type": "application/json"}},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=5) as resp:
        assert resp.status == 200
if "acting through the `plan_review` lens" in prompt:
    reply = json.dumps({{"verdict":"approve"}})
elif "tool `submit_spec_brief`" in prompt:
    reply = json.dumps({{"requirements":[{{"id":"R1","summary":"Deliver task","source":"goal"}}],"invariants":[{{"id":"I1","rule":"Keep clean","source":"goal"}}],"existing_patterns":[{{"existing_path":"src/base.txt","pattern":"base"}}],"non_goals":[]}})
elif "# Kickoff" in prompt:
    reply = json.dumps({{"tickets":[{{"id":"m1","title":"M1","goal":"g","owned_paths":["src/**"],"covers_requirements":["R1"],"must_haves":["m1","m2"],"acceptance_scenarios":["s1","s2","s3"]}}]}})
elif "acting through the `diff_review` lens" in prompt:
    reply = json.dumps({{"approved":True,"summary":"ok","findings":[],"reviewed_files":["src/m1.txt"]}})
elif "acting through the `blind_judge` lens" in prompt:
    if "judge-1-1" in os.environ["SWARM_MCP_CONFIG"]:
        call("submit_blind_findings", {{"findings": [], "reviewed_files": ["src/m1.txt"]}})
        sys.stderr.write("crashed after MCP submit\n")
        sys.exit(1)
    if flag.exists():
        print(json.dumps({{"type":"result","subtype":"error_during_execution","is_error":True,"result":"usage limit exceeded · resets 3pm"}}), flush=True)
        sys.exit(0)
    call("submit_blind_findings", {{"findings": [], "reviewed_files": ["src/m1.txt"]}})
    reply = "done"
else:
    os.makedirs("src", exist_ok=True)
    open("src/m1.txt", "w").write("built\ncheck() {{ grep -q base src/base.txt; }}\ntest_s1() {{ check; }}\ntest_s2() {{ check; }}\ntest_s3() {{ check; }}\n")
    reply = json.dumps({{"summary": "built", "scenario_tests": [{{"scenario": "s1", "test": "test_s1"}}, {{"scenario": "s2", "test": "test_s2"}}, {{"scenario": "s3", "test": "test_s3"}}]}})
print(json.dumps({{"type":"result","subtype":"success","is_error":False,"result":reply,"session_id":"mcp-s5"}}), flush=True)
'
"##
        ),
    )?;
    let mut perms = std::fs::metadata(&agent)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&agent, perms)?;
    let a = agent.to_string_lossy();
    let cfg = home.join("owner-config.toml");
    std::fs::write(
        &cfg,
        format!(
            "[sandbox]\nmode = \"off\"\n\n\
             [models.default]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"claude-sonnet\"\ncommand = [\"/bin/sh\", \"{a}\"]\n\n\
             [models.roles.verifier]\ndriver = \"claude_cli\"\nprovider = \"other\"\nmodel = \"other-model\"\ncommand = [\"/bin/sh\", \"{a}\"]\n"
        ),
    )?;
    let mut opts = engine_options(&home, &cfg);
    opts.available_drivers = Some(vec![swarm_core::ports::DriverKind::ClaudeCli]);
    let engine = EngineManager::open(
        opts,
        Arc::new(LiveDriverExecutor::default()) as Arc<dyn DriverExecutor>,
        ProjectCheckRegistry::new(),
    )
    .await?;
    let repo_entry = engine.register_repo(&repo, None).await?;
    let run = engine
        .launch_run(
            spec(&repo_entry.id, "seam5", "g", Rigour::Standard, None),
            Actor::Owner,
        )
        .await?;
    assert_eq!(engine.wait_for_run(&run, WAIT).await?, RunState::Paused);
    let snap = engine.snapshot(&run).await?;
    let card = snap.pending_card().ok_or("missing sibling fault card")?;
    assert_eq!(
        card.reruns.len(),
        1,
        "rescued judge-1-1 must NOT be on the card: {:?}",
        card.reruns
    );
    assert!(
        matches!(
            &card.reruns[0].action,
            swarm_core::scheduler::SchedulerAction::StartBlindCouncil { judges, .. }
                if judges.len() == 1 && judges[0].0.as_str() == "judge-1-2"
        ),
        "only faulted judge-1-2 should rerun: {:?}",
        card.reruns
    );
    std::fs::remove_file(&flag)?;
    engine
        .resolve_decision(
            &run,
            &card.id,
            swarm_engine::DecisionResolution {
                approved: true,
                choice: Some("Approve & Re-run".to_owned()),
                ..swarm_engine::DecisionResolution::default()
            },
            Actor::Owner,
        )
        .await?;
    assert_eq!(engine.wait_for_run(&run, WAIT).await?, RunState::Completed);
    engine.shutdown().await;
    Ok(())
}
