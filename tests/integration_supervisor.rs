// Uses Unix-only APIs (std::os::unix), so this target is empty on Windows.
#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "scripted multi-agent supervisor test models 4 collaborating roles in one scenario"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;

#[path = "it/isolated.rs"]
mod isolated;

use swarm_runner::adapters::broker::WORKTREE_INHERIT_CONSENT_META_KEY;
use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::store::BoardStore;
use swarm_runner::adapters::supervisor::{RunOptions, SwarmSupervisor};

/// Deterministic scripted executor simulating a full live PDD multi-agent swarm
/// (`coordinator` -> `spec-author` -> `reviewer` -> `builder` -> `coordinator [done]`)
/// communicating strictly over the real local `axum` MCP endpoint.
struct ScriptedPddExecutor {
    client: reqwest::Client,
    coord_turns: AtomicUsize,
}

impl ScriptedPddExecutor {
    fn new() -> Self {
        Self {
            client: reqwest::Client::new(),
            coord_turns: AtomicUsize::new(0),
        }
    }

    async fn call_mcp(&self, url: &str, token: &str, tool: &str, args: Value) -> Value {
        let resp = self
            .client
            .post(url)
            .bearer_auth(token)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": tool, "arguments": args }
            }))
            .send()
            .await
            .expect("MCP call succeeds");
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        resp.json::<Value>().await.expect("valid JSON")
    }
}

