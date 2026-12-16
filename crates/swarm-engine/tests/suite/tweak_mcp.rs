//! Tweak needs no @coordinator; the per-member MCP server hides board and decision tools
//! from blind judges and never offers a gate waiver.

use serde_json::{Value, json};
use swarm_core::ids::{MemberName, RunId};
use swarm_core::scheduler::RunState;
use swarm_core::ticket::TicketState;
use swarm_core::types::{MemberRecord, MemberState, Rigour, RoleId, VerifierLens};
use swarm_engine::{AgentMcpServer, allowed_tools, post_json};
use swarm_store::{MemberSessionRow, RunStore};

use crate::common::{Harness, Res, Script, WAIT};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tweak_runs_without_coordinator_turns() -> Res<()> {
    let h = Harness::new(true, Script::default()).await?;
    let run = h
        .engine
        .launch_run(
            &h.repo_entry.id,
            "tweak",
            "tickets: tw",
            Rigour::Tweak,
            None,
            None,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    assert!(
        h.requests_of(RoleId::Coordinator).is_empty(),
        "0 coordinator turns"
    );
    assert!(
        h.requests_of(RoleId::Verifier).is_empty(),
        "tweak has no review"
    );
    let builders = h.requests_of(RoleId::Builder);
    assert_eq!(builders.len(), 1);
    assert_eq!(builders[0].member.as_str(), "build-tweak");
    let snap = h.engine.snapshot(&run).await?;
    assert_eq!(snap.tickets.len(), 1);
    assert_eq!(snap.tickets[0].state, TicketState::Merged);
    assert_eq!(snap.tickets[0].owned_paths, vec!["**".to_owned()]);
    h.engine.shutdown().await;
    Ok(())
}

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

const BOARD_AND_DECISIONS: [&str; 6] = [
    "post_message",
    "read_messages",
    "resolve_decision",
    "request_gate_override",
    "escalate",
    "waive_gate",
];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blind_judge_and_coordinator_tool_surfaces() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let store = RunStore::open(tmp.path().join("run.db")).await?;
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
        };
        store.upsert_member(&row).await?;
    }
    // The pure policy.
    assert_eq!(allowed_tools(&judge), vec!["submit_blind_findings"]);
    let coord_tools = allowed_tools(&coordinator);
    assert!(!coord_tools.contains(&"waive_gate"));
    assert!(coord_tools.contains(&"submit_plan") && coord_tools.contains(&"request_gate_override"));

    let run_id = RunId::parse("run-mcp")?;
    let server = AgentMcpServer::start(
        run_id,
        store,
        &tmp.path().join("mcp"),
        vec!["/bin/false".to_owned()],
    )
    .await?;
    let url = server.url();

    let (status, _) = rpc(&url, "wrong-token", "tools/list", json!({})).await?;
    assert_eq!(status, 401, "unknown token is refused");

    let (_, listed) = rpc(&url, "judge-token", "tools/list", json!({})).await?;
    assert_eq!(
        tool_names(&listed),
        vec!["submit_blind_findings".to_owned()]
    );
    for tool in BOARD_AND_DECISIONS {
        let params = json!({"name": tool, "arguments": {"channel": "all", "body": "hi"}});
        let (_, reply) = rpc(&url, "judge-token", "tools/call", params).await?;
        assert_eq!(reply["error"]["code"], -32601, "judge must not call {tool}");
    }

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
    // A submit outside the member's own turn is refused.
    let params = json!({"name": "submit_plan", "arguments": {"tickets": []}});
    let (_, reply) = rpc(&url, "coord-token", "tools/call", params).await?;
    assert_eq!(reply["error"]["code"], -32600);

    // The per-member config file is private and names only that member's token.
    let row = MemberSessionRow {
        record: judge,
        auth_token: "judge-token".to_owned(),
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
