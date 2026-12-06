//! PDD invariants and end-to-end proof suite for the Multi-Repo Advisor Hub (`swarm-runner ui`).
//!
//! Covers:
//! - INV-A1: Curated memory line-budget enforcement (`advisor.md` <= 120 lines, `user.md` <= 80 lines)
//! - INV-A2: Fail-closed read-only ACP permission guard for Advisor turns
//! - INV-A3: Adaptive Interview Card validation (1..=4 questions, 2..=6 options, recommended defaults)
//! - INV-A4: Multi-repo registration, isolated memory/SQLite, and read-only cross-repo peek
//! - INV-A5: Full non-blocking Interview -> Brief Preview -> 1-click Launch -> Embedded Command Center
//!   proxy + Max-1-active-swarm-per-repo (409) + Unlimited concurrent repos + Stop/Steer
//! - INV-A6: New Session resets `session_id` cleanly while preserving chat history & curated memory
//! - INV-A8: Pure photo attachment validation, RFC 4648 base64 round-trip, magic-byte sniffing & prompt context
//! - INV-A9: End-to-end Hub attachment storage isolation, HTTP serving, security boundaries & legacy DB compatibility
//! - INV-A10: Driver multimodal delivery (`TurnAttachment` propagation, ACP image capability/blocks & Claude CLI prompt)

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::too_many_lines,
    clippy::similar_names,
    reason = "PDD integration test assertions use expect/unwrap for concise failure diagnostics"
)]

use crate::isolated;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use proptest::prelude::*;
use rusqlite::Connection;
use serde_json::{Value, json};
use tempfile::TempDir;

use swarm_runner::adapters::drivers::acp::{build_acp_prompt_blocks, parse_acp_image_capability};
use swarm_runner::adapters::drivers::claude_cli::compose_claude_user_prompt;
use swarm_runner::adapters::drivers::{
    BoxTurnFuture, TurnAttachment, TurnExecutor, TurnOutcome, TurnRequest,
};
use swarm_runner::adapters::hub::{AdvisorStore, HubError, IncomingAttachment, SwarmHub};
use swarm_runner::adapters::hub_web::build_hub_router;
use swarm_runner::core::advisor::{
    AttachmentPromptMeta, InterviewAnswer, InterviewOption, InterviewQuestion,
    MAX_ADVISOR_MEMORY_LINES, MAX_ATTACHMENT_BYTES, MAX_ATTACHMENTS_PER_MESSAGE,
    MAX_USER_MEMORY_LINES, SUPPORTED_IMAGE_MIMES, compose_swarm_goal, decode_base64,
    derive_repo_id, encode_base64, format_attachment_context, format_interview_answers_message,
    is_read_only_acp_tool_allowed, mime_to_extension, recommended_interview_answers,
    sanitize_attachment_filename, sniff_image_mime, validate_advisor_message_submission,
    validate_attachment_id, validate_brief_proposal, validate_image_attachment,
    validate_interview_card, validate_memory_update,
};
use swarm_runner::core::types::ProofTier;

fn init_temp_git_repo(dir: &Path) {
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "pdd@test.local"][..],
        &["config", "user.name", "PDD Test"][..],
    ] {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git init");
        assert!(status.success());
    }
    std::fs::write(dir.join("README.md"), "# temp repo\n").expect("write readme");
    let add = Command::new("git")
        .args(["add", "."])
        .current_dir(dir)
        .status()
        .expect("git add");
    assert!(add.success());
    let commit = Command::new("git")
        .args(["commit", "-q", "-m", "initial"])
        .current_dir(dir)
        .status()
        .expect("git commit");
    assert!(commit.success());
}

// =========================================================================
// INV-A1: Curated Memory Line Budget & Normalization (Property + Boundary)
// =========================================================================

proptest! {
    #[test]
    fn inv_a1_memory_budget_property(
        line_count in 1usize..=160,
        max_lines in 10usize..=120,
    ) {
        let content: String = (0..line_count)
            .map(|i| format!("- line {i}   "))
            .collect::<Vec<_>>()
            .join("\r\n");
        let res = validate_memory_update(&content, max_lines);
        if line_count <= max_lines {
            let ok = res.expect("within budget must pass");
            prop_assert!(!ok.contains('\r'));
            prop_assert_eq!(ok.lines().count(), line_count);
            for line in ok.lines() {
                prop_assert!(!line.ends_with(' '));
            }
        } else {
            prop_assert!(res.is_err(), "exceeding budget must be rejected");
        }
    }
}

