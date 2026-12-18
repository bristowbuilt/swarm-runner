//! Real-path HTTP + `hub-mcp` + Hub-restart drills for budget ceilings and scheduler-owned actor
//! authority: `X-Swarm-Actor` 400/case-insensitivity, agent launch cost ceiling, `AgentRequested`
//! pause, agent-stamped steering, and 3x turn ceiling + `unreported_cost_turns` across restart.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use swarm_core::controls::Actor;

use serde_json::{Value, json};
use swarm_app::{
    AppService, HubHttpClient, HubMcpTarget, LaunchRunRequest, RegisterRepoRequest,
    ResolveDecisionRequest, bind_loopback, handle_hub_mcp_message, serve_loopback,
};
use swarm_checks::ProjectCheckRegistry;
use swarm_core::gates::{BUDGET_TURN_CAP_GATE_ID, DecisionKind};
use swarm_core::ids::RunId;
use swarm_core::ports::{DriverKind, TurnRequest};
use swarm_core::scheduler::{PauseReason, RunState};
use swarm_core::types::{Rigour, RoleId, UsageMetrics};
use swarm_drivers::recovery::RecoveryPolicy;
use swarm_drivers::{DriverError, MockDriverExecutor};
use swarm_engine::EngineOptions;
use swarm_github::MockGithubClient;

use crate::common::{Hub, Res, WAIT, git, write};

async fn mcp_call(t: &HubMcpTarget, name: &str, args: Value) -> Result<Value, String> {
    let msg = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": name, "arguments": args }
    });
    let reply = handle_hub_mcp_message(t, &msg)
        .await
        .ok_or_else(|| "no reply".to_owned())?;
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    if reply["result"]["isError"] == true {
        return Err(text);
    }
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

async fn assert_bad_actor_headers(http: &reqwest::Client, url: &str, token: &str) -> Res<()> {
    let endpoint = format!("{url}/api/repos");
    for bad in ["admin", "agent2", "", "superuser"] {
        let st = http
            .get(&endpoint)
            .bearer_auth(token)
            .header("x-swarm-actor", bad)
            .send()
            .await?
            .status();
        assert_eq!(st, reqwest::StatusCode::BAD_REQUEST, "bad={bad:?}");
    }
    let dup = http
        .get(&endpoint)
        .bearer_auth(token)
        .header("x-swarm-actor", "agent")
        .header("x-swarm-actor", "owner")
        .send()
        .await?;
    assert_eq!(dup.status(), reqwest::StatusCode::BAD_REQUEST);
    Ok(())
}

async fn assert_agent_pause_and_steer(
    h: &Hub,
    http: &reqwest::Client,
    url: &str,
    token: &str,
    http_mcp: &HubMcpTarget,
    repo_id: &str,
) -> Res<()> {
    h.hold.store(true, Ordering::SeqCst);
    let launched = mcp_call(
        http_mcp,
        "launch_run",
        json!({ "repo_id": repo_id, "goal": "no-cap", "rigour": "fast" }),
    )
    .await?;
    assert!(launched["max_cost_usd"].is_null(), "{launched}");
    let note = launched["cost_ceiling_note"]
        .as_str()
        .ok_or("missing cost_ceiling_note on uncapped launch")?;
    assert!(note.contains("no cost ceiling"), "{note}");
    let run_str = launched["run_id"].as_str().ok_or("no run_id")?.to_owned();
    let run_id = RunId::parse(&run_str)?;
    h.wait_state(&run_str, |s| s == RunState::Running).await?;
    let snap = h.service.run_snapshot(&run_id).await?;
    assert!(
        snap.budget_notice
            .as_deref()
            .is_some_and(|n| n.contains("no cost ceiling"))
    );

    for (hdr, body, want_sender) in [
        (Some("AGENT"), "agent guidance", "agent"),
        (None, "owner guidance", "owner"),
    ] {
        let mut req = http
            .post(format!("{url}/api/runs/{run_id}/steer"))
            .bearer_auth(token)
            .json(&json!({ "channel": "all", "message": body }));
        if let Some(v) = hdr {
            req = req.header("x-swarm-actor", v);
        }
        assert!(req.send().await?.status().is_success());
        let msgs = h.service.run_snapshot(&run_id).await?.messages;
        assert!(
            msgs.iter()
                .any(|m| m.body == body && m.sender == want_sender)
        );
    }

    mcp_call(http_mcp, "pause_run", json!({ "run_id": run_str })).await?;
    let paused = h.service.run_snapshot(&run_id).await?.snapshot;
    assert_eq!(paused.pause_reason, Some(PauseReason::AgentRequested));
    mcp_call(http_mcp, "resume_run", json!({ "run_id": run_str })).await?;
    assert_eq!(
        h.service.run_snapshot(&run_id).await?.snapshot.state,
        RunState::Running
    );

    h.service.pause_run(&run_id, Actor::Owner).await?;
    for (tool, args) in [
        ("pause_run", json!({ "run_id": run_str })),
        ("resume_run", json!({ "run_id": run_str })),
        (
            "steer_run",
            json!({ "run_id": run_str, "message": "blocked" }),
        ),
    ] {
        assert!(
            mcp_call(http_mcp, tool, args).await.is_err(),
            "{tool} must fail under owner pause"
        );
    }
    h.service.cancel_run(&run_id, Actor::Owner).await?;
    h.hold.store(false, Ordering::SeqCst);
    Ok(())
}

