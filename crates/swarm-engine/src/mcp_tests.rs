//! The per-run MCP endpoint: blind judges see only their submit tool, nobody can waive a gate,
//! every tool (the board too) needs a running turn, and the stdio bridge turns HTTP refusals
//! into JSON-RPC errors.

use serde_json::{Value, json};
use swarm_core::ids::{MemberName, RunId};
use swarm_core::types::{MemberRecord, MemberState, RoleId, VerifierLens};
use swarm_store::{MemberSessionRow, RunStore};

use crate::mcp_http::{bridge_stdio, post_json};
use crate::mcp_server::{AgentMcpServer, allowed_tools};

type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn record(
    name: &str,
    role: RoleId,
    lens: Option<VerifierLens>,
    blinded: bool,
) -> Res<MemberRecord> {
    Ok(MemberRecord {
        name: MemberName::parse(name)?,
        role,
        lens,
        blinded,
        ticket_id: None,
        provider: "anthropic".to_owned(),
        model: "claude-sonnet".to_owned(),
        worktree_path: None,
        state: MemberState::Waiting,
        session_id: None,
        turns_used: 0,
    })
}

async fn rpc(url: &str, token: &str, method: &str, params: Value) -> Res<(u16, Value)> {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    let (status, text) = post_json(url, token, &body.to_string()).await?;
    let value = if text.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&text)?
    };
    Ok((status, value))
}

