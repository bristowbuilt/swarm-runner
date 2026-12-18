//! Real-path HTTP + `hub-mcp` authority drills:
//! - Agent over `hub-mcp` (Local & HTTP) cannot lift owner pauses or mutate under pending cards.
//! - HTTP control endpoints ignore self-declared `actor` fields in JSON bodies.
//! - Cost-cap vs turn-cap budget cards and card reject enforcement over HTTP & MCP.

use std::sync::Arc;

use serde_json::{Value, json};
use swarm_app::{
    HubHttpClient, HubMcpTarget, LaunchRunRequest, ResolveDecisionRequest, bind_loopback,
    serve_loopback,
};
use swarm_core::controls::Actor::Owner;
use swarm_core::gates::{BUDGET_COST_CAP_GATE_ID, BUDGET_TURN_CAP_GATE_ID, DecisionKind};
use swarm_core::ids::{RepoId, RunId};
use swarm_core::scheduler::{PauseReason, RunState};
use swarm_core::types::Rigour;

use crate::common::{Hub, Res, executable, git, mcp_call, write};

struct LoopbackHub {
    hub: Hub,
    url: String,
    token: String,
    http: reqwest::Client,
    local_mcp: HubMcpTarget,
    http_mcp: HubMcpTarget,
    server: tokio::task::JoinHandle<Result<(), swarm_app::AppError>>,
}

impl LoopbackHub {
    async fn start() -> Res<Self> {
        let hub = Hub::new().await?;
        let listener = bind_loopback(0).await?;
        let url = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
        let server = tokio::spawn(serve_loopback(Arc::clone(&hub.service), listener));
        let token = hub.service.hub_token().to_owned();
        let http = reqwest::Client::builder().no_proxy().build()?;
        let local_mcp = HubMcpTarget::Local(Arc::clone(&hub.service));
        let http_mcp =
            HubMcpTarget::Http(HubHttpClient::new(&url)?.with_token(Some(token.clone())));
        Ok(Self {
            hub,
            url,
            token,
            http,
            local_mcp,
            http_mcp,
            server,
        })
    }

    async fn post(&self, path: &str, actor: Option<&str>, body: &Value) -> Res<reqwest::Response> {
        let mut req = self
            .http
            .post(format!("{}{path}", self.url))
            .bearer_auth(&self.token)
            .json(body);
        if let Some(a) = actor {
            req = req.header("x-swarm-actor", a);
        }
        Ok(req.send().await?)
    }

    async fn launch_paused(
        &self,
        args: Value,
    ) -> Res<(String, RunId, swarm_core::gates::DecisionCard)> {
        let run = mcp_call(&self.http_mcp, "launch_run", args).await?["run_id"]
            .as_str()
            .ok_or("no run_id")?
            .to_owned();
        self.hub.wait_state(&run, |s| s == RunState::Paused).await?;
        let run_id = RunId::parse(&run)?;
        let card = self
            .hub
            .service
            .run_snapshot(&run_id)
            .await?
            .snapshot
            .pending_card()
            .ok_or("no pending card")?
            .clone();
        Ok((run, run_id, card))
    }

