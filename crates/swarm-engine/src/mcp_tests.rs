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
        current_turn_started_at: None,
        last_activity_at: None,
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
    assert_eq!(
        allowed_tools(&judge),
        vec![
            "submit_blind_findings",
            "search_export",
            "list_export_files"
        ]
    );
    let coord_tools = allowed_tools(&coordinator);
    assert!(!coord_tools.contains(&"waive_gate"));
    assert!(coord_tools.contains(&"submit_spec_brief"));
    assert!(coord_tools.contains(&"submit_plan") && coord_tools.contains(&"request_gate_override"));
    assert!(coord_tools.contains(&"respec_ticket"));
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
        vec![
            "submit_blind_findings".to_owned(),
            "search_export".to_owned(),
            "list_export_files".to_owned(),
        ]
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
    assert!(names.iter().any(|n| n == "submit_spec_brief"));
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
    // Blind judge must never be able to call submit_spec_brief.
    server.begin_turn(&judge.name);
    let params = json!({"name": "submit_spec_brief", "arguments": {"requirements": []}});
    let (_, reply) = rpc(&url, "judge-token", "tools/call", params).await?;
    assert_eq!(reply["error"]["code"], -32601);
    drop(server.end_turn(&judge.name));
    // Coordinator validates RunSpecBrief immediately on tools/call.
    server.begin_turn(&coordinator.name);
    let bad = json!({"name": "submit_spec_brief", "arguments": {"requirements": []}});
    let (_, reply) = rpc(&url, "coord-token", "tools/call", bad).await?;
    assert_eq!(reply["error"]["code"], -32602);
    let good = json!({
        "name": "submit_spec_brief",
        "arguments": {"requirements": [{"id": "R1", "summary": "S", "source": "goal"}]}
    });
    let (_, reply) = rpc(&url, "coord-token", "tools/call", good).await?;
    assert!(reply["error"].is_null(), "{reply}");
    assert!(server.end_turn(&coordinator.name).is_some());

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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tool_schemas_and_blind_findings_validation() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (server, judge, coordinator) = server(tmp.path()).await?;
    let url = server.url();

    // `tools/list` advertises real JSON Schema properties (explicit `array` types and
    // `required` fields) so model tool-calling stacks do not stringify array arguments.
    let (_, judge_list) = rpc(&url, "judge-token", "tools/list", json!({})).await?;
    let bf_tool = &judge_list["result"]["tools"][0];
    assert_eq!(bf_tool["name"], "submit_blind_findings");
    assert_eq!(bf_tool["inputSchema"]["type"], "object");
    assert_eq!(
        bf_tool["inputSchema"]["required"],
        json!(["findings", "reviewed_files"])
    );
    assert_eq!(
        bf_tool["inputSchema"]["properties"]["findings"]["type"],
        "array"
    );
    assert_eq!(
        bf_tool["inputSchema"]["properties"]["reviewed_files"]["type"],
        "array"
    );

    let (_, coord_list) = rpc(&url, "coord-token", "tools/list", json!({})).await?;
    let plan_tool = coord_list["result"]["tools"]
        .as_array()
        .and_then(|arr| arr.iter().find(|t| t["name"] == "submit_plan"))
        .ok_or("missing submit_plan in tools/list")?;
    assert_eq!(plan_tool["inputSchema"]["required"], json!(["tickets"]));
    assert_eq!(
        plan_tool["inputSchema"]["properties"]["tickets"]["type"],
        "array"
    );

    // A valid empty-findings submission with `reviewed_files` (the exact live turn-7 payload)
    // is accepted and recorded cleanly.
    server.begin_turn(&judge.name);
    let valid = json!({
        "name": "submit_blind_findings",
        "arguments": {
            "findings": [],
            "reviewed_files": ["README.md", "src/div.rs", "src/lib.rs", "src/sub.rs"]
        }
    });
    let (_, reply) = rpc(&url, "judge-token", "tools/call", valid).await?;
    assert!(reply["error"].is_null(), "valid payload rejected: {reply}");
    let sub = server
        .end_turn(&judge.name)
        .ok_or("expected recorded submission")?;
    assert_eq!(sub["findings"], json!([]));
    assert_eq!(
        sub["reviewed_files"],
        json!(["README.md", "src/div.rs", "src/lib.rs", "src/sub.rs"])
    );

    // Stringified arrays (the exact failure mode when schemas lacked `properties`) get a
    // clear actionable error naming the field and telling the caller to pass a JSON array.
    server.begin_turn(&judge.name);
    let stringified = json!({
        "name": "submit_blind_findings",
        "arguments": {
            "findings": "[]",
            "reviewed_files": "[\"README.md\"]"
        }
    });
    let (_, reply) = rpc(&url, "judge-token", "tools/call", stringified).await?;
    assert_eq!(reply["error"]["code"], -32602);
    let msg = reply["error"]["message"].as_str().unwrap_or("");
    assert!(
        msg.contains("findings") && msg.contains("JSON array") && msg.contains("string"),
        "error should explain stringified array clearly: {msg}"
    );

    // Missing required field also returns a concise, actionable error naming `findings`.
    let missing = json!({"name": "submit_blind_findings", "arguments": {}});
    let (_, reply) = rpc(&url, "judge-token", "tools/call", missing).await?;
    assert_eq!(reply["error"]["code"], -32602);
    let msg = reply["error"]["message"].as_str().unwrap_or("");
    assert!(
        msg.contains("findings") && msg.contains("required"),
        "missing field error should be clear: {msg}"
    );
    drop(server.end_turn(&judge.name));

    let _ = coordinator;
    server.shutdown().await;
    Ok(())
}