impl TurnExecutor for ScriptedPddExecutor {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        Box::pin(async move {
            match req.member.as_str() {
                "coordinator" => {
                    let turn = self.coord_turns.fetch_add(1, Ordering::SeqCst);
                    if turn == 0 {
                        let _ = self
                            .call_mcp(
                                &req.mcp_url,
                                &req.mcp_token,
                                "swarm",
                                json!({"action": "title", "title": "Dogfood PDD Supervisor Test"}),
                            )
                            .await;
                        let _ = self
                            .call_mcp(
                                &req.mcp_url,
                                &req.mcp_token,
                                "swarm",
                                json!({
                                    "action": "add",
                                    "name": "spec-auth",
                                    "role": "spec-author",
                                    "brief": "Submit PDD invariants and ping spec-chal when ready"
                                }),
                            )
                            .await;
                        let _ = self
                            .call_mcp(
                                &req.mcp_url,
                                &req.mcp_token,
                                "swarm",
                                json!({
                                    "action": "add",
                                    "name": "spec-chal",
                                    "role": "reviewer",
                                    "brief": "Wait for spec-auth then review and approve the invariants"
                                }),
                            )
                            .await;
                        let _ = self
                            .call_mcp(
                                &req.mcp_url,
                                &req.mcp_token,
                                "swarm",
                                json!({
                                    "action": "add",
                                    "name": "impl-builder",
                                    "role": "builder",
                                    "brief": "Wait for locked spec then implement"
                                }),
                            )
                            .await;
                        let _ = self
                            .call_mcp(
                                &req.mcp_url,
                                &req.mcp_token,
                                "swarm",
                                json!({
                                    "action": "add",
                                    "name": "qa-verif",
                                    "role": "qa",
                                    "brief": "Wait for builder then run checks, record verification, and sign off"
                                }),
                            )
                            .await;
                    } else if req.user_message.contains("QA verified and signed off") {
                        // Coordinator woke on `@coordinator [done]` from qa -> post terminal `[done]`.
                        let done_res = self
                            .call_mcp(
                                &req.mcp_url,
                                &req.mcp_token,
                                "post_message",
                                json!({"text": "[done] PDD spec locked and verified end-to-end"}),
                            )
                            .await;
                        assert_eq!(
                            done_res["result"]["isError"], false,
                            "expected terminal [done] to pass completion gate: {done_res}"
                        );
                    }
                }
                "spec-auth" => {
                    let submit = self
                        .call_mcp(
                            &req.mcp_url,
                            &req.mcp_token,
                            "pdd",
                            json!({
                                "action": "submit_spec",
                                "spec_id": "board-ui",
                                "invariants": ["Board renders monotonically ordered #seq posts"],
                                "locked_paths": ["tests/pdd_board_ui.rs"],
                                "test_command": "test -f built.txt"
                            }),
                        )
                        .await;
                    assert_eq!(submit["result"]["isError"], false);

                    let _ = self
                        .call_mcp(
                            &req.mcp_url,
                            &req.mcp_token,
                            "post_message",
                            json!({"text": "@spec-chal board-ui spec submitted; review invariants"}),
                        )
                        .await;
                }
                "spec-chal" => {
                    if req.user_message.contains("review invariants") {
                        let approve = self
                            .call_mcp(
                                &req.mcp_url,
                                &req.mcp_token,
                                "pdd",
                                json!({
                                    "action": "approve_invariants",
                                    "spec_id": "board-ui"
                                }),
                            )
                            .await;
                        assert_eq!(approve["result"]["isError"], false);

                        let lock = self
                            .call_mcp(
                                &req.mcp_url,
                                &req.mcp_token,
                                "pdd",
                                json!({
                                    "action": "lock_spec",
                                    "spec_id": "board-ui",
                                    "commit_sha": "HEAD"
                                }),
                            )
                            .await;
                        assert_eq!(lock["result"]["isError"], false);

                        let _ = self
                            .call_mcp(
                                &req.mcp_url,
                                &req.mcp_token,
                                "post_message",
                                json!({"text": "@impl-builder board-ui spec locked at HEAD; proceed"}),
                            )
                            .await;
                    }
                }
                "impl-builder" if req.user_message.contains("spec locked") => {
                    // The work that makes the spec's tests pass.
                    std::fs::write(req.cwd.join("built.txt"), "").expect("build");
                    let _ = self
                        .call_mcp(
                            &req.mcp_url,
                            &req.mcp_token,
                            "post_message",
                            json!({"text": "@qa-verif [done] implemented board-ui against locked spec"}),
                        )
                        .await;
                }
                "qa-verif" if req.user_message.contains("implemented board-ui") => {
                    let chk = self
                        .call_mcp(&req.mcp_url, &req.mcp_token, "run_check", json!({}))
                        .await;
                    assert_eq!(chk["result"]["isError"], false);
                    let ver = self
                        .call_mcp(
                            &req.mcp_url,
                            &req.mcp_token,
                            "pdd",
                            json!({
                                "action": "record_verification",
                                "spec_id": "board-ui",
                                "l1": "pass",
                                "l3": "pass",
                                "mutation_kill_rate_pct": 95
                            }),
                        )
                        .await;
                    assert_eq!(ver["result"]["isError"], false);
                    let br = self
                        .call_mcp(
                            &req.mcp_url,
                            &req.mcp_token,
                            "verify",
                            json!({
                                "action": "record_blast_radius",
                                "whole_run": true,
                                "proofs": [{
                                    "surface": "board-ui",
                                    "safety_fact": "locked spec passes after implementation",
                                    "proof_step": 4,
                                    "command": "test -f built.txt",
                                    "exit_code": 0,
                                    "observed": "built.txt present and verified"
                                }]
                            }),
                        )
                        .await;
                    assert_eq!(br["result"]["isError"], false);
                    let so = self
                        .call_mcp(
                            &req.mcp_url,
                            &req.mcp_token,
                            "pdd",
                            json!({
                                "action": "record_signoff",
                                "approved": true,
                                "summary": "Full-scope PDD and checks verified",
                                "checks_run": ["run_check", "proptest"]
                            }),
                        )
                        .await;
                    assert_eq!(so["result"]["isError"], false);
                    let _ = self
                        .call_mcp(
                            &req.mcp_url,
                            &req.mcp_token,
                            "post_message",
                            json!({"text": "@coordinator [done] QA verified and signed off"}),
                        )
                        .await;
                }
                _ => {}
            }

            Ok(TurnOutcome {
                session_id: Some(format!("sess-{}", req.member)),
                final_text: "ok".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

#[tokio::test]
async fn supervisor_orchestrates_live_pdd_board_swarm_to_completion() {
    if !isolated::rerun("supervisor_orchestrates_live_pdd_board_swarm_to_completion") {
        return;
    }
    let tmp = TempDir::new().expect("tempdir");
    let repo_dir = tmp.path().join("repo");
    let run_dir = tmp.path().join("run");
    std::fs::create_dir_all(&repo_dir).expect("create repo dir");
    // The spec lock runs its test command at a real commit.
    for args in [
        &["init", "-q"][..],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ][..],
    ] {
        let ok = std::process::Command::new("git")
            .args(args)
            .current_dir(&repo_dir)
            .status()
            .expect("git");
        assert!(ok.success(), "git {args:?}");
    }

    // The builder works in the repo root (`workspace: "inherit"`), which a git repo allows only
    // with the owner's consent; seed it the way the owner's card answer records it.
    std::fs::create_dir_all(&run_dir).expect("create run dir");
    BoardStore::open(&run_dir.join("run.db"))
        .and_then(|store| store.set_meta(WORKTREE_INHERIT_CONSENT_META_KEY, "true"))
        .expect("seed inherit consent");

    let executor = Arc::new(ScriptedPddExecutor::new());
    let supervisor = SwarmSupervisor::new(executor);

    let summary = tokio::time::timeout(
        Duration::from_secs(10),
        supervisor.run(RunOptions {
            target: repo_dir,
            run_dir,
            goal: "Build embedded Web Swarm Board UI with PDD".to_owned(),
            port: 0,
            driver_override: None,
            model_override: None,
            proof_tier_override: None,
            watchdog_interval: Duration::from_secs(60),
        }),
    )
    .await
    .expect("swarm completed before timeout")
    .expect("swarm run succeeded");

    assert!(summary.completed);
    assert!(summary.total_posts >= 6);
    assert!(
        summary
            .final_post
            .as_ref()
            .is_some_and(|p| p.signals.is_done() && p.sender.is_coordinator())
    );
}
