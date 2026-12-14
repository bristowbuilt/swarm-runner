#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "PDD proof suite assertions use expect/unwrap for explicit counterexample diagnostics"
)]

use std::sync::Arc;

use reqwest::StatusCode;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::Barrier;

use super::fixtures::{
    BarrierExecutor, ScriptedTurn, TIMEOUT, mcp_http_post, sample_spec, start_hub_server,
    wait_for_challenge_done,
};
use crate::with_saved_models;
use swarm_runner::adapters::hub::SwarmHub;
use swarm_runner::core::blueprint::{
    BlueprintKind, BlueprintRecord, BlueprintStatus, ChallengeVerdict,
};

#[tokio::test]
async fn inv_t2_1_challenge_concurrency_barrier_cleanup_and_fault_recovery() {
    let tmp = TempDir::new().expect("tempdir");
    let hub_home = with_saved_models(tmp.path().join("hub-home"));
    let exec = Arc::new(BarrierExecutor::new());
    let hub = Arc::new(SwarmHub::open(hub_home, Arc::clone(&exec)).expect("open hub"));
    let (base_url, server) = start_hub_server(Arc::clone(&hub)).await;
    let client = reqwest::Client::new();

    let repo_dir = tmp.path().join("conc-repo");
    let repo = hub
        .create_and_register_project(&repo_dir, Some("conc-repo"))
        .expect("create project");
    let mut events = hub.subscribe_events();

    let spec = sample_spec("conc-bp", BlueprintKind::Greenfield);
    let create_resp = client
        .post(format!("{base_url}/api/repos/{}/blueprints", repo.id))
        .json(&spec)
        .send()
        .await
        .expect("create bp");
    assert!(create_resp.status().is_success(), "POST blueprint failed");
    let bp: BlueprintRecord = create_resp.json().await.expect("parse blueprint");
    assert_eq!(bp.status, BlueprintStatus::Draft);

    // Round 1: park mock TurnExecutor at barrier while two simultaneous POST .../challenge race.
    let entered_1 = Arc::new(Barrier::new(2));
    let release_1 = Arc::new(Barrier::new(2));
    exec.push(ScriptedTurn::gated(
        Arc::clone(&entered_1),
        Arc::clone(&release_1),
        "challenge round 1 done",
    ));

    let challenge_url = format!(
        "{base_url}/api/repos/{}/blueprints/{}/challenge",
        repo.id, bp.id
    );
    let start_race = Arc::new(Barrier::new(2));
    let mut racers = Vec::new();
    for _ in 0..2 {
        let c = client.clone();
        let url = challenge_url.clone();
        let b = Arc::clone(&start_race);
        racers.push(tokio::spawn(async move {
            tokio::time::timeout(TIMEOUT, b.wait())
                .await
                .expect("race start barrier");
            tokio::time::timeout(TIMEOUT, c.post(&url).send())
                .await
                .expect("challenge post timeout")
                .expect("challenge post send")
                .status()
        }));
    }

    let mut statuses = Vec::new();
    for handle in racers {
        statuses.push(handle.await.expect("racer join"));
    }
    let accepted = statuses
        .iter()
        .filter(|&&s| s == StatusCode::ACCEPTED)
        .count();
    let conflicts = statuses
        .iter()
        .filter(|&&s| s == StatusCode::CONFLICT)
        .count();
    assert_eq!(
        (accepted, conflicts),
        (1, 1),
        "expected exactly 1x 202 Accepted and 1x 409 Conflict, got {statuses:?}"
    );

    // Wait until the winning Challenger turn is genuinely mid-flight inside execute_turn.
    tokio::time::timeout(TIMEOUT, entered_1.wait())
        .await
        .expect("turn entered barrier");

    // Mid-flight: another challenge request returns 409 and GET shows status == Challenging.
    let mid_resp = client.post(&challenge_url).send().await.expect("mid post");
    assert_eq!(mid_resp.status(), StatusCode::CONFLICT);
    let mid_bp: BlueprintRecord = client
        .get(format!(
            "{base_url}/api/repos/{}/blueprints/{}",
            repo.id, bp.id
        ))
        .send()
        .await
        .expect("get mid bp")
        .json()
        .await
        .expect("parse mid bp");
    assert_eq!(mid_bp.status, BlueprintStatus::Challenging);

    let captured = exec.captured();
    assert_eq!(captured.len(), 1);
    let token_1 = captured[0].mcp_token.clone();
    let mcp_endpoint = captured[0].mcp_url.clone();

    // Submit Round 1 findings via live ephemeral Challenger MCP token.
    let (st, body) = mcp_http_post(
        &client,
        &mcp_endpoint,
        Some(&token_1),
        &json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {
                "name": "submit_blueprint_challenge",
                "arguments": {
                    "verdict": "revise",
                    "summary": "Missing rollback test.",
                    "findings": [{
                        "severity": "blocker",
                        "category": "safety",
                        "title": "Rollback gap",
                        "detail": "Document atomic rollback.",
                        "recommendation": "Add transaction guard."
                    }]
                }
            }
        }),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::OK,
        "submit_blueprint_challenge failed: {body}"
    );
    let rpc: Value = serde_json::from_str(&body).expect("rpc json");
    assert_eq!(rpc["result"]["isError"], json!(false));

    // Release Round 1 and await completion event.
    tokio::time::timeout(TIMEOUT, release_1.wait())
        .await
        .expect("release round 1");
    let err_1 = wait_for_challenge_done(&mut events, &bp.id).await;
    assert!(
        err_1.is_none(),
        "clean round 1 must not report error: {err_1:?}"
    );

    let after_1: BlueprintRecord = client
        .get(format!(
            "{base_url}/api/repos/{}/blueprints/{}",
            repo.id, bp.id
        ))
        .send()
        .await
        .expect("get after 1")
        .json()
        .await
        .expect("parse after 1");
    assert_eq!(after_1.status, BlueprintStatus::Draft);
    assert_eq!(after_1.challenges.len(), 1);
    assert_eq!(after_1.challenges[0].verdict, ChallengeVerdict::Revise);

    // Stale token from Round 1 MUST now be invalidated (401 Unauthorized).
    let (stale_st, _) = mcp_http_post(
        &client,
        &mcp_endpoint,
        Some(&token_1),
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
    )
    .await;
    assert_eq!(stale_st, StatusCode::UNAUTHORIZED);

    // Status guard: direct submit_blueprint_challenge on Draft (not Challenging) MUST fail.
    assert!(
        hub.submit_blueprint_challenge(
            &repo.id,
            &bp.id,
            Some("reviewer"),
            ChallengeVerdict::Pass,
            "out-of-state",
            &[],
        )
        .is_err(),
        "submit_blueprint_challenge must reject non-Challenging blueprint"
    );

    // Silent / non-submitting Challenger: finishes with plain prose (no tool call, no JSON).
    // MUST surface explicit error, restore Draft, leave challenges.len() unchanged, & revoke token.
    exec.push(ScriptedTurn::immediate("Looks fine to me."));
    assert_eq!(
        client
            .post(&challenge_url)
            .send()
            .await
            .expect("no-submit post")
            .status(),
        StatusCode::ACCEPTED
    );
    let no_sub_err = wait_for_challenge_done(&mut events, &bp.id).await;
    assert!(
        no_sub_err.as_deref().is_some_and(|e| !e.trim().is_empty()),
        "non-submitting Challenger MUST surface explicit error, got {no_sub_err:?}"
    );
    let after_no_sub = hub.get_blueprint(&repo.id, &bp.id).expect("after no-sub");
    assert_eq!(after_no_sub.status, BlueprintStatus::Draft);
    assert_eq!(after_no_sub.challenges.len(), 1);
    let token_no_sub = exec
        .captured()
        .last()
        .expect("no-sub req")
        .mcp_token
        .clone();
    let (no_sub_stale_st, _) = mcp_http_post(
        &client,
        &mcp_endpoint,
        Some(&token_no_sub),
        &json!({ "jsonrpc": "2.0", "id": 20, "method": "tools/list", "params": {} }),
    )
    .await;
    assert_eq!(no_sub_stale_st, StatusCode::UNAUTHORIZED);

    // Compound fault: mid-flight transport error MUST restore Draft, clear slot/token, & surface error.
    let entered_err = Arc::new(Barrier::new(2));
    let release_err = Arc::new(Barrier::new(2));
    exec.push(ScriptedTurn::failing(
        Arc::clone(&entered_err),
        Arc::clone(&release_err),
        "simulated 503 upstream outage",
    ));
    let fault_resp = client
        .post(&challenge_url)
        .send()
        .await
        .expect("fault post");
    assert_eq!(fault_resp.status(), StatusCode::ACCEPTED);
    tokio::time::timeout(TIMEOUT, entered_err.wait())
        .await
        .expect("fault entered");
    let token_fault = exec.captured().last().expect("fault req").mcp_token.clone();
    assert_ne!(token_fault, token_1, "each round must mint a fresh token");
    tokio::time::timeout(TIMEOUT, release_err.wait())
        .await
        .expect("fault release");

    let surfaced_err = wait_for_challenge_done(&mut events, &bp.id).await;
    assert!(
        surfaced_err
            .as_deref()
            .is_some_and(|e| !e.trim().is_empty()),
        "compound fault MUST surface explicit user-visible error, got {surfaced_err:?}"
    );
    let after_fault = hub.get_blueprint(&repo.id, &bp.id).expect("after fault");
    assert_eq!(
        after_fault.status,
        BlueprintStatus::Draft,
        "blueprint must never stay stuck in Challenging after error"
    );
    let (fault_stale_st, _) = mcp_http_post(
        &client,
        &mcp_endpoint,
        Some(&token_fault),
        &json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {} }),
    )
    .await;
    assert_eq!(fault_stale_st, StatusCode::UNAUTHORIZED);

    // Subsequent round after fault succeeds with a clean Pass verdict.
    let entered_2 = Arc::new(Barrier::new(2));
    let release_2 = Arc::new(Barrier::new(2));
    exec.push(ScriptedTurn::gated(
        Arc::clone(&entered_2),
        Arc::clone(&release_2),
        "round 2 pass",
    ));
    assert_eq!(
        client
            .post(&challenge_url)
            .send()
            .await
            .expect("r2")
            .status(),
        StatusCode::ACCEPTED
    );
    tokio::time::timeout(TIMEOUT, entered_2.wait())
        .await
        .expect("r2 entered");
    let token_2 = exec.captured().last().expect("r2 req").mcp_token.clone();
    assert_ne!(token_2, token_1);
    let (st2, _) = mcp_http_post(
        &client,
        &mcp_endpoint,
        Some(&token_2),
        &json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": {
                "name": "submit_blueprint_challenge",
                "arguments": { "verdict": "pass", "summary": "Looks solid.", "findings": [] }
            }
        }),
    )
    .await;
    assert_eq!(st2, StatusCode::OK);
    tokio::time::timeout(TIMEOUT, release_2.wait())
        .await
        .expect("r2 release");
    let err_2 = wait_for_challenge_done(&mut events, &bp.id).await;
    assert!(err_2.is_none());

    let final_bp = hub.get_blueprint(&repo.id, &bp.id).expect("final bp");
    assert_eq!(final_bp.status, BlueprintStatus::Draft);
    assert_eq!(final_bp.challenges.len(), 2);
    assert_eq!(final_bp.challenges[1].verdict, ChallengeVerdict::Pass);
    server.abort();
}