fn tool_names(reply: &Value) -> Vec<String> {
    reply["result"]["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|t| t["name"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

const BOARD_AND_DECISIONS: [&str; 7] = [
    "post_message",
    "read_messages",
    "resolve_decision",
    "request_gate_override",
    "escalate",
    "respec_ticket",
    "waive_gate",
];

/// A server over a fresh `run.db` holding a blind judge and the coordinator.
async fn server(tmp: &std::path::Path) -> Res<(AgentMcpServer, MemberRecord, MemberRecord)> {
    let store = RunStore::open(tmp.join("run.db")).await?;
    let judge = record(
        "judge-1-1",
        RoleId::Verifier,
        Some(VerifierLens::BlindJudge),
        true,
    )?;
    let coordinator = record("coordinator", RoleId::Coordinator, None, false)?;
    for (rec, token) in [(&judge, "judge-token"), (&coordinator, "coord-token")] {
        let row = MemberSessionRow {
            record: rec.clone(),
            auth_token: token.to_owned(),
            session_cost_usd: 0.0,
        };
        store.upsert_member(&row).await?;
    }
    let server = AgentMcpServer::start(
        RunId::parse("run-mcp")?,
        store,
        &tmp.join("mcp"),
        vec!["/bin/false".to_owned()],
    )
    .await?;
    Ok((server, judge, coordinator))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blind_judge_and_coordinator_tool_surfaces() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (server, judge, coordinator) = server(tmp.path()).await?;
    assert_eq!(allowed_tools(&judge), vec!["submit_blind_findings"]);
    let coord_tools = allowed_tools(&coordinator);
    assert!(!coord_tools.contains(&"waive_gate"));
    assert!(coord_tools.contains(&"submit_plan") && coord_tools.contains(&"request_gate_override"));
    assert!(coord_tools.contains(&"respec_ticket"));
    for (role, lens) in [
        (RoleId::SpecAuthor, None),
        (RoleId::Builder, None),
        (RoleId::Verifier, Some(VerifierLens::PlanReview)),
        (RoleId::Verifier, Some(VerifierLens::SpecReview)),
        (RoleId::Verifier, Some(VerifierLens::DiffReview)),
        (RoleId::Verifier, Some(VerifierLens::TraceAudit)),
    ] {
        let other = record("worker-1", role, lens, false)?;
        assert!(
            !allowed_tools(&other).contains(&"respec_ticket"),
            "{role:?} must not respec"
        );
    }
    let plan_rev = record(
        "plan-review",
        RoleId::Verifier,
        Some(VerifierLens::PlanReview),
        false,
    )?;
    assert_eq!(
        allowed_tools(&plan_rev),
        vec!["post_message", "read_messages", "submit_plan_review"]
    );
    let url = server.url();

    let (status, _) = rpc(&url, "wrong-token", "tools/list", json!({})).await?;
    assert_eq!(status, 401, "unknown token is refused");
    let (_, listed) = rpc(&url, "judge-token", "tools/list", json!({})).await?;
    assert_eq!(
        tool_names(&listed),
        vec!["submit_blind_findings".to_owned()]
    );
    server.begin_turn(&judge.name);
    for tool in BOARD_AND_DECISIONS {
        let params = json!({"name": tool, "arguments": {"channel": "all", "body": "hi"}});
        let (_, reply) = rpc(&url, "judge-token", "tools/call", params).await?;
        assert_eq!(reply["error"]["code"], -32601, "judge must not call {tool}");
    }
    drop(server.end_turn(&judge.name));

    let (_, listed) = rpc(&url, "coord-token", "tools/list", json!({})).await?;
    let names = tool_names(&listed);
    assert!(names.iter().any(|n| n == "submit_plan"));
    assert!(
        names
            .iter()
            .all(|n| n != "waive_gate" && n != "resolve_decision")
    );
    let params = json!({"name": "waive_gate", "arguments": {"gate_id": "full_check"}});
    let (_, reply) = rpc(&url, "coord-token", "tools/call", params).await?;
    assert_eq!(reply["error"]["code"], -32601);
    let params = json!({"name": "submit_plan", "arguments": {"tickets": []}});
    let (_, reply) = rpc(&url, "coord-token", "tools/call", params).await?;
    assert_eq!(reply["error"]["code"], -32600, "no submit outside a turn");

    // The per-member config file is private and names only that member's token.
    let row = MemberSessionRow {
        record: judge,
        auth_token: "judge-token".to_owned(),
        session_cost_usd: 0.0,
    };
    let path = server.write_member_config(&row).await?;
    let text = std::fs::read_to_string(&path)?;
    assert!(text.contains("judge-token") && !text.contains("coord-token"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path)?.permissions().mode() & 0o777,
            0o600
        );
    }
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idle_token_cannot_use_the_board() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (server, _, coordinator) = server(tmp.path()).await?;
    let url = server.url();
    let read = json!({"name": "read_messages", "arguments": {}});
    let post = json!({"name": "post_message", "arguments": {"body": "hello"}});
    let (_, reply) = rpc(&url, "coord-token", "tools/call", read.clone()).await?;
    assert_eq!(reply["error"]["code"], -32600, "idle read refused");
    let (_, reply) = rpc(&url, "coord-token", "tools/call", post.clone()).await?;
    assert_eq!(reply["error"]["code"], -32600, "idle post refused");

    server.begin_turn(&coordinator.name);
    let (_, reply) = rpc(&url, "coord-token", "tools/call", post).await?;
    assert!(reply["error"].is_null(), "{reply}");
    let (_, reply) = rpc(&url, "coord-token", "tools/call", read.clone()).await?;
    let text = reply["result"]["content"][0]["text"].as_str().unwrap_or("");
    assert!(text.contains("hello"), "{reply}");
    drop(server.end_turn(&coordinator.name));

    let (_, reply) = rpc(&url, "coord-token", "tools/call", read).await?;
    assert_eq!(
        reply["error"]["code"], -32600,
        "refused again after the turn"
    );
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bridge_turns_http_refusals_into_rpc_errors() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (server, _, _) = server(tmp.path()).await?;
    let input = concat!(
        r#"{"jsonrpc":"2.0","id":7,"method":"tools/list"}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        "\n"
    );
    let mut output = Vec::new();
    bridge_stdio(input.as_bytes(), &mut output, &server.url(), "stolen-token").await?;
    let text = String::from_utf8(output)?;
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 1, "only the request gets an answer: {text}");
    let reply: Value = serde_json::from_str(lines[0])?;
    assert_eq!(reply["id"], 7);
    assert!(
        reply["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("401"))
    );
    server.shutdown().await;
    Ok(())
}
