//! Advisor MCP `add_ticket_to_batch` tool definition, whitelist, boot context & RPC proof tests (`INV-A7`).

use serde_json::{Value, json};

use swarm_runner::adapters::advisor_mcp::advisor_tool_definitions;
use swarm_runner::adapters::hub::{AddedBatchTicket, AdvisorStore};
use swarm_runner::core::advisor::{
    BriefStatus, compose_advisor_boot_context, is_read_only_acp_tool_allowed,
};
use swarm_runner::core::types::{ProofTier, RoleId};

use crate::assert_plain_words_refusal;
use crate::batch_support::{BatchHubHarness, add_worker};

async fn mcp_call(
    h: &BatchHubHarness,
    url: &str,
    token: &str,
    method: &str,
    params: Value,
) -> (reqwest::StatusCode, Value) {
    let resp = h
        .client
        .post(url)
        .header("authorization", format!("Bearer {token}"))
        .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }))
        .send()
        .await
        .expect("mcp post");
    let st = resp.status();
    (st, resp.json().await.unwrap_or(Value::Null))
}

#[tokio::test]
async fn inv_a7_advisor_mcp_add_ticket_to_batch_whitelist_boot_context_and_calls() {
    let defs = advisor_tool_definitions();
    let def = defs
        .as_array()
        .expect("arr")
        .iter()
        .find(|t| t["name"] == "add_ticket_to_batch")
        .expect("defined");
    assert!(
        def["inputSchema"]["properties"].get("brief_id").is_some()
            && def["inputSchema"]["properties"].get("depends_on").is_some()
    );
    assert!(is_read_only_acp_tool_allowed(
        Some("other"),
        Some("add_ticket_to_batch")
    ));
    assert!(is_read_only_acp_tool_allowed(
        Some("other"),
        Some("mcp_advisor_add_ticket_to_batch")
    ));
    assert!(
        compose_advisor_boot_context("demo-repo", "demo-dir", "", "", &[], None)
            .contains("add_ticket_to_batch")
    );

    let h = BatchHubHarness::start(false).await;
    let repo_id = h.register_path(&h.repo_dir).await;
    let token = h.hub.advisor_token(&repo_id).expect("token");
    let mcp_url = h.url(&format!("/advisor-mcp/{repo_id}"));
    let store = AdvisorStore::open(&h.repo_dir).expect("store");

    assert_eq!(
        mcp_call(&h, &mcp_url, "wrong", "tools/list", json!({}))
            .await
            .0,
        401
    );
    let (st, list) = mcp_call(&h, &mcp_url, &token, "tools/list", json!({})).await;
    assert_eq!(st, 200);
    assert!(
        list["result"]["tools"]
            .as_array()
            .is_some_and(|a| a.iter().any(|t| t["name"] == "add_ticket_to_batch"))
    );

    let b1 = h.brief(
        &repo_id,
        "MCP Base",
        "Edit `src/mcp_base.rs`.",
        ProofTier::Stateful,
    );
    let (_, no_run) = mcp_call(
        &h,
        &mcp_url,
        &token,
        "tools/call",
        json!({ "name": "add_ticket_to_batch", "arguments": { "brief_id": b1.id } }),
    )
    .await;
    assert_eq!(no_run["result"]["isError"], json!(true));

    let run = h
        .hub
        .launch_brief(&repo_id, &b1.id, None, None, None)
        .expect("launch");
    let broker = h
        .hub
        .resolve_run_broker(&repo_id, &run.run_id)
        .expect("broker");
    add_worker(
        &broker,
        "builder-t1",
        RoleId::Builder,
        "t1-mcp-base",
        vec!["src/mcp_base.rs".into()],
        Some("t1"),
    );

    let b2 = h.brief(
        &repo_id,
        "MCP Added",
        "Implement `src/mcp_extra.rs`.",
        ProofTier::Stateful,
    );
    let (_, ok) = mcp_call(&h, &mcp_url, &token, "tools/call", json!({ "name": "add_ticket_to_batch", "arguments": { "brief_id": b2.id, "depends_on": ["t1"] } })).await;
    assert_eq!(ok["result"]["isError"], json!(false));
    let added: AddedBatchTicket =
        serde_json::from_str(ok["result"]["content"][0]["text"].as_str().expect("text"))
            .expect("json");
    assert_eq!(
        (added.ticket_id.as_str(), added.depends_on),
        ("t2", vec!["t1".to_owned()])
    );
    assert_eq!(
        store.get_brief_proposal(&b2.id).expect("b2").status,
        BriefStatus::Launched
    );

    let b_ov = h.brief(
        &repo_id,
        "MCP Overlap",
        "Edit `src/mcp_base.rs` in parallel.",
        ProofTier::Stateful,
    );
    let (_, refused) = mcp_call(
        &h,
        &mcp_url,
        &token,
        "tools/call",
        json!({ "name": "add_ticket_to_batch", "arguments": { "brief_id": b_ov.id } }),
    )
    .await;
    assert_eq!(refused["result"]["isError"], json!(true));
    let err_text = refused["result"]["content"][0]["text"]
        .as_str()
        .expect("err");
    assert_plain_words_refusal(err_text, "mcp overlap");
    assert!(err_text.contains("t1") && err_text.contains("src/mcp_base.rs"));
    assert_eq!(
        store.get_brief_proposal(&b_ov.id).expect("pending").status,
        BriefStatus::Pending
    );
    h.stop_and_wait(&repo_id).await;
}
