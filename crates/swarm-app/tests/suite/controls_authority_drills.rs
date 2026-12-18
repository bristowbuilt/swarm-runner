//! Real-path HTTP + `hub-mcp` authority drills:
//! - Agent over `hub-mcp` (both Local and real loopback HTTP) cannot lift an explicit owner pause
//!   (`resume_run`) and cannot reassign, re-run, cancel/retry tickets, or cancel runs while any
//!   owner decision card (including `BudgetPause` and `EnvironmentFault`) is pending.
//! - HTTP control endpoints ignore self-declared `actor` fields in JSON request bodies and derive
//!   caller authority strictly from the authenticated transport adapter.

use std::sync::Arc;

use serde_json::{Value, json};
use swarm_app::{
    HubHttpClient, HubMcpTarget, bind_loopback, handle_hub_mcp_message, serve_loopback,
};
use swarm_core::gates::DecisionKind;
use swarm_core::ids::RunId;
use swarm_core::scheduler::{PauseReason, RunState};

use crate::common::{Hub, Res};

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
    h.service.pause_run(&run_id).await?;
    h.service
        .resolve_decision(
            &run_id,
            &budget_card.id,
            swarm_app::ResolveDecisionRequest {
                approved: true,
                new_max_cost_usd: Some(100.0),
                ..swarm_app::ResolveDecisionRequest::default()
            },
        )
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
    h.service.resume_run(&run_id).await?;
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
    let run_id = h
        .service
        .launch_run(swarm_app::LaunchRunRequest {
            repo_id: swarm_core::ids::RepoId::parse(&repo)?,
            title: "http-actor".to_owned(),
            goal: "g".to_owned(),
            rigour: swarm_core::types::Rigour::Fast,
            max_cost_usd: Some(1.5),
            opt_in_flags: std::collections::BTreeSet::new(),
        })
        .await?
        .run_id;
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

    let halt_card = swarm_core::gates::DecisionCard {
        id: swarm_core::ids::DecisionCardId::parse("dc-halt-test")?,
        run_id: run_id.clone(),
        kind: DecisionKind::EnvironmentFault,
        gate_id: None,
        code_tree_oid: None,
        title: "Run halted".to_owned(),
        body: "halt detail".to_owned(),
        options: vec!["Approve & Resume".to_owned(), "Cancel Run".to_owned()],
        status: swarm_core::gates::DecisionStatus::Pending,
        resolution_choice: None,
        resolution_note: None,
        reruns: Vec::new(),
    };
    h.service
        .engine()
        .hub()
        .upsert_decision_card(&halt_card, "2026-12-17T00:00:00Z")
        .await?;
    let agent_resolve = http
        .post(format!(
            "{url}/api/runs/{run_id}/decisions/dc-halt-test/resolve"
        ))
        .bearer_auth(token)
        .header("x-swarm-actor", "agent")
        .json(&json!({ "approved": true, "choice": "Approve & Resume" }))
        .send()
        .await?;
    assert_eq!(agent_resolve.status(), reqwest::StatusCode::CONFLICT);
    let agent_err = agent_resolve.text().await?;
    assert!(agent_err.contains("owner gate decision"), "{agent_err}");

    let budget_id = h
        .service
        .run_snapshot(run_id)
        .await?
        .snapshot
        .pending_card()
        .ok_or("no pending budget card")?
        .id
        .clone();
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
