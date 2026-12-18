//! Real-path HTTP + `hub-mcp` authority drills:
//! - Agent over `hub-mcp` (both Local and real loopback HTTP) cannot lift an explicit owner pause
//!   (`resume_run`) and cannot reassign, re-run, cancel/retry tickets, or cancel runs while any
//!   owner decision card (including `BudgetPause` and `EnvironmentFault`) is pending.
//! - HTTP control endpoints ignore self-declared `actor` fields in JSON request bodies and derive
//!   caller authority strictly from the authenticated transport adapter.

use std::sync::Arc;
use swarm_core::controls::Actor::Owner;

use serde_json::{Value, json};
use swarm_app::{
    HubHttpClient, HubMcpTarget, ResolveDecisionRequest, bind_loopback, handle_hub_mcp_message,
    serve_loopback,
};
use swarm_core::gates::{BUDGET_COST_CAP_GATE_ID, BUDGET_TURN_CAP_GATE_ID, DecisionKind};
use swarm_core::ids::RunId;
use swarm_core::scheduler::{PauseReason, RunState};

use crate::common::{Hub, Res, git, write};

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

async fn assert_agent_blocked_under_card(
    transport: &str,
    target: &HubMcpTarget,
    run_str: &str,
) -> Res<()> {
    let attempts: Vec<(&str, &str, Value)> = vec![
        (
            "reassign_model under BudgetPause",
            "reassign_model",
            json!({
                "run_id": run_str,
                "role": "builder",
                "provider": "anthropic",
                "model": "claude-sonnet"
            }),
        ),
        (
            "rerun_step under BudgetPause",
            "rerun_step",
            json!({ "run_id": run_str, "step_id": "proof-1" }),
        ),
        (
            "retry_ticket under BudgetPause",
            "retry_ticket",
            json!({ "run_id": run_str, "ticket_id": "t1" }),
        ),
        (
            "cancel_ticket under BudgetPause",
            "cancel_ticket",
            json!({ "run_id": run_str, "ticket_id": "t1" }),
        ),
        (
            "cancel_run under BudgetPause",
            "cancel_run",
            json!({ "run_id": run_str }),
        ),
        (
            "resume_run under BudgetPause",
            "resume_run",
            json!({ "run_id": run_str }),
        ),
    ];
    for (label, tool, args) in attempts {
        let err = mcp_call(target, tool, args)
            .await
            .err()
            .ok_or_else(|| format!("[{transport}] expected refusal for {label}"))?;
        assert!(
            err.contains("owner"),
            "[{transport}] {label} refusal must explain owner rule: {err}"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_agent_cannot_resume_owner_pause_or_mutate_under_budget_card() -> Res<()> {
    let h = Hub::new().await?;
    let listener = bind_loopback(0).await?;
    let url = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    let server = tokio::spawn(serve_loopback(Arc::clone(&h.service), listener));
    let client = HubHttpClient::new(&url)?.with_token(Some(h.service.hub_token().to_owned()));
    let local_target = HubMcpTarget::Local(Arc::clone(&h.service));
    let http_target = HubMcpTarget::Http(client);

    let repo = h.register().await?;
    let run_str = mcp_call(
        &local_target,
        "launch_run",
        json!({ "repo_id": repo, "goal": "g", "rigour": "fast", "max_cost_usd": 1.5 }),
    )
    .await
    .map_err(|e| format!("launch failed: {e}"))?["run_id"]
        .as_str()
        .ok_or("no run_id")?
        .to_owned();
    h.wait_state(&run_str, |s| s == RunState::Paused).await?;
    let run_id = RunId::parse(&run_str)?;
    let snap = h.service.run_snapshot(&run_id).await?;
    let budget_card = snap.snapshot.pending_card().ok_or("no budget card")?;
    assert_eq!(budget_card.kind, DecisionKind::BudgetPause);

    for (transport, target) in [("local", &local_target), ("http", &http_target)] {
        assert_agent_blocked_under_card(transport, target, &run_str).await?;
    }

    // Owner explicitly pauses the run (`OwnerRequested`), then resolves BudgetPause -> run
    // stays owner-paused, and agent over hub-mcp MUST NOT be able to lift the owner pause.
    h.service.pause_run(&run_id, Owner).await?;
    let raise_req = swarm_app::ResolveDecisionRequest {
        approved: true,
        new_max_cost_usd: Some(100.0),
        ..swarm_app::ResolveDecisionRequest::default()
    };
    h.service
        .resolve_decision(&run_id, &budget_card.id, raise_req, Owner)
        .await?;
    let still_paused = h.service.run_snapshot(&run_id).await?;
    assert_eq!(still_paused.snapshot.state, RunState::Paused);
    assert_eq!(
        still_paused.snapshot.pause_reason,
        Some(PauseReason::OwnerRequested)
    );

    for (transport, target) in [("local", &local_target), ("http", &http_target)] {
        let err = mcp_call(target, "resume_run", json!({ "run_id": run_str }))
            .await
            .err()
            .ok_or_else(|| format!("[{transport}] agent lifted owner pause"))?;
        assert!(err.contains("owner-only"), "[{transport}] {err}");
    }
    // Owner pause is still active until the owner resumes it directly.
    assert_eq!(
        h.service.run_snapshot(&run_id).await?.snapshot.state,
        RunState::Paused
    );
    h.service.resume_run(&run_id, Owner).await?;
    h.wait_state(&run_str, RunState::is_terminal).await?;

    server.abort();
    h.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http_control_routes_ignore_self_declared_actor_in_json_body() -> Res<()> {
    let h = Hub::new().await?;
    let listener = bind_loopback(0).await?;
    let url = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    let server = tokio::spawn(serve_loopback(Arc::clone(&h.service), listener));
    let token = h.service.hub_token().to_owned();
    let http = reqwest::Client::builder().no_proxy().build()?;

    let repo = h.register().await?;
    let launch_req = swarm_app::LaunchRunRequest {
        repo_id: swarm_core::ids::RepoId::parse(&repo)?,
        title: "http-actor".to_owned(),
        goal: "g".to_owned(),
        rigour: swarm_core::types::Rigour::Fast,
        max_cost_usd: Some(1.5),
        opt_in_flags: std::collections::BTreeSet::new(),
    };
    let run_id = h.service.launch_run(launch_req, Owner).await?.run_id;
    h.wait_state(run_id.as_str(), |s| s == RunState::Paused)
        .await?;

    // 1. Authenticated owner request passing self-declared `"actor": "spoofed"` in JSON body:
    //    server ignores the body's actor and records `"owner"`.
    let resp = http
        .post(format!("{url}/api/runs/{run_id}/models/reassign"))
        .bearer_auth(&token)
        .json(&json!({
            "target": { "kind": "role", "name": "builder" },
            "driver": "claude_cli",
            "provider": "anthropic",
            "model": "claude-sonnet",
            "actor": "spoofed"
        }))
        .send()
        .await?;
    assert!(resp.status().is_success(), "status={}", resp.status());
    let body: Value = resp.json().await?;
    assert_eq!(body["actor"], "owner");

    // 2. Agent-narrowed request (`X-Swarm-Actor: agent`) attempting to spoof `"actor": "owner"`
    //    in JSON body while BudgetPause card is open: MUST be refused as an agent!
    let resp = http
        .post(format!("{url}/api/runs/{run_id}/models/reassign"))
        .bearer_auth(&token)
        .header("x-swarm-actor", "agent")
        .json(&json!({
            "target": { "kind": "role", "name": "builder" },
            "driver": "claude_cli",
            "provider": "anthropic",
            "model": "claude-sonnet",
            "actor": "owner"
        }))
        .send()
        .await?;
    assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT);
    let err_text = resp.text().await?;
    assert!(err_text.contains("owner"), "{err_text}");
    assert_http_resolve_and_snapshot(&h, &http, &url, &token, &run_id).await?;

    server.abort();
    h.shutdown().await;
    Ok(())
}

async fn assert_http_resolve_and_snapshot(
    h: &Hub,
    http: &reqwest::Client,
    url: &str,
    token: &str,
    run_id: &RunId,
) -> Res<()> {
    let snap_resp: Value = http
        .get(format!("{url}/api/runs/{run_id}/snapshot"))
        .bearer_auth(token)
        .send()
        .await?
        .json()
        .await?;
    assert!(
        snap_resp["snapshot"].get("step_reruns").is_none(),
        "read snapshot must omit internal step_reruns: {}",
        snap_resp["snapshot"]
    );

    let budget_card = h
        .service
        .run_snapshot(run_id)
        .await?
        .snapshot
        .pending_card()
        .ok_or("no pending budget card")?
        .clone();
    assert_eq!(
        budget_card.gate_id.as_deref(),
        Some(BUDGET_COST_CAP_GATE_ID)
    );
    let budget_id = budget_card.id;
    // Direct HTTP with X-Swarm-Actor: agent cannot approve OR reject a cost-cap budget card.
    for payload in [
        json!({ "approved": true, "new_max_cost_usd": 100.0 }),
        json!({ "approved": false }),
    ] {
        let resp = http
            .post(format!(
                "{url}/api/runs/{run_id}/decisions/{budget_id}/resolve"
            ))
            .bearer_auth(token)
            .header("x-swarm-actor", "agent")
            .json(&payload)
            .send()
            .await?;
        assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT);
        let err = resp.text().await?;
        assert!(err.contains("owner-only"), "{err}");
    }
    // Exact UI `Decisions.tsx` JSON payload deserializes cleanly and runs through
    // `prepare_decision_reassignment` (here refusing because BudgetPause has no turn to infer).
    let ui_reassign = http
        .post(format!(
            "{url}/api/runs/{run_id}/decisions/{budget_id}/resolve"
        ))
        .bearer_auth(token)
        .json(&json!({
            "approved": true,
            "choice": "Reassign & Re-run",
            "note": "switch",
            "reassign": {
                "target": null,
                "driver": null,
                "provider": "anthropic",
                "model": "claude-sonnet",
                "override_family_rule": false,
                "reason": "switch"
            }
        }))
        .send()
        .await?;
    assert_eq!(ui_reassign.status(), reqwest::StatusCode::BAD_REQUEST);
    let ui_err = ui_reassign.text().await?;
    assert!(ui_err.contains("no agent turn to reassign"), "{ui_err}");
    // Approving with "Cancel Run" is rejected by the scheduler over HTTP.
    let cancel_approve = http
        .post(format!(
            "{url}/api/runs/{run_id}/decisions/{budget_id}/resolve"
        ))
        .bearer_auth(token)
        .json(&json!({ "approved": true, "choice": "Cancel Run" }))
        .send()
        .await?;
    assert_eq!(cancel_approve.status(), reqwest::StatusCode::BAD_REQUEST);
    let cancel_err = cancel_approve.text().await?;
    assert!(cancel_err.contains("Cancel Run"), "{cancel_err}");
    Ok(())
}

async fn launch_paused_card(
    h: &Hub,
    mcp: &HubMcpTarget,
    args: Value,
) -> Res<(String, RunId, swarm_core::gates::DecisionCard)> {
    let run = mcp_call(mcp, "launch_run", args).await?["run_id"]
        .as_str()
        .ok_or("no run_id")?
        .to_owned();
    h.wait_state(&run, |s| s == RunState::Paused).await?;
    let run_id = RunId::parse(&run)?;
    let card = h
        .service
        .run_snapshot(&run_id)
        .await?
        .snapshot
        .pending_card()
        .ok_or("no pending card")?
        .clone();
    Ok((run, run_id, card))
}

/// Real-path `hub-mcp` over loopback HTTP + direct HTTP `X-Swarm-Actor: agent` drill:
/// - Agent reject (and approve) of an environment-fault card is refused; owner can resolve it.
/// - Agent approve/reject of a cost-cap budget card and raising `new_max_cost_usd` are refused;
///   owner can approve and finish the run.
/// - Agent approve (raising `new_max_turns_per_worker` only) of a per-worker turn-cap budget card
///   succeeds and advances the run, while raising `new_max_cost_usd` on it is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_over_http_enforces_card_reject_and_cost_vs_turn_budget_authority() -> Res<()> {
    let h = Hub::new().await?;
    let listener = bind_loopback(0).await?;
    let url = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    let server = tokio::spawn(serve_loopback(Arc::clone(&h.service), listener));
    let token = h.service.hub_token().to_owned();
    let http = reqwest::Client::builder().no_proxy().build()?;
    let http_mcp = HubMcpTarget::Http(HubHttpClient::new(&url)?.with_token(Some(token.clone())));

    // 1. Environment-fault card: agent reject and approve over hub-mcp HTTP are refused; owner works.
    write(
        &h.repo,
        ".swarm/jigs/sh/check",
        "#!/bin/sh\necho 'missing-tool: not found'\nexit 2\n",
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let p = h.repo.join(".swarm/jigs/sh/check");
        let mut perms = std::fs::metadata(&p)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&p, perms)?;
    }
    git(&h.repo, &["add", "."])?;
    git(&h.repo, &["commit", "-m", "missing tool jig"])?;
    let repo_id = h.register().await?;
    let (env_run, env_run_id, env_card) = launch_paused_card(
        &h,
        &http_mcp,
        json!({ "repo_id": repo_id, "goal": "env-fault", "rigour": "fast" }),
    )
    .await?;
    assert_eq!(env_card.kind, DecisionKind::EnvironmentFault);
    for approved in [false, true] {
        let err = mcp_call(
            &http_mcp,
            "resolve_decision",
            json!({ "run_id": env_run, "card_id": env_card.id, "approved": approved }),
        )
        .await
        .err()
        .ok_or_else(|| format!("expected refusal for env-fault approved={approved}"))?;
        assert!(err.contains("owner"), "{err}");
    }
    h.service
        .resolve_decision(
            &env_run_id,
            &env_card.id,
            ResolveDecisionRequest::default(),
            Owner,
        )
        .await?;
    assert_eq!(
        h.wait_state(&env_run, RunState::is_terminal).await?,
        RunState::Cancelled
    );
    assert_cost_and_turn_budget_authority(&h, &http, &http_mcp, &url, &token, &repo_id).await?;
    server.abort();
    h.shutdown().await;
    Ok(())
}

