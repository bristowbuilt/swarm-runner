//! `hub-mcp`: JSON-RPC framing, flat tool schemas without override knobs, and tool calls
//! against an in-process `AppService` and a live loopback Hub.

use std::sync::Arc;
use swarm_core::controls::Actor;

use serde_json::{Value, json};
use swarm_app::{
    HubHttpClient, HubMcpTarget, bind_loopback, handle_hub_mcp_message, serve_hub_mcp,
    serve_loopback, tool_list,
};
use swarm_core::scheduler::RunState;

use crate::common::{Hub, Res};

const TOOLS: &[&str] = &[
    "list_repos",
    "register_repo",
    "list_runs",
    "launch_run",
    "run_snapshot",
    "inspect_steps",
    "rerun_step",
    "reassign_model",
    "pause_run",
    "resume_run",
    "cancel_run",
    "steer_run",
    "retry_ticket",
    "cancel_ticket",
    "list_decisions",
    "resolve_decision",
    "apply_run",
    "land_pr",
    "list_pr_babysitters",
    "start_pr_babysitter",
    "step_pr_babysitter",
    "stop_pr_babysitter",
    "gc_workspaces",
    "doctor",
];

async fn rpc(t: &HubMcpTarget, id: u64, method: &str, params: Value) -> Res<Value> {
    let msg = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
    let reply = handle_hub_mcp_message(t, &msg).await.ok_or("no reply")?;
    assert_eq!(reply["id"], id);
    Ok(reply)
}

/// `tools/call` and the tool's text output parsed as JSON (`Err` when `isError`).
async fn call(t: &HubMcpTarget, name: &str, args: Value) -> Res<Value> {
    let reply = rpc(
        t,
        9,
        "tools/call",
        json!({ "name": name, "arguments": args }),
    )
    .await?;
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .ok_or("no text")?;
    if reply["result"]["isError"] == true {
        return Err(text.to_owned().into());
    }
    Ok(serde_json::from_str(text)?)
}

