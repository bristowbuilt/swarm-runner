#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "end-to-end integration test exercises full MCP + PDD flow in one scenario"
)]

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;

use swarm_runner::adapters::broker::SwarmBroker;
use swarm_runner::adapters::mcp::build_mcp_router;
use swarm_runner::core::providers::ModelsConfig;

async fn mcp_call(
    client: &reqwest::Client,
    url: &str,
    token: &str,
    tool_name: &str,
    arguments: Value,
) -> Value {
    let resp = client
        .post(url)
        .bearer_auth(token)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": tool_name,
                "arguments": arguments,
            }
        }))
        .send()
        .await
        .expect("HTTP request succeeds");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    resp.json::<Value>().await.expect("valid JSON response")
}

#[tokio::test]
async fn end_to_end_mcp_board_wakeup_and_pdd_lock_flow() {
    let tmp = TempDir::new().expect("tempdir");
    let repo_dir = tmp.path().join("repo");
    let run_dir = tmp.path().join("run");
    std::fs::create_dir_all(&repo_dir).expect("create repo");
    // The lock runs the spec's test command at a real commit.
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(&repo_dir)
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    git(&["init", "-q"]);
    git(&["commit", "-q", "--allow-empty", "-m", "spec and outlines"]);
    let head = git(&["rev-parse", "HEAD"]);

    let (broker, coord_token) =
        SwarmBroker::open_with_models_config(repo_dir, run_dir, ModelsConfig::default())
            .expect("open broker");
    // Builders/testers here work in the repo root, which a git repo allows only with owner consent.
    broker
        .set_inherit_workspace_consent(true)
        .expect("inherit consent");
    let broker = Arc::new(broker);
    let app = build_mcp_router(Arc::clone(&broker));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let mcp_url = format!("http://{addr}/mcp");
    let board_url = format!("http://{addr}/board");
    let client = reqwest::Client::new();

    // 1. Unauthenticated request is rejected with 401.
    let unauth = client
        .post(&mcp_url)
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}))
        .send()
        .await
        .expect("unauth request");
    assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

    // 2. Coordinator names the swarm and spawns independent PDD roles.
    let title_res = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "swarm",
        json!({"action": "title", "title": "OAuth PDD Swarm"}),
    )
    .await;
    assert_eq!(title_res["result"]["isError"], false);

    let add_author = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "swarm",
        json!({
            "action": "add",
            "name": "spec-auth",
            "role": "spec-author",
            "brief": "Author OAuth expiry invariants"
        }),
    )
    .await;
    assert_eq!(add_author["result"]["isError"], false);
    let author_token = member_token(&broker, "spec-auth");

    let add_builder = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "swarm",
        json!({
            "action": "add",
            "name": "auth-builder",
            "role": "builder",
            "brief": "Wait for locked spec then implement"
        }),
    )
    .await;
    assert_eq!(add_builder["result"]["isError"], false);
    let builder_token = member_token(&broker, "auth-builder");

    // 3. Zero-cost `swarm_wait` wakes immediately when `@auth-builder` is mentioned.
    let wait_client = client.clone();
    let wait_url = mcp_url.clone();
    let wait_tok = builder_token.clone();
    let waiter = tokio::spawn(async move {
        mcp_call(
            &wait_client,
            &wait_url,
            &wait_tok,
            "swarm_wait",
            json!({"since": 2, "mentions_only": true, "timeout_ms": 5000}),
        )
        .await
    });

    tokio::time::sleep(Duration::from_millis(40)).await;
    let _ = mcp_call(
        &client,
        &mcp_url,
        &author_token,
        "post_message",
        json!({"text": "@auth-builder spec is ready for review on #4"}),
    )
    .await;

    let woke = waiter.await.expect("waiter completed");
    let woken_posts = woke["result"]["structuredContent"]["posts"]
        .as_array()
        .expect("posts array");
    assert_eq!(woken_posts.len(), 1);
    assert_eq!(woken_posts[0]["sender"], "spec-auth");

    // 4. PDD flow: submit spec -> retired probe call is ignored -> fail lock before sign-off -> sign-off -> lock!
    // A spec at a PDD tier must say how to run its tests.
    let no_command = mcp_call(
        &client,
        &mcp_url,
        &author_token,
        "pdd",
        json!({"action": "submit_spec", "spec_id": "oauth-expiry", "invariants": ["x"]}),
    )
    .await;
    assert_eq!(no_command["result"]["isError"], true);
    let submit = mcp_call(
        &client,
        &mcp_url,
        &author_token,
        "pdd",
        json!({
            "action": "submit_spec",
            "spec_id": "oauth-expiry",
            "invariants": ["Tokens expire monotonically", "Expired tokens always reject"],
            "locked_paths": ["tests/pdd_oauth.rs"],
            "tier": "none",
            "test_command": "false"
        }),
    )
    .await;
    assert_eq!(submit["result"]["isError"], false);
    // Asking for tier `none` cannot loosen the run's tier; the spec still needs approval to lock.
    assert_eq!(submit["result"]["structuredContent"]["tier"], "standard");

    // Retired `record_probe` from an older client is accepted and ignored.
    let legacy_probe = mcp_call(
        &client,
        &mcp_url,
        &author_token,
        "pdd",
        json!({
            "action": "record_probe",
            "spec_id": "oauth-expiry",
            "kind": "dummy",
            "outcome": "rejected_by_spec",
            "command": "cargo test",
            "evidence": "failed"
        }),
    )
    .await;
    assert_eq!(legacy_probe["result"]["isError"], false);
    assert_eq!(legacy_probe["result"]["structuredContent"]["ignored"], true);

    // Locking before sign-off MUST fail closed.
    let premature_lock = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "pdd",
        json!({"action": "lock_spec", "spec_id": "oauth-expiry", "commit_sha": head}),
    )
    .await;
    assert_eq!(premature_lock["result"]["isError"], true);

    // Spawn an independent reviewer to approve the invariants.
    let add_reviewer = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "swarm",
        json!({
            "action": "add",
            "name": "spec-rev",
            "role": "reviewer",
            "brief": "Review OAuth expiry invariants"
        }),
    )
    .await;
    assert_eq!(add_reviewer["result"]["isError"], false);
    // Spawning a worker must not hand its token to the caller, who could then act as it.
    assert!(
        add_reviewer["result"]["structuredContent"]
            .get("auth_token")
            .is_none()
    );
    let reviewer_token = member_token(&broker, "spec-rev");

    // The spec author, the coordinator and the builder cannot approve, whatever approver or
    // mode they claim.
    for (who, token) in [
        ("author", &author_token),
        ("coordinator", &coord_token),
        ("builder", &builder_token),
    ] {
        for extra in [
            json!({}),
            json!({"approver": "spec-rev"}),
            json!({"mode": "interactive", "approver": "owner"}),
        ] {
            let mut args = json!({"action": "approve_invariants", "spec_id": "oauth-expiry"});
            if let (Some(a), Some(e)) = (args.as_object_mut(), extra.as_object()) {
                a.extend(e.clone());
            }
            let res = mcp_call(&client, &mcp_url, token, "pdd", args).await;
            assert_eq!(
                res["result"]["isError"], true,
                "{who} approved with {extra}"
            );
        }
    }
    let still_unlocked = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "pdd",
        json!({"action": "lock_spec", "spec_id": "oauth-expiry", "commit_sha": head}),
    )
    .await;
    assert_eq!(still_unlocked["result"]["isError"], true);

    // Even a reviewer cannot claim the human owner's interactive sign-off.
    let reviewer_interactive = mcp_call(
        &client,
        &mcp_url,
        &reviewer_token,
        "pdd",
        json!({"action": "approve_invariants", "spec_id": "oauth-expiry", "mode": "interactive"}),
    )
    .await;
    assert_eq!(reviewer_interactive["result"]["isError"], true);

    // The reviewer approves; a caller-supplied approver naming someone else has no effect.
    let approve = mcp_call(
        &client,
        &mcp_url,
        &reviewer_token,
        "pdd",
        json!({
            "action": "approve_invariants",
            "spec_id": "oauth-expiry",
            "approver": "owner"
        }),
    )
    .await;
    assert_eq!(approve["result"]["isError"], false);
    let sign_off = &approve["result"]["structuredContent"]["sign_off"];
    assert_eq!(sign_off["approver"], "spec-rev");
    assert_eq!(sign_off["mode"], "autonomous");

    // A builder cannot choose the commit an approved spec is locked at.
    let builder_lock = mcp_call(
        &client,
        &mcp_url,
        &builder_token,
        "pdd",
        json!({"action": "lock_spec", "spec_id": "oauth-expiry", "commit_sha": head}),
    )
    .await;
    assert_eq!(builder_lock["result"]["isError"], true);

    let locked = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "pdd",
        json!({"action": "lock_spec", "spec_id": "oauth-expiry", "commit_sha": head}),
    )
    .await;
    assert_eq!(locked["result"]["isError"], false);
    assert_eq!(
        locked["result"]["structuredContent"]["locked_commit"],
        head.as_str()
    );

    // A lock is set once: nobody can move it to a later commit.
    let relock = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "pdd",
        json!({"action": "lock_spec", "spec_id": "oauth-expiry", "commit_sha": head}),
    )
    .await;
    assert_eq!(relock["result"]["isError"], true);
    let status = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "pdd",
        json!({"action": "status"}),
    )
    .await;
    assert_eq!(
        status["result"]["structuredContent"]["specs"][0]["locked_commit"],
        head.as_str()
    );

    // A spec may ask for a stricter tier than the run's.
    let strict = mcp_call(
        &client,
        &mcp_url,
        &author_token,
        "pdd",
        json!({"action": "submit_spec", "spec_id": "strict-spec", "invariants": ["x"], "tier": "formal", "test_command": "false"}),
    )
    .await;
    assert_eq!(strict["result"]["structuredContent"]["tier"], "formal");

    // A second QA member cannot replace the sign-off of a locked spec, cannot become a builder
    // (a tester may approve specs, so it may not build them), and loses access once killed.
    let add_tester = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "swarm",
        json!({"action": "add", "name": "spec-tester", "role": "tester", "brief": "standby"}),
    )
    .await;
    assert_eq!(add_tester["result"]["isError"], false);
    let tester_token = member_token(&broker, "spec-tester");
    let late_approve = mcp_call(
        &client,
        &mcp_url,
        &tester_token,
        "pdd",
        json!({"action": "approve_invariants", "spec_id": "oauth-expiry"}),
    )
    .await;
    assert_eq!(late_approve["result"]["isError"], true);
    for not_a_builder in ["spec-tester", "nobody-registered"] {
        let res = mcp_call(
            &client,
            &mcp_url,
            &coord_token,
            "pdd",
            json!({"action": "assign_builder", "spec_id": "oauth-expiry", "builder": not_a_builder}),
        )
        .await;
        assert_eq!(res["result"]["isError"], true, "{not_a_builder} assigned");
    }
    let kill = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "swarm",
        json!({"action": "kill", "name": "spec-tester"}),
    )
    .await;
    assert_eq!(kill["result"]["isError"], false);
    let killed_call = client
        .post(&mcp_url)
        .bearer_auth(&tester_token)
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}))
        .send()
        .await
        .expect("killed member request");
    assert_eq!(killed_call.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Assigning spec-auth as builder MUST be rejected; independent auth-builder succeeds.
    let bad_assign = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "pdd",
        json!({"action": "assign_builder", "spec_id": "oauth-expiry", "builder": "spec-auth"}),
    )
    .await;
    assert_eq!(bad_assign["result"]["isError"], true);

    // The reviewer who approved the spec cannot become its builder.
    let reviewer_assign = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "pdd",
        json!({"action": "assign_builder", "spec_id": "oauth-expiry", "builder": "spec-rev"}),
    )
    .await;
    assert_eq!(reviewer_assign["result"]["isError"], true);

    let ok_assign = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "pdd",
        json!({"action": "assign_builder", "spec_id": "oauth-expiry", "builder": "auth-builder"}),
    )
    .await;
    assert_eq!(ok_assign["result"]["isError"], false);

    // 5. Board snapshot HTTP endpoint exposes full live state.
    let snap: Value = client
        .get(&board_url)
        .send()
        .await
        .expect("board snapshot")
        .json()
        .await
        .expect("valid json");
    assert_eq!(snap["title"], "OAuth PDD Swarm");
    assert_eq!(snap["pdd_specs"].as_array().expect("specs").len(), 2);

    server.abort();
}

/// Worker tokens are never returned over MCP; tests read them from the broker.
fn member_token(broker: &SwarmBroker, name: &str) -> String {
    broker
        .list_members_with_tokens()
        .expect("members")
        .into_iter()
        .find(|(m, _)| m.name.as_str() == name)
        .map(|(_, token)| token)
        .expect("member token")
}