#[test]
fn inv_a1_memory_rejects_empty_and_over_budget() {
    assert!(validate_memory_update("   \n\t\n", MAX_ADVISOR_MEMORY_LINES).is_err());
    let exact = (0..MAX_USER_MEMORY_LINES)
        .map(|i| format!("pref {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(validate_memory_update(&exact, MAX_USER_MEMORY_LINES).is_ok());
    let over = format!("{exact}\none too many");
    assert!(validate_memory_update(&over, MAX_USER_MEMORY_LINES).is_err());
}

// =========================================================================
// INV-A2: Read-Only ACP Permission Guard (Fail-Closed)
// =========================================================================

#[test]
fn inv_a2_read_only_acp_guard_fail_closed() {
    // Allowed: all 5 Advisor MCP tools regardless of kind
    for tool in [
        "advisor_memory",
        "read_other_repo_memory",
        "ask_interview",
        "propose_swarm_brief",
        "swarm_control",
    ] {
        assert!(
            is_read_only_acp_tool_allowed(Some("other"), Some(tool)),
            "advisor tool {tool} must be allowed"
        );
    }

    // Allowed: pure inspection kinds and read-only shell commands
    for kind in ["read", "search", "think", "fetch"] {
        assert!(is_read_only_acp_tool_allowed(Some(kind), Some("anything")));
    }
    for cmd in [
        "git status",
        "git log -n 5",
        "git diff HEAD~1",
        "rg fn src/",
        "swarm-runner check --target .",
        "cargo check",
        "uname -s; rustc --version; cargo --version; git status -s",
        "pwd && git branch && ls",
        "git log -n 10 --oneline && rg -n \"image|attachment|upload\" src/ ui/ || true",
        "find src -maxdepth 3 2>/dev/null | sort | head -n 40",
    ] {
        assert!(
            is_read_only_acp_tool_allowed(Some("execute"), Some(cmd)),
            "read-only command '{cmd}' must be allowed"
        );
    }

    // Denied: mutating kinds, mutating commands, redirections, unknown kinds
    for kind in ["edit", "write", "delete", "move", "unknown_kind"] {
        assert!(
            !is_read_only_acp_tool_allowed(Some(kind), Some("src/main.rs")),
            "kind '{kind}' must be denied"
        );
    }
    for cmd in [
        "rm -rf src",
        "git commit -m hack",
        "git checkout main",
        "git status > /tmp/out",
        "git status && rm -rf src",
        "uname -s; cargo fmt",
        "sed -i 's/a/b/' src/lib.rs",
        "cargo fmt",
        "mv a b",
        "python3 -c 'open(\"x\",\"w\").write(\"y\")'",
    ] {
        assert!(
            !is_read_only_acp_tool_allowed(Some("execute"), Some(cmd)),
            "mutating command '{cmd}' must be denied"
        );
    }
    assert!(!is_read_only_acp_tool_allowed(None, None));
    assert!(!is_read_only_acp_tool_allowed(Some("other"), Some("")));
    assert!(!is_read_only_acp_tool_allowed(
        Some("other"),
        Some("write_file")
    ));
    // Hybrid read+mutating name must still be denied fail-closed
    assert!(!is_read_only_acp_tool_allowed(
        Some("other"),
        Some("read_and_write_file")
    ));
    // Each read-only inspection verb on kind="other" / None is allowed when non-mutating
    for safe_other in [
        "read_file",
        "list_dir",
        "search_files",
        "grep_code",
        "find_by_name",
        "glob_paths",
        "view_outline",
    ] {
        assert!(
            is_read_only_acp_tool_allowed(Some("other"), Some(safe_other)),
            "read-only other tool '{safe_other}' must be allowed"
        );
    }
}

// =========================================================================
// INV-A3: Interview Card Validation & Recommended Defaults
// =========================================================================

#[test]
fn inv_a3_interview_validation_and_formatting() {
    let valid_q = |id: &str| InterviewQuestion {
        id: id.to_owned(),
        prompt: format!("Question {id}?"),
        multi_select: false,
        options: vec![
            InterviewOption {
                label: "Option A".to_owned(),
                recommended: false,
            },
            InterviewOption {
                label: "Option B".to_owned(),
                recommended: true,
            },
        ],
    };

    assert!(validate_interview_card("", &[valid_q("q1")]).is_err());
    assert!(validate_interview_card("Title", &[]).is_err());
    // Exact upper bound (4 questions) succeeds; 5 fails
    assert!(
        validate_interview_card(
            "Max four",
            &[valid_q("q1"), valid_q("q2"), valid_q("q3"), valid_q("q4")]
        )
        .is_ok()
    );
    assert!(
        validate_interview_card(
            "Too many",
            &[
                valid_q("q1"),
                valid_q("q2"),
                valid_q("q3"),
                valid_q("q4"),
                valid_q("q5")
            ]
        )
        .is_err()
    );
    // Duplicate IDs rejected
    assert!(validate_interview_card("Dup", &[valid_q("q1"), valid_q("q1")]).is_err());
    // Option count boundaries: 1 fails, 6 succeeds, 7 fails
    let mk_opts = |n: usize| InterviewQuestion {
        id: "q1".to_owned(),
        prompt: "Pick one?".to_owned(),
        multi_select: false,
        options: (0..n)
            .map(|i| InterviewOption {
                label: format!("Opt {i}"),
                recommended: i == 0,
            })
            .collect(),
    };
    assert!(validate_interview_card("Too few", &[mk_opts(1)]).is_err());
    assert!(validate_interview_card("Exact max", &[mk_opts(6)]).is_ok());
    assert!(validate_interview_card("Too many opts", &[mk_opts(7)]).is_err());

    assert!(validate_interview_card("Auth Design", &[valid_q("q1")]).is_ok());

    let card = swarm_runner::core::advisor::InterviewCard {
        id: "int-1".to_owned(),
        title: "Auth Design".to_owned(),
        questions: vec![valid_q("q1")],
        status: swarm_runner::core::advisor::CardStatus::Pending,
        answers: Vec::new(),
        created_at_utc: "2026-01-01T00:00:00Z".to_owned(),
    };
    let rec = recommended_interview_answers(&card);
    assert_eq!(rec.len(), 1);
    assert_eq!(rec[0].selected, vec!["Option B".to_owned()]);
    let formatted = format_interview_answers_message(&card, &rec);
    assert!(formatted.contains("Auth Design"));
    assert!(formatted.contains("Option B"));
    assert!(!formatted.contains("Other:"));

    // Custom note rendered when non-empty and omitted when blank
    let with_note = vec![InterviewAnswer {
        question_id: "q1".to_owned(),
        selected: vec!["Option A".to_owned()],
        custom_note: Some("Short-lived tokens".to_owned()),
    }];
    assert!(
        format_interview_answers_message(&card, &with_note).contains("Other: Short-lived tokens")
    );
    let blank_note = vec![InterviewAnswer {
        question_id: "q1".to_owned(),
        selected: vec!["Option A".to_owned()],
        custom_note: Some("   ".to_owned()),
    }];
    assert!(!format_interview_answers_message(&card, &blank_note).contains("Other:"));

    // Brief proposal validation
    assert!(validate_brief_proposal("", "Valid goal").is_err());
    assert!(validate_brief_proposal("Valid title", "   ").is_err());
    assert!(validate_brief_proposal("Valid title", "Valid goal").is_ok());

    let synthesized = compose_swarm_goal("OAuth", "Add OAuth login", &["Use PKCE".to_owned()]);
    assert!(synthesized.contains("# OAuth"));
    assert!(synthesized.contains("Add OAuth login"));
    assert!(synthesized.contains("Use PKCE"));

    // Repo ID slug normalization and FNV-1a stability
    let messy = derive_repo_id("/tmp/___My---App__Repo___");
    assert!(
        messy.starts_with("my-app-repo-"),
        "expected normalized slug prefix, got {messy}"
    );
    let id_a = derive_repo_id("/tmp/repo-a");
    let id_b = derive_repo_id("/tmp/repo-b");
    assert_ne!(id_a, id_b);
    // Exact FNV-1a hash check defeats |= and &= mutations
    let mut expected: u64 = 0xcbf2_9ce4_8422_2325;
    for b in b"/tmp/repo-a" {
        expected ^= u64::from(*b);
        expected = expected.wrapping_mul(0x0100_0000_01b3);
    }
    let expected_id = format!("repo-a-{:08x}", expected & 0xffff_ffff);
    assert_eq!(id_a, expected_id);
}

// =========================================================================
// Mock Executor for Deterministic Hub + Advisor + Swarm Integration Proofs
// =========================================================================

#[derive(Debug, Clone)]
struct RecordedTurn {
    member: String,
    read_only: bool,
    resume_session_id: Option<String>,
    system_prompt: String,
    attachments: Vec<TurnAttachment>,
}

#[derive(Debug, Default)]
struct ScriptedHubExecutor {
    turns: Mutex<Vec<RecordedTurn>>,
}

impl ScriptedHubExecutor {
    fn recorded(&self) -> Vec<RecordedTurn> {
        self.turns.lock().expect("lock turns").clone()
    }
}

async fn call_mcp(
    client: &reqwest::Client,
    url: &str,
    token: &str,
    tool: &str,
    args: Value,
) -> Value {
    let resp = client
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
        .expect("mcp request");
    assert!(resp.status().is_success(), "mcp status {}", resp.status());
    resp.json::<Value>().await.expect("mcp json")
}

impl TurnExecutor for ScriptedHubExecutor {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        Box::pin(async move {
            self.turns.lock().expect("lock").push(RecordedTurn {
                member: req.member.to_string(),
                read_only: req.read_only,
                resume_session_id: req.resume_session_id.clone(),
                system_prompt: req.system_prompt.clone(),
                attachments: req.attachments.clone(),
            });

            let client = reqwest::Client::new();
            if req.member.as_str() == "advisor" {
                if req.user_message.contains("Build OAuth") {
                    let _ = call_mcp(
                        &client,
                        &req.mcp_url,
                        &req.mcp_token,
                        "ask_interview",
                        json!({
                            "title": "OAuth Decisions",
                            "questions": [{
                                "id": "flow",
                                "prompt": "Which OAuth flow should we support?",
                                "options": [
                                    { "label": "PKCE Authorization Code", "recommended": true },
                                    { "label": "Device Code", "recommended": false }
                                ]
                            }]
                        }),
                    )
                    .await;
                    return Ok(TurnOutcome {
                        session_id: Some("adv-sess-1".to_owned()),
                        final_text: "Quick question before I draft the swarm brief.".to_owned(),
                        quota_exhausted: false,
                    });
                }
                if req.user_message.contains("Interview answers for") {
                    let _ = call_mcp(
                        &client,
                        &req.mcp_url,
                        &req.mcp_token,
                        "propose_swarm_brief",
                        json!({
                            "title": "Implement OAuth PKCE",
                            "goal": "Implement PKCE OAuth login with PDD invariants.",
                            "locked_decisions": ["Flow: PKCE Authorization Code"],
                            "proof_tier": "stateful"
                        }),
                    )
                    .await;
                    return Ok(TurnOutcome {
                        session_id: Some("adv-sess-1".to_owned()),
                        final_text: "Brief ready — review and click Launch Swarm.".to_owned(),
                        quota_exhausted: false,
                    });
                }
                return Ok(TurnOutcome {
                    session_id: Some("adv-sess-fresh".to_owned()),
                    final_text: "Fresh session ready.".to_owned(),
                    quota_exhausted: false,
                });
            }

            // Coordinator turn for launched swarms: post a progress note and stay parked
            // (not posting [done]) so tests can verify active swarm concurrency, steering,
            // embedded Command Center proxy, and explicit Stop.
            let _ = call_mcp(
                &client,
                &req.mcp_url,
                &req.mcp_token,
                "post_message",
                json!({
                    "channel": "main",
                    "text": "Coordinator active and awaiting work."
                }),
            )
            .await;

            Ok(TurnOutcome {
                session_id: Some("coord-sess-1".to_owned()),
                final_text: "end_turn".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

struct HubHarness {
    _tmp: TempDir,
    hub_home: PathBuf,
    repo_a: PathBuf,
    repo_b: PathBuf,
    hub: Arc<SwarmHub<ScriptedHubExecutor>>,
    executor: Arc<ScriptedHubExecutor>,
    base_url: String,
    client: reqwest::Client,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for HubHarness {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl HubHarness {
    async fn start() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let hub_home = tmp.path().join("hub-home");
        let repo_a = tmp.path().join("repo-alpha");
        let repo_b = tmp.path().join("repo-beta");
        std::fs::create_dir_all(&repo_a).expect("mkdir repo_a");
        std::fs::create_dir_all(&repo_b).expect("mkdir repo_b");
        init_temp_git_repo(&repo_a);
        init_temp_git_repo(&repo_b);

        let executor = Arc::new(ScriptedHubExecutor::default());
        let hub = Arc::new(
            SwarmHub::open(
                crate::with_saved_models(hub_home.clone()),
                Arc::clone(&executor),
            )
            .expect("open hub"),
        );
        let app = build_hub_router(Arc::clone(&hub));
        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("bind");
        let bound = listener.local_addr().expect("addr");
        let base_url = format!("http://{bound}");
        hub.set_base_url(base_url.clone());

        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        Self {
            _tmp: tmp,
            hub_home,
            repo_a,
            repo_b,
            hub,
            executor,
            base_url,
            client: reqwest::Client::new(),
            server,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }
}

async fn wait_until<F, Fut>(timeout: Duration, mut pred: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if pred().await {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for condition"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

// =========================================================================
// INV-A4, INV-A5, INV-A6: Full Multi-Repo Hub End-to-End Proof
// =========================================================================

#[tokio::test]
async fn inv_a4_a5_a6_a7_multi_repo_advisor_interview_brief_launch_and_isolation() {
    if !isolated::rerun(
        "pdd_advisor_hub::inv_a4_a5_a6_a7_multi_repo_advisor_interview_brief_launch_and_isolation",
    ) {
        return;
    }
    let h = HubHarness::start().await;

    let html_resp = h.client.get(h.url("/")).send().await.expect("GET /");
    assert_eq!(html_resp.status(), 200);

    // INV-A4: Register Repo A and Repo B + verify isolated memory + cross-repo read-only peek
    let repo_a_val: Value = h
        .client
        .post(h.url("/api/repos"))
        .json(&json!({ "path": h.repo_a }))
        .send()
        .await
        .expect("add repo_a")
        .json()
        .await
        .expect("repo_a json");
    let repo_a_id = repo_a_val["id"].as_str().expect("id").to_owned();

    let repo_b_val: Value = h
        .client
        .post(h.url("/api/repos"))
        .json(&json!({ "path": h.repo_b }))
        .send()
        .await
        .expect("add repo_b")
        .json()
        .await
        .expect("repo_b json");
    let repo_b_id = repo_b_val["id"].as_str().expect("id").to_owned();
    assert_ne!(repo_a_id, repo_b_id);

    // Update Repo B memory and verify Repo A's Advisor MCP can read it via `read_other_repo_memory`
    let put_b = h
        .client
        .put(h.url(&format!("/api/repos/{repo_b_id}/memory")))
        .json(&json!({
            "scope": "repo",
            "content": "## Architecture\n- Beta GraphQL API uses JWT RS256."
        }))
        .send()
        .await
        .expect("put repo_b memory");
    assert_eq!(put_b.status(), 200);

    let tok_a = h.hub.advisor_token(&repo_a_id).expect("token_a");
    let peek = call_mcp(
        &h.client,
        &h.url(&format!("/advisor-mcp/{repo_a_id}")),
        &tok_a,
        "read_other_repo_memory",
        json!({ "repo": "repo-beta" }),
    )
    .await;
    let peek_text = peek
        .pointer("/result/content/0/text")
        .and_then(Value::as_str)
        .expect("peek text");
    assert!(peek_text.contains("JWT RS256"));

    // Verify unauthorized Advisor MCP call is rejected (401)
    let unauth = h
        .client
        .post(h.url(&format!("/advisor-mcp/{repo_a_id}")))
        .bearer_auth("wrong-token")
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}))
        .send()
        .await
        .expect("unauth mcp");
    assert_eq!(unauth.status(), 401);

    // Verify GET /api/repos/{repo_a_id}/diff returns branch, HEAD, files, and diff text
    let diff_resp = h
        .client
        .get(h.url(&format!("/api/repos/{repo_a_id}/diff")))
        .send()
        .await
        .expect("GET diff");
    assert_eq!(diff_resp.status(), 200);
    let diff_json: Value = diff_resp.json().await.expect("diff json");
    assert!(diff_json["branch"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(diff_json["files"].is_array());
    assert!(
        diff_json["diff"]
            .as_str()
            .is_some_and(|s| s.contains("README.md"))
    );

    // INV-A5: User asks Repo A Advisor -> Interview Card -> Submit Recommended -> Brief Preview -> Launch
    let send_resp = h
        .client
        .post(h.url(&format!("/api/repos/{repo_a_id}/advisor/message")))
        .json(&json!({ "text": "Build OAuth login for alpha" }))
        .send()
        .await
        .expect("send msg");
    assert_eq!(send_resp.status(), 200);

    wait_until(Duration::from_secs(5), || {
        let client = h.client.clone();
        let url = h.url(&format!("/api/repos/{repo_a_id}/state"));
        async move {
            let snap: Value = client
                .get(url)
                .send()
                .await
                .expect("state")
                .json()
                .await
                .expect("json");
            let busy = snap["attention"]["advisor_busy"].as_bool().unwrap_or(true);
            let interviews = snap["interviews"].as_array().map_or(0, Vec::len);
            !busy && interviews == 1
        }
    })
    .await;

    // Advisor turn MUST have executed with `read_only: true`
    let recorded = h.executor.recorded();
    assert!(
        recorded
            .iter()
            .all(|t| t.member != "advisor" || t.read_only),
        "Advisor turns must ALWAYS be read_only=true"
    );

    let snap_a: Value = h
        .client
        .get(h.url(&format!("/api/repos/{repo_a_id}/state")))
        .send()
        .await
        .expect("snap")
        .json()
        .await
        .expect("json");
    let card_id = snap_a["interviews"][0]["id"]
        .as_str()
        .expect("card_id")
        .to_owned();

    // Submit interview with 1-click "Use Recommended"
    let sub_resp = h
        .client
        .post(h.url(&format!(
            "/api/repos/{repo_a_id}/interviews/{card_id}/submit"
        )))
        .json(&json!({ "use_recommended": true }))
        .send()
        .await
        .expect("submit interview");
    assert_eq!(sub_resp.status(), 200);

    // Wait for Advisor to resume session and emit Brief Preview card
    wait_until(Duration::from_secs(5), || {
        let client = h.client.clone();
        let url = h.url(&format!("/api/repos/{repo_a_id}/state"));
        async move {
            let snap: Value = client
                .get(url)
                .send()
                .await
                .expect("state")
                .json()
                .await
                .expect("json");
            let busy = snap["attention"]["advisor_busy"].as_bool().unwrap_or(true);
            let briefs = snap["briefs"].as_array().map_or(0, Vec::len);
            !busy && briefs == 1
        }
    })
    .await;

    let snap_a2: Value = h
        .client
        .get(h.url(&format!("/api/repos/{repo_a_id}/state")))
        .send()
        .await
        .expect("snap2")
        .json()
        .await
        .expect("json");
    let brief_id = snap_a2["briefs"][0]["id"]
        .as_str()
        .expect("brief_id")
        .to_owned();

    // Launch swarm on Repo A directly from the Brief Preview card (with inline edited goal)
    let launch_a = h
        .client
        .post(h.url(&format!("/api/repos/{repo_a_id}/briefs/{brief_id}/launch")))
        .json(&json!({
            "title": "Implement OAuth PKCE (Edited)",
            "goal": "Implement PKCE OAuth login with PDD invariants and unit tests.",
            "proof_tier": "stateful"
        }))
        .send()
        .await
        .expect("launch_a");
    assert_eq!(launch_a.status(), 200);
    let run_a: Value = launch_a.json().await.expect("run_a");
    let run_a_id = run_a["run_id"].as_str().expect("run_a_id").to_owned();

    // Verify embedded Command Center proxy serves live HTML & /board for Repo A's active run
    let cc_html = h
        .client
        .get(h.url(&format!("/runs/{repo_a_id}/{run_a_id}/")))
        .send()
        .await
        .expect("cc html");
    assert_eq!(cc_html.status(), 200);
    let cc_board = h
        .client
        .get(h.url(&format!("/runs/{repo_a_id}/{run_a_id}/board")))
        .send()
        .await
        .expect("cc board");
    assert_eq!(cc_board.status(), 200);

    // Mechanically enforce MAX 1 active swarm per repo (409 Conflict)
    let second_brief = h
        .hub
        .create_brief_proposal(
            &repo_a_id,
            "Second Task",
            "Should be rejected while first is active",
            &[],
            ProofTier::Contract,
        )
        .expect("second brief");
    let dup_launch = h
        .client
        .post(h.url(&format!(
            "/api/repos/{repo_a_id}/briefs/{}/launch",
            second_brief.id
        )))
        .json(&json!({}))
        .send()
        .await
        .expect("dup launch");
    assert_eq!(
        dup_launch.status(),
        409,
        "launching a 2nd concurrent swarm on the SAME repo must return 409 Conflict"
    );

    // Simultaneously launching a swarm on Repo B MUST SUCCEED (unlimited concurrent repos)
    let brief_b = h
        .hub
        .create_brief_proposal(
            &repo_b_id,
            "Beta Task",
            "Concurrent swarm in Repo B",
            &[],
            ProofTier::Contract,
        )
        .expect("brief_b");
    let launch_b = h
        .client
        .post(h.url(&format!(
            "/api/repos/{repo_b_id}/briefs/{}/launch",
            brief_b.id
        )))
        .json(&json!({}))
        .send()
        .await
        .expect("launch_b");
    assert_eq!(
        launch_b.status(),
        200,
        "concurrent swarms across DIFFERENT repos must succeed"
    );

    // Verify GET /api/board reflects active swarms across repos
    let board_resp = h
        .client
        .get(h.url("/api/board"))
        .send()
        .await
        .expect("GET /api/board");
    assert_eq!(board_resp.status(), 200);
    let board_json: Value = board_resp.json().await.expect("board json");
    let cards = board_json["cards"].as_array().expect("cards array");
    assert!(
        cards
            .iter()
            .any(|c| c["repo_id"] == repo_a_id && c["column"] == "in_progress"),
        "active swarm in repo_a must appear in 'in_progress' Kanban column"
    );
    assert!(
        cards
            .iter()
            .any(|c| c["repo_id"] == repo_b_id && c["column"] == "in_progress"),
        "active swarm in repo_b must appear in 'in_progress' Kanban column"
    );

    // Steer Repo A's active swarm via Advisor MCP `swarm_control`
    let steer = call_mcp(
        &h.client,
        &h.url(&format!("/advisor-mcp/{repo_a_id}")),
        &tok_a,
        "swarm_control",
        json!({ "action": "steer", "message": "@coordinator Keep it minimal" }),
    )
    .await;
    assert_eq!(steer.pointer("/result/isError"), Some(&json!(false)));

    // Stop Repo A's active swarm via Advisor MCP `swarm_control` and verify run_summary posts back
    let stop = call_mcp(
        &h.client,
        &h.url(&format!("/advisor-mcp/{repo_a_id}")),
        &tok_a,
        "swarm_control",
        json!({ "action": "stop" }),
    )
    .await;
    assert_eq!(stop.pointer("/result/isError"), Some(&json!(false)));

    wait_until(Duration::from_secs(5), || {
        let hub = Arc::clone(&h.hub);
        let id = repo_a_id.clone();
        async move { !hub.has_active_swarm(&id) }
    })
    .await;

    // Cleanly stop Repo B as well
    let _ = h.hub.stop_active_swarm(&repo_b_id);
    wait_until(Duration::from_secs(5), || {
        let hub = Arc::clone(&h.hub);
        let id = repo_b_id.clone();
        async move { !hub.has_active_swarm(&id) }
    })
    .await;

    let snap_after_stop: Value = h
        .client
        .get(h.url(&format!("/api/repos/{repo_a_id}/state")))
        .send()
        .await
        .expect("snap after stop")
        .json()
        .await
        .expect("json");
    let has_summary_card = snap_after_stop["messages"]
        .as_array()
        .expect("msgs")
        .iter()
        .any(|m| m["card_type"] == "run_summary" && m["card_id"] == run_a_id);
    assert!(
        has_summary_card,
        "stopping/completing a swarm must post a run_summary back into Advisor chat"
    );

    // INV-A6: New Session clears session_id while preserving visible history & curated memory
    let reset = h
        .client
        .post(h.url(&format!("/api/repos/{repo_a_id}/advisor/new-session")))
        .send()
        .await
        .expect("reset");
    assert_eq!(reset.status(), 200);

    let after_reset = h
        .client
        .post(h.url(&format!("/api/repos/{repo_a_id}/advisor/message")))
        .json(&json!({ "text": "Hello fresh session" }))
        .send()
        .await
        .expect("fresh msg");
    assert_eq!(after_reset.status(), 200);

    wait_until(Duration::from_secs(5), || {
        let client = h.client.clone();
        let url = h.url(&format!("/api/repos/{repo_a_id}/state"));
        async move {
            let snap: Value = client
                .get(url)
                .send()
                .await
                .expect("state")
                .json()
                .await
                .expect("json");
            !snap["attention"]["advisor_busy"].as_bool().unwrap_or(true)
        }
    })
    .await;

    let advisor_turns: Vec<RecordedTurn> = h
        .executor
        .recorded()
        .into_iter()
        .filter(|t| t.member == "advisor")
        .collect();
    assert_eq!(advisor_turns.len(), 3);
    assert_eq!(advisor_turns[0].resume_session_id, None);
    assert_eq!(
        advisor_turns[1].resume_session_id.as_deref(),
        Some("adv-sess-1")
    );
    assert_eq!(
        advisor_turns[2].resume_session_id, None,
        "New Session must boot a fresh ACP session without resuming the old one"
    );
    assert!(
        advisor_turns[2].system_prompt.contains(&run_a_id),
        "Fresh session boot prompt must carry recent run summaries from SQLite"
    );
}

// =========================================================================
// Shared Independent Test Fixtures for Photo Attachments (INV-A7..INV-A10)
// =========================================================================

fn sample_png_bytes() -> Vec<u8> {
    // Valid PNG magic header + IHDR chunk bytes (16 bytes).
    vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52,
    ]
}

fn sample_jpeg_bytes() -> Vec<u8> {
    // Valid JPEG SOI + APP0 JFIF header bytes.
    vec![
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0xFF, 0xD9,
    ]
}

fn sample_webp_bytes() -> Vec<u8> {
    // Valid RIFF....WEBP header bytes.
    vec![
        b'R', b'I', b'F', b'F', 0x18, 0x00, 0x00, 0x00, b'W', b'E', b'B', b'P', b'V', b'P', b'8',
        b' ', 0x00, 0x00, 0x00, 0x00,
    ]
}

fn sample_gif87a_bytes() -> Vec<u8> {
    b"GIF87a\x01\x00\x01\x00\x00\x00\x00;".to_vec()
}

fn sample_gif89a_bytes() -> Vec<u8> {
    b"GIF89a\x01\x00\x01\x00\x00\x00\x00;".to_vec()
}

/// Independent RFC 4648 standard base64 encoder local to the proof suite so HTTP/driver
/// proofs never depend circularly on `swarm_runner::core::advisor::encode_base64`.
fn ref_base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = usize::from(chunk[0]);
        let b1 = chunk.get(1).copied().map_or(0usize, usize::from);
        let b2 = chunk.get(2).copied().map_or(0usize, usize::from);
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(char::from(TABLE[(triple >> 18) & 0x3F]));
        out.push(char::from(TABLE[(triple >> 12) & 0x3F]));
        if chunk.len() > 1 {
            out.push(char::from(TABLE[(triple >> 6) & 0x3F]));
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(char::from(TABLE[triple & 0x3F]));
        } else {
            out.push('=');
        }
    }
    out
}

async fn wait_advisor_idle(h: &HubHarness, repo_id: &str) {
    wait_until(Duration::from_secs(5), || {
        let client = h.client.clone();
        let url = h.url(&format!("/api/repos/{repo_id}/state"));
        async move {
            let snap: Value = client
                .get(url)
                .send()
                .await
                .expect("state")
                .json()
                .await
                .expect("json");
            !snap["attention"]["advisor_busy"].as_bool().unwrap_or(true)
        }
    })
    .await;
}

// =========================================================================
// INV-A8: Pure Attachment Validation, Base64 & Prompt Context (Unit + Proptest)
// =========================================================================

proptest! {
    #![proptest_config(ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn inv_a8_base64_roundtrip_property(bytes in prop::collection::vec(any::<u8>(), 0..=512)) {
        let encoded = encode_base64(&bytes);
        let expected_len = bytes.len().div_ceil(3) * 4;
        prop_assert_eq!(encoded.len(), expected_len, "RFC 4648 base64 length law violated");
        prop_assert!(
            encoded
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=')),
            "encoded base64 contains non-RFC-4648 characters"
        );
        prop_assert_eq!(&encoded, &ref_base64_encode(&bytes));
        let decoded = decode_base64(&encoded).expect("valid encoded base64 must decode");
        prop_assert_eq!(decoded, bytes);
    }

    #[test]
    fn inv_a8_submission_and_filename_sanitization_property(
        has_text in any::<bool>(),
        attachment_count in 0usize..=10,
        raw_name in ".*",
    ) {
        let text = if has_text { "Check this" } else { "   \t\n " };
        let res = validate_advisor_message_submission(text, attachment_count);
        let should_accept = (has_text || attachment_count > 0)
            && attachment_count <= MAX_ATTACHMENTS_PER_MESSAGE;
        prop_assert_eq!(res.is_ok(), should_accept);

        let safe = sanitize_attachment_filename(&raw_name, "png");
        prop_assert!(!safe.is_empty(), "sanitized filename must never be empty");
        prop_assert!(!safe.contains('/'), "sanitized filename must not contain '/'");
        prop_assert!(!safe.contains('\\'), "sanitized filename must not contain '\\'");
        prop_assert!(!safe.contains(".."), "sanitized filename must not contain '..'");
        prop_assert!(
            !safe.chars().any(char::is_control),
            "sanitized filename must not contain control characters"
        );
    }
}

#[test]
fn inv_a8_base64_vectors_and_invalid_inputs() {
    let vectors: &[(&[u8], &str)] = &[
        (b"", ""),
        (b"f", "Zg=="),
        (b"fo", "Zm8="),
        (b"foo", "Zm9v"),
        (b"foob", "Zm9vYg=="),
        (b"fooba", "Zm9vYmE="),
        (b"foobar", "Zm9vYmFy"),
        (&[0x00, 0xFF, 0x89, 0x50], "AP+JUA=="),
    ];
    for &(raw, expected_b64) in vectors {
        assert_eq!(encode_base64(raw), expected_b64);
        assert_eq!(decode_base64(expected_b64).expect("valid vector"), raw);
    }

    for invalid in ["a", "ab", "abc", "!!!!", "====", "A=AA", "Zg=a", "Zm9$"] {
        assert!(
            decode_base64(invalid).is_err(),
            "invalid base64 '{invalid}' must be rejected"
        );
    }
}

#[test]
fn inv_a8_magic_bytes_mime_bounds_and_validation() {
    const EXPECTED_MAX_ATTACHMENT_BYTES: usize = 25 * 1024 * 1024;
    assert_eq!(MAX_ATTACHMENTS_PER_MESSAGE, 4);
    assert_eq!(MAX_ATTACHMENT_BYTES, EXPECTED_MAX_ATTACHMENT_BYTES);
    assert_eq!(
        SUPPORTED_IMAGE_MIMES,
        &["image/png", "image/jpeg", "image/webp", "image/gif"]
    );

    // Magic-byte sniffing for all supported formats
    assert_eq!(sniff_image_mime(&sample_png_bytes()), Some("image/png"));
    assert_eq!(sniff_image_mime(&sample_jpeg_bytes()), Some("image/jpeg"));
    assert_eq!(sniff_image_mime(&sample_webp_bytes()), Some("image/webp"));
    assert_eq!(sniff_image_mime(&sample_gif87a_bytes()), Some("image/gif"));
    assert_eq!(sniff_image_mime(&sample_gif89a_bytes()), Some("image/gif"));

    // Magic-byte sniffing rejects empty, truncated, RIFF-non-WebP, SVG, PDF, plain text
    for bad in [
        &b""[..],
        &b"\x89PNG"[..],
        &b"RIFF\x24\x00\x00\x00WAVEfmt "[..],
        &b"<svg xmlns='http://www.w3.org/2000/svg'></svg>"[..],
        &b"%PDF-1.7\n"[..],
        &b"plain text payload"[..],
    ] {
        assert_eq!(sniff_image_mime(bad), None);
    }

    // Canonical extension mapping
    assert_eq!(mime_to_extension("image/png"), Some("png"));
    assert_eq!(mime_to_extension("image/jpeg"), Some("jpg"));
    assert_eq!(mime_to_extension("image/webp"), Some("webp"));
    assert_eq!(mime_to_extension("image/gif"), Some("gif"));
    assert_eq!(mime_to_extension("image/svg+xml"), None);
    assert_eq!(mime_to_extension("application/pdf"), None);
    assert_eq!(mime_to_extension(""), None);

    // Valid attachments accepted when declared MIME matches magic bytes
    for (name, mime, ext, bytes) in [
        ("shot.png", "image/png", "png", sample_png_bytes()),
        ("photo.jpg", "image/jpeg", "jpg", sample_jpeg_bytes()),
        ("ui.webp", "image/webp", "webp", sample_webp_bytes()),
        ("old.gif", "image/gif", "gif", sample_gif87a_bytes()),
        ("anim.gif", "image/gif", "gif", sample_gif89a_bytes()),
    ] {
        let validated =
            validate_image_attachment(name, mime, bytes.clone()).expect("valid image must pass");
        assert_eq!(validated.mime_type, mime);
        assert_eq!(validated.extension, ext);
        assert_eq!(validated.bytes, bytes);
        assert_ne!(validated.filename, "");
    }

    // Spoofed MIME & unsupported MIME rejected fail-closed
    assert!(validate_image_attachment("x.jpg", "image/jpeg", sample_png_bytes()).is_err());
    assert!(validate_image_attachment("x.png", "image/png", sample_jpeg_bytes()).is_err());
    assert!(validate_image_attachment("x.png", "image/png", b"hello world".to_vec()).is_err());
    assert!(validate_image_attachment("x.svg", "image/svg+xml", b"<svg></svg>".to_vec()).is_err());
    assert!(validate_image_attachment("x.png", "image/png", b"<svg></svg>".to_vec()).is_err());
    assert!(validate_image_attachment("doc.pdf", "application/pdf", b"%PDF-1.7".to_vec()).is_err());

    // Size bounds: 0 rejected, exact 25 MiB accepted, 25 MiB + 1 byte rejected
    assert!(validate_image_attachment("empty.png", "image/png", Vec::new()).is_err());

    let mut exact_max = sample_png_bytes();
    exact_max.resize(EXPECTED_MAX_ATTACHMENT_BYTES, 0xAB);
    let ok_max = validate_image_attachment("max.png", "image/png", exact_max)
        .expect("exact 25 MiB PNG must be accepted");
    assert_eq!(ok_max.bytes.len(), EXPECTED_MAX_ATTACHMENT_BYTES);

    let mut over_max = sample_png_bytes();
    over_max.resize(EXPECTED_MAX_ATTACHMENT_BYTES + 1, 0xAB);
    assert!(
        validate_image_attachment("over.png", "image/png", over_max).is_err(),
        "25 MiB + 1 byte image must be rejected"
    );
}

#[test]
fn inv_a8_submission_filename_id_and_prompt_context() {
    // Submission boundaries
    for count in 1..=4 {
        assert!(validate_advisor_message_submission("", count).is_ok());
        assert!(validate_advisor_message_submission("   \n\t", count).is_ok());
    }
    for count in 0..=4 {
        assert!(validate_advisor_message_submission("hi", count).is_ok());
    }
    assert!(validate_advisor_message_submission("", 0).is_err());
    assert!(validate_advisor_message_submission("   ", 0).is_err());
    assert!(validate_advisor_message_submission("hi", 5).is_err());
    assert!(validate_advisor_message_submission("", 5).is_err());

    // Filename sanitization
    let cleaned_traversal = sanitize_attachment_filename("../../etc/passwd.png", "png");
    assert_ne!(cleaned_traversal, "");
    assert!(!cleaned_traversal.contains(".."));
    assert!(!cleaned_traversal.contains('/'));
    assert!(!cleaned_traversal.contains('\\'));

    let fallback = sanitize_attachment_filename("   ", "webp");
    assert!(
        Path::new(&fallback)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("webp"))
            && fallback.len() > ".webp".len(),
        "blank filename must fall back with extension, got '{fallback}'"
    );
    assert_eq!(
        sanitize_attachment_filename("mockup-v2.png", "png"),
        "mockup-v2.png"
    );

    // Attachment ID validation
    for bad_id in [
        "",
        "../secret",
        "..",
        "a/b",
        "a\\b",
        "att with space",
        "att.png",
        "att\0null",
    ] {
        assert!(
            validate_attachment_id(bad_id).is_err(),
            "attachment id '{bad_id}' must be rejected"
        );
    }
    assert!(validate_attachment_id("att-0123_abcd").is_ok());
    assert!(validate_attachment_id("att-abcdef012345").is_ok());

    // Prompt context formatting
    assert_eq!(format_attachment_context(&[]), "");

    let ctx = format_attachment_context(&[
        AttachmentPromptMeta {
            filename: "header-bug.png".to_owned(),
            mime_type: "image/png".to_owned(),
            size_bytes: 512,
            abs_path: "/tmp/hub/attachments/repo-a/att-1.png".to_owned(),
        },
        AttachmentPromptMeta {
            filename: "mobile-view.webp".to_owned(),
            mime_type: "image/webp".to_owned(),
            size_bytes: 768,
            abs_path: "/tmp/hub/attachments/repo-a/att-2.webp".to_owned(),
        },
    ]);
    for expected in [
        "header-bug.png",
        "image/png",
        "512",
        "/tmp/hub/attachments/repo-a/att-1.png",
        "mobile-view.webp",
        "image/webp",
        "768",
        "/tmp/hub/attachments/repo-a/att-2.webp",
    ] {
        assert!(
            ctx.contains(expected),
            "formatted attachment context missing '{expected}': {ctx}"
        );
    }
}

// =========================================================================
// INV-A9: End-to-End Hub Storage, Legacy DB Compatibility & HTTP Attachment API
// =========================================================================

#[tokio::test]
async fn inv_a9_hub_attachment_storage_http_api_security_and_legacy_db() {
    const EXPECTED_MAX_BYTES: usize = 25 * 1024 * 1024;
    const LARGE_PNG_BYTES: usize = 16 * 1024 * 1024;
    if !isolated::rerun(
        "pdd_advisor_hub::inv_a9_hub_attachment_storage_http_api_security_and_legacy_db",
    ) {
        return;
    }
    let h = HubHarness::start().await;

    // Register Repo A and Repo B
    let repo_a_val: Value = h
        .client
        .post(h.url("/api/repos"))
        .json(&json!({ "path": h.repo_a }))
        .send()
        .await
        .expect("add repo_a")
        .json()
        .await
        .expect("repo_a json");
    let repo_a_id = repo_a_val["id"].as_str().expect("repo_a id").to_owned();

    let repo_b_val: Value = h
        .client
        .post(h.url("/api/repos"))
        .json(&json!({ "path": h.repo_b }))
        .send()
        .await
        .expect("add repo_b")
        .json()
        .await
        .expect("repo_b json");
    let repo_b_id = repo_b_val["id"].as_str().expect("repo_b id").to_owned();

    // Commit standard .gitignore (for advisor.db* and runs/) + .swarm/advisor.md so
    // repo_a starts with a 100% clean working tree prior to attachment uploads.
    std::fs::write(
        h.repo_a.join(".gitignore"),
        "/.swarm/advisor.db*\n/.swarm/runs/\n",
    )
    .expect("write .gitignore");
    assert!(
        Command::new("git")
            .args(["add", ".gitignore", ".swarm/advisor.md"])
            .current_dir(&h.repo_a)
            .status()
            .expect("git add")
            .success()
    );
    assert!(
        Command::new("git")
            .args(["commit", "-q", "-m", "track advisor memory"])
            .current_dir(&h.repo_a)
            .status()
            .expect("git commit")
            .success()
    );
    let pre_status = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(&h.repo_a)
        .output()
        .expect("git status before");
    assert!(
        pre_status.stdout.is_empty(),
        "repo_a must start clean before attachment uploads"
    );

    // 1. Upload 4 valid images (PNG, JPEG, WebP, GIF) in a single message with text
    let samples = [
        ("screen.png", "image/png", sample_png_bytes()),
        ("photo.jpg", "image/jpeg", sample_jpeg_bytes()),
        ("mock.webp", "image/webp", sample_webp_bytes()),
        ("flow.gif", "image/gif", sample_gif89a_bytes()),
    ];
    let payload_attachments: Vec<Value> = samples
        .iter()
        .map(|(name, mime, bytes)| {
            json!({
                "filename": name,
                "mime_type": mime,
                "data_base64": ref_base64_encode(bytes),
            })
        })
        .collect();

    let send_resp = h
        .client
        .post(h.url(&format!("/api/repos/{repo_a_id}/advisor/message")))
        .json(&json!({
            "text": "Review these 4 mockups",
            "attachments": payload_attachments,
        }))
        .send()
        .await
        .expect("post 4 attachments");
    assert_eq!(send_resp.status(), 200);
    let sent_msg: Value = send_resp.json().await.expect("sent msg json");
    let sent_atts = sent_msg["attachments"]
        .as_array()
        .expect("response message must include attachments array");
    assert_eq!(sent_atts.len(), 4);

    let mut uploaded_ids = Vec::new();
    for (idx, (expected_name, expected_mime, expected_bytes)) in samples.iter().enumerate() {
        let att = &sent_atts[idx];
        let id = att["id"].as_str().expect("attachment id").to_owned();
        assert!(
            validate_attachment_id(&id).is_ok(),
            "generated attachment id '{id}' must satisfy validate_attachment_id"
        );
        assert_eq!(att["filename"].as_str(), Some(*expected_name));
        assert_eq!(att["mime_type"].as_str(), Some(*expected_mime));
        assert_eq!(
            att["size_bytes"].as_u64(),
            Some(u64::try_from(expected_bytes.len()).expect("usize->u64"))
        );
        let expected_url = format!("/api/repos/{repo_a_id}/advisor/attachments/{id}");
        assert_eq!(att["url"].as_str(), Some(expected_url.as_str()));

        // Verify GET /api/repos/{repo_id}/advisor/attachments/{id}
        let get_resp = h
            .client
            .get(h.url(&expected_url))
            .send()
            .await
            .expect("GET attachment");
        assert_eq!(get_resp.status(), 200);
        assert_eq!(
            get_resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some(*expected_mime)
        );
        assert_eq!(
            get_resp
                .headers()
                .get("x-content-type-options")
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
        let cache_ctl = get_resp
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok())
            .expect("Cache-Control header must be set");
        for directive in ["private", "max-age=31536000", "immutable"] {
            assert!(
                cache_ctl.contains(directive),
                "Cache-Control '{cache_ctl}' must contain '{directive}'"
            );
        }
        let body_bytes = get_resp.bytes().await.expect("attachment bytes");
        assert_eq!(body_bytes.as_ref(), expected_bytes.as_slice());

        // Direct Hub API verification
        let (direct_mime, direct_bytes) = h
            .hub
            .read_advisor_attachment(&repo_a_id, &id)
            .expect("direct read_advisor_attachment");
        assert_eq!(direct_mime, *expected_mime);
        assert_eq!(direct_bytes, *expected_bytes);

        uploaded_ids.push(id);
    }

    wait_advisor_idle(&h, &repo_a_id).await;

    // 2. Verify GET /api/repos/{repo_id}/state carries attachments
    let state_val: Value = h
        .client
        .get(h.url(&format!("/api/repos/{repo_a_id}/state")))
        .send()
        .await
        .expect("GET state")
        .json()
        .await
        .expect("state json");
    let state_msgs = state_val["messages"].as_array().expect("messages array");
    let matching_msg = state_msgs
        .iter()
        .find(|m| m["content"].as_str() == Some("Review these 4 mockups"))
        .expect("uploaded message must appear in RepoSnapshot");
    assert_eq!(
        matching_msg["attachments"].as_array().map(Vec::len),
        Some(4)
    );

    // 3. Image-only upload with empty `text: ""`
    let empty_text_resp = h
        .client
        .post(h.url(&format!("/api/repos/{repo_a_id}/advisor/message")))
        .json(&json!({
            "text": "",
            "attachments": [{
                "filename": "only-empty-text.png",
                "mime_type": "image/png",
                "data_base64": ref_base64_encode(&sample_png_bytes()),
            }]
        }))
        .send()
        .await
        .expect("post image-only empty text");
    assert_eq!(empty_text_resp.status(), 200);
    wait_advisor_idle(&h, &repo_a_id).await;

    // 4. Image-only upload with omitted `text` field
    let omitted_text_resp = h
        .client
        .post(h.url(&format!("/api/repos/{repo_a_id}/advisor/message")))
        .json(&json!({
            "attachments": [{
                "filename": "only-omitted-text.png",
                "mime_type": "image/png",
                "data_base64": ref_base64_encode(&sample_png_bytes()),
            }]
        }))
        .send()
        .await
        .expect("post image-only omitted text");
    assert_eq!(omitted_text_resp.status(), 200);
    wait_advisor_idle(&h, &repo_a_id).await;

    // 5. Direct Hub Rust API `send_advisor_message_with_attachments`
    let direct_msg = h
        .hub
        .send_advisor_message_with_attachments(
            &repo_a_id,
            "Direct Rust upload",
            vec![IncomingAttachment {
                filename: "direct.png".to_owned(),
                mime_type: "image/png".to_owned(),
                data_base64: ref_base64_encode(&sample_png_bytes()),
            }],
        )
        .expect("direct send_advisor_message_with_attachments");
    assert_eq!(direct_msg.attachments.len(), 1);
    wait_advisor_idle(&h, &repo_a_id).await;

    // 6. Persistence across a fresh `AdvisorStore::open(&repo_dir)`
    let reopened = AdvisorStore::open(&h.repo_a).expect("reopen AdvisorStore");
    let persisted_msgs = reopened.list_messages(50).expect("list persisted messages");
    let persisted_four = persisted_msgs
        .iter()
        .find(|m| m.content == "Review these 4 mockups")
        .expect("persisted message with 4 attachments must survive reopen");
    assert_eq!(persisted_four.attachments.len(), 4);
    assert_eq!(persisted_four.attachments[0].id, uploaded_ids[0]);
    assert_eq!(
        persisted_four.attachments[0].url,
        format!(
            "/api/repos/{repo_a_id}/advisor/attachments/{}",
            uploaded_ids[0]
        )
    );

    // 7. Backwards-compatible opening on a legacy `advisor.db` WITHOUT `chat_attachments` table
    let legacy_tmp = TempDir::new().expect("legacy tempdir");
    let legacy_swarm_dir = legacy_tmp.path().join(".swarm");
    std::fs::create_dir_all(&legacy_swarm_dir).expect("mkdir legacy .swarm");
    {
        let conn = Connection::open(legacy_swarm_dir.join("advisor.db")).expect("open legacy db");
        conn.execute_batch(
            "CREATE TABLE advisor_state (
                 id INTEGER PRIMARY KEY CHECK (id = 1),
                 session_id TEXT,
                 model TEXT NOT NULL DEFAULT 'neon',
                 updated_at_utc TEXT NOT NULL
             );
             CREATE TABLE chat_messages (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 role TEXT NOT NULL,
                 content TEXT NOT NULL,
                 card_type TEXT,
                 card_id TEXT,
                 created_at_utc TEXT NOT NULL
             );
             CREATE TABLE interview_cards (
                 id TEXT PRIMARY KEY,
                 title TEXT NOT NULL,
                 questions_json TEXT NOT NULL,
                 status TEXT NOT NULL,
                 answers_json TEXT NOT NULL DEFAULT '[]',
                 created_at_utc TEXT NOT NULL
             );
             CREATE TABLE brief_proposals (
                 id TEXT PRIMARY KEY,
                 title TEXT NOT NULL,
                 goal TEXT NOT NULL,
                 locked_decisions_json TEXT NOT NULL DEFAULT '[]',
                 proof_tier TEXT NOT NULL,
                 status TEXT NOT NULL,
                 launched_run_id TEXT,
                 created_at_utc TEXT NOT NULL
             );
             CREATE TABLE run_records (
                 run_id TEXT PRIMARY KEY,
                 title TEXT NOT NULL,
                 goal TEXT NOT NULL,
                 run_dir TEXT NOT NULL,
                 proof_tier TEXT NOT NULL,
                 status TEXT NOT NULL,
                 started_at_utc TEXT NOT NULL,
                 finished_at_utc TEXT,
                 summary TEXT NOT NULL DEFAULT ''
             );
             INSERT INTO advisor_state (id, session_id, model, updated_at_utc)
             VALUES (1, NULL, 'neon', '2026-01-01T00:00:00Z');
             INSERT INTO chat_messages (role, content, card_type, card_id, created_at_utc)
             VALUES ('user', 'Legacy message before attachments', NULL, NULL, '2026-01-01T00:00:01Z');",
        )
        .expect("seed legacy schema");
    }
    let legacy_store = AdvisorStore::open(legacy_tmp.path()).expect("open legacy AdvisorStore");
    let legacy_msgs = legacy_store.list_messages(50).expect("list legacy msgs");
    assert_eq!(legacy_msgs.len(), 1);
    assert_eq!(legacy_msgs[0].content, "Legacy message before attachments");
    assert_eq!(legacy_msgs[0].attachments.len(), 0);

    // 8. Security & error paths: cross-repo 404, unknown 404, traversal/invalid IDs 404
    let first_id = &uploaded_ids[0];
    let cross_repo = h
        .client
        .get(h.url(&format!(
            "/api/repos/{repo_b_id}/advisor/attachments/{first_id}"
        )))
        .send()
        .await
        .expect("cross-repo GET");
    assert_eq!(cross_repo.status(), 404);
    assert!(matches!(
        h.hub.read_advisor_attachment(&repo_b_id, first_id),
        Err(HubError::AttachmentNotFound(_))
    ));

    let unknown_resp = h
        .client
        .get(h.url(&format!(
            "/api/repos/{repo_a_id}/advisor/attachments/att-doesnotexist"
        )))
        .send()
        .await
        .expect("unknown GET");
    assert_eq!(unknown_resp.status(), 404);

    for bad_path_seg in ["..%2Fsecret", "att.png", "att%20space"] {
        let resp = h
            .client
            .get(h.url(&format!(
                "/api/repos/{repo_a_id}/advisor/attachments/{bad_path_seg}"
            )))
            .send()
            .await
            .expect("bad id GET");
        assert_eq!(
            resp.status(),
            404,
            "invalid/traversal attachment segment '{bad_path_seg}' must return 404"
        );
    }
    assert!(matches!(
        h.hub.read_advisor_attachment(&repo_a_id, "../secret"),
        Err(HubError::AttachmentNotFound(_))
    ));
    assert!(matches!(
        h.hub.read_advisor_attachment(&repo_a_id, ".."),
        Err(HubError::AttachmentNotFound(_))
    ));

    // Validation 400 paths
    let bad_requests: Vec<(&str, Value)> = vec![
        (
            "spoofed PNG as JPEG",
            json!({
                "text": "spoof",
                "attachments": [{
                    "filename": "fake.jpg",
                    "mime_type": "image/jpeg",
                    "data_base64": ref_base64_encode(&sample_png_bytes()),
                }]
            }),
        ),
        (
            "plain text declared as PNG",
            json!({
                "text": "spoof",
                "attachments": [{
                    "filename": "fake.png",
                    "mime_type": "image/png",
                    "data_base64": ref_base64_encode(b"not an image"),
                }]
            }),
        ),
        (
            "unsupported SVG",
            json!({
                "text": "svg",
                "attachments": [{
                    "filename": "icon.svg",
                    "mime_type": "image/svg+xml",
                    "data_base64": ref_base64_encode(b"<svg></svg>"),
                }]
            }),
        ),
        (
            "unsupported PDF",
            json!({
                "text": "pdf",
                "attachments": [{
                    "filename": "doc.pdf",
                    "mime_type": "application/pdf",
                    "data_base64": ref_base64_encode(b"%PDF-1.7"),
                }]
            }),
        ),
        (
            "invalid base64",
            json!({
                "text": "bad b64",
                "attachments": [{
                    "filename": "broken.png",
                    "mime_type": "image/png",
                    "data_base64": "!!!!not-base64!!!!",
                }]
            }),
        ),
        (
            "more than 4 attachments",
            json!({
                "text": "too many",
                "attachments": (0..5).map(|i| json!({
                    "filename": format!("img-{i}.png"),
                    "mime_type": "image/png",
                    "data_base64": ref_base64_encode(&sample_png_bytes()),
                })).collect::<Vec<_>>()
            }),
        ),
        (
            "empty text and zero attachments",
            json!({ "text": "   ", "attachments": [] }),
        ),
        ("empty object", json!({})),
    ];

    for (label, body) in bad_requests {
        let resp = h
            .client
            .post(h.url(&format!("/api/repos/{repo_a_id}/advisor/message")))
            .json(&body)
            .send()
            .await
            .expect("send bad request");
        assert_eq!(
            resp.status(),
            400,
            "invalid upload case '{label}' must return 400 Bad Request"
        );
    }

    // > 25 MiB image returns 400 Bad Request (explicitly NOT 413 Payload Too Large)
    let mut oversized = sample_png_bytes();
    oversized.resize(EXPECTED_MAX_BYTES + 1, 0x55);
    let oversized_resp = h
        .client
        .post(h.url(&format!("/api/repos/{repo_a_id}/advisor/message")))
        .json(&json!({
            "text": "too large",
            "attachments": [{
                "filename": "huge.png",
                "mime_type": "image/png",
                "data_base64": ref_base64_encode(&oversized),
            }]
        }))
        .send()
        .await
        .expect("send oversized image");
    assert_ne!(
        oversized_resp.status(),
        413,
        "25 MiB + 1 byte image must reach domain validation, not fail with 413 Payload Too Large"
    );
    assert_eq!(
        oversized_resp.status(),
        400,
        "image larger than 25 MiB must return 400 Bad Request"
    );
    drop(oversized);

    // Raised route body limit (150 MiB scoped strictly to /advisor/message):
    // 3 valid 16 MiB PNGs -> ~64 MiB base64 JSON body (strictly > old 60 MiB limit, < 150 MiB)
    let mut large_png = sample_png_bytes();
    large_png.resize(LARGE_PNG_BYTES, 0x42);
    let large_png_b64 = ref_base64_encode(&large_png);
    drop(large_png);

    let multi_large_payload = serde_json::to_vec(&json!({
        "text": "Three 16 MiB screenshots",
        "attachments": [
            { "filename": "big-1.png", "mime_type": "image/png", "data_base64": &large_png_b64 },
            { "filename": "big-2.png", "mime_type": "image/png", "data_base64": &large_png_b64 },
            { "filename": "big-3.png", "mime_type": "image/png", "data_base64": &large_png_b64 },
        ]
    }))
    .expect("serialize 3x16MiB payload");
    drop(large_png_b64);
    assert!(
        multi_large_payload.len() > 60 * 1024 * 1024
            && multi_large_payload.len() < 150 * 1024 * 1024,
        "multi-attachment JSON body ({} bytes) must exceed old 60 MiB limit and fit under 150 MiB",
        multi_large_payload.len()
    );

    let multi_large_resp = h
        .client
        .post(h.url(&format!("/api/repos/{repo_a_id}/advisor/message")))
        .header("content-type", "application/json")
        .body(multi_large_payload)
        .send()
        .await
        .expect("send 3x16MiB attachments");
    assert_eq!(
        multi_large_resp.status(),
        200,
        "valid 3x16 MiB PNG upload (>60 MiB JSON, <150 MiB route limit) must return 200 OK"
    );
    let multi_large_msg: Value = multi_large_resp.json().await.expect("multi-large msg json");
    let multi_large_atts = multi_large_msg["attachments"]
        .as_array()
        .expect("multi-large response must include attachments array");
    assert_eq!(multi_large_atts.len(), 3);
    for (idx, att) in multi_large_atts.iter().enumerate() {
        assert_eq!(
            att["filename"].as_str(),
            Some(format!("big-{}.png", idx + 1).as_str())
        );
        assert_eq!(att["mime_type"].as_str(), Some("image/png"));
        assert_eq!(
            att["size_bytes"].as_u64(),
            Some(u64::try_from(LARGE_PNG_BYTES).expect("usize->u64"))
        );
    }
    wait_advisor_idle(&h, &repo_a_id).await;

    // Route-scoping proof: another route (POST /api/repos) keeps Axum's default 2 MiB limit (413)
    let over_default_body = serde_json::to_vec(&json!({
        "path": "a".repeat(2 * 1024 * 1024 + 4096)
    }))
    .expect("serialize >2 MiB /api/repos payload");
    let scoped_limit_resp = h
        .client
        .post(h.url("/api/repos"))
        .header("content-type", "application/json")
        .body(over_default_body)
        .send()
        .await
        .expect("send >2 MiB body to /api/repos");
    assert_eq!(
        scoped_limit_resp.status(),
        413,
        "POST /api/repos with >2 MiB body must still return 413 Payload Too Large (150 MiB limit stays scoped strictly to /advisor/message)"
    );

    // 9. Storage isolation: files strictly under `<hub_home>/attachments/<repo_id>/`
    // and ZERO untracked files inside the registered git repository.
    let expected_att_dir = h.hub_home.join("attachments").join(&repo_a_id);
    assert!(
        expected_att_dir.is_dir(),
        "attachments must be stored under {}",
        expected_att_dir.display()
    );
    let stored_files: Vec<PathBuf> = std::fs::read_dir(&expected_att_dir)
        .expect("read attachment dir")
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .collect();
    assert!(
        stored_files.len() >= 10,
        "expected >= 10 persisted attachment files under hub_home, found {}",
        stored_files.len()
    );
    assert!(
        !h.repo_a.join(".swarm/attachments").exists(),
        "attachments must NEVER be written inside the registered git repo"
    );

    let git_status = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(&h.repo_a)
        .output()
        .expect("git status after");
    assert!(
        git_status.stdout.is_empty(),
        "registered git repo working tree must remain 100% clean; got: {}",
        String::from_utf8_lossy(&git_status.stdout)
    );
}

// =========================================================================
// INV-A10: Driver Multimodal Delivery Proof
// =========================================================================

#[tokio::test]
async fn inv_a10_driver_multimodal_delivery() {
    if !isolated::rerun("pdd_advisor_hub::inv_a10_driver_multimodal_delivery") {
        return;
    }
    let h = HubHarness::start().await;
    let repo_a_val: Value = h
        .client
        .post(h.url("/api/repos"))
        .json(&json!({ "path": h.repo_a }))
        .send()
        .await
        .expect("add repo_a")
        .json()
        .await
        .expect("repo_a json");
    let repo_a_id = repo_a_val["id"].as_str().expect("repo_a id").to_owned();

    // 1. End-to-end Hub -> TurnExecutor TurnAttachment propagation
    let png = sample_png_bytes();
    let resp = h
        .client
        .post(h.url(&format!("/api/repos/{repo_a_id}/advisor/message")))
        .json(&json!({
            "text": "Inspect this layout screenshot",
            "attachments": [{
                "filename": "layout.png",
                "mime_type": "image/png",
                "data_base64": ref_base64_encode(&png),
            }]
        }))
        .send()
        .await
        .expect("send image msg");
    assert_eq!(resp.status(), 200);
    wait_advisor_idle(&h, &repo_a_id).await;

    let turns = h.executor.recorded();
    let img_turn = turns
        .iter()
        .find(|t| t.member == "advisor")
        .expect("advisor turn recorded");
    assert_eq!(img_turn.attachments.len(), 1);
    let delivered = &img_turn.attachments[0];
    assert_eq!(delivered.filename, "layout.png");
    assert_eq!(delivered.mime_type, "image/png");
    assert_eq!(delivered.size_bytes, png.len());
    assert!(
        delivered.path.is_file(),
        "delivered TurnAttachment path must exist on disk: {}",
        delivered.path.display()
    );
    assert!(
        delivered
            .path
            .starts_with(h.hub_home.join("attachments").join(&repo_a_id)),
        "delivered TurnAttachment path must live under hub_home/attachments/<repo_id>"
    );
    assert_eq!(
        std::fs::read(&delivered.path).expect("read delivered file"),
        png
    );

    // Text-only message delivers zero attachments
    let text_resp = h
        .client
        .post(h.url(&format!("/api/repos/{repo_a_id}/advisor/message")))
        .json(&json!({ "text": "Plain text follow-up" }))
        .send()
        .await
        .expect("send plain text");
    assert_eq!(text_resp.status(), 200);
    wait_advisor_idle(&h, &repo_a_id).await;

    let turns_after = h.executor.recorded();
    let second_turn = turns_after
        .iter()
        .filter(|t| t.member == "advisor")
        .nth(1)
        .expect("second advisor turn recorded");
    assert_eq!(second_turn.attachments.len(), 0);

    // 2. ACP image capability detection
    assert!(parse_acp_image_capability(&json!({
        "result": {
            "agentCapabilities": {
                "promptCapabilities": { "image": true }
            }
        }
    })));
    assert!(!parse_acp_image_capability(&json!({
        "result": {
            "agentCapabilities": {
                "promptCapabilities": { "image": false }
            }
        }
    })));
    assert!(!parse_acp_image_capability(&json!({
        "result": { "agentCapabilities": { "promptCapabilities": {} } }
    })));
    assert!(!parse_acp_image_capability(&json!({ "result": {} })));
    assert!(!parse_acp_image_capability(&json!({})));

    // 3. ACP prompt blocks construction with a real temp PNG file
    let tmp = TempDir::new().expect("driver tempdir");
    let png_path = tmp.path().join("ui-bug.png");
    std::fs::write(&png_path, &png).expect("write temp png");
    let turn_att = TurnAttachment {
        filename: "ui-bug.png".to_owned(),
        mime_type: "image/png".to_owned(),
        path: png_path.clone(),
        size_bytes: png.len(),
    };
    let png_path_str = png_path.to_string_lossy().into_owned();
    let expected_b64 = ref_base64_encode(&png);

    // image_capable == true: text block with metadata + image block with exact base64
    let blocks_cap =
        build_acp_prompt_blocks("Please inspect", std::slice::from_ref(&turn_att), true)
            .expect("build blocks image_capable=true");
    let text_block = blocks_cap
        .iter()
        .find(|b| b["type"].as_str() == Some("text"))
        .expect("must emit text block");
    let text_body = text_block["text"].as_str().expect("text string");
    for needle in ["Please inspect", "ui-bug.png", "image/png", &png_path_str] {
        assert!(
            text_body.contains(needle),
            "ACP text block missing '{needle}': {text_body}"
        );
    }
    let img_block = blocks_cap
        .iter()
        .find(|b| b["type"].as_str() == Some("image"))
        .expect("must emit image block when image_capable=true");
    assert_eq!(img_block["mimeType"].as_str(), Some("image/png"));
    assert_eq!(img_block["data"].as_str(), Some(expected_b64.as_str()));

    // image_capable == false: ONLY text block with disk path metadata, NO image block
    let blocks_fallback =
        build_acp_prompt_blocks("Please inspect", std::slice::from_ref(&turn_att), false)
            .expect("build blocks image_capable=false");
    assert_eq!(blocks_fallback.len(), 1);
    assert_eq!(blocks_fallback[0]["type"].as_str(), Some("text"));
    assert!(
        blocks_fallback
            .iter()
            .all(|b| b["type"].as_str() != Some("image")),
        "must NOT emit image blocks when image_capable=false"
    );
    let fallback_text = blocks_fallback[0]["text"].as_str().expect("fallback text");
    for needle in ["Please inspect", "ui-bug.png", "image/png", &png_path_str] {
        assert!(
            fallback_text.contains(needle),
            "ACP fallback text block missing '{needle}': {fallback_text}"
        );
    }

    // Empty attachments -> single plain text block
    let blocks_empty =
        build_acp_prompt_blocks("Plain prompt", &[], true).expect("build blocks empty");
    assert_eq!(
        blocks_empty,
        vec![json!({ "type": "text", "text": "Plain prompt" })]
    );

    // 4. Claude CLI prompt composition
    assert_eq!(compose_claude_user_prompt("Just text", &[]), "Just text");
    let claude_with_att =
        compose_claude_user_prompt("Please inspect", std::slice::from_ref(&turn_att));
    for needle in [
        "Please inspect",
        "ui-bug.png",
        "image/png",
        &png_path_str,
        &png.len().to_string(),
    ] {
        assert!(
            claude_with_att.contains(needle),
            "Claude prompt missing '{needle}': {claude_with_att}"
        );
    }
    let claude_img_only = compose_claude_user_prompt("", std::slice::from_ref(&turn_att));
    assert!(claude_img_only.contains("ui-bug.png"));
    assert!(claude_img_only.contains(&png_path_str));
}

// =========================================================================
// INV-A11: Hub Restart Reconciliation, Graceful Shutdown & 1-Click Resume
// =========================================================================

struct ResumeAwareExecutor {
    seen_resume_prompt: Arc<Mutex<bool>>,
}

impl TurnExecutor for ResumeAwareExecutor {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        let flag = Arc::clone(&self.seen_resume_prompt);
        Box::pin(async move {
            if req.user_message.contains("RESUMED SWARM RUN") {
                *flag.lock().expect("lock") = true;
                let client = reqwest::Client::new();
                let resp = call_mcp(
                    &client,
                    &req.mcp_url,
                    &req.mcp_token,
                    "post_message",
                    json!({
                        "channel": "main",
                        "text": "[done] Resumed cleanly from persisted board."
                    }),
                )
                .await;
                assert_eq!(resp.pointer("/result/isError"), Some(&json!(false)));
            }
            Ok(TurnOutcome {
                session_id: Some("resume-sess-1".to_owned()),
                final_text: "resumed".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

#[tokio::test]
async fn inv_a11_interrupted_run_reconciles_on_restart_and_resumes_cleanly() {
    let tmp = TempDir::new().expect("tempdir");
    let hub_home = tmp.path().join("hub");
    let repo_dir = tmp.path().join("durable-repo");
    std::fs::create_dir_all(&repo_dir).expect("mkdir");
    init_temp_git_repo(&repo_dir);

    // 1. Open Hub #1, launch a swarm, then simulate graceful shutdown (marking run `interrupted`).
    let (repo_id, run_id) = {
        let executor = Arc::new(ResumeAwareExecutor {
            seen_resume_prompt: Arc::new(Mutex::new(false)),
        });
        let hub = Arc::new(
            SwarmHub::open(crate::with_saved_models(hub_home.clone()), executor)
                .expect("open hub1"),
        );
        let reg = hub.register_repo(&repo_dir).expect("register");
        let brief = hub
            .create_brief_proposal(
                &reg.id,
                "Durable Task",
                "Survive daemon restarts cleanly.",
                &[],
                ProofTier::Contract,
            )
            .expect("brief");
        let rec = hub
            .launch_brief(&reg.id, &brief.id, None, None, None)
            .expect("launch");
        // Simulate SIGTERM shutdown while the swarm is still active.
        hub.shutdown_all_swarms();
        tokio::time::sleep(Duration::from_millis(80)).await;
        let (_, store) = hub.open_store(&reg.id).expect("store");
        let persisted = store
            .list_run_records()
            .expect("runs")
            .into_iter()
            .find(|r| r.run_id == rec.run_id)
            .expect("persisted run");
        assert_eq!(
            persisted.status, "interrupted",
            "shutdown_all_swarms must mark active runs as interrupted"
        );
        // Also simulate an unclean crash (force status back to `running` on disk before Hub #2 boots).
        let mut crashed = persisted;
        crashed.status = "running".to_owned();
        crashed.finished_at_utc = None;
        crashed.summary.clear();
        store.upsert_run_record(&crashed).expect("simulate crash");
        (reg.id, rec.run_id)
    };

    // 2. Open Hub #2 over the same hub_home: startup reconciliation must mark it `interrupted`,
    //    surface it in `needs_you` on `/api/board`, and allow 1-click resume via HTTP.
    let seen_resume = Arc::new(Mutex::new(false));
    let exec2 = Arc::new(ResumeAwareExecutor {
        seen_resume_prompt: Arc::clone(&seen_resume),
    });
    let hub2 =
        Arc::new(SwarmHub::open(crate::with_saved_models(hub_home), exec2).expect("open hub2"));

    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    hub2.set_base_url(format!("http://{addr}"));
    let app = build_hub_router(Arc::clone(&hub2));
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = reqwest::Client::new();
    let att = hub2.repo_attention(&repo_id);
    assert_eq!(att.stage, "interrupted");
    assert_eq!(att.interrupted_run_id.as_deref(), Some(run_id.as_str()));

    let board: Value = client
        .get(format!("http://{addr}/api/board"))
        .send()
        .await
        .expect("board")
        .json()
        .await
        .expect("json");
    let cards = board["cards"].as_array().expect("cards");
    assert!(
        cards.iter().any(|c| c["id"] == run_id
            && c["column"] == "needs_you"
            && c["kind"] == "interrupted_run"),
        "interrupted run must surface in Kanban `needs_you`: {cards:?}"
    );

    // 3. Trigger 1-click resume over HTTP and verify coordinator receives RESUMED prompt & completes.
    let resume_resp = client
        .post(format!(
            "http://{addr}/api/repos/{repo_id}/runs/{run_id}/resume"
        ))
        .send()
        .await
        .expect("resume");
    assert_eq!(resume_resp.status(), 200);

    wait_until(Duration::from_secs(10), || {
        let hub_ref = Arc::clone(&hub2);
        let rid = repo_id.clone();
        let run = run_id.clone();
        async move {
            let Ok((_, store)) = hub_ref.open_store(&rid) else {
                return false;
            };
            store
                .list_run_records()
                .ok()
                .and_then(|v| v.into_iter().find(|r| r.run_id == run))
                .is_some_and(|r| r.status == "completed")
        }
    })
    .await;

    assert!(
        *seen_resume.lock().expect("lock"),
        "resumed coordinator must receive the RESUMED SWARM RUN briefing"
    );
    server.abort();
}

// =========================================================================
// INV-T1-1, INV-T1-2, INV-T1-3: Hub Run Proxy Screenshot & WebSocket Contract
// =========================================================================

fn launch_hub_run_for_t1(h: &HubHarness) -> (String, String) {
    let reg = h.hub.register_repo(&h.repo_a).expect("register repo_a");
    let brief = h
        .hub
        .create_brief_proposal(
            &reg.id,
            "T1 Proxy Contract",
            "Verify Hub run proxy screenshot serving and WebSocket upgrades.",
            &[],
            ProofTier::Contract,
        )
        .expect("create brief");
    let run = h
        .hub
        .launch_brief(&reg.id, &brief.id, None, None, None)
        .expect("launch brief");
    (reg.id, run.run_id)
}

async fn ws_connect_path(addr: SocketAddr, path: &str) -> tokio::net::TcpStream {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut stream = tokio::net::TcpStream::connect(addr)
        .await
        .expect("tcp connect");
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .await
        .expect("write ws handshake");

    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        let n = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut byte))
            .await
            .expect("ws handshake timeout")
            .expect("read ws handshake");
        assert!(n > 0, "connection closed during ws handshake");
        head.push(byte[0]);
    }
    let head_str = String::from_utf8_lossy(&head);
    assert!(
        head_str.starts_with("HTTP/1.1 101"),
        "expected 101 Switching Protocols for {path}, got: {head_str}"
    );
    let head_lower = head_str.to_ascii_lowercase();
    assert!(
        head_lower.contains("upgrade: websocket"),
        "101 response missing 'Upgrade: websocket': {head_str}"
    );
    assert!(
        head_str.contains("s3pPLMBiTxaQ9kYGzzhZRbK+xOo="),
        "101 response missing RFC 6455 Sec-WebSocket-Accept digest: {head_str}"
    );
    stream
}

async fn ws_read_next_json(stream: &mut tokio::net::TcpStream) -> Value {
    use tokio::io::AsyncReadExt;

    loop {
        let mut hdr = [0u8; 2];
        stream.read_exact(&mut hdr).await.expect("ws frame header");
        let opcode = hdr[0] & 0x0f;
        let mut len = u64::from(hdr[1] & 0x7f);
        if len == 126 {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext).await.expect("ws len16");
            len = u64::from(u16::from_be_bytes(ext));
        } else if len == 127 {
            let mut ext = [0u8; 8];
            stream.read_exact(&mut ext).await.expect("ws len64");
            len = u64::from_be_bytes(ext);
        }
        let mut payload = vec![0u8; usize::try_from(len).expect("ws frame len fits usize")];
        stream
            .read_exact(&mut payload)
            .await
            .expect("ws frame payload");
        assert_ne!(opcode, 0x8, "server closed websocket unexpectedly");
        if opcode == 0x1 {
            return serde_json::from_slice(&payload).expect("ws text frame must be valid JSON");
        }
    }
}

async fn ws_expect_post_created(stream: &mut tokio::net::TcpStream, expected_text: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let ev = ws_read_next_json(stream).await;
            if ev["type"].as_str() == Some("post_created")
                && ev["post"]["text"].as_str() == Some(expected_text)
            {
                return ev;
            }
        }
    })
    .await
    .expect("timed out waiting for expected post_created event on proxied /ws")
}

#[tokio::test]
async fn inv_t1_1_hub_proxy_screenshot_serves_200_headers_and_exact_bytes() {
    use swarm_runner::core::types::MemberName;

    let h = HubHarness::start().await;
    let (repo_id, run_id) = launch_hub_run_for_t1(&h);
    let broker = h
        .hub
        .resolve_run_broker(&repo_id, &run_id)
        .expect("resolve run broker");

    let shots_dir = TempDir::new().expect("shots tempdir");
    let mut png_bytes = sample_png_bytes();
    png_bytes.extend_from_slice(b"PNG-PAYLOAD-ALPHA-01");
    let mut jpg_bytes = sample_jpeg_bytes();
    jpg_bytes.extend_from_slice(b"JPG-PAYLOAD-BETA-02");
    let mut webp_bytes = sample_webp_bytes();
    webp_bytes.extend_from_slice(b"WEBP-PAYLOAD-GAMMA-03");
    let mut gif_bytes = sample_gif89a_bytes();
    gif_bytes.extend_from_slice(b"GIF-PAYLOAD-DELTA-04");
    let mut second_png_bytes = sample_png_bytes();
    second_png_bytes.extend_from_slice(b"SECOND-POST-PNG-OMEGA-99");

    let png_path = shots_dir.path().join("shot-0.png");
    let jpg_path = shots_dir.path().join("shot-1.jpg");
    let webp_path = shots_dir.path().join("shot-2.webp");
    let gif_path = shots_dir.path().join("shot-3.gif");
    let second_png_path = shots_dir.path().join("shot-second.png");

    std::fs::write(&png_path, &png_bytes).expect("write png");
    std::fs::write(&jpg_path, &jpg_bytes).expect("write jpg");
    std::fs::write(&webp_path, &webp_bytes).expect("write webp");
    std::fs::write(&gif_path, &gif_bytes).expect("write gif");
    std::fs::write(&second_png_path, &second_png_bytes).expect("write second png");

    let post1_text = format!(
        "Visual QA captures:\n\
         Screenshot: {} | Desktop PNG view\n\
         Screenshot: {} | Mobile JPEG view\n\
         Screenshot: {} | Compact WebP view\n\
         Screenshot: {} | Animated GIF flow",
        png_path.display(),
        jpg_path.display(),
        webp_path.display(),
        gif_path.display()
    );
    let post1 = broker
        .post_message(&MemberName::coordinator(), None, &post1_text)
        .expect("post multi-screenshot board message");
    assert_eq!(
        post1.signals.screenshots.len(),
        4,
        "all 4 Screenshot flags must be parsed"
    );

    let post2_text = format!(
        "Follow-up capture:\nScreenshot: {} | Second post PNG",
        second_png_path.display()
    );
    let post2 = broker
        .post_message(&MemberName::coordinator(), None, &post2_text)
        .expect("post second screenshot board message");
    assert_ne!(post1.seq, post2.seq);

    let seq1 = post1.seq.as_u64();
    let seq2 = post2.seq.as_u64();

    let expected_cases: &[(u64, usize, &str, &[u8])] = &[
        (seq1, 0, "image/png", &png_bytes),
        (seq1, 1, "image/jpeg", &jpg_bytes),
        (seq1, 2, "image/webp", &webp_bytes),
        (seq1, 3, "image/gif", &gif_bytes),
        (seq2, 0, "image/png", &second_png_bytes),
    ];

    for &(seq, idx, expected_mime, expected_bytes) in expected_cases {
        let url = h.url(&format!(
            "/runs/{repo_id}/{run_id}/api/screenshot/{seq}/{idx}"
        ));
        let resp = h
            .client
            .get(&url)
            .send()
            .await
            .expect("GET proxied screenshot");
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = resp.bytes().await.expect("screenshot body bytes");
        assert_eq!(
            status,
            reqwest::StatusCode::OK,
            "GET {url} must return 200 OK (never 500 path param error); got {status}: {}",
            String::from_utf8_lossy(&body)
        );
        assert_eq!(
            headers.get("content-type").and_then(|v| v.to_str().ok()),
            Some(expected_mime),
            "Content-Type mismatch for seq={seq} idx={idx}"
        );
        assert_eq!(
            headers
                .get("x-content-type-options")
                .and_then(|v| v.to_str().ok()),
            Some("nosniff"),
            "X-Content-Type-Options must be 'nosniff' for seq={seq} idx={idx}"
        );
        assert_eq!(
            headers.get("cache-control").and_then(|v| v.to_str().ok()),
            Some("private, max-age=3600"),
            "Cache-Control must be 'private, max-age=3600' for seq={seq} idx={idx}"
        );
        assert_eq!(
            body.as_ref(),
            expected_bytes,
            "proxied screenshot bytes must match disk byte-for-byte for seq={seq} idx={idx}"
        );
    }

    let _ = h.hub.stop_active_swarm(&repo_id);
}

#[tokio::test]
async fn inv_t1_2_hub_proxy_screenshot_invalid_or_missing_returns_404_fail_closed() {
    use swarm_runner::core::types::MemberName;

    let h = HubHarness::start().await;
    let (repo_id, run_id) = launch_hub_run_for_t1(&h);
    let broker = h
        .hub
        .resolve_run_broker(&repo_id, &run_id)
        .expect("resolve run broker");

    let shots_dir = TempDir::new().expect("shots tempdir");
    let valid_png = shots_dir.path().join("valid.png");
    let deleted_png = shots_dir.path().join("deleted.png");
    let non_image = shots_dir.path().join("notes.txt");

    std::fs::write(&valid_png, sample_png_bytes()).expect("write valid png");
    std::fs::write(&deleted_png, sample_png_bytes()).expect("write deleted png");
    std::fs::write(&non_image, b"plain text not an image").expect("write txt");

    let valid_post = broker
        .post_message(
            &MemberName::coordinator(),
            None,
            &format!("Screenshot: {} | Existing PNG", valid_png.display()),
        )
        .expect("post valid screenshot");
    let deleted_post = broker
        .post_message(
            &MemberName::coordinator(),
            None,
            &format!(
                "Screenshot: {} | Backing file removed",
                deleted_png.display()
            ),
        )
        .expect("post deleted screenshot");
    let no_shot_post = broker
        .post_message(
            &MemberName::coordinator(),
            None,
            "Plain update without shots",
        )
        .expect("post plain message");
    let unsafe_post = broker
        .post_message(
            &MemberName::coordinator(),
            None,
            &format!(
                "Screenshot: relative/shot.png | Relative path\n\
                 Screenshot: {} | Non-image extension",
                non_image.display()
            ),
        )
        .expect("post unsafe screenshot paths");

    std::fs::remove_file(&deleted_png).expect("delete backing screenshot file");

    let valid_seq = valid_post.seq.as_u64();
    let deleted_seq = deleted_post.seq.as_u64();
    let no_shot_seq = no_shot_post.seq.as_u64();
    let unsafe_seq = unsafe_post.seq.as_u64();

    // Positive control defeats an always-404 stub.
    let ok_resp = h
        .client
        .get(h.url(&format!(
            "/runs/{repo_id}/{run_id}/api/screenshot/{valid_seq}/0"
        )))
        .send()
        .await
        .expect("GET valid screenshot");
    assert_eq!(
        ok_resp.status(),
        reqwest::StatusCode::OK,
        "positive control screenshot must return 200 OK"
    );

    let fail_closed_cases = [
        ("out-of-range idx=1", format!("{valid_seq}/1")),
        ("out-of-range idx=99", format!("{valid_seq}/99")),
        ("non-numeric idx", format!("{valid_seq}/abc")),
        ("negative idx", format!("{valid_seq}/-1")),
        ("missing seq", "999999/0".to_owned()),
        ("zero seq", "0/0".to_owned()),
        ("non-numeric seq", "not-a-seq/0".to_owned()),
        ("post without screenshots", format!("{no_shot_seq}/0")),
        ("deleted backing file on disk", format!("{deleted_seq}/0")),
        ("relative screenshot path", format!("{unsafe_seq}/0")),
        ("non-image file extension", format!("{unsafe_seq}/1")),
    ];

    for (label, tail) in fail_closed_cases {
        let url = h.url(&format!("/runs/{repo_id}/{run_id}/api/screenshot/{tail}"));
        let resp = h
            .client
            .get(&url)
            .send()
            .await
            .expect("GET invalid screenshot");
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        assert_eq!(
            status,
            reqwest::StatusCode::NOT_FOUND,
            "fail-closed case '{label}' ({url}) must return 404 Not Found; got {status}: {body}"
        );
    }

    let _ = h.hub.stop_active_swarm(&repo_id);
}

#[tokio::test]
async fn inv_t1_3_hub_proxy_preserves_websocket_upgrade_and_proxied_routes() {
    use swarm_runner::core::types::MemberName;

    let h = HubHarness::start().await;
    let (repo_id, run_id) = launch_hub_run_for_t1(&h);
    let broker = h
        .hub
        .resolve_run_broker(&repo_id, &run_id)
        .expect("resolve run broker");

    let addr: SocketAddr = h
        .base_url
        .strip_prefix("http://")
        .expect("http:// prefix")
        .parse()
        .expect("parse bound socket addr");
    let ws_path = format!("/runs/{repo_id}/{run_id}/ws");
    let mut ws = ws_connect_path(addr, &ws_path).await;

    // Allow the upgraded server handler to attach its broadcast subscriber.
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Event 1: posted via proxied HTTP POST /runs/{repo_id}/{run_id}/api/human/post
    let human_post_resp = h
        .client
        .post(h.url(&format!("/runs/{repo_id}/{run_id}/api/human/post")))
        .json(&json!({ "text": "live proxied ws event alpha" }))
        .send()
        .await
        .expect("POST proxied human/post");
    assert_eq!(human_post_resp.status(), reqwest::StatusCode::OK);
    let human_post_json: Value = human_post_resp.json().await.expect("human post json");
    let seq_alpha = human_post_json["seq"].as_u64().expect("seq_alpha");

    let expected_alpha = "@coordinator live proxied ws event alpha";
    let ev_alpha = ws_expect_post_created(&mut ws, expected_alpha).await;
    assert_eq!(ev_alpha["post"]["seq"].as_u64(), Some(seq_alpha));

    // Event 2: posted directly through broker (second distinct payload defeats constant stubs)
    let post_beta = broker
        .post_message(
            &MemberName::coordinator(),
            None,
            "live proxied ws event beta",
        )
        .expect("post beta");
    let ev_beta = ws_expect_post_created(&mut ws, "live proxied ws event beta").await;
    assert_eq!(
        ev_beta["post"]["seq"].as_u64(),
        Some(post_beta.seq.as_u64())
    );
    drop(ws);

    // Other proxied run routes continue returning 200 OK with valid payloads.
    let plan_resp = h
        .client
        .get(h.url(&format!("/runs/{repo_id}/{run_id}/api/plan")))
        .send()
        .await
        .expect("GET proxied /api/plan");
    assert_eq!(
        plan_resp.status(),
        reqwest::StatusCode::OK,
        "proxied /api/plan must return 200 OK"
    );
    let _plan_val: Value = plan_resp.json().await.expect("valid JSON from /api/plan");

    let board_resp = h
        .client
        .get(h.url(&format!("/runs/{repo_id}/{run_id}/board?check=1")))
        .send()
        .await
        .expect("GET proxied /board");
    assert_eq!(
        board_resp.status(),
        reqwest::StatusCode::OK,
        "proxied /board must return 200 OK"
    );
    let board_json: Value = board_resp.json().await.expect("board json");
    let posts = board_json["posts"]
        .as_array()
        .expect("/board response must include posts array");
    assert!(
        posts
            .iter()
            .any(|p| p["text"].as_str() == Some(expected_alpha)),
        "proxied /board must contain event alpha"
    );
    assert!(
        posts
            .iter()
            .any(|p| p["text"].as_str() == Some("live proxied ws event beta")),
        "proxied /board must contain event beta"
    );

    let root_resp = h
        .client
        .get(h.url(&format!("/runs/{repo_id}/{run_id}/")))
        .send()
        .await
        .expect("GET proxied /");
    assert_eq!(
        root_resp.status(),
        reqwest::StatusCode::OK,
        "proxied root / must return 200 OK"
    );
    let root_html = root_resp.text().await.expect("root html");
    assert!(!root_html.is_empty(), "proxied root HTML must be non-empty");

    let _ = h.hub.stop_active_swarm(&repo_id);
}
