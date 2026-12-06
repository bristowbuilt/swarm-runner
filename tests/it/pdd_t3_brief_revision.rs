//! PDD Phase 1 executable proof suite for T3 (`campaign-t3-in-board-brief-preview-drawer`):
//! Manual Brief Edits (`PUT /briefs/{brief_id}`) & In-Place Advisor Revision (`/revise` + MCP
//! `update_swarm_brief`).
//!
//! Universal invariants covered:
//! - INV-T3.1: Pure `format_brief_revision_prompt(&BriefProposal, &str)` deterministically
//!   includes `brief.id`, `brief.title`, `brief.goal`, every non-empty `locked_decisions` entry,
//!   `brief.proof_tier`, user `feedback`, and explicit instructions to call `update_swarm_brief`
//!   in place (proved via seeded `proptest!`).
//! - INV-T3.2: Read-only ACP permission guard (`is_read_only_acp_tool_allowed`) permits
//!   `update_swarm_brief` while keeping mutating tools/commands denied fail-closed.
//! - INV-T3.3: `PUT /api/repos/{repo_id}/briefs/{brief_id}` persists manual edits (`title`,
//!   `goal`, `locked_decisions`, `proof_tier`) in place on Pending briefs with zero duplicates,
//!   emits `HubEvent::BriefUpdated` + `HubEvent::ReposUpdated`, rejects empty title/goal (400),
//!   returns 404 on unknown repo/brief, and rejects Dismissed/Launched briefs (400/409) without
//!   mutating persisted state.
//! - INV-T3.4: `POST /api/repos/{repo_id}/briefs/{brief_id}/revise` validates non-empty feedback
//!   (400), unknown brief/repo (404), non-pending brief (400/409), busy advisor (409), dispatches
//!   a strictly `read_only: true` Advisor turn with the formatted revision prompt, and when MCP
//!   `update_swarm_brief` is invoked (full AND partial updates preserving unspecified fields!),
//!   updates the SAME `brief_id` in place in SQLite and `GET /api/board` with zero duplicates.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::too_many_lines,
    clippy::similar_names,
    reason = "PDD proof suite assertions use expect/unwrap for direct failure diagnostics"
)]

use crate::isolated;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use proptest::prelude::*;
use proptest::test_runner::{Config as ProptestConfig, RngSeed};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::{Notify, broadcast};

use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::{AdvisorStore, HubEvent, SwarmHub};
use swarm_runner::adapters::hub_web::build_hub_router;
use swarm_runner::core::advisor::{
    BriefProposal, BriefStatus, format_brief_revision_prompt, is_read_only_acp_tool_allowed,
};
use swarm_runner::core::types::ProofTier;

fn init_temp_git_repo(dir: &Path) {
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "pdd-t3@test.local"][..],
        &["config", "user.name", "PDD T3"][..],
    ] {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git init");
        assert!(status.success());
    }
    std::fs::write(dir.join("README.md"), "# t3 brief revision repo\n").expect("write readme");
    for args in [&["add", "."][..], &["commit", "-q", "-m", "initial"][..]] {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git commit");
        assert!(status.success());
    }
}

fn proof_tier_strategy() -> impl Strategy<Value = ProofTier> {
    prop_oneof![
        Just(ProofTier::Stateful),
        Just(ProofTier::Formal),
        Just(ProofTier::Contract),
        Just(ProofTier::None),
    ]
}

fn proof_tier_label(tier: ProofTier) -> &'static str {
    match tier {
        ProofTier::Stateful => "stateful",
        ProofTier::Formal => "formal",
        ProofTier::Contract => "contract",
        ProofTier::None => "none",
    }
}

#[derive(Debug, Clone)]
struct RecordedAdvisorTurn {
    member: String,
    read_only: bool,
    user_message: String,
}

#[derive(Debug)]
struct RevisionTestExecutor {
    turns: Mutex<Vec<RecordedAdvisorTurn>>,
    revise_brief_id: Mutex<Option<String>>,
    hold_started: Arc<Notify>,
    hold_release: Arc<Notify>,
}

impl Default for RevisionTestExecutor {
    fn default() -> Self {
        Self {
            turns: Mutex::new(Vec::new()),
            revise_brief_id: Mutex::new(None),
            hold_started: Arc::new(Notify::new()),
            hold_release: Arc::new(Notify::new()),
        }
    }
}

