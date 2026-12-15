#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "PDD proof suite assertions use expect/unwrap for explicit counterexample diagnostics"
)]

use std::collections::BTreeSet;
use std::fs;
use std::sync::Arc;

use reqwest::StatusCode;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::Barrier;

use super::fixtures::{
    BarrierExecutor, ScriptedTurn, TIMEOUT, mcp_http_post, sample_spec, start_hub_server,
    wait_for_advisor_idle, wait_for_challenge_done,
};
use swarm_runner::adapters::config::{ModelsConfig, save_global_models_config};
use swarm_runner::adapters::hub::{AdvisorStore, SwarmHub};
use swarm_runner::core::blueprint::{BlueprintKind, BlueprintStatus};
use swarm_runner::core::providers::RoleModelTarget;

#[tokio::test]
async fn inv_t2_2_challenger_isolation_and_mcp_endpoints() {
    let tmp = TempDir::new().expect("tempdir");
    let hub_home = tmp.path().join("hub-home");
    fs::create_dir_all(&hub_home).expect("mkdir hub_home");

    let mk_target = |driver: &str, provider: &str, model: &str| RoleModelTarget {
        driver: driver.to_owned(),
        provider: provider.to_owned(),
        model: model.to_owned(),
        command: Vec::new(),
        reasoning_effort: None,
        billing: None,
        fallbacks: Vec::new(),
    };
    let mut models = ModelsConfig::default();
    models.roles.insert(
        "advisor".to_owned(),
        mk_target("claude", "claude", "advisor-alpha"),
    );
    models.roles.insert(
        "reviewer".to_owned(),
        mk_target("codex", "codex", "reviewer-omega"),
    );
    save_global_models_config(&hub_home, &models).expect("save models");

    let exec = Arc::new(BarrierExecutor::new());
    let hub = Arc::new(SwarmHub::open(hub_home, Arc::clone(&exec)).expect("open hub"));
    let (base_url, server) = start_hub_server(Arc::clone(&hub)).await;
    let client = reqwest::Client::new();

    let repo_dir = tmp.path().join("iso-repo");
    let repo = hub
        .create_and_register_project(&repo_dir, Some("iso-repo"))
        .expect("create repo");
    let advisor_token = hub.advisor_token(&repo.id).expect("advisor token");
    let advisor_mcp_url = format!("{base_url}/advisor-mcp/{}", repo.id);

    // Seed Advisor session + secret chat message to verify zero leakage to Challenger.
    let store = AdvisorStore::open(&repo_dir).expect("open store");
    store
        .set_session_id(Some("advisor-private-session-42"))
        .expect("set session");
    store
        .append_message("user", "ADVISOR_PRIVATE_CHAT_SENTINEL", None, None)
        .expect("append sentinel");
    drop(store);

    // 1. Advisor MCP advertises and executes Blueprint tools.
    let (adv_list_st, adv_list_body) = mcp_http_post(
        &client,
        &advisor_mcp_url,
        Some(&advisor_token),
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }),
    )
    .await;
    assert_eq!(adv_list_st, StatusCode::OK);
    let adv_list: Value = serde_json::from_str(&adv_list_body).expect("adv list json");
    let adv_names: BTreeSet<&str> = adv_list["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    for needed in [
        "propose_blueprint",
        "update_blueprint",
        "get_blueprint",
        "challenge_blueprint",
        "dismiss_card",
    ] {
        assert!(adv_names.contains(needed), "advisor-mcp missing '{needed}'");
    }

    let spec = sample_spec("iso-bp", BlueprintKind::Greenfield);
    let (prop_st, prop_body) = mcp_http_post(
        &client,
        &advisor_mcp_url,
        Some(&advisor_token),
        &json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": "propose_blueprint", "arguments": { "spec": spec } }
        }),
    )
    .await;
    assert_eq!(prop_st, StatusCode::OK);
    let prop_rpc: Value = serde_json::from_str(&prop_body).expect("prop rpc");
    assert_eq!(
        prop_rpc["result"]["isError"],
        json!(false),
        "prop err: {prop_rpc}"
    );
    let prop_val: Value =
        serde_json::from_str(prop_rpc["result"]["content"][0]["text"].as_str().unwrap())
            .expect("prop payload");
    let bp_id = prop_val["blueprint_id"]
        .as_str()
        .or_else(|| prop_val["id"].as_str())
        .or_else(|| prop_val["blueprint"]["id"].as_str())
        .expect("propose_blueprint must return blueprint id")
        .to_owned();

    // Verify inline chat card message was appended for blueprint creation.
    let msgs = AdvisorStore::open(&repo_dir)
        .expect("reopen")
        .list_messages(50)
        .expect("msgs");
    assert!(
        msgs.iter().any(|m| {
            m.card_type.as_deref() == Some("blueprint") && m.card_id.as_deref() == Some(&bp_id)
        }),
        "creating blueprint must append inline blueprint chat card message"
    );

    // Revise in place via Advisor MCP update_blueprint & read back via get_blueprint.
    let mut spec_v2 = spec.clone();
    spec_v2.summary = "Revised via Advisor MCP.".to_owned();
    let (_, upd_body) = mcp_http_post(
        &client,
        &advisor_mcp_url,
        Some(&advisor_token),
        &json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": { "name": "update_blueprint", "arguments": { "blueprint_id": bp_id, "spec": spec_v2 } }
        }),
    )
    .await;
    let upd_rpc: Value = serde_json::from_str(&upd_body).expect("upd rpc");
    assert_eq!(
        upd_rpc["result"]["isError"],
        json!(false),
        "upd err: {upd_rpc}"
    );
    let (_, get_body) = mcp_http_post(
        &client,
        &advisor_mcp_url,
        Some(&advisor_token),
        &json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": { "name": "get_blueprint", "arguments": { "blueprint_id": bp_id } }
        }),
    )
    .await;
    let get_rpc: Value = serde_json::from_str(&get_body).expect("get rpc");
    assert_eq!(get_rpc["result"]["isError"], json!(false));
    assert_eq!(
        hub.get_blueprint(&repo.id, &bp_id).expect("get").revision,
        2
    );

    // 2. Start independent Challenger round and verify strict isolation & fail-closed MCP.
    let mut events = hub.subscribe_events();
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    exec.push(ScriptedTurn::gated(
        Arc::clone(&entered),
        Arc::clone(&release),
        "challenger finished",
    ));
    let (_, ch_body) = mcp_http_post(
        &client,
        &advisor_mcp_url,
        Some(&advisor_token),
        &json!({
            "jsonrpc": "2.0", "id": 5, "method": "tools/call",
            "params": { "name": "challenge_blueprint", "arguments": { "blueprint_id": bp_id } }
        }),
    )
    .await;
    let ch_rpc: Value = serde_json::from_str(&ch_body).expect("ch rpc");
    assert_eq!(
        ch_rpc["result"]["isError"],
        json!(false),
        "ch err: {ch_rpc}"
    );
    tokio::time::timeout(TIMEOUT, entered.wait())
        .await
        .expect("challenger entered");

    let req = exec
        .captured()
        .last()
        .expect("challenger TurnRequest")
        .clone();
    assert_eq!(
        req.model, "reviewer-omega",
        "challenger MUST use RoleId::Reviewer model"
    );
    assert_eq!(req.driver, "codex");
    assert_eq!(
        req.resume_session_id, None,
        "challenger MUST have ZERO Advisor session"
    );
    assert!(req.read_only, "challenger MUST be read_only");
    assert!(
        req.mcp_url
            .ends_with(&format!("/challenger-mcp/{}/{}", repo.id, bp_id)),
        "unexpected challenger mcp_url: {}",
        req.mcp_url
    );
    assert!(!req.system_prompt.contains("ADVISOR_PRIVATE_CHAT_SENTINEL"));
    assert!(!req.user_message.contains("ADVISOR_PRIVATE_CHAT_SENTINEL"));
    let challenger_prompt = format!("{}\n{}", req.system_prompt, req.user_message);
    for needle in [
        "Ledger Blueprint",
        "iso-bp",
        "Double-entry ledger balances to zero",
        "submit_blueprint_challenge",
    ] {
        assert!(
            challenger_prompt.contains(needle),
            "challenger prompt missing expected blueprint content '{needle}'"
        );
    }

    // Fail-closed /challenger-mcp auth: missing token, bad token, and Advisor's token -> 401.
    for bad_tok in [None, Some("wrong-token"), Some(advisor_token.as_str())] {
        let (st, _) = mcp_http_post(
            &client,
            &req.mcp_url,
            bad_tok,
            &json!({ "jsonrpc": "2.0", "id": 10, "method": "tools/list", "params": {} }),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::UNAUTHORIZED,
            "token {bad_tok:?} must return 401"
        );
    }

    // Valid token: tools/list exposes ONLY impact_scan + submit_blueprint_challenge.
    let (ok_list_st, ok_list_body) = mcp_http_post(
        &client,
        &req.mcp_url,
        Some(&req.mcp_token),
        &json!({ "jsonrpc": "2.0", "id": 11, "method": "tools/list", "params": {} }),
    )
    .await;
    assert_eq!(ok_list_st, StatusCode::OK);
    let ch_list_json: Value = serde_json::from_str(&ok_list_body).expect("ch list json");
    let ch_tools: BTreeSet<&str> = ch_list_json["result"]["tools"]
        .as_array()
        .expect("ch tools array")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert_eq!(
        ch_tools,
        BTreeSet::from(["impact_scan", "submit_blueprint_challenge"]),
        "challenger-mcp MUST expose ONLY impact_scan and submit_blueprint_challenge"
    );

    // Non-allowlisted tools MUST be rejected on /challenger-mcp.
    for forbidden in ["propose_swarm_brief", "advisor_memory", "update_blueprint"] {
        let (st, body) = mcp_http_post(
            &client,
            &req.mcp_url,
            Some(&req.mcp_token),
            &json!({
                "jsonrpc": "2.0", "id": 12, "method": "tools/call",
                "params": { "name": forbidden, "arguments": {} }
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let parsed: Value = serde_json::from_str(&body).expect("forbidden rpc");
        assert_eq!(
            parsed["result"]["isError"],
            json!(true),
            "challenger-mcp MUST refuse '{forbidden}'"
        );
    }

    // Allowlisted impact_scan + submit_blueprint_challenge MUST succeed.
    let (imp_st, imp_body) = mcp_http_post(
        &client,
        &req.mcp_url,
        Some(&req.mcp_token),
        &json!({
            "jsonrpc": "2.0", "id": 13, "method": "tools/call",
            "params": { "name": "impact_scan", "arguments": { "targets": ["README.md"] } }
        }),
    )
    .await;
    assert_eq!(imp_st, StatusCode::OK);
    assert_eq!(
        serde_json::from_str::<Value>(&imp_body).unwrap()["result"]["isError"],
        json!(false)
    );
    let (sub_st, sub_body) = mcp_http_post(
        &client,
        &req.mcp_url,
        Some(&req.mcp_token),
        &json!({
            "jsonrpc": "2.0", "id": 14, "method": "tools/call",
            "params": {
                "name": "submit_blueprint_challenge",
                "arguments": {
                    "verdict": "revise",
                    "summary": "Clarify retry budget.",
                    "findings": [{
                        "severity": "major",
                        "category": "reliability",
                        "title": "Retry bound",
                        "detail": "Specify retry limit.",
                        "recommendation": "Cap at 3."
                    }]
                }
            }
        }),
    )
    .await;
    assert_eq!(sub_st, StatusCode::OK);
    assert_eq!(
        serde_json::from_str::<Value>(&sub_body).unwrap()["result"]["isError"],
        json!(false)
    );

    tokio::time::timeout(TIMEOUT, release.wait())
        .await
        .expect("release challenger");
    let _ = wait_for_challenge_done(&mut events, &bp_id).await;

    // 3. address-findings dispatches a read-only Advisor turn targeting the blueprint.
    exec.clear_captured();
    exec.push(ScriptedTurn::immediate("Updated blueprint."));
    let addr_resp = client
        .post(format!(
            "{base_url}/api/repos/{}/blueprints/{bp_id}/address-findings",
            repo.id
        ))
        .json(&json!({ "note": "Keep Wave 1 minimal" }))
        .send()
        .await
        .expect("address-findings");
    assert!(addr_resp.status().is_success());
    wait_for_advisor_idle(&mut events, &repo.id).await;
    let adv_req = exec.captured().last().expect("advisor turn").clone();
    assert!(adv_req.read_only && adv_req.mcp_url.contains("/advisor-mcp/"));
    assert!(adv_req.user_message.contains(&bp_id) && adv_req.user_message.contains("Retry bound"));

    // 4. Advisor MCP dismiss_card works for card_type == "blueprint".
    let (_, dis_body) = mcp_http_post(
        &client,
        &advisor_mcp_url,
        Some(&advisor_token),
        &json!({
            "jsonrpc": "2.0", "id": 15, "method": "tools/call",
            "params": { "name": "dismiss_card", "arguments": { "card_type": "blueprint", "card_id": bp_id } }
        }),
    )
    .await;
    assert_eq!(
        serde_json::from_str::<Value>(&dis_body).unwrap()["result"]["isError"],
        json!(false)
    );
    assert_eq!(
        hub.get_blueprint(&repo.id, &bp_id)
            .expect("dismissed")
            .status,
        BlueprintStatus::Dismissed
    );
    server.abort();
}
