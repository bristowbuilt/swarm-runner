#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "PDD proof suite assertions use expect/unwrap for explicit counterexample diagnostics"
)]

use std::collections::BTreeSet;
use std::sync::Arc;

use serde_json::{Value, json};
use tempfile::TempDir;

use super::fixtures::{
    BarrierExecutor, call_stdio_mcp, call_stdio_tool, sample_spec, start_hub_server,
};
use crate::with_saved_models;
use swarm_runner::adapters::hub::SwarmHub;
use swarm_runner::adapters::hub_mcp::HubMcpServer;
use swarm_runner::core::blueprint::BlueprintKind;
use swarm_runner::core::hub_mcp::{
    hub_mcp_instructions, hub_mcp_tool_definitions, validate_flat_mcp_schema,
};

#[tokio::test]
async fn inv_t2_4_hub_mcp_nine_flat_tools_and_blueprint_roundtrip() {
    // 1. Pure schema invariants: 9 strictly flat tools, hub_repos(create) + hub_blueprints.
    let tools = hub_mcp_tool_definitions();
    assert_eq!(tools.len(), 9, "expected exactly 9 compact hub-mcp tools");
    assert!(hub_mcp_instructions().contains("hub_blueprints"));
    let names: BTreeSet<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(names.contains("hub_repos") && names.contains("hub_blueprints"));
    for tool in &tools {
        assert!(
            validate_flat_mcp_schema(&tool["inputSchema"]).is_ok(),
            "non-flat schema on {}",
            tool["name"]
        );
    }
    let repos_tool = tools.iter().find(|t| t["name"] == "hub_repos").unwrap();
    let repo_actions: BTreeSet<&str> = repos_tool["inputSchema"]["properties"]["action"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(repo_actions.contains("create"));

    let bp_tool = tools
        .iter()
        .find(|t| t["name"] == "hub_blueprints")
        .unwrap();
    let bp_actions: BTreeSet<&str> = bp_tool["inputSchema"]["properties"]["action"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(
        bp_actions,
        BTreeSet::from([
            "create",
            "list",
            "get",
            "update",
            "challenge",
            "address_findings",
            "lock",
            "materialize",
            "dismiss",
        ])
    );

    // 2. Live stdio JSON-RPC proxy round-trip against in-process Hub router.
    let tmp = TempDir::new().expect("tempdir");
    let hub_home = with_saved_models(tmp.path().join("hub-home"));
    let exec = Arc::new(BarrierExecutor::new());
    let hub = Arc::new(SwarmHub::open(hub_home, Arc::clone(&exec)).expect("open hub"));
    let (base_url, server_handle) = start_hub_server(Arc::clone(&hub)).await;
    let mcp = HubMcpServer::new(&base_url, None);

    let list_resp = call_stdio_mcp(
        &mcp,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }),
    )
    .await;
    assert_eq!(list_resp["result"]["tools"].as_array().unwrap().len(), 9);

    // hub_repos(create) initializes + registers a fresh greenfield repo, rejects second create.
    let new_repo_dir = tmp.path().join("mcp-greenfield");
    let (err_create, created_repo) = call_stdio_tool(
        &mcp,
        2,
        "hub_repos",
        json!({
            "action": "create",
            "repo_path": new_repo_dir.to_string_lossy(),
            "name": "mcp-greenfield"
        }),
    )
    .await;
    assert!(!err_create, "hub_repos(create) failed: {created_repo}");
    let repo_id = created_repo["id"].as_str().expect("repo id").to_owned();
    assert_eq!(created_repo["name"], json!("mcp-greenfield"));
    assert!(new_repo_dir.join(".git").exists());
    let (err_dup, _) = call_stdio_tool(
        &mcp,
        3,
        "hub_repos",
        json!({ "action": "create", "repo_path": new_repo_dir.to_string_lossy() }),
    )
    .await;
    assert!(
        err_dup,
        "second hub_repos(create) on non-empty repo must fail"
    );

    // hub_blueprints(create -> list -> get -> update -> lock -> materialize).
    let spec = sample_spec("mcp-bp", BlueprintKind::Greenfield);
    let (e_c, bp_created) = call_stdio_tool(
        &mcp,
        4,
        "hub_blueprints",
        json!({
            "action": "create",
            "repo_id": repo_id,
            "spec_json": serde_json::to_string(&spec).unwrap()
        }),
    )
    .await;
    assert!(!e_c, "hub_blueprints(create) failed: {bp_created}");
    let bp_id = bp_created["id"].as_str().expect("bp id").to_owned();

    let (e_l, bp_list) = call_stdio_tool(
        &mcp,
        5,
        "hub_blueprints",
        json!({ "action": "list", "repo_id": repo_id }),
    )
    .await;
    assert!(!e_l && bp_list["blueprints"].as_array().unwrap().len() == 1);

    let (e_g, bp_got) = call_stdio_tool(
        &mcp,
        6,
        "hub_blueprints",
        json!({ "action": "get", "repo_id": repo_id, "blueprint_id": bp_id }),
    )
    .await;
    assert!(!e_g && bp_got["id"] == json!(bp_id));

    let mut spec_v2 = spec.clone();
    spec_v2.summary = "Updated via hub-mcp".to_owned();
    let (e_u, bp_upd) = call_stdio_tool(
        &mcp,
        7,
        "hub_blueprints",
        json!({
            "action": "update",
            "repo_id": repo_id,
            "blueprint_id": bp_id,
            "spec_json": serde_json::to_string(&spec_v2).unwrap()
        }),
    )
    .await;
    assert!(!e_u && bp_upd["revision"] == json!(2));

    let (e_lock_fail, _) = call_stdio_tool(
        &mcp,
        8,
        "hub_blueprints",
        json!({ "action": "lock", "repo_id": repo_id, "blueprint_id": bp_id, "force": false }),
    )
    .await;
    assert!(e_lock_fail, "unchallenged lock without force must fail");

    let (e_lock_ok, bp_locked) = call_stdio_tool(
        &mcp,
        9,
        "hub_blueprints",
        json!({ "action": "lock", "repo_id": repo_id, "blueprint_id": bp_id, "force": true }),
    )
    .await;
    assert!(!e_lock_ok && bp_locked["status"] == json!("locked"));

    let (e_mat, bp_mat) = call_stdio_tool(
        &mcp,
        10,
        "hub_blueprints",
        json!({
            "action": "materialize",
            "repo_id": repo_id,
            "blueprint_id": bp_id,
            "apply_to_disk": true,
            "commit_bootstrap": true
        }),
    )
    .await;
    assert!(!e_mat, "hub_blueprints(materialize) failed: {bp_mat}");
    assert_eq!(bp_mat["blueprint"]["status"], json!("materialized"));
    assert_eq!(bp_mat["briefs"].as_array().unwrap().len(), 3);
    assert_eq!(bp_mat["links"].as_array().unwrap().len(), 3);

    // Dismiss a second Draft blueprint via hub_blueprints(dismiss).
    let (_, bp2) = call_stdio_tool(
        &mcp,
        11,
        "hub_blueprints",
        json!({
            "action": "create",
            "repo_id": repo_id,
            "spec_json": serde_json::to_string(&sample_spec("mcp-bp-2", BlueprintKind::Feature)).unwrap()
        }),
    )
    .await;
    let second_id = bp2["id"].as_str().expect("bp2 id");
    let (e_dis, bp2_dis) = call_stdio_tool(
        &mcp,
        12,
        "hub_blueprints",
        json!({ "action": "dismiss", "repo_id": repo_id, "blueprint_id": second_id }),
    )
    .await;
    assert!(!e_dis && bp2_dis["status"] == json!("dismissed"));
    server_handle.abort();
}