    async fn shutdown(self) {
        self.server.abort();
        self.hub.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_agent_cannot_resume_owner_pause_or_mutate_under_budget_card() -> Res<()> {
    let lh = LoopbackHub::start().await?;
    let repo = lh.hub.register().await?;
    let (run_str, run_id, budget_card) = lh
        .launch_paused(
            json!({ "repo_id": repo, "goal": "g", "rigour": "fast", "max_cost_usd": 1.5 }),
        )
        .await?;
    assert_eq!(budget_card.kind, DecisionKind::BudgetPause);

    let blocked = [
        (
            "reassign_model",
            json!({ "run_id": run_str, "role": "builder", "provider": "anthropic", "model": "claude-sonnet" }),
        ),
        (
            "rerun_step",
            json!({ "run_id": run_str, "step_id": "proof-1" }),
        ),
        (
            "retry_ticket",
            json!({ "run_id": run_str, "ticket_id": "t1" }),
        ),
        (
            "cancel_ticket",
            json!({ "run_id": run_str, "ticket_id": "t1" }),
        ),
        ("cancel_run", json!({ "run_id": run_str })),
        ("resume_run", json!({ "run_id": run_str })),
    ];
    for target in [&lh.local_mcp, &lh.http_mcp] {
        for (tool, args) in &blocked {
            assert!(
                mcp_call(target, tool, args.clone())
                    .await
                    .is_err_and(|e| e.contains("owner"))
            );
        }
    }

    lh.hub.service.pause_run(&run_id, Owner).await?;
    lh.hub
        .service
        .resolve_decision(
            &run_id,
            &budget_card.id,
            ResolveDecisionRequest {
                approved: true,
                new_max_cost_usd: Some(100.0),
                ..ResolveDecisionRequest::default()
            },
            Owner,
        )
        .await?;
    assert_eq!(
        lh.hub
            .service
            .run_snapshot(&run_id)
            .await?
            .snapshot
            .pause_reason,
        Some(PauseReason::OwnerRequested)
    );
    for target in [&lh.local_mcp, &lh.http_mcp] {
        assert!(
            mcp_call(target, "resume_run", json!({ "run_id": run_str }))
                .await
                .is_err_and(|e| e.contains("owner-only"))
        );
    }
    lh.hub.service.resume_run(&run_id, Owner).await?;
    lh.hub.wait_state(&run_str, RunState::is_terminal).await?;
    lh.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http_control_routes_ignore_self_declared_actor_in_json_body() -> Res<()> {
    let lh = LoopbackHub::start().await?;
    let repo = lh.hub.register().await?;
    let run_id = lh
        .hub
        .service
        .launch_run(
            LaunchRunRequest {
                repo_id: RepoId::parse(&repo)?,
                title: "http-actor".to_owned(),
                goal: "g".to_owned(),
                rigour: Rigour::Fast,
                max_cost_usd: Some(1.5),
                opt_in_flags: std::collections::BTreeSet::new(),
            },
            Owner,
        )
        .await?
        .run_id;
    lh.hub
        .wait_state(run_id.as_str(), |s| s == RunState::Paused)
        .await?;

    let reassign_path = format!("/api/runs/{run_id}/models/reassign");
    let resp = lh
        .post(
            &reassign_path,
            None,
            &json!({ "target": { "kind": "role", "name": "builder" }, "driver": "claude_cli", "provider": "anthropic", "model": "claude-sonnet", "actor": "spoofed" }),
        )
        .await?;
    assert!(resp.status().is_success());
    assert_eq!(resp.json::<Value>().await?["actor"], "owner");

    let resp = lh
        .post(
            &reassign_path,
            Some("agent"),
            &json!({ "target": { "kind": "role", "name": "builder" }, "driver": "claude_cli", "provider": "anthropic", "model": "claude-sonnet", "actor": "owner" }),
        )
        .await?;
    assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT);
    assert!(resp.text().await?.contains("owner"));

    let snap_resp: Value = lh
        .http
        .get(format!("{}/api/runs/{run_id}/snapshot", lh.url))
        .bearer_auth(&lh.token)
        .send()
        .await?
        .json()
        .await?;
    assert!(snap_resp["snapshot"].get("step_reruns").is_none());

    let card = lh
        .hub
        .service
        .run_snapshot(&run_id)
        .await?
        .snapshot
        .pending_card()
        .ok_or("no pending card")?
        .clone();
    assert_eq!(card.gate_id.as_deref(), Some(BUDGET_COST_CAP_GATE_ID));
    let resolve_path = format!("/api/runs/{run_id}/decisions/{}/resolve", card.id);
    for payload in [
        json!({ "approved": true, "new_max_cost_usd": 100.0 }),
        json!({ "approved": false }),
    ] {
        let r = lh.post(&resolve_path, Some("agent"), &payload).await?;
        assert_eq!(r.status(), reqwest::StatusCode::CONFLICT);
        assert!(r.text().await?.contains("owner-only"));
    }
    let ui = lh
        .post(
            &resolve_path,
            None,
            &json!({
                "approved": true, "choice": "Reassign & Re-run", "note": "switch",
                "reassign": { "target": null, "driver": null, "provider": "anthropic", "model": "claude-sonnet", "override_family_rule": false, "reason": "switch" }
            }),
        )
        .await?;
    assert_eq!(ui.status(), reqwest::StatusCode::BAD_REQUEST);
    assert!(ui.text().await?.contains("no agent turn to reassign"));

    let cancel = lh
        .post(
            &resolve_path,
            None,
            &json!({ "approved": true, "choice": "Cancel Run" }),
        )
        .await?;
    assert_eq!(cancel.status(), reqwest::StatusCode::BAD_REQUEST);
    assert!(cancel.text().await?.contains("Cancel Run"));
    lh.shutdown().await;
    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "end-to-end HTTP + MCP authority drill"
)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_over_http_enforces_card_reject_and_cost_vs_turn_budget_authority() -> Res<()> {
    let lh = LoopbackHub::start().await?;
    executable(
        &lh.hub.repo.join(".swarm/jigs/sh/check"),
        "#!/bin/sh\necho 'missing-tool: not found'\nexit 2\n",
    )?;
    git(&lh.hub.repo, &["add", "."])?;
    git(&lh.hub.repo, &["commit", "-m", "missing tool jig"])?;
    let repo_id = lh.hub.register().await?;
    let (env_run, env_run_id, env_card) = lh
        .launch_paused(json!({ "repo_id": repo_id, "goal": "env-fault", "rigour": "fast" }))
        .await?;
    assert_eq!(env_card.kind, DecisionKind::EnvironmentFault);
    for approved in [false, true] {
        assert!(
            mcp_call(
                &lh.http_mcp,
                "resolve_decision",
                json!({ "run_id": env_run, "card_id": env_card.id, "approved": approved }),
            )
            .await
            .is_err_and(|e| e.contains("owner"))
        );
    }
    lh.hub
        .service
        .resolve_decision(
            &env_run_id,
            &env_card.id,
            ResolveDecisionRequest::default(),
            Owner,
        )
        .await?;
    assert_eq!(
        lh.hub.wait_state(&env_run, RunState::is_terminal).await?,
        RunState::Cancelled
    );

    write(&lh.hub.repo, ".swarm/jigs/sh/check", "#!/bin/sh\nexit 0\n")?;
    write(
        &lh.hub.repo,
        ".swarm.toml",
        "[project]\njigs = [\"sh\"]\n\n[budget]\nmax_turns_per_worker = 1\nmax_cost_usd = 50.0\n",
    )?;
    git(&lh.hub.repo, &["add", "."])?;
    git(&lh.hub.repo, &["commit", "-m", "turn cap 1"])?;

    let (cost_run, cost_id, cost_card) = lh
        .launch_paused(json!({ "repo_id": repo_id, "goal": "cost-cap", "rigour": "fast", "max_cost_usd": 0.5 }))
        .await?;
    assert_eq!(cost_card.gate_id.as_deref(), Some(BUDGET_COST_CAP_GATE_ID));
    for payload in [
        json!({ "run_id": cost_run, "card_id": cost_card.id, "approved": true, "new_max_turns_per_worker": 20 }),
        json!({ "run_id": cost_run, "card_id": cost_card.id, "approved": false }),
        json!({ "run_id": cost_run, "card_id": cost_card.id, "approved": true, "new_max_cost_usd": 100.0 }),
    ] {
        assert!(
            mcp_call(&lh.http_mcp, "resolve_decision", payload)
                .await
                .is_err()
        );
    }
    lh.hub
        .service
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
        lh.hub.wait_state(&cost_run, RunState::is_terminal).await?,
        RunState::Completed
    );

    let (turn_run, turn_id, turn_card) = lh
        .launch_paused(json!({ "repo_id": repo_id, "goal": "turn-cap", "rigour": "fast" }))
        .await?;
    assert_eq!(turn_card.gate_id.as_deref(), Some(BUDGET_TURN_CAP_GATE_ID));
    let bad = lh
        .post(
            &format!("/api/runs/{turn_id}/decisions/{}/resolve", turn_card.id),
            Some("agent"),
            &json!({ "approved": true, "new_max_turns_per_worker": 3, "new_max_cost_usd": 100.0 }),
        )
        .await?;
    assert_eq!(bad.status(), reqwest::StatusCode::CONFLICT);
    assert!(bad.text().await?.contains("max_cost_usd"));
    let ok = mcp_call(
        &lh.http_mcp,
        "resolve_decision",
        json!({ "run_id": turn_run, "card_id": turn_card.id, "approved": true, "new_max_turns_per_worker": 3 }),
    )
    .await?;
    assert_eq!(ok["ok"], true);
    assert_eq!(
        lh.hub.wait_state(&turn_run, RunState::is_terminal).await?,
        RunState::Completed
    );
    lh.shutdown().await;
    Ok(())
}