/// Seam 7 drill: every in-run agent MCP tool across every role and verifier lens publishes a
fn minimal_agent_tool_input(tool: &str) -> Res<Value> {
    Ok(match tool {
        "post_message" => json!({"body": "hello"}),
        "read_messages" | "list_export_files" => json!({}),
        "submit_spec_brief" => {
            json!({"requirements": [{"id": "R1", "summary": "S", "source": "goal"}]})
        }
        "submit_plan" | "append_tickets" => {
            json!({"tickets": [{"id": "t1", "title": "T", "goal": "G", "owned_paths": ["src/a.rs"]}]})
        }
        "submit_plan_review" => json!({"verdict": "approve", "blocking": false}),
        "retry_ticket" | "cancel_ticket" => json!({"ticket_id": "t1"}),
        "respec_ticket" => json!({"ticket_id": "t1", "reason": "bad spec"}),
        "expand_ticket_fence" => {
            json!({"ticket_id": "t1", "add_paths": ["src/seam.rs"], "reason": "compile seam"})
        }
        "request_gate_override" => {
            json!({"gate_id": "full_check_on_head", "reason": "need owner"})
        }
        "escalate" => json!({"reason": "stuck"}),
        "submit_spec" => json!({"test_paths": ["tests/a.rs"]}),
        "submit_build" => json!({"summary": "done"}),
        "submit_spec_verdict" => {
            json!({"correctness": "pass", "simplicity": "pass", "scope_fit": "pass", "reviewed_files": ["tests/a.rs"]})
        }
        "submit_diff_signoff" => {
            json!({"approved": true, "summary": "ok", "reviewed_files": ["src/a.rs"]})
        }
        "submit_blind_findings" => json!({"findings": [], "reviewed_files": ["src/a.rs"]}),
        "search_export" => json!({"query": "needle"}),
        "submit_audit_verdicts" => {
            json!({"verdicts": [{"finding_id": 1, "verdict": "confirmed"}]})
        }
        other => return Err(format!("missing minimal payload for tool '{other}'").into()),
    })
}

/// Real-path Seam 7 drill: every in-run agent MCP tool across every role/lens publishes a
/// full `inputSchema` (with typed `items` for every array) and accepts its minimal schema-valid
/// input through the live HTTP JSON-RPC server.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_agent_mcp_tool_schema_matches_handler_minimal_valid_input() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let store = RunStore::open(tmp.path().join("run.db")).await?;
    let roles = [
        ("coordinator", RoleId::Coordinator, None, false),
        ("spec-t1", RoleId::SpecAuthor, None, false),
        ("build-t1", RoleId::Builder, None, false),
        (
            "planrev",
            RoleId::Verifier,
            Some(VerifierLens::PlanReview),
            false,
        ),
        (
            "specrev",
            RoleId::Verifier,
            Some(VerifierLens::SpecReview),
            false,
        ),
        (
            "diffrev",
            RoleId::Verifier,
            Some(VerifierLens::DiffReview),
            false,
        ),
        (
            "judge-1-1",
            RoleId::Verifier,
            Some(VerifierLens::BlindJudge),
            true,
        ),
        (
            "audit-1",
            RoleId::Verifier,
            Some(VerifierLens::TraceAudit),
            false,
        ),
    ];
    let export_dir = tmp.path().join("export");
    std::fs::create_dir_all(&export_dir)?;
    let mut members = Vec::new();
    for (name, role, lens, blinded) in roles {
        let mut rec = record(name, role, lens, blinded)?;
        if blinded || lens == Some(VerifierLens::BlindJudge) {
            rec.worktree_path = Some(export_dir.to_string_lossy().into_owned());
        }
        let tok = format!("tok-{name}");
        let row = MemberSessionRow {
            record: rec.clone(),
            auth_token: tok.clone(),
            session_cost_usd: 0.0,
        };
        store.upsert_member(&row).await?;
        members.push((rec, tok));
    }
    let server = AgentMcpServer::start(
        RunId::parse("run-schema")?,
        store,
        tmp.path(),
        vec!["bridge".to_owned()],
    )
    .await?;
    let url = server.url();
    let mut covered = std::collections::BTreeSet::new();
    for (rec, tok) in &members {
        let (_, listed) = rpc(&url, tok, "tools/list", json!({})).await?;
        let tools = listed["result"]["tools"]
            .as_array()
            .ok_or("tools/list missing array")?;
        for tool in tools {
            let name = tool["name"].as_str().ok_or("missing name")?;
            assert_schema_typed(&name, &tool["inputSchema"])?;
            if covered.insert(name.to_owned()) {
                server.begin_turn(&rec.name);
                let payload = json!({"name": name, "arguments": minimal_agent_tool_input(name)?});
                let (status, reply) = rpc(&url, tok, "tools/call", payload).await?;
                assert_eq!(status, 200, "{name}");
                assert!(
                    reply["error"].is_null(),
                    "minimal valid input for {name} rejected: {reply}"
                );
                drop(server.end_turn(&rec.name));
            }
        }
    }
    assert_eq!(
        covered.len(),
        20,
        "expected all 20 agent MCP tools: {covered:?}"
    );
    server.shutdown().await;
    Ok(())
}

fn assert_schema_typed(name: &&str, schema: &Value) -> Res<()> {
    assert_eq!(schema["type"], "object", "{name}");
    let props = schema["properties"]
        .as_object()
        .ok_or("missing properties")?;
    assert!(!props.is_empty(), "{name} must publish explicit properties");
    for (pname, pval) in props {
        if pval["type"] == "array" {
            assert!(
                pval["items"].is_object(),
                "{name}.{pname} array must declare items: {pval}"
            );
        }
    }
    Ok(())
}