#[test]
fn tool_schemas_are_flat_and_never_expose_overrides() -> Res<()> {
    let tools = tool_list();
    let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
    assert_eq!(names, TOOLS);
    for tool in &tools {
        let schema = &tool["inputSchema"];
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["additionalProperties"], false);
        let props = schema["properties"].as_object().ok_or("no properties")?;
        for (name, prop) in props {
            let ty = prop["type"].as_str().ok_or("untyped property")?;
            assert!(
                ["string", "integer", "number", "boolean"].contains(&ty),
                "{name} is {ty}"
            );
            assert!(
                !name.contains("override") && !name.contains("waive"),
                "{name}"
            );
        }
        for required in schema["required"].as_array().ok_or("no required")? {
            assert!(props.contains_key(required.as_str().ok_or("bad required")?));
        }
    }
    let text = serde_json::to_string(&tools)?;
    assert!(
        !text.contains("waive_gate")
            && !text.contains("cli_override_reason")
            && !text.contains("new_max_cost_usd")
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tools_run_against_an_in_process_service() -> Res<()> {
    let h = Hub::new().await?;
    let t = HubMcpTarget::Local(Arc::clone(&h.service));
    let init = rpc(
        &t,
        1,
        "initialize",
        json!({ "protocolVersion": "2025-03-26" }),
    )
    .await?;
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(init["result"]["serverInfo"]["name"], "swarm-runner-hub");
    let note = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
    assert!(handle_hub_mcp_message(&t, &note).await.is_none());
    let listed = rpc(&t, 2, "tools/list", json!({})).await?;
    assert_eq!(
        listed["result"]["tools"].as_array().map(Vec::len),
        Some(TOOLS.len())
    );
    let unknown = rpc(&t, 3, "resources/list", json!({})).await?;
    assert_eq!(unknown["error"]["code"], -32601);

    // Outside-live-run mutations (register_repo, apply_run, land_pr, babysitters, gc_workspaces)
    // are owner-only and refused for hub-mcp agents.
    let path = h.repo.to_string_lossy().into_owned();
    let err = call(&t, "register_repo", json!({ "path": path }))
        .await
        .err()
        .ok_or("agent register_repo accepted")?;
    assert!(err.to_string().contains("owner-only"), "{err}");
    let repo_id = h.register().await?;
    let smuggled = json!({ "repo_id": repo_id, "goal": "g", "cli_override_reason": "trust me" });
    let err = call(&t, "launch_run", smuggled)
        .await
        .err()
        .ok_or("override accepted")?;
    assert!(
        err.to_string()
            .contains("unknown argument 'cli_override_reason'")
    );
    let err = call(&t, "launch_run", json!({ "repo_id": repo_id }))
        .await
        .err();
    assert!(err.is_some_and(|e| e.to_string().contains("'goal' is required")));

    let args = json!({ "repo_id": repo_id, "goal": "tweak it", "rigour": "tweak" });
    let launched = call(&t, "launch_run", args).await?;
    let run = launched["run_id"].as_str().ok_or("no run id")?.to_owned();
    h.wait_state(&run, RunState::is_terminal).await?;
    let snap = call(&t, "run_snapshot", json!({ "run_id": run })).await?;
    assert_eq!(snap["run"]["state"], "completed");
    let steps = call(&t, "inspect_steps", json!({ "run_id": run })).await?;
    let first = steps["steps"][0]["id"]
        .as_str()
        .ok_or("no steps")?
        .to_owned();
    let one = call(
        &t,
        "inspect_steps",
        json!({ "run_id": run, "step_id": first }),
    )
    .await?;
    assert_eq!(one["steps"].as_array().map(Vec::len), Some(1));
    let runs = call(&t, "list_runs", json!({ "repo_id": repo_id })).await?;
    assert_eq!(runs["runs"].as_array().map(Vec::len), Some(1));
    for (tool, args) in [
        ("apply_run", json!({ "run_id": run })),
        ("land_pr", json!({ "run_id": run })),
        (
            "start_pr_babysitter",
            json!({ "repo_id": repo_id, "pr_number": 7 }),
        ),
        ("step_pr_babysitter", json!({ "id": "repo-pr-7" })),
        ("stop_pr_babysitter", json!({ "id": "repo-pr-7" })),
        ("gc_workspaces", json!({})),
    ] {
        let err = call(&t, tool, args)
            .await
            .err()
            .ok_or_else(|| format!("agent {tool} accepted"))?;
        assert!(err.to_string().contains("owner-only"), "{tool}: {err}");
    }
    let decisions = call(&t, "list_decisions", json!({ "run_id": run })).await?;
    assert_eq!(decisions["decisions"], json!([]));
    h.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stdio_server_talks_to_a_live_loopback_hub() -> Res<()> {
    let h = Hub::new().await?;
    let listener = bind_loopback(0).await?;
    let url = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    let server = tokio::spawn(serve_loopback(Arc::clone(&h.service), listener));
    assert!(
        HubHttpClient::connect(&url).await?.is_some(),
        "/health needs no token"
    );
    let anon = HubHttpClient::new(&url)?;
    let err = anon.list_repos().await.err().ok_or("no token accepted")?;
    assert!(err.to_string().contains("unauthorized"), "{err}");
    let client = HubHttpClient::connect_for_home(&url, &h.home)
        .await?
        .ok_or("hub not reachable")?;
    let t = HubMcpTarget::Http(client);

    let _repo_id = h.register().await?;
    let path = h.repo.to_string_lossy().into_owned();
    let messages = [
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": { "name": "register_repo", "arguments": { "path": path } } }),
        json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": { "name": "list_repos", "arguments": {} } }),
        json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call",
                "params": { "name": "run_snapshot", "arguments": { "run_id": "missing" } } }),
    ];
    let mut input = String::new();
    for message in messages {
        input.push_str(&message.to_string());
        input.push('\n');
    }
    input.push_str("not json\n");
    let mut output = Vec::new();
    serve_hub_mcp(&t, input.as_bytes(), &mut output).await?;
    let replies: Vec<Value> = String::from_utf8(output)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert_eq!(
        replies.len(),
        5,
        "one reply per request, none for the notification"
    );
    assert_eq!(replies[1]["result"]["isError"], true);
    let reg_err = replies[1]["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(reg_err.contains("owner-only"), "{reg_err}");
    let listed: Value = serde_json::from_str(
        replies[2]["result"]["content"][0]["text"]
            .as_str()
            .ok_or("no text")?,
    )?;
    assert_eq!(listed["repos"].as_array().map(Vec::len), Some(1));
    assert_eq!(replies[3]["result"]["isError"], true);
    let missing = replies[3]["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(missing.contains("not found"), "{missing}");
    assert_eq!(replies[4]["error"]["code"], -32700);

    let doctor = call(&t, "doctor", json!({})).await?;
    assert_eq!(doctor["hub_home"], h.home.to_string_lossy().as_ref());
    assert!(HubHttpClient::new("http://example.com:7742").is_err());
    assert!(HubHttpClient::new("https://127.0.0.1:7742").is_err());
    server.abort();
    h.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agents_cannot_approve_owner_gate_decisions() -> Res<()> {
    use swarm_core::gates::BUDGET_COST_CAP_GATE_ID;
    use swarm_core::ids::{DecisionCardId, RunId};
    let h = Hub::new().await?;
    let t = HubMcpTarget::Local(Arc::clone(&h.service));
    let repo = h.register().await?;
    // Every turn costs 1.0: kickoff + builder trip the 1.5 cost ceiling.
    let args = json!({ "repo_id": repo, "goal": "g", "rigour": "fast", "max_cost_usd": 1.5 });
    let run = call(&t, "launch_run", args).await?["run_id"]
        .as_str()
        .ok_or("no run id")?
        .to_owned();
    h.wait_state(&run, |s| s == RunState::Paused).await?;
    let list = call(&t, "list_decisions", json!({ "run_id": run })).await?;
    assert_eq!(
        list["decisions"][0]["card"]["gate_id"],
        BUDGET_COST_CAP_GATE_ID
    );
    let budget = list["decisions"][0]["card"]["id"]
        .as_str()
        .ok_or("no budget card")?
        .to_owned();
    // Cost-cap budget card is owner-only in both directions and new_max_cost_usd is never exposed.
    for (label, payload, expect) in [
        (
            "approve cost cap",
            json!({ "run_id": run, "card_id": budget, "approved": true }),
            "owner-only",
        ),
        (
            "reject cost cap",
            json!({ "run_id": run, "card_id": budget, "approved": false }),
            "owner-only",
        ),
        (
            "smuggle new_max_cost_usd",
            json!({ "run_id": run, "card_id": budget, "approved": true, "new_max_cost_usd": 100.0 }),
            "unknown argument",
        ),
    ] {
        let err = call(&t, "resolve_decision", payload).await.err();
        assert!(
            err.as_ref().is_some_and(|e| e.to_string().contains(expect)),
            "{label}: expected '{expect}', got {err:?}"
        );
    }
    // Owner can raise max_cost_usd and finish the run.
    let run_id = RunId::parse(&run)?;
    let card_id = DecisionCardId::parse(&budget)?;
    h.service
        .resolve_decision(
            &run_id,
            &card_id,
            swarm_app::ResolveDecisionRequest {
                approved: true,
                new_max_cost_usd: Some(100.0),
                ..swarm_app::ResolveDecisionRequest::default()
            },
            Actor::Owner,
        )
        .await?;
    h.wait_state(&run, RunState::is_terminal).await?;
    h.shutdown().await;
    Ok(())
}

/// Seam 7 drill: every `hub-mcp` tool publishes a full input schema with zero owner-only fields
/// and parses its minimal schema-valid input through `handle_hub_mcp_message` without any
/// argument/schema validation errors.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_hub_mcp_tool_schema_matches_handler_and_excludes_owner_fields() -> Res<()> {
    let h = Hub::new().await?;
    let t = HubMcpTarget::Local(Arc::clone(&h.service));
    let repo = h.register().await?;
    let run = call(
        &t,
        "launch_run",
        json!({ "repo_id": repo, "goal": "schema check", "rigour": "tweak" }),
    )
    .await?["run_id"]
        .as_str()
        .ok_or("no run_id")?
        .to_owned();
    h.wait_state(&run, RunState::is_terminal).await?;

    let list_reply = handle_hub_mcp_message(
        &t,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
    )
    .await
    .ok_or("no tools/list reply")?;
    let tools = list_reply["result"]["tools"]
        .as_array()
        .ok_or("tools/list missing array")?;
    let forbidden = [
        "cli_override_reason",
        "allow_override_reason",
        "verify_sandbox_override",
        "override_family_rule",
        "new_max_cost_usd",
        "reassign",
        "drop_judge",
        "actor",
    ];
    let mut seq = 10_i64;
    for tool in tools {
        let name = tool["name"].as_str().ok_or("missing tool name")?;
        let schema = &tool["inputSchema"];
        assert_eq!(schema["type"], "object", "{name}");
        assert_eq!(schema["additionalProperties"], false, "{name}");
        let props = schema["properties"]
            .as_object()
            .ok_or("missing properties")?;
        for f in forbidden {
            assert!(
                !props.contains_key(f),
                "hub-mcp tool '{name}' must not expose owner-only field '{f}'"
            );
        }
        let args = match name {
            "list_repos"
            | "list_runs"
            | "list_decisions"
            | "list_pr_babysitters"
            | "gc_workspaces"
            | "doctor" => json!({}),
            "register_repo" => json!({"path": h.repo.to_string_lossy()}),
            "launch_run" => json!({"repo_id": repo, "goal": "g"}),
            "run_snapshot" | "inspect_steps" | "pause_run" | "resume_run" | "cancel_run"
            | "apply_run" | "land_pr" => json!({"run_id": run}),
            "rerun_step" => json!({"run_id": run, "step_id": "proof-1"}),
            "reassign_model" => {
                json!({"run_id": run, "role": "builder", "provider": "anthropic", "model": "claude-sonnet"})
            }
            "steer_run" => json!({"run_id": run, "message": "hi"}),
            "retry_ticket" | "cancel_ticket" => json!({"run_id": run, "ticket_id": "t1"}),
            "resolve_decision" => json!({"run_id": run, "card_id": "dc-1", "approved": true}),
            "start_pr_babysitter" => json!({"repo_id": repo, "pr_number": 1}),
            "step_pr_babysitter" | "stop_pr_babysitter" => json!({"id": "missing-sitter"}),
            other => {
                return Err(format!("missing minimal payload for hub-mcp tool '{other}'").into());
            }
        };
        seq += 1;
        let reply = handle_hub_mcp_message(
            &t,
            &json!({"jsonrpc": "2.0", "id": seq, "method": "tools/call", "params": {"name": name, "arguments": args}}),
        )
        .await
        .ok_or("no tools/call reply")?;
        assert!(reply["error"].is_null(), "{name} rpc error: {reply}");
        let text = reply["result"]["content"][0]["text"].as_str().unwrap_or("");
        for bad in ["unknown tool", "unknown argument", "is required", "must be"] {
            assert!(
                !text.contains(bad),
                "hub-mcp tool '{name}' schema/handler parse mismatch: {text}"
            );
        }
    }
    assert_eq!(tools.len(), 24, "expected all 24 hub-mcp tools");
    h.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn compact_list_runs_and_run_snapshot_shrink_large_payloads() -> Res<()> {
    let h = Hub::new().await?;
    let t = HubMcpTarget::Local(Arc::clone(&h.service));
    let repo = h.register().await?;
    let goal = format!("Compact test: {}", "x".repeat(55_000));
    let launch = json!({ "repo_id": repo, "goal": goal, "rigour": "tweak" });
    let run = call(&t, "launch_run", launch).await?["run_id"]
        .as_str()
        .ok_or("no run_id")?
        .to_owned();
    let state = h.wait_state(&run, RunState::is_terminal).await;
    // Terminal publication can precede final usage writes and the switch from live
    // to stored data. Shutdown joins the run loop and its tasks before both reads.
    tokio::time::timeout(crate::common::WAIT, h.shutdown()).await?;
    assert_eq!(state?, RunState::Completed);

    let full_runs = call(&t, "list_runs", json!({ "repo_id": repo })).await?;
    assert!(full_runs["runs"][0]["finished_at_utc"].is_string());
    let r_false = json!({ "repo_id": repo, "compact": false });
    assert_eq!(full_runs, call(&t, "list_runs", r_false).await?);
    let full_goal = full_runs["runs"][0]["goal"].as_str().unwrap_or_default();
    assert!(full_goal.len() > 50_000);

    let r_true = json!({ "repo_id": repo, "compact": true });
    let compact_runs = call(&t, "list_runs", r_true).await?;
    let cr = &compact_runs["runs"][0];
    assert!(cr.get("goal").is_none());
    assert!(
        cr["goal_preview"]
            .as_str()
            .is_some_and(|p| p.chars().count() <= 240)
    );
    let keys = "id repo_id title state rigour unreported_cost_turns created_at_utc updated_at_utc run_branch";
    for key in keys.split_whitespace() {
        assert!(cr.get(key).is_some(), "missing {key}");
    }
    assert!(compact_runs.to_string().len() * 20 < full_runs.to_string().len());

    let full_snap = call(&t, "run_snapshot", json!({ "run_id": run })).await?;
    assert_eq!(full_snap["run"]["goal"], goal);
    let turns = full_snap["turn_usage"].as_array().ok_or("no turn usage")?;
    turns.first().ok_or("empty turn usage")?;
    let s_false = json!({ "run_id": run, "compact": false });
    assert_eq!(full_snap, call(&t, "run_snapshot", s_false).await?);
    let s_true = json!({ "run_id": run, "compact": true });
    let cs = call(&t, "run_snapshot", s_true).await?;
    assert!(
        cs["run"].get("goal").is_none()
            && cs.get("messages").is_none()
            && cs.get("turn_usage").is_none()
    );
    assert_eq!(cs["state"], "completed");
    assert_eq!(cs["usage"], full_snap["snapshot"]["usage"]);
    assert_eq!(cs["turn_usage_count"], turns.len());
    assert!(
        cs.get("usage").is_some()
            && cs.get("unreported_cost_turns").is_some()
            && cs["proofs"].is_array()
    );
    assert!(cs.to_string().len() * 10 < full_snap.to_string().len());

    let bad = call(&t, "list_runs", json!({ "compact": "yes" })).await;
    assert!(
        bad.err()
            .is_some_and(|e| e.to_string().contains("must be a boolean"))
    );
    Ok(())
}
