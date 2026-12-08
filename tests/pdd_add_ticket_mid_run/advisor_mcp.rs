//! Advisor MCP `add_ticket_to_batch` tool definition, whitelist, boot context & RPC proof tests (`INV-A7`).

use serde_json::{Value, json};

use swarm_runner::adapters::advisor_mcp::advisor_tool_definitions;
use swarm_runner::adapters::broker::AddWorkerParams;
use swarm_runner::adapters::hub::{AddedBatchTicket, AdvisorStore};
use swarm_runner::core::advisor::{
    BriefStatus, compose_advisor_boot_context, is_read_only_acp_tool_allowed,
};
use swarm_runner::core::types::{MemberName, ProofTier, RoleId, WorkspaceMode};

use crate::assert_plain_words_refusal;
use crate::harness::MidRunHarness;

async fn mcp_call(
    client: &reqwest::Client,
    url: &str,
    token: &str,
    method: &str,
    params: Value,
) -> (reqwest::StatusCode, Value) {
    let resp = client
        .post(url)
        .header("authorization", format!("Bearer {token}"))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        }))
        .send()
        .await
        .expect("mcp post");
    let status = resp.status();
    let val: Value = resp.json().await.unwrap_or(Value::Null);
    (status, val)
}

#[tokio::test]
async fn inv_a7_advisor_mcp_add_ticket_to_batch_whitelist_boot_context_and_calls() {
    let defs = advisor_tool_definitions();
    let tools = defs.as_array().expect("tool array");
    let def = tools
        .iter()
        .find(|t| t.get("name").and_then(Value::as_str) == Some("add_ticket_to_batch"))
        .expect("advisor_tool_definitions must include add_ticket_to_batch");
    let schema = &def["inputSchema"];
    assert!(
        schema["properties"].get("brief_id").is_some(),
        "add_ticket_to_batch schema must define brief_id: {schema}"
    );
    assert!(
        schema["properties"].get("depends_on").is_some(),
        "add_ticket_to_batch schema must define depends_on: {schema}"
    );
    assert!(
        schema["required"]
            .as_array()
            .is_some_and(|req| req.iter().any(|r| r.as_str() == Some("brief_id"))),
        "brief_id must be required in add_ticket_to_batch schema: {schema}"
    );

    assert!(
        is_read_only_acp_tool_allowed(Some("other"), Some("add_ticket_to_batch")),
        "add_ticket_to_batch must be whitelisted in ADVISOR_MCP_TOOLS"
    );
    assert!(
        is_read_only_acp_tool_allowed(Some("other"), Some("mcp_advisor_add_ticket_to_batch")),
        "MCP-prefixed add_ticket_to_batch must be whitelisted in ADVISOR_MCP_TOOLS"
    );

    let boot = compose_advisor_boot_context("demo-repo", "demo-repo-dir", "", "", &[], None);
    assert!(
        boot.contains("add_ticket_to_batch"),
        "compose_advisor_boot_context must document add_ticket_to_batch"
    );

    let h = MidRunHarness::start().await;
    let repo_id = h.register().await;
    let token = h.hub.advisor_token(&repo_id).expect("advisor token");
    let mcp_url = h.url(&format!("/advisor-mcp/{repo_id}"));
    let store = AdvisorStore::open(&h.repo_dir).expect("store");

    let (bad_st, _) = mcp_call(&h.client, &mcp_url, "wrong-token", "tools/list", json!({})).await;
    assert_eq!(bad_st, 401);

    let (list_st, list_val) = mcp_call(&h.client, &mcp_url, &token, "tools/list", json!({})).await;
    assert_eq!(list_st, 200);
    assert!(
        list_val["result"]["tools"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|t| t["name"] == "add_ticket_to_batch")),
        "MCP tools/list must advertise add_ticket_to_batch"
    );

    let b1 = h
        .hub
        .create_brief_proposal(
            &repo_id,
            "MCP Base",
            "Edit `src/mcp_base.rs`.",
            &[],
            ProofTier::Stateful,
        )
        .expect("b1");
    let (no_run_st, no_run_val) = mcp_call(
        &h.client,
        &mcp_url,
        &token,
        "tools/call",
        json!({ "name": "add_ticket_to_batch", "arguments": { "brief_id": b1.id } }),
    )
    .await;
    assert_eq!(no_run_st, 200);
    assert_eq!(no_run_val["result"]["isError"], json!(true));
    assert_eq!(
        store.get_brief_proposal(&b1.id).expect("b1").status,
        BriefStatus::Pending
    );

    let run = h
        .hub
        .launch_brief(&repo_id, &b1.id, None, None, None)
        .expect("launch b1");
    let broker = h
        .hub
        .resolve_run_broker(&repo_id, &run.run_id)
        .expect("broker");
    broker
        .add_worker_on_ticket(
            &MemberName::coordinator(),
            AddWorkerParams {
                name: "builder-t1".to_owned(),
                role: RoleId::Builder,
                brief: "Build mcp base".to_owned(),
                model: None,
                workspace: WorkspaceMode::Share,
                channels: vec!["t1-mcp-base".to_owned()],
                fork: None,
                owned_paths: vec!["src/mcp_base.rs".to_owned()],
            },
            Some("t1"),
        )
        .expect("builder-t1");

    let b2 = h
        .hub
        .create_brief_proposal(
            &repo_id,
            "MCP Added Ticket",
            "Implement `src/mcp_extra.rs`.",
            &["Keep MCP pure".to_owned()],
            ProofTier::Stateful,
        )
        .expect("b2");
    let (ok_st, ok_val) = mcp_call(
        &h.client,
        &mcp_url,
        &token,
        "tools/call",
        json!({
            "name": "add_ticket_to_batch",
            "arguments": { "brief_id": b2.id, "depends_on": ["t1"] }
        }),
    )
    .await;
    assert_eq!(ok_st, 200);
    assert_eq!(
        ok_val["result"]["isError"],
        json!(false),
        "valid add_ticket_to_batch must succeed: {ok_val}"
    );
    let payload_text = ok_val["result"]["content"][0]["text"]
        .as_str()
        .expect("tool text");
    let added: AddedBatchTicket =
        serde_json::from_str(payload_text).expect("AddedBatchTicket JSON");
    assert_eq!(added.run_id, run.run_id);
    assert_eq!(added.ticket_id, "t2");
    assert_eq!(added.brief_id, b2.id);
    assert_eq!(added.depends_on, vec!["t1".to_owned()]);
    assert_eq!(broker.get_tickets().expect("tk").len(), 2);
    assert_eq!(
        store
            .get_brief_proposal(&b2.id)
            .expect("b2 launched")
            .status,
        BriefStatus::Launched
    );

    let b_ov = h
        .hub
        .create_brief_proposal(
            &repo_id,
            "MCP Overlap",
            "Edit `src/mcp_base.rs` in parallel.",
            &[],
            ProofTier::Stateful,
        )
        .expect("b_ov");
    let before_t = broker.get_tickets().expect("bt");
    let (ref_st, ref_val) = mcp_call(
        &h.client,
        &mcp_url,
        &token,
        "tools/call",
        json!({ "name": "add_ticket_to_batch", "arguments": { "brief_id": b_ov.id } }),
    )
    .await;
    assert_eq!(ref_st, 200);
    assert_eq!(ref_val["result"]["isError"], json!(true));
    let err_text = ref_val["result"]["content"][0]["text"]
        .as_str()
        .expect("err text");
    assert_plain_words_refusal(err_text, "mcp overlap refusal");
    assert!(
        err_text.contains("t1") && err_text.contains("src/mcp_base.rs"),
        "MCP overlap refusal must name t1 and src/mcp_base.rs: {err_text}"
    );
    assert_eq!(broker.get_tickets().expect("at"), before_t);
    assert_eq!(
        store
            .get_brief_proposal(&b_ov.id)
            .expect("still pending")
            .status,
        BriefStatus::Pending
    );

    h.stop_and_wait(&repo_id).await;
}