impl RevisionTestExecutor {
    fn recorded(&self) -> Vec<RecordedAdvisorTurn> {
        self.turns.lock().expect("lock turns").clone()
    }

    fn set_revise_brief_id(&self, id: String) {
        *self.revise_brief_id.lock().expect("lock brief_id") = Some(id);
    }
}

async fn call_advisor_mcp(
    client: &reqwest::Client,
    url: &str,
    token: &str,
    method: &str,
    params: Value,
) -> Value {
    let resp = client
        .post(url)
        .bearer_auth(token)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        }))
        .send()
        .await
        .expect("mcp request");
    assert!(
        resp.status().is_success(),
        "mcp HTTP status {}",
        resp.status()
    );
    resp.json::<Value>().await.expect("mcp json")
}

impl TurnExecutor for RevisionTestExecutor {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        Box::pin(async move {
            self.turns
                .lock()
                .expect("lock turns")
                .push(RecordedAdvisorTurn {
                    member: req.member.to_string(),
                    read_only: req.read_only,
                    user_message: req.user_message.clone(),
                });

            if req.member.as_str() == "advisor" {
                if req.user_message.contains("HOLD_ADVISOR_TURN") {
                    self.hold_started.notify_one();
                    self.hold_release.notified().await;
                    return Ok(TurnOutcome {
                        session_id: Some("adv-t3-hold".to_owned()),
                        final_text: "Hold turn released.".to_owned(),
                        quota_exhausted: false,
                    });
                }

                let target_id = self.revise_brief_id.lock().expect("lock id").clone();
                if let Some(brief_id) = target_id {
                    if req.user_message.contains(&brief_id) {
                        let client = reqwest::Client::new();
                        let res = call_advisor_mcp(
                            &client,
                            &req.mcp_url,
                            &req.mcp_token,
                            "tools/call",
                            json!({
                                "name": "update_swarm_brief",
                                "arguments": {
                                    "brief_id": brief_id,
                                    "title": "Revised Audit-Ready Auth Brief",
                                    "goal": "Implement Ed25519 auth with tamper-evident audit logging.",
                                    "locked_decisions": [
                                        "Keep API v1 routes",
                                        "Emit structured audit logs"
                                    ],
                                    "proof_tier": "formal"
                                }
                            }),
                        )
                        .await;
                        assert_eq!(
                            res["result"]["isError"], false,
                            "update_swarm_brief MCP call failed inside advisor turn: {res}"
                        );
                        return Ok(TurnOutcome {
                            session_id: Some("adv-t3-rev".to_owned()),
                            final_text:
                                "Updated the brief in place with audit logging and Formal tier."
                                    .to_owned(),
                            quota_exhausted: false,
                        });
                    }
                }

                return Ok(TurnOutcome {
                    session_id: Some("adv-t3-default".to_owned()),
                    final_text: "Acknowledged.".to_owned(),
                    quota_exhausted: false,
                });
            }

            Ok(TurnOutcome {
                session_id: Some("coord-t3".to_owned()),
                final_text: "end_turn".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

struct T3Harness {
    _tmp: TempDir,
    repo_a: PathBuf,
    hub: Arc<SwarmHub<RevisionTestExecutor>>,
    executor: Arc<RevisionTestExecutor>,
    base_url: String,
    client: reqwest::Client,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for T3Harness {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl T3Harness {
    async fn start() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let hub_home = tmp.path().join("hub-home");
        let repo_a = tmp.path().join("repo-revise");
        std::fs::create_dir_all(&repo_a).expect("mkdir repo_a");
        init_temp_git_repo(&repo_a);

        let executor = Arc::new(RevisionTestExecutor::default());
        let hub = Arc::new(
            SwarmHub::open(crate::with_saved_models(hub_home), Arc::clone(&executor))
                .expect("open SwarmHub"),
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
            repo_a,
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

fn drain_events(rx: &mut broadcast::Receiver<HubEvent>) -> Vec<HubEvent> {
    let mut out = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        out.push(ev);
    }
    out
}

async fn wait_advisor_idle(h: &T3Harness, repo_id: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let snap: Value = h
            .client
            .get(h.url(&format!("/api/repos/{repo_id}/state")))
            .send()
            .await
            .expect("GET state")
            .json()
            .await
            .expect("state json");
        if !snap["attention"]["advisor_busy"].as_bool().unwrap_or(true) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for advisor to become idle"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

// =========================================================================
// INV-T3.1: Pure `format_brief_revision_prompt` Seeded Property Laws
// =========================================================================

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_7301_0001),
        ..ProptestConfig::default()
    })]

    /// INV-T3.1: `format_brief_revision_prompt` deterministically includes brief ID, title, goal,
    /// every locked decision, proof tier, user feedback, and `update_swarm_brief` in-place guidance.
    #[test]
    fn inv_t3_1_format_brief_revision_prompt_invariants(
        id_suffix in "[a-f0-9]{8}",
        title in "[A-Za-z0-9][A-Za-z0-9 _-]{2,36}",
        goal_lines in prop::collection::vec("[A-Za-z0-9][A-Za-z0-9 *`.,:_/-]{3,50}", 1..=4),
        decisions in prop::collection::vec("[A-Za-z0-9][A-Za-z0-9 _:-]{2,36}", 0..=5),
        tier in proof_tier_strategy(),
        feedback in "[A-Za-z0-9][A-Za-z0-9 .,;:!?_-]{3,60}",
    ) {
        let brief = BriefProposal {
            id: format!("brief-{id_suffix}"),
            title: title.clone(),
            goal: goal_lines.join("\n"),
            locked_decisions: decisions.clone(),
            proof_tier: tier, workflow_mode: swarm_runner::core::types::WorkflowMode::Standard,
            status: BriefStatus::Pending,
            launched_run_id: None,
            created_at_utc: "2026-12-02T00:00:00Z".to_owned(),
        };

        let prompt = format_brief_revision_prompt(&brief, &feedback);
        let prompt_again = format_brief_revision_prompt(&brief, &feedback);
        prop_assert_eq!(&prompt, &prompt_again, "prompt formatting must be deterministic");

        prop_assert!(
            prompt.contains(brief.id.trim()),
            "revision prompt must include brief.id '{}'",
            brief.id
        );
        prop_assert!(
            prompt.contains(brief.title.trim()),
            "revision prompt must include brief.title '{}'",
            brief.title
        );
        prop_assert!(
            prompt.contains(brief.goal.trim()),
            "revision prompt must include brief.goal"
        );
        for d in &brief.locked_decisions {
            if !d.trim().is_empty() {
                prop_assert!(
                    prompt.contains(d.trim()),
                    "revision prompt must include locked decision '{}'",
                    d
                );
            }
        }
        let tier_name = proof_tier_label(brief.proof_tier);
        prop_assert!(
            prompt.to_ascii_lowercase().contains(tier_name),
            "revision prompt must include proof_tier '{tier_name}'"
        );
        prop_assert!(
            prompt.contains(feedback.trim()),
            "revision prompt must include user feedback '{}'",
            feedback
        );
        prop_assert!(
            prompt.contains("update_swarm_brief"),
            "revision prompt must instruct calling `update_swarm_brief` in place"
        );

        // Anti-vacuity sensitivity: mutating feedback produces distinct prompt output
        let alt_feedback = format!("{feedback} EXTRA_TOKEN");
        prop_assert_ne!(
            prompt,
            format_brief_revision_prompt(&brief, &alt_feedback),
            "revision prompt must depend on user feedback"
        );
    }
}

// =========================================================================
// INV-T3.2: Read-Only ACP Permission Guard Permits `update_swarm_brief`
// =========================================================================

#[test]
fn inv_t3_2_read_only_acp_guard_allows_update_swarm_brief_and_stays_fail_closed() {
    assert!(
        is_read_only_acp_tool_allowed(Some("other"), Some("update_swarm_brief")),
        "Advisor MCP tool `update_swarm_brief` must be allowed by read-only ACP guard"
    );
    assert!(
        is_read_only_acp_tool_allowed(None, Some("mcp__advisor__update_swarm_brief")),
        "Namespaced `update_swarm_brief` MCP tool must be allowed"
    );
    // Fail-closed boundary for mutating tools remains intact.
    assert!(!is_read_only_acp_tool_allowed(
        Some("other"),
        Some("write_file")
    ));
    assert!(!is_read_only_acp_tool_allowed(
        Some("other"),
        Some("apply_patch")
    ));
    assert!(!is_read_only_acp_tool_allowed(
        Some("execute"),
        Some("git commit -m nope")
    ));
}

// =========================================================================
// INV-T3.3: Manual Brief Edit (`PUT /api/repos/{repo_id}/briefs/{brief_id}`)
// =========================================================================

#[tokio::test]
async fn inv_t3_3_put_brief_manual_edits_events_validation_and_status_guards() {
    let h = T3Harness::start().await;
    let repo = h.hub.register_repo(&h.repo_a).expect("register repo");
    let mut events_rx = h.hub.subscribe_events();
    let store = AdvisorStore::open(&h.repo_a).expect("open store");

    let original = h
        .hub
        .create_brief_proposal(
            &repo.id,
            "Initial Title",
            "Initial goal description.",
            &["Initial Decision".to_owned()],
            ProofTier::Contract,
        )
        .expect("create brief");
    let _ = drain_events(&mut events_rx);

    // Happy path: PUT persists title, goal, locked_decisions, proof_tier in place
    let put_resp = h
        .client
        .put(h.url(&format!("/api/repos/{}/briefs/{}", repo.id, original.id)))
        .json(&json!({
            "title": "Edited Brief Title",
            "goal": "## Updated Scope\n- Support inline editing\n- Preserve brief ID",
            "locked_decisions": ["Use Ed25519", "Zero unsafe"],
            "proof_tier": "formal"
        }))
        .send()
        .await
        .expect("PUT brief");
    assert_eq!(
        put_resp.status(),
        200,
        "PUT on Pending brief must return 200 OK"
    );
    let updated: BriefProposal = put_resp.json().await.expect("decode updated brief");
    assert_eq!(updated.id, original.id);
    assert_eq!(updated.title, "Edited Brief Title");
    assert_eq!(
        updated.goal,
        "## Updated Scope\n- Support inline editing\n- Preserve brief ID"
    );
    assert_eq!(
        updated.locked_decisions,
        vec!["Use Ed25519".to_owned(), "Zero unsafe".to_owned()]
    );
    assert_eq!(updated.proof_tier, ProofTier::Formal);
    assert_eq!(updated.status, BriefStatus::Pending);

    // Persisted in SQLite with zero duplicates
    let all_briefs = store.list_brief_proposals().expect("list briefs");
    assert_eq!(
        all_briefs.len(),
        1,
        "PUT must update in place without duplicates"
    );
    let stored = store.get_brief_proposal(&original.id).expect("get brief");
    assert_eq!(stored.title, "Edited Brief Title");
    assert_eq!(stored.locked_decisions, vec!["Use Ed25519", "Zero unsafe"]);
    assert_eq!(stored.proof_tier, ProofTier::Formal);

    // Reflected on `GET /api/board`
    let board: Value = h
        .client
        .get(h.url("/api/board"))
        .send()
        .await
        .expect("GET board")
        .json()
        .await
        .expect("board json");
    let matching_cards: Vec<&Value> = board["cards"]
        .as_array()
        .expect("cards")
        .iter()
        .filter(|c| c["id"] == original.id)
        .collect();
    assert_eq!(matching_cards.len(), 1);
    assert_eq!(matching_cards[0]["title"], "Edited Brief Title");

    // Events emitted: BriefUpdated + ReposUpdated
    let evs = drain_events(&mut events_rx);
    assert!(
        evs.iter().any(|ev| matches!(
            ev,
            HubEvent::BriefUpdated { repo_id, brief }
                if repo_id == &repo.id
                    && brief.id == original.id
                    && brief.title == "Edited Brief Title"
                    && brief.proof_tier == ProofTier::Formal
        )),
        "PUT brief must emit HubEvent::BriefUpdated"
    );
    assert!(
        evs.iter().any(|ev| matches!(ev, HubEvent::ReposUpdated)),
        "PUT brief must emit HubEvent::ReposUpdated"
    );

    // Validation: empty title or empty goal -> 400 Bad Request, stored brief unchanged
    for (label, payload) in [
        (
            "empty title",
            json!({ "title": "   ", "goal": "Valid goal", "locked_decisions": [], "proof_tier": "stateful" }),
        ),
        (
            "empty goal",
            json!({ "title": "Valid title", "goal": " \n\t ", "locked_decisions": [], "proof_tier": "stateful" }),
        ),
    ] {
        let bad = h
            .client
            .put(h.url(&format!("/api/repos/{}/briefs/{}", repo.id, original.id)))
            .json(&payload)
            .send()
            .await
            .expect("PUT invalid");
        assert_eq!(bad.status(), 400, "{label} must return 400 Bad Request");
        let unchanged = store.get_brief_proposal(&original.id).expect("unchanged");
        assert_eq!(unchanged.title, "Edited Brief Title");
    }

    // 404 on unknown brief and unknown repo
    let unknown_brief = h
        .client
        .put(h.url(&format!("/api/repos/{}/briefs/brief-nope", repo.id)))
        .json(
            &json!({ "title": "X", "goal": "Y", "locked_decisions": [], "proof_tier": "stateful" }),
        )
        .send()
        .await
        .expect("PUT unknown brief");
    assert_eq!(unknown_brief.status(), 404);

    let unknown_repo = h
        .client
        .put(h.url(&format!("/api/repos/repo-nope/briefs/{}", original.id)))
        .json(
            &json!({ "title": "X", "goal": "Y", "locked_decisions": [], "proof_tier": "stateful" }),
        )
        .send()
        .await
        .expect("PUT unknown repo");
    assert_eq!(unknown_repo.status(), 404);

    // Reject PUT on Dismissed brief (400/409) without mutating stored record
    let dismissed = h
        .hub
        .create_brief_proposal(
            &repo.id,
            "Dismissed Original",
            "Dismissed goal",
            &[],
            ProofTier::None,
        )
        .expect("dismissed brief");
    let _ = h
        .hub
        .dismiss_brief(&repo.id, &dismissed.id)
        .expect("dismiss");
    let put_dismissed = h
        .client
        .put(h.url(&format!("/api/repos/{}/briefs/{}", repo.id, dismissed.id)))
        .json(&json!({ "title": "Hacked", "goal": "Hacked", "locked_decisions": [], "proof_tier": "formal" }))
        .send()
        .await
        .expect("PUT dismissed");
    assert!(
        matches!(put_dismissed.status().as_u16(), 400 | 409),
        "PUT on Dismissed brief must return 400 or 409, got {}",
        put_dismissed.status()
    );
    assert_eq!(
        store.get_brief_proposal(&dismissed.id).expect("get").title,
        "Dismissed Original"
    );

    // Reject PUT on Launched brief (400/409) without mutating stored record
    let launched = h
        .hub
        .create_brief_proposal(
            &repo.id,
            "Launched Original",
            "Launched goal",
            &[],
            ProofTier::Stateful,
        )
        .expect("launched brief");
    let _ = h
        .hub
        .launch_brief(&repo.id, &launched.id, None, None, None)
        .expect("launch");
    let put_launched = h
        .client
        .put(h.url(&format!("/api/repos/{}/briefs/{}", repo.id, launched.id)))
        .json(&json!({ "title": "Hacked", "goal": "Hacked", "locked_decisions": [], "proof_tier": "formal" }))
        .send()
        .await
        .expect("PUT launched");
    assert!(
        matches!(put_launched.status().as_u16(), 400 | 409),
        "PUT on Launched brief must return 400 or 409, got {}",
        put_launched.status()
    );
    let stored_launched = store
        .get_brief_proposal(&launched.id)
        .expect("get launched");
    assert_eq!(stored_launched.title, "Launched Original");
    assert_eq!(stored_launched.status, BriefStatus::Launched);

    let _ = h.hub.stop_active_swarm(&repo.id);
}

// =========================================================================
// INV-T3.4: Advisor Revision (`/revise`) + In-Place MCP `update_swarm_brief`
// =========================================================================

#[tokio::test]
async fn inv_t3_4_revise_endpoint_guards_advisor_turn_and_in_place_mcp_updates() {
    if !isolated::rerun(
        "pdd_t3_brief_revision::inv_t3_4_revise_endpoint_guards_advisor_turn_and_in_place_mcp_updates",
    ) {
        return;
    }
    let h = T3Harness::start().await;
    let repo = h.hub.register_repo(&h.repo_a).expect("register repo");
    let tok = h.hub.advisor_token(&repo.id).expect("advisor token");
    let mcp_url = h.url(&format!("/advisor-mcp/{}", repo.id));
    let mut events_rx = h.hub.subscribe_events();
    let store = AdvisorStore::open(&h.repo_a).expect("open store");

    // 1. Verify `tools/list` advertises `update_swarm_brief`
    let list_resp = call_advisor_mcp(&h.client, &mcp_url, &tok, "tools/list", json!({})).await;
    let tools = list_resp
        .pointer("/result/tools")
        .and_then(Value::as_array)
        .expect("tools array");
    let update_def = tools
        .iter()
        .find(|t| t["name"] == "update_swarm_brief")
        .expect("advisor MCP tools/list must advertise `update_swarm_brief`");
    let props = update_def
        .pointer("/inputSchema/properties")
        .and_then(Value::as_object)
        .expect("update_swarm_brief properties");
    for key in [
        "brief_id",
        "title",
        "goal",
        "locked_decisions",
        "proof_tier",
    ] {
        assert!(
            props.contains_key(key),
            "update_swarm_brief schema must define property '{key}'"
        );
    }

    // Seed briefs: one Pending (for revision), one Dismissed, one Launched
    let b_rev = h
        .hub
        .create_brief_proposal(
            &repo.id,
            "Original Auth Brief",
            "Implement basic token auth.",
            &["Keep API v1 routes".to_owned()],
            ProofTier::Contract,
        )
        .expect("create b_rev");
    let b_dismissed = h
        .hub
        .create_brief_proposal(
            &repo.id,
            "Closed Brief",
            "Closed goal",
            &[],
            ProofTier::None,
        )
        .expect("create b_dismissed");
    let _ = h
        .hub
        .dismiss_brief(&repo.id, &b_dismissed.id)
        .expect("dismiss");

    let b_launched = h
        .hub
        .create_brief_proposal(
            &repo.id,
            "Running Brief",
            "Running goal",
            &[],
            ProofTier::Stateful,
        )
        .expect("create b_launched");
    let _ = h
        .hub
        .launch_brief(&repo.id, &b_launched.id, None, None, None)
        .expect("launch");

    let count_before_revise = store.list_brief_proposals().expect("list").len();

    // 2. Guard checks on `POST /api/repos/{repo_id}/briefs/{brief_id}/revise`
    // Empty feedback -> 400
    let empty_fb = h
        .client
        .post(h.url(&format!(
            "/api/repos/{}/briefs/{}/revise",
            repo.id, b_rev.id
        )))
        .json(&json!({ "feedback": "   \n  " }))
        .send()
        .await
        .expect("empty feedback");
    assert_eq!(empty_fb.status(), 400, "empty feedback must return 400");

    // Unknown brief -> 404
    let missing_brief = h
        .client
        .post(h.url(&format!(
            "/api/repos/{}/briefs/brief-unknown/revise",
            repo.id
        )))
        .json(&json!({ "feedback": "Add tests" }))
        .send()
        .await
        .expect("unknown brief");
    assert_eq!(missing_brief.status(), 404);

    // Unknown repo -> 404
    let missing_repo = h
        .client
        .post(h.url(&format!(
            "/api/repos/repo-unknown/briefs/{}/revise",
            b_rev.id
        )))
        .json(&json!({ "feedback": "Add tests" }))
        .send()
        .await
        .expect("unknown repo");
    assert_eq!(missing_repo.status(), 404);

    // Dismissed brief -> 400 or 409
    let rev_dismissed = h
        .client
        .post(h.url(&format!(
            "/api/repos/{}/briefs/{}/revise",
            repo.id, b_dismissed.id
        )))
        .json(&json!({ "feedback": "Try revising dismissed" }))
        .send()
        .await
        .expect("revise dismissed");
    assert!(
        matches!(rev_dismissed.status().as_u16(), 400 | 409),
        "revising Dismissed brief must return 400 or 409, got {}",
        rev_dismissed.status()
    );

    // Launched brief -> 400 or 409
    let rev_launched = h
        .client
        .post(h.url(&format!(
            "/api/repos/{}/briefs/{}/revise",
            repo.id, b_launched.id
        )))
        .json(&json!({ "feedback": "Try revising launched" }))
        .send()
        .await
        .expect("revise launched");
    assert!(
        matches!(rev_launched.status().as_u16(), 400 | 409),
        "revising Launched brief must return 400 or 409, got {}",
        rev_launched.status()
    );

    // Busy advisor -> 409 Conflict
    let hold_resp = h
        .client
        .post(h.url(&format!("/api/repos/{}/advisor/message", repo.id)))
        .json(&json!({ "text": "HOLD_ADVISOR_TURN" }))
        .send()
        .await
        .expect("hold advisor");
    assert_eq!(hold_resp.status(), 200);
    // Generous bound: this waits for the turn to start, it does not measure latency, and the
    // shared test binary runs this alongside hundreds of other tests.
    tokio::time::timeout(Duration::from_secs(30), h.executor.hold_started.notified())
        .await
        .expect("advisor hold turn started");

    let busy_rev = h
        .client
        .post(h.url(&format!(
            "/api/repos/{}/briefs/{}/revise",
            repo.id, b_rev.id
        )))
        .json(&json!({ "feedback": "Should conflict while busy" }))
        .send()
        .await
        .expect("revise while busy");
    assert_eq!(
        busy_rev.status(),
        409,
        "revising while Advisor is busy must return 409 Conflict"
    );
    h.executor.hold_release.notify_one();
    wait_advisor_idle(&h, &repo.id).await;

    // 3. Happy path: POST /revise dispatches read-only Advisor turn with formatted revision prompt
    //    and fake executor calls MCP `update_swarm_brief` in place.
    h.executor.set_revise_brief_id(b_rev.id.clone());
    let _ = drain_events(&mut events_rx);

    let feedback = "Switch to Formal tier and require structured audit logging";
    let rev_resp = h
        .client
        .post(h.url(&format!(
            "/api/repos/{}/briefs/{}/revise",
            repo.id, b_rev.id
        )))
        .json(&json!({ "feedback": feedback }))
        .send()
        .await
        .expect("POST revise");
    assert!(
        rev_resp.status().is_success(),
        "POST /revise on Pending brief must succeed, got {}",
        rev_resp.status()
    );
    wait_advisor_idle(&h, &repo.id).await;

    // Verify recorded Advisor turn was strictly read-only and carried the formatted revision prompt
    let recorded = h.executor.recorded();
    let rev_turn = recorded
        .iter()
        .rev()
        .find(|t| t.member == "advisor" && t.user_message.contains(&b_rev.id))
        .expect("expected Advisor turn carrying brief revision prompt");
    assert!(
        rev_turn.read_only,
        "Advisor revision turn MUST be read_only=true"
    );
    let expected_prompt = format_brief_revision_prompt(&b_rev, feedback);
    assert!(
        !expected_prompt.is_empty() && rev_turn.user_message.contains(&expected_prompt),
        "Advisor revision turn must contain `format_brief_revision_prompt` output"
    );
    assert!(rev_turn.user_message.contains("update_swarm_brief"));
    assert!(rev_turn.user_message.contains(feedback));

    // Verify in-place SQLite update with ZERO duplicate briefs
    let after_full = store.list_brief_proposals().expect("list after full");
    assert_eq!(
        after_full.len(),
        count_before_revise,
        "revising a brief in place MUST NOT create duplicate brief proposals"
    );
    let revised = store.get_brief_proposal(&b_rev.id).expect("get revised");
    assert_eq!(revised.id, b_rev.id);
    assert_eq!(revised.status, BriefStatus::Pending);
    assert_eq!(revised.title, "Revised Audit-Ready Auth Brief");
    assert_eq!(
        revised.goal,
        "Implement Ed25519 auth with tamper-evident audit logging."
    );
    assert_eq!(
        revised.locked_decisions,
        vec![
            "Keep API v1 routes".to_owned(),
            "Emit structured audit logs".to_owned()
        ]
    );
    assert_eq!(revised.proof_tier, ProofTier::Formal);

    // Verify `GET /api/board` reflects the updated brief in place with zero duplicates
    let board: Value = h
        .client
        .get(h.url("/api/board"))
        .send()
        .await
        .expect("GET board")
        .json()
        .await
        .expect("board json");
    let plan_matches: Vec<&Value> = board["cards"]
        .as_array()
        .expect("cards")
        .iter()
        .filter(|c| c["column"] == "plan" && c["kind"] == "brief")
        .collect();
    assert_eq!(
        plan_matches.len(),
        1,
        "GET /api/board must contain exactly 1 pending brief card (no duplicate)"
    );
    assert_eq!(plan_matches[0]["id"], b_rev.id);
    assert_eq!(plan_matches[0]["title"], "Revised Audit-Ready Auth Brief");

    let evs = drain_events(&mut events_rx);
    assert!(
        evs.iter().any(|ev| matches!(
            ev,
            HubEvent::BriefUpdated { repo_id, brief }
                if repo_id == &repo.id
                    && brief.id == b_rev.id
                    && brief.title == "Revised Audit-Ready Auth Brief"
        )),
        "MCP update_swarm_brief must emit HubEvent::BriefUpdated"
    );
    assert!(
        evs.iter().any(|ev| matches!(ev, HubEvent::ReposUpdated)),
        "MCP update_swarm_brief must emit HubEvent::ReposUpdated"
    );

    // 4. Partial MCP `update_swarm_brief` updates MUST preserve unspecified fields
    let partial_goal = call_advisor_mcp(
        &h.client,
        &mcp_url,
        &tok,
        "tools/call",
        json!({
            "name": "update_swarm_brief",
            "arguments": {
                "brief_id": b_rev.id,
                "goal": "Partial goal refinement only."
            }
        }),
    )
    .await;
    assert_eq!(partial_goal["result"]["isError"], false);
    let after_partial_1 = store.get_brief_proposal(&b_rev.id).expect("partial 1");
    assert_eq!(after_partial_1.goal, "Partial goal refinement only.");
    assert_eq!(
        after_partial_1.title, "Revised Audit-Ready Auth Brief",
        "partial update must preserve unspecified `title`"
    );
    assert_eq!(
        after_partial_1.locked_decisions,
        vec![
            "Keep API v1 routes".to_owned(),
            "Emit structured audit logs".to_owned()
        ],
        "partial update must preserve unspecified `locked_decisions`"
    );
    assert_eq!(
        after_partial_1.proof_tier,
        ProofTier::Formal,
        "partial update must preserve unspecified `proof_tier`"
    );

    // Second partial update changing only `locked_decisions`
    let partial_decisions = call_advisor_mcp(
        &h.client,
        &mcp_url,
        &tok,
        "tools/call",
        json!({
            "name": "update_swarm_brief",
            "arguments": {
                "brief_id": b_rev.id,
                "locked_decisions": ["Keep API v1 routes", "Strict 409 on busy advisor"]
            }
        }),
    )
    .await;
    assert_eq!(partial_decisions["result"]["isError"], false);
    let after_partial_2 = store.get_brief_proposal(&b_rev.id).expect("partial 2");
    assert_eq!(after_partial_2.title, "Revised Audit-Ready Auth Brief");
    assert_eq!(after_partial_2.goal, "Partial goal refinement only.");
    assert_eq!(after_partial_2.proof_tier, ProofTier::Formal);
    assert_eq!(
        after_partial_2.locked_decisions,
        vec![
            "Keep API v1 routes".to_owned(),
            "Strict 409 on busy advisor".to_owned()
        ]
    );

    // Still zero duplicate briefs in SQLite
    assert_eq!(
        store.list_brief_proposals().expect("list final").len(),
        count_before_revise
    );

    // 5. MCP `update_swarm_brief` fail-closed guards (dismissed, launched, blank title, unknown)
    for (label, args) in [
        (
            "dismissed brief",
            json!({ "brief_id": b_dismissed.id, "title": "Nope" }),
        ),
        (
            "launched brief",
            json!({ "brief_id": b_launched.id, "title": "Nope" }),
        ),
        (
            "blank title",
            json!({ "brief_id": b_rev.id, "title": "   " }),
        ),
        (
            "blank goal",
            json!({ "brief_id": b_rev.id, "goal": " \n " }),
        ),
        (
            "unknown brief_id",
            json!({ "brief_id": "brief-missing-999", "title": "Nope" }),
        ),
    ] {
        let err_res = call_advisor_mcp(
            &h.client,
            &mcp_url,
            &tok,
            "tools/call",
            json!({
                "name": "update_swarm_brief",
                "arguments": args
            }),
        )
        .await;
        assert_eq!(
            err_res["result"]["isError"], true,
            "update_swarm_brief must fail closed for {label}"
        );
    }

    let _ = h.hub.stop_active_swarm(&repo.id);
}