async fn assert_agent_launch_cost_ceiling(
    h: &Hub,
    local_mcp: &HubMcpTarget,
    http_mcp: &HubMcpTarget,
    repo_id: &str,
) -> Res<()> {
    write(
        &h.repo,
        ".swarm.toml",
        "[project]\njigs = [\"sh\"]\n\n[budget]\nmax_cost_usd = 10.0\n",
    )?;
    git(&h.repo, &["add", ".swarm.toml"])?;
    git(&h.repo, &["commit", "-q", "-m", "cap 10"])?;

    for (label, target) in [("local", local_mcp), ("http", http_mcp)] {
        let too_high = mcp_call(
            target,
            "launch_run",
            json!({ "repo_id": repo_id, "goal": "high", "rigour": "fast", "max_cost_usd": 25.0 }),
        )
        .await
        .err()
        .ok_or_else(|| format!("[{label}] agent launched above configured ceiling"))?;
        assert!(too_high.contains("ceiling"), "[{label}] {too_high}");
    }
    h.hold.store(true, Ordering::SeqCst);
    let inherited = mcp_call(
        http_mcp,
        "launch_run",
        json!({ "repo_id": repo_id, "goal": "inherit", "rigour": "fast" }),
    )
    .await?;
    assert_eq!(inherited["max_cost_usd"], json!(10.0));
    assert!(inherited.get("cost_ceiling_note").is_none());
    let inherit_id = RunId::parse(inherited["run_id"].as_str().ok_or("no id")?)?;
    h.service.cancel_run(&inherit_id, Actor::Owner).await?;
    h.hold.store(false, Ordering::SeqCst);

    let tight = mcp_call(
        http_mcp,
        "launch_run",
        json!({ "repo_id": repo_id, "goal": "tight", "rigour": "fast", "max_cost_usd": 1.5 }),
    )
    .await?;
    assert_eq!(tight["max_cost_usd"], json!(1.5));
    let tight_str = tight["run_id"].as_str().ok_or("no id")?.to_owned();
    let tight_id = RunId::parse(&tight_str)?;
    h.wait_state(&tight_str, |s| s == RunState::Paused).await?;
    let snap = h.service.run_snapshot(&tight_id).await?.snapshot;
    let card_id = snap.pending_card().ok_or("no cost card")?.id.clone();
    for (tool, args) in [
        ("pause_run", json!({ "run_id": tight_str })),
        (
            "steer_run",
            json!({ "run_id": tight_str, "message": "during card" }),
        ),
    ] {
        assert!(mcp_call(http_mcp, tool, args).await.is_err());
    }
    let after = h.service.run_snapshot(&tight_id).await?.snapshot;
    assert_eq!(after.pause_reason, Some(PauseReason::BudgetExceeded));
    let req = ResolveDecisionRequest {
        approved: true,
        new_max_cost_usd: Some(50.0),
        ..ResolveDecisionRequest::default()
    };
    h.service
        .resolve_decision(&tight_id, &card_id, req, Actor::Owner)
        .await?;
    let terminal = h.wait_state(&tight_str, RunState::is_terminal).await?;
    assert_eq!(terminal, RunState::Completed);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http_actor_header_validation_and_agent_pause_steer_and_launch_ceilings() -> Res<()> {
    let h = Hub::new().await?;
    let listener = bind_loopback(0).await?;
    let url = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    let server = tokio::spawn(serve_loopback(Arc::clone(&h.service), listener));
    let token = h.service.hub_token().to_owned();
    let http = reqwest::Client::builder().no_proxy().build()?;
    let http_mcp = HubMcpTarget::Http(HubHttpClient::new(&url)?.with_token(Some(token.clone())));
    let local_mcp = HubMcpTarget::Local(Arc::clone(&h.service));
    let repo_id = h.register().await?;

    assert_bad_actor_headers(&http, &url, &token).await?;
    assert_agent_pause_and_steer(&h, &http, &url, &token, &http_mcp, &repo_id).await?;
    assert_agent_launch_cost_ceiling(&h, &local_mcp, &http_mcp, &repo_id).await?;

    server.abort();
    h.shutdown().await;
    Ok(())
}

async fn wait_for(
    service: &AppService,
    run_id: &RunId,
    pred: impl Fn(&swarm_core::scheduler::RunSnapshot) -> bool,
) -> Res<RunState> {
    let start = Instant::now();
    loop {
        let snap = service.run_snapshot(run_id).await?.snapshot;
        if pred(&snap) {
            return Ok(snap.state);
        }
        if start.elapsed() > WAIT {
            return Err(format!("timed out waiting for state; got {:?}", snap.state).into());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn resolve_turns_mcp(
    t: &HubMcpTarget,
    run_id: &RunId,
    card_id: &swarm_core::ids::DecisionCardId,
    approved: bool,
    turns: u32,
) -> Result<Value, String> {
    mcp_call(
        t,
        "resolve_decision",
        json!({
            "run_id": run_id.as_str(),
            "card_id": card_id.as_str(),
            "approved": approved,
            "new_max_turns_per_worker": turns
        }),
    )
    .await
}

fn unreported_cost_driver(review_attempts: Arc<AtomicU32>) -> Arc<MockDriverExecutor> {
    Arc::new(MockDriverExecutor::with_handler(
        move |req: &TurnRequest| {
            let text = match req.role {
            RoleId::Coordinator => {
                r#"{"tickets":[{"id":"t1","title":"T1","goal":"build","owned_paths":["src/t1.*"]}]}"#
                    .to_owned()
            }
            RoleId::Builder => {
                let n = review_attempts.load(Ordering::SeqCst);
                let file = Path::new(&req.workspace_path).join("src/t1.txt");
                std::fs::create_dir_all(file.parent().unwrap_or(Path::new(".")))
                    .and_then(|()| std::fs::write(&file, format!("pass-{n}\n")))
                    .map_err(|e| DriverError::Protocol(e.to_string()))?;
                r#"{"summary":"built"}"#.to_owned()
            }
            RoleId::SpecAuthor | RoleId::Verifier => {
                // Reject twice so builder reaches turns 1, 2, 3, then approve on attempt 3.
                let n = review_attempts.fetch_add(1, Ordering::SeqCst);
                let approved = n >= 2;
                json!({
                    "approved": approved,
                    "summary": if approved { "ok" } else { "try again" },
                    "reviewed_files": ["src/t1.txt"]
                })
                .to_string()
            }
        };
            // Simulate ACP/Codex subscription turns: tokens reported, cost_usd = None.
            let usage = UsageMetrics {
                input_tokens: 50,
                output_tokens: 15,
                cost_usd: None,
                ..UsageMetrics::default()
            };
            Ok(MockDriverExecutor::completed(
                &format!("s-{}", req.member),
                &text,
                usage,
            ))
        },
    ))
}

fn init_turn_cap_fixture(repo: &Path, home: &Path) -> Res<()> {
    std::fs::create_dir_all(repo)?;
    std::fs::create_dir_all(home)?;
    git(repo, &["init", "-q", "-b", "main"])?;
    for (k, v) in [
        ("user.name", "Owner"),
        ("user.email", "owner@example.com"),
        ("commit.gpgsign", "false"),
    ] {
        git(repo, &["config", k, v])?;
    }
    write(
        repo,
        ".swarm.toml",
        "[project]\njigs = [\"sh\"]\n\n[budget]\nmax_turns_per_worker = 1\n",
    )?;
    write(repo, ".swarm/jigs/sh/check", "#!/bin/sh\nexit 0\n")?;
    write(repo, "src/base.txt", "base\n")?;
    git(repo, &["add", "-A"])?;
    git(repo, &["commit", "-q", "-m", "init"])?;
    write(
        home,
        "owner-config.toml",
        "[sandbox]\nmode = \"off\"\n\n\
         [models.default]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"claude-sonnet\"\n",
    )?;
    Ok(())
}

async fn open_turn_cap_service(home: &Path, attempts: &Arc<AtomicU32>) -> Res<Arc<AppService>> {
    let mut opts = EngineOptions::new(home);
    opts.global_config_path = Some(home.join("owner-config.toml"));
    opts.available_drivers = Some(vec![DriverKind::ClaudeCli]);
    opts.turn_timeout = Duration::from_secs(60);
    opts.check_timeout = Duration::from_secs(60);
    opts.recovery = RecoveryPolicy {
        retry_backoff: Duration::from_millis(5),
        rate_limit_backoff: Duration::from_millis(5),
        max_rate_limit_retries: 1,
    };
    opts.mcp_bridge_command = Some(vec!["/bin/false".to_owned()]);
    Ok(Arc::new(
        AppService::open(
            opts,
            unreported_cost_driver(Arc::clone(attempts)),
            ProjectCheckRegistry::new(),
            Arc::new(MockGithubClient::new()),
        )
        .await?,
    ))
}

/// Real-path drill with unreported-cost (`cost_usd: None`) turns across a real Hub restart:
/// initial `max_turns_per_worker = 1` -> 3x agent ceiling = 3 survives restart in `run.db` v11,
/// agent raises 1 -> 2 -> 3 (refused > 3), and at 3/3 the card becomes owner-only.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turn_cap_3x_ceiling_and_unreported_cost_turns_survive_hub_restart() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, home) = (tmp.path().join("repo"), tmp.path().join("hub"));
    init_turn_cap_fixture(&repo, &home)?;

    let attempts = Arc::new(AtomicU32::new(0));
    let svc1 = open_turn_cap_service(&home, &attempts).await?;
    let reg = RegisterRepoRequest {
        path: repo.to_string_lossy().into_owned(),
        name: None,
    };
    let repo_entry = svc1.register_repo(reg, Actor::Owner).await?;
    let launch_req = LaunchRunRequest {
        repo_id: repo_entry.id,
        title: "turn-ceiling".to_owned(),
        goal: "build".to_owned(),
        rigour: Rigour::Fast,
        max_cost_usd: None,
        opt_in_flags: BTreeSet::new(),
    };
    let launched = svc1.launch_run(launch_req, Actor::Owner).await?;
    assert!(
        launched
            .cost_ceiling_note
            .as_deref()
            .is_some_and(|n| n.contains("no cost ceiling"))
    );
    let run_id = launched.run_id;

    // Turn 1 hits 1/1 -> agent raises 1 -> 2 (within 3x = 3), refused on 10.
    wait_for(&svc1, &run_id, |s| s.state == RunState::Paused).await?;
    let snap1 = svc1.run_snapshot(&run_id).await?;
    assert!(snap1.snapshot.unreported_cost_turns >= 1);
    assert!(
        snap1
            .budget_notice
            .as_deref()
            .is_some_and(|n| n.contains("reported no dollar cost"))
    );
    let card1 = snap1.snapshot.pending_card().ok_or("no card1")?.clone();
    assert_eq!(card1.kind, DecisionKind::BudgetPause);
    assert_eq!(card1.gate_id.as_deref(), Some(BUDGET_TURN_CAP_GATE_ID));
    let mcp1 = HubMcpTarget::Local(Arc::clone(&svc1));
    assert!(
        resolve_turns_mcp(&mcp1, &run_id, &card1.id, true, 10)
            .await
            .is_err()
    );
    resolve_turns_mcp(&mcp1, &run_id, &card1.id, true, 2).await?;

    // Turn 2 hits 2/2 -> wait until builder's commit is held before shutting down Hub cleanly.
    wait_for(&svc1, &run_id, |s| {
        s.state == RunState::Paused && !s.held.is_empty()
    })
    .await?;
    svc1.shutdown().await;

    let svc2 = open_turn_cap_service(&home, &attempts).await?;
    let snap2 = svc2.run_snapshot(&run_id).await?;
    assert_eq!(snap2.snapshot.initial_max_turns_per_worker, Some(1));
    assert!(snap2.snapshot.unreported_cost_turns >= 2);
    let card2 = snap2.snapshot.pending_card().ok_or("no card2")?.clone();
    let mcp2 = HubMcpTarget::Local(Arc::clone(&svc2));
    assert!(
        resolve_turns_mcp(&mcp2, &run_id, &card2.id, true, 4)
            .await
            .is_err()
    );
    resolve_turns_mcp(&mcp2, &run_id, &card2.id, true, 3).await?;

    // Turn 3 hits 3/3 (at 3x ceiling): card is now owner-only!
    wait_for(&svc2, &run_id, |s| {
        s.state == RunState::Paused && !s.held.is_empty()
    })
    .await?;
    let snap3 = svc2.run_snapshot(&run_id).await?;
    let card3 = snap3.snapshot.pending_card().ok_or("no card3")?.clone();
    assert!(
        card3.title.contains("owner approval required"),
        "{}",
        card3.title
    );
    for approved in [true, false] {
        let err = resolve_turns_mcp(&mcp2, &run_id, &card3.id, approved, 5)
            .await
            .err()
            .ok_or("agent must be refused at 3x turn ceiling")?;
        assert!(err.contains("owner-only"), "{err}");
    }
    let req = ResolveDecisionRequest {
        approved: true,
        new_max_turns_per_worker: Some(5),
        ..ResolveDecisionRequest::default()
    };
    svc2.resolve_decision(&run_id, &card3.id, req, Actor::Owner)
        .await?;
    assert_eq!(
        wait_for(&svc2, &run_id, |s| s.state.is_terminal()).await?,
        RunState::Completed
    );
    svc2.shutdown().await;
    Ok(())
}