async fn assert_cost_and_turn_budget_authority(
    h: &Hub,
    http: &reqwest::Client,
    mcp: &HubMcpTarget,
    url: &str,
    token: &str,
    repo_id: &str,
) -> Res<()> {
    write(&h.repo, ".swarm/jigs/sh/check", "#!/bin/sh\nexit 0\n")?;
    write(
        &h.repo,
        ".swarm.toml",
        "[project]\njigs = [\"sh\"]\n\n[budget]\nmax_turns_per_worker = 1\nmax_cost_usd = 50.0\n",
    )?;
    git(&h.repo, &["add", "."])?;
    git(&h.repo, &["commit", "-m", "turn cap 1"])?;
    // Cost-cap card (`max_cost_usd: 0.5` trips on turn 1): cost cap wins; agent refused, owner completes.
    let (cost_run, cost_id, cost_card) = launch_paused_card(
        h,
        mcp,
        json!({ "repo_id": repo_id, "goal": "cost-cap", "rigour": "fast", "max_cost_usd": 0.5 }),
    )
    .await?;
    assert_eq!(cost_card.kind, DecisionKind::BudgetPause);
    assert_eq!(cost_card.gate_id.as_deref(), Some(BUDGET_COST_CAP_GATE_ID));
    for payload in [
        json!({ "run_id": cost_run, "card_id": cost_card.id, "approved": true, "new_max_turns_per_worker": 20 }),
        json!({ "run_id": cost_run, "card_id": cost_card.id, "approved": false }),
        json!({ "run_id": cost_run, "card_id": cost_card.id, "approved": true, "new_max_cost_usd": 100.0 }),
    ] {
        assert!(mcp_call(mcp, "resolve_decision", payload).await.is_err());
    }
    h.service
        .resolve_decision(
            &cost_id,
            &cost_card.id,
            ResolveDecisionRequest {
                approved: true,
                new_max_cost_usd: Some(50.0),
                new_max_turns_per_worker: Some(20),
                ..ResolveDecisionRequest::default()
            },
            Owner,
        )
        .await?;
    assert_eq!(
        h.wait_state(&cost_run, RunState::is_terminal).await?,
        RunState::Completed
    );
    // Turn-cap card (`max_cost_usd = 50.0` not tripped, initial max_turns = 1 -> 3x ceiling = 3):
    // agent refused on `new_max_cost_usd`, accepted within ceiling (`3`) over hub-mcp HTTP.
    let (turn_run, turn_id, turn_card) = launch_paused_card(
        h,
        mcp,
        json!({ "repo_id": repo_id, "goal": "turn-cap", "rigour": "fast" }),
    )
    .await?;
    assert_eq!(turn_card.kind, DecisionKind::BudgetPause);
    assert_eq!(turn_card.gate_id.as_deref(), Some(BUDGET_TURN_CAP_GATE_ID));
    let bad_cost = http
        .post(format!(
            "{url}/api/runs/{turn_id}/decisions/{}/resolve",
            turn_card.id
        ))
        .bearer_auth(token)
        .header("x-swarm-actor", "agent")
        .json(
            &json!({ "approved": true, "new_max_turns_per_worker": 3, "new_max_cost_usd": 100.0 }),
        )
        .send()
        .await?;
    assert_eq!(bad_cost.status(), reqwest::StatusCode::CONFLICT);
    assert!(bad_cost.text().await?.contains("max_cost_usd"));
    let ok = mcp_call(
        mcp,
        "resolve_decision",
        json!({ "run_id": turn_run, "card_id": turn_card.id, "approved": true, "new_max_turns_per_worker": 3 }),
    )
    .await?;
    assert_eq!(ok["ok"], true);
    assert_eq!(
        h.wait_state(&turn_run, RunState::is_terminal).await?,
        RunState::Completed
    );
    Ok(())
}
