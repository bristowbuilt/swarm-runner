//! PDD Phase 1 executable proof suite for T1 (`campaign-t1-auto-supersede-dismiss-interv`):
//! Auto-supersede & Dismiss for Advisor Interview Cards and Brief Proposals.
//!
//! Universal invariants covered:
//! - INV-T1.1: Pure dismissal guards (`can_dismiss_interview`, `can_dismiss_brief`) satisfy exact
//!   state-transition truth tables (Pending -> true, Dismissed -> true idempotently, Submitted /
//!   Launched -> false fail-closed) with determinism across seeded proptest sequences.
//! - INV-T1.2: Read-only ACP permission guard (`is_read_only_acp_tool_allowed`) permits
//!   `dismiss_card` while keeping mutating tools/commands denied fail-closed.
//! - INV-T1.3: `POST /api/repos/{repo_id}/interviews/{card_id}/dismiss` transitions Pending ->
//!   Dismissed, clears `pending_interviews` / `needs_interview` on `/api/repos` and `/api/board`,
//!   emits `HubEvent::InterviewCardUpdated` + `HubEvent::ReposUpdated`, is idempotent on Dismissed,
//!   returns 404 on unknown repo/card, and rejects dismissing Submitted interviews (400/409)
//!   without clobbering Submitted status or answers.
//! - INV-T1.4: `POST /api/repos/{repo_id}/briefs/{brief_id}/dismiss` emits `HubEvent::ReposUpdated`
//!   alongside `HubEvent::BriefUpdated`, is idempotent on Dismissed, returns 404 on unknown brief,
//!   and rejects dismissing Launched briefs (400/409) without clobbering Launched status or run ID.
//! - INV-T1.5: Auto-supersede transitions all prior Pending interview cards in the target repo to
//!   Dismissed (emitting `InterviewCardUpdated` + `ReposUpdated`) on (a) normal Advisor chat
//!   message, (b) newer interview card creation (`create_interview_card` / MCP `ask_interview`),
//!   and (c) brief proposal creation (`create_brief_proposal` / MCP `propose_swarm_brief`), while
//!   leaving Submitted interviews and other repositories' Pending interviews strictly untouched.
//! - INV-T1.6: Advisor MCP `dismiss_card` (`card_type: "interview" | "brief"`, `card_id`) over
//!   `/advisor-mcp/{repo_id}` is advertised in `tools/list`, dismisses Pending cards cleanly, and
//!   rejects Submitted interviews, Launched briefs, unknown IDs, and invalid `card_type`.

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
use std::sync::Arc;
use std::time::Duration;

use proptest::prelude::*;
use proptest::test_runner::{Config as ProptestConfig, RngSeed};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::broadcast;

use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::{AdvisorStore, HubEvent, SwarmHub};
use swarm_runner::adapters::hub_web::build_hub_router;
use swarm_runner::core::advisor::{
    BriefStatus, CardStatus, InterviewOption, InterviewQuestion, can_dismiss_brief,
    can_dismiss_interview, is_read_only_acp_tool_allowed,
};
use swarm_runner::core::types::ProofTier;

fn init_temp_git_repo(dir: &Path) {
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "pdd-t1@test.local"][..],
        &["config", "user.name", "PDD T1"][..],
    ] {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git init");
        assert!(status.success());
    }
    std::fs::write(dir.join("README.md"), "# t1 test repo\n").expect("write readme");
    for args in [&["add", "."][..], &["commit", "-q", "-m", "initial"][..]] {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git commit");
        assert!(status.success());
    }
}

fn sample_questions(tag: &str) -> Vec<InterviewQuestion> {
    vec![InterviewQuestion {
        id: format!("q-{tag}"),
        prompt: format!("Choose strategy for {tag}?"),
        multi_select: false,
        options: vec![
            InterviewOption {
                label: "Option A".to_owned(),
                recommended: true,
            },
            InterviewOption {
                label: "Option B".to_owned(),
                recommended: false,
            },
        ],
    }]
}

#[derive(Debug, Default)]
struct QuietHubExecutor;

impl TurnExecutor for QuietHubExecutor {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        Box::pin(async move {
            if req.member.as_str() == "advisor" {
                return Ok(TurnOutcome {
                    session_id: Some("adv-t1-sess".to_owned()),
                    final_text: "Understood, continuing without creating extra cards.".to_owned(),
                    quota_exhausted: false,
                });
            }
            Ok(TurnOutcome {
                session_id: Some("coord-t1-sess".to_owned()),
                final_text: "end_turn".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

struct T1Harness {
    _tmp: TempDir,
    repo_a: PathBuf,
    repo_b: PathBuf,
    hub: Arc<SwarmHub<QuietHubExecutor>>,
    base_url: String,
    client: reqwest::Client,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for T1Harness {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl T1Harness {
    async fn start() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let hub_home = tmp.path().join("hub-home");
        let repo_a = tmp.path().join("repo-alpha");
        let repo_b = tmp.path().join("repo-beta");
        std::fs::create_dir_all(&repo_a).expect("mkdir repo_a");
        std::fs::create_dir_all(&repo_b).expect("mkdir repo_b");
        init_temp_git_repo(&repo_a);
        init_temp_git_repo(&repo_b);

        let executor = Arc::new(QuietHubExecutor);
        let hub = Arc::new(SwarmHub::open(hub_home, Arc::clone(&executor)).expect("open SwarmHub"));
        let app = build_hub_router(Arc::clone(&hub));
        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("bind listener");
        let bound = listener.local_addr().expect("local addr");
        let base_url = format!("http://{bound}");
        hub.set_base_url(base_url.clone());

        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        Self {
            _tmp: tmp,
            repo_a,
            repo_b,
            hub,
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

async fn wait_advisor_idle(h: &T1Harness, repo_id: &str) {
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
        .expect("advisor mcp request");
    assert!(
        resp.status().is_success(),
        "advisor mcp HTTP status {}",
        resp.status()
    );
    resp.json::<Value>().await.expect("advisor mcp json")
}

fn card_status_strategy() -> impl Strategy<Value = CardStatus> {
    prop_oneof![
        Just(CardStatus::Pending),
        Just(CardStatus::Submitted),
        Just(CardStatus::Dismissed),
    ]
}

fn brief_status_strategy() -> impl Strategy<Value = BriefStatus> {
    prop_oneof![
        Just(BriefStatus::Pending),
        Just(BriefStatus::Launched),
        Just(BriefStatus::Dismissed),
    ]
}

// =========================================================================
// INV-T1.1: Pure Dismissal Transition Guards (Seeded Property Proofs)
// =========================================================================

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_7101_0001),
        ..ProptestConfig::default()
    })]

    /// INV-T1.1a: `can_dismiss_interview` is pure, deterministic, permits Pending and Dismissed
    /// (idempotent), and strictly rejects Submitted across arbitrary transition sequences.
    #[test]
    fn inv_t1_1_can_dismiss_interview_transition_laws(
        initial in card_status_strategy(),
        steps in prop::collection::vec(0u8..3, 1..=12),
    ) {
        let mut status = initial;
        for step in steps {
            let expected = !matches!(status, CardStatus::Submitted);
            let first = can_dismiss_interview(status);
            let second = can_dismiss_interview(status);
            prop_assert_eq!(first, second, "can_dismiss_interview must be deterministic");
            prop_assert_eq!(
                first,
                expected,
                "status {:?} dismissibility mismatch",
                status
            );

            match step {
                0 => {
                    // Attempt dismiss transition
                    if first {
                        status = CardStatus::Dismissed;
                        prop_assert!(
                            can_dismiss_interview(status),
                            "Dismissed status must remain idempotently dismissible"
                        );
                    } else {
                        prop_assert_eq!(
                            status,
                            CardStatus::Submitted,
                            "only Submitted cards reject dismissal"
                        );
                    }
                }
                1 => {
                    // Submit transition only legal from Pending
                    if status == CardStatus::Pending {
                        status = CardStatus::Submitted;
                    }
                }
                _ => {
                    // Terminal Submitted state can never become dismissible again
                    if status == CardStatus::Submitted {
                        prop_assert!(!can_dismiss_interview(status));
                    }
                }
            }
        }
    }

    /// INV-T1.1b: `can_dismiss_brief` is pure, deterministic, permits Pending and Dismissed
    /// (idempotent), and strictly rejects Launched across arbitrary transition sequences.
    #[test]
    fn inv_t1_1_can_dismiss_brief_transition_laws(
        initial in brief_status_strategy(),
        steps in prop::collection::vec(0u8..3, 1..=12),
    ) {
        let mut status = initial;
        for step in steps {
            let expected = !matches!(status, BriefStatus::Launched);
            let first = can_dismiss_brief(status);
            let second = can_dismiss_brief(status);
            prop_assert_eq!(first, second, "can_dismiss_brief must be deterministic");
            prop_assert_eq!(
                first,
                expected,
                "status {:?} dismissibility mismatch",
                status
            );

            match step {
                0 => {
                    if first {
                        status = BriefStatus::Dismissed;
                        prop_assert!(
                            can_dismiss_brief(status),
                            "Dismissed status must remain idempotently dismissible"
                        );
                    } else {
                        prop_assert_eq!(
                            status,
                            BriefStatus::Launched,
                            "only Launched briefs reject dismissal"
                        );
                    }
                }
                1 => {
                    if status == BriefStatus::Pending {
                        status = BriefStatus::Launched;
                    }
                }
                _ => {
                    if status == BriefStatus::Launched {
                        prop_assert!(!can_dismiss_brief(status));
                    }
                }
            }
        }
    }
}

#[test]
fn inv_t1_1_exhaustive_truth_table() {
    assert!(can_dismiss_interview(CardStatus::Pending));
    assert!(can_dismiss_interview(CardStatus::Dismissed));
    assert!(!can_dismiss_interview(CardStatus::Submitted));

    assert!(can_dismiss_brief(BriefStatus::Pending));
    assert!(can_dismiss_brief(BriefStatus::Dismissed));
    assert!(!can_dismiss_brief(BriefStatus::Launched));
}

// =========================================================================
// INV-T1.2: Read-Only ACP Permission Guard Permits `dismiss_card`
// =========================================================================

#[test]
fn inv_t1_2_read_only_acp_guard_allows_dismiss_card_and_stays_fail_closed() {
    assert!(
        is_read_only_acp_tool_allowed(Some("other"), Some("dismiss_card")),
        "Advisor MCP tool `dismiss_card` must be permitted by read-only ACP guard"
    );
    assert!(
        is_read_only_acp_tool_allowed(None, Some("mcp__advisor__dismiss_card")),
        "Namespaced `dismiss_card` MCP tool must be permitted"
    );
    // Fail-closed boundary for mutating tools remains intact.
    assert!(!is_read_only_acp_tool_allowed(
        Some("other"),
        Some("write_file")
    ));
    assert!(!is_read_only_acp_tool_allowed(
        Some("edit"),
        Some("src/core/advisor.rs")
    ));
    assert!(!is_read_only_acp_tool_allowed(
        Some("execute"),
        Some("rm -rf src")
    ));
}

// =========================================================================
// INV-T1.3 & INV-T1.4: HTTP Interview & Brief Dismiss Endpoints, Events, Guards
// =========================================================================

#[tokio::test]
async fn inv_t1_3_t1_4_http_dismiss_interview_and_brief_lifecycle_and_guards() {
    if !isolated::rerun(
        "pdd_t1_card_lifecycle::inv_t1_3_t1_4_http_dismiss_interview_and_brief_lifecycle_and_guards",
    ) {
        return;
    }
    let h = T1Harness::start().await;
    let repo_a = h.hub.register_repo(&h.repo_a).expect("register repo_a");
    let mut events_rx = h.hub.subscribe_events();

    // --- Interview dismissal ---
    let pending_int = h
        .hub
        .create_interview_card(&repo_a.id, "Auth Flow", &sample_questions("auth"))
        .expect("create pending interview");

    // Pre-condition: `/api/repos` reports pending_interviews == 1 & stage == "needs_interview",
    // and `/api/board` shows the pending interview in `plan`.
    let repos_before: Value = h
        .client
        .get(h.url("/api/repos"))
        .send()
        .await
        .expect("GET /api/repos")
        .json()
        .await
        .expect("repos json");
    let entry_before = repos_before["repos"]
        .as_array()
        .expect("repos array")
        .iter()
        .find(|r| r["id"] == repo_a.id)
        .expect("repo_a entry");
    assert_eq!(entry_before["attention"]["pending_interviews"], 1);
    assert_eq!(entry_before["attention"]["stage"], "needs_interview");

    let board_before: Value = h
        .client
        .get(h.url("/api/board"))
        .send()
        .await
        .expect("GET /api/board")
        .json()
        .await
        .expect("board json");
    assert!(
        board_before["cards"]
            .as_array()
            .expect("cards")
            .iter()
            .any(|c| c["id"] == pending_int.id && c["column"] == "plan"),
        "pending interview must appear on /api/board before dismissal"
    );

    let _ = drain_events(&mut events_rx);

    let dismiss_resp = h
        .client
        .post(h.url(&format!(
            "/api/repos/{}/interviews/{}/dismiss",
            repo_a.id, pending_int.id
        )))
        .send()
        .await
        .expect("POST dismiss interview");
    assert_eq!(
        dismiss_resp.status(),
        200,
        "dismissing a Pending interview must return 200 OK"
    );
    let dismissed_body: Value = dismiss_resp.json().await.expect("dismissed card json");
    assert_eq!(dismissed_body["id"], pending_int.id);
    assert_eq!(dismissed_body["status"], "dismissed");

    // Events emitted: InterviewCardUpdated(Dismissed) + ReposUpdated
    let evs = drain_events(&mut events_rx);
    assert!(
        evs.iter().any(|ev| matches!(
            ev,
            HubEvent::InterviewCardUpdated { repo_id, card }
                if repo_id == &repo_a.id
                    && card.id == pending_int.id
                    && card.status == CardStatus::Dismissed
        )),
        "dismissing interview must emit HubEvent::InterviewCardUpdated with Dismissed status"
    );
    assert!(
        evs.iter().any(|ev| matches!(ev, HubEvent::ReposUpdated)),
        "dismissing interview must emit HubEvent::ReposUpdated"
    );

    // `/api/repos` clears pending_interviews & needs_interview; `/api/board` removes the card
    let repos_after: Value = h
        .client
        .get(h.url("/api/repos"))
        .send()
        .await
        .expect("GET /api/repos")
        .json()
        .await
        .expect("repos json");
    let entry_after = repos_after["repos"]
        .as_array()
        .expect("repos")
        .iter()
        .find(|r| r["id"] == repo_a.id)
        .expect("repo_a entry");
    assert_eq!(entry_after["attention"]["pending_interviews"], 0);
    assert_ne!(entry_after["attention"]["stage"], "needs_interview");

    let board_after: Value = h
        .client
        .get(h.url("/api/board"))
        .send()
        .await
        .expect("GET /api/board")
        .json()
        .await
        .expect("board json");
    assert!(
        !board_after["cards"]
            .as_array()
            .expect("cards")
            .iter()
            .any(|c| c["id"] == pending_int.id),
        "dismissed interview must disappear from /api/board"
    );

    // Idempotent repeat dismiss on already-Dismissed interview returns 200 OK
    let repeat_resp = h
        .client
        .post(h.url(&format!(
            "/api/repos/{}/interviews/{}/dismiss",
            repo_a.id, pending_int.id
        )))
        .send()
        .await
        .expect("repeat dismiss interview");
    assert_eq!(
        repeat_resp.status(),
        200,
        "re-dismissing an already-Dismissed interview must be idempotent (200 OK)"
    );
    let repeat_body: Value = repeat_resp.json().await.expect("repeat json");
    assert_eq!(repeat_body["status"], "dismissed");

    // 404 on unknown interview ID and unknown repo ID
    let unknown_card = h
        .client
        .post(h.url(&format!(
            "/api/repos/{}/interviews/int-missing-999/dismiss",
            repo_a.id
        )))
        .send()
        .await
        .expect("unknown card dismiss");
    assert_eq!(unknown_card.status(), 404);

    let unknown_repo = h
        .client
        .post(h.url(&format!(
            "/api/repos/no-such-repo/interviews/{}/dismiss",
            pending_int.id
        )))
        .send()
        .await
        .expect("unknown repo dismiss");
    assert_eq!(unknown_repo.status(), 404);

    // Reject dismissing an already-Submitted interview without clobbering Submitted status
    let sub_int = h
        .hub
        .create_interview_card(&repo_a.id, "DB Choice", &sample_questions("db"))
        .expect("create sub interview");
    let sub_resp = h
        .client
        .post(h.url(&format!(
            "/api/repos/{}/interviews/{}/submit",
            repo_a.id, sub_int.id
        )))
        .json(&json!({ "use_recommended": true }))
        .send()
        .await
        .expect("submit interview");
    assert_eq!(sub_resp.status(), 200);
    wait_advisor_idle(&h, &repo_a.id).await;

    let reject_sub = h
        .client
        .post(h.url(&format!(
            "/api/repos/{}/interviews/{}/dismiss",
            repo_a.id, sub_int.id
        )))
        .send()
        .await
        .expect("dismiss submitted interview");
    assert!(
        matches!(reject_sub.status().as_u16(), 400 | 409),
        "dismissing a Submitted interview must return 400 or 409, got {}",
        reject_sub.status()
    );
    let store = AdvisorStore::open(&h.repo_a).expect("open store");
    let stored_sub = store
        .get_interview_card(&sub_int.id)
        .expect("get submitted interview");
    assert_eq!(
        stored_sub.status,
        CardStatus::Submitted,
        "rejected dismiss must never clobber Submitted interview status"
    );
    assert!(
        !stored_sub.answers.is_empty(),
        "Submitted interview answers must remain intact"
    );

    // --- Brief dismissal ---
    let pending_brief = h
        .hub
        .create_brief_proposal(
            &repo_a.id,
            "Disposable Brief",
            "Goal to dismiss",
            &["Decision 1".to_owned()],
            ProofTier::Contract,
        )
        .expect("create pending brief");
    let _ = drain_events(&mut events_rx);

    let dismiss_brief_resp = h
        .client
        .post(h.url(&format!(
            "/api/repos/{}/briefs/{}/dismiss",
            repo_a.id, pending_brief.id
        )))
        .send()
        .await
        .expect("POST dismiss brief");
    assert_eq!(dismiss_brief_resp.status(), 200);
    let dismiss_brief_json: Value = dismiss_brief_resp.json().await.expect("brief json");
    assert_eq!(dismiss_brief_json["status"], "dismissed");

    let brief_evs = drain_events(&mut events_rx);
    assert!(
        brief_evs.iter().any(|ev| matches!(
            ev,
            HubEvent::BriefUpdated { repo_id, brief }
                if repo_id == &repo_a.id
                    && brief.id == pending_brief.id
                    && brief.status == BriefStatus::Dismissed
        )),
        "dismissing brief must emit HubEvent::BriefUpdated(Dismissed)"
    );
    assert!(
        brief_evs
            .iter()
            .any(|ev| matches!(ev, HubEvent::ReposUpdated)),
        "dismissing brief must emit HubEvent::ReposUpdated alongside BriefUpdated"
    );

    // Idempotent repeat dismiss on already-Dismissed brief
    let repeat_brief = h
        .client
        .post(h.url(&format!(
            "/api/repos/{}/briefs/{}/dismiss",
            repo_a.id, pending_brief.id
        )))
        .send()
        .await
        .expect("repeat dismiss brief");
    assert_eq!(repeat_brief.status(), 200);

    // Reject dismissing an already-Launched brief without clobbering Launched status
    let launched_brief = h
        .hub
        .create_brief_proposal(
            &repo_a.id,
            "Launched Brief",
            "Goal to launch and protect",
            &["Keep invariants".to_owned()],
            ProofTier::Stateful,
        )
        .expect("create launch brief");
    let launch_resp = h
        .client
        .post(h.url(&format!(
            "/api/repos/{}/briefs/{}/launch",
            repo_a.id, launched_brief.id
        )))
        .json(&json!({}))
        .send()
        .await
        .expect("launch brief");
    assert_eq!(launch_resp.status(), 200);
    let run_body: Value = launch_resp.json().await.expect("run body");
    let run_id = run_body["run_id"].as_str().expect("run_id").to_owned();

    let reject_launch = h
        .client
        .post(h.url(&format!(
            "/api/repos/{}/briefs/{}/dismiss",
            repo_a.id, launched_brief.id
        )))
        .send()
        .await
        .expect("dismiss launched brief");
    assert!(
        matches!(reject_launch.status().as_u16(), 400 | 409),
        "dismissing a Launched brief must return 400 or 409, got {}",
        reject_launch.status()
    );
    let stored_brief = store
        .get_brief_proposal(&launched_brief.id)
        .expect("get launched brief");
    assert_eq!(
        stored_brief.status,
        BriefStatus::Launched,
        "rejected dismiss must never clobber Launched brief status"
    );
    assert_eq!(
        stored_brief.launched_run_id.as_deref(),
        Some(run_id.as_str()),
        "Launched brief run_id must remain intact"
    );

    let _ = h.hub.stop_active_swarm(&repo_a.id);
}

// =========================================================================
// INV-T1.5: Auto-Supersede of Prior Pending Interview Cards
// =========================================================================

#[tokio::test]
async fn inv_t1_5_auto_supersede_prior_pending_interviews_across_all_three_triggers() {
    if !isolated::rerun(
        "pdd_t1_card_lifecycle::inv_t1_5_auto_supersede_prior_pending_interviews_across_all_three_triggers",
    ) {
        return;
    }
    let h = T1Harness::start().await;
    let repo_a = h.hub.register_repo(&h.repo_a).expect("register repo_a");
    let repo_b = h.hub.register_repo(&h.repo_b).expect("register repo_b");
    let tok_a = h.hub.advisor_token(&repo_a.id).expect("token_a");
    let mcp_a = h.url(&format!("/advisor-mcp/{}", repo_a.id));
    let mut events_rx = h.hub.subscribe_events();

    // Sentinel cards that MUST NEVER be touched by auto-supersede on repo_a:
    // 1. A Pending interview in repo_b (cross-repo isolation)
    let repo_b_pending = h
        .hub
        .create_interview_card(&repo_b.id, "Beta Pending", &sample_questions("beta"))
        .expect("create repo_b interview");

    // 2. An already-Submitted interview in repo_a
    let submitted_a = h
        .hub
        .create_interview_card(&repo_a.id, "Already Answered", &sample_questions("sub"))
        .expect("create submitted_a");
    let sub_resp = h
        .client
        .post(h.url(&format!(
            "/api/repos/{}/interviews/{}/submit",
            repo_a.id, submitted_a.id
        )))
        .json(&json!({ "use_recommended": true }))
        .send()
        .await
        .expect("submit");
    assert_eq!(sub_resp.status(), 200);
    wait_advisor_idle(&h, &repo_a.id).await;

    let store_a = AdvisorStore::open(&h.repo_a).expect("store_a");
    let store_b = AdvisorStore::open(&h.repo_b).expect("store_b");

    // --- Trigger 1: Normal user chat message supersedes ALL prior Pending interviews ---
    let p1 = h
        .hub
        .create_interview_card(&repo_a.id, "Stale Q1", &sample_questions("s1"))
        .expect("p1");
    let p2 = h
        .hub
        .create_interview_card(&repo_a.id, "Stale Q2", &sample_questions("s2"))
        .expect("p2");
    let _ = drain_events(&mut events_rx);

    let msg_resp = h
        .client
        .post(h.url(&format!("/api/repos/{}/advisor/message", repo_a.id)))
        .json(&json!({ "text": "Actually let's pivot to a simpler REST endpoint." }))
        .send()
        .await
        .expect("POST advisor message");
    assert_eq!(msg_resp.status(), 200);
    wait_advisor_idle(&h, &repo_a.id).await;

    let evs_msg = drain_events(&mut events_rx);
    assert_eq!(
        store_a.get_interview_card(&p1.id).expect("p1").status,
        CardStatus::Dismissed,
        "prior pending interview p1 must be auto-superseded on normal chat message"
    );
    assert_eq!(
        store_a.get_interview_card(&p2.id).expect("p2").status,
        CardStatus::Dismissed,
        "prior pending interview p2 must be auto-superseded on normal chat message"
    );
    assert!(
        evs_msg.iter().any(|ev| matches!(
            ev,
            HubEvent::InterviewCardUpdated { repo_id, card }
                if repo_id == &repo_a.id && card.id == p2.id && card.status == CardStatus::Dismissed
        )),
        "auto-supersede on chat message must emit HubEvent::InterviewCardUpdated"
    );
    assert!(
        evs_msg
            .iter()
            .any(|ev| matches!(ev, HubEvent::ReposUpdated)),
        "auto-supersede on chat message must emit HubEvent::ReposUpdated"
    );
    assert_eq!(
        store_a
            .get_interview_card(&submitted_a.id)
            .expect("sub")
            .status,
        CardStatus::Submitted,
        "already-Submitted interview must remain untouched"
    );
    assert_eq!(
        store_b
            .get_interview_card(&repo_b_pending.id)
            .expect("b")
            .status,
        CardStatus::Pending,
        "other repo's Pending interview must remain untouched"
    );

    // --- Trigger 2: Creating a newer interview card (MCP `ask_interview` & direct hub method) ---
    let old_int = h
        .hub
        .create_interview_card(&repo_a.id, "Old Interview", &sample_questions("old"))
        .expect("old_int");
    let _ = drain_events(&mut events_rx);

    let mcp_int_resp = call_advisor_mcp(
        &h.client,
        &mcp_a,
        &tok_a,
        "tools/call",
        json!({
            "name": "ask_interview",
            "arguments": {
                "title": "Newer MCP Interview",
                "questions": [{
                    "id": "q_new",
                    "prompt": "Pick caching layer?",
                    "options": [
                        { "label": "In-memory", "recommended": true },
                        { "label": "SQLite", "recommended": false }
                    ]
                }]
            }
        }),
    )
    .await;
    assert_eq!(mcp_int_resp["result"]["isError"], false);
    let mcp_int_payload: Value = serde_json::from_str(
        mcp_int_resp
            .pointer("/result/content/0/text")
            .and_then(Value::as_str)
            .expect("mcp int text"),
    )
    .expect("parse mcp int payload");
    let newer_mcp_id = mcp_int_payload["card_id"]
        .as_str()
        .expect("card_id")
        .to_owned();

    let evs_int = drain_events(&mut events_rx);
    assert_eq!(
        store_a.get_interview_card(&old_int.id).expect("old").status,
        CardStatus::Dismissed,
        "MCP ask_interview must auto-supersede prior Pending interview"
    );
    assert_eq!(
        store_a
            .get_interview_card(&newer_mcp_id)
            .expect("newer")
            .status,
        CardStatus::Pending,
        "newly created interview must remain Pending"
    );
    assert!(
        evs_int.iter().any(|ev| matches!(
            ev,
            HubEvent::InterviewCardUpdated { repo_id, card }
                if repo_id == &repo_a.id
                    && card.id == old_int.id
                    && card.status == CardStatus::Dismissed
        )),
        "auto-supersede on newer interview must emit InterviewCardUpdated"
    );

    // Direct `SwarmHub::create_interview_card` also supersedes `newer_mcp_id`
    let newest_int = h
        .hub
        .create_interview_card(&repo_a.id, "Newest Direct", &sample_questions("newest"))
        .expect("newest_int");
    assert_eq!(
        store_a
            .get_interview_card(&newer_mcp_id)
            .expect("newer after direct")
            .status,
        CardStatus::Dismissed
    );
    assert_eq!(
        store_a
            .get_interview_card(&newest_int.id)
            .expect("newest")
            .status,
        CardStatus::Pending
    );

    // --- Trigger 3: Proposing a brief (MCP `propose_swarm_brief` & direct hub method) ---
    let _ = drain_events(&mut events_rx);
    let mcp_brief_resp = call_advisor_mcp(
        &h.client,
        &mcp_a,
        &tok_a,
        "tools/call",
        json!({
            "name": "propose_swarm_brief",
            "arguments": {
                "title": "Build Caching Layer",
                "goal": "Implement deterministic in-memory cache.",
                "locked_decisions": ["Bounded LRU size"],
                "proof_tier": "stateful"
            }
        }),
    )
    .await;
    assert_eq!(mcp_brief_resp["result"]["isError"], false);

    let evs_brief = drain_events(&mut events_rx);
    assert_eq!(
        store_a
            .get_interview_card(&newest_int.id)
            .expect("newest after brief")
            .status,
        CardStatus::Dismissed,
        "proposing a brief via MCP must auto-supersede prior Pending interview"
    );
    assert!(
        evs_brief.iter().any(|ev| matches!(
            ev,
            HubEvent::InterviewCardUpdated { repo_id, card }
                if repo_id == &repo_a.id
                    && card.id == newest_int.id
                    && card.status == CardStatus::Dismissed
        )),
        "auto-supersede on brief proposal must emit InterviewCardUpdated"
    );
    assert!(
        evs_brief
            .iter()
            .any(|ev| matches!(ev, HubEvent::ReposUpdated)),
        "auto-supersede on brief proposal must emit ReposUpdated"
    );

    // Direct `SwarmHub::create_brief_proposal` also supersedes prior Pending interviews
    let p_direct = h
        .hub
        .create_interview_card(&repo_a.id, "Before Direct Brief", &sample_questions("db2"))
        .expect("p_direct");
    let _ = h
        .hub
        .create_brief_proposal(
            &repo_a.id,
            "Direct Brief",
            "Direct brief goal",
            &[],
            ProofTier::Contract,
        )
        .expect("direct brief");
    assert_eq!(
        store_a
            .get_interview_card(&p_direct.id)
            .expect("p_direct")
            .status,
        CardStatus::Dismissed,
        "direct create_brief_proposal must auto-supersede prior Pending interviews"
    );

    // Final sentinel verification
    assert_eq!(
        store_a
            .get_interview_card(&submitted_a.id)
            .expect("sub final")
            .status,
        CardStatus::Submitted,
        "Submitted interview must never be touched by any auto-supersede trigger"
    );
    assert_eq!(
        store_b
            .get_interview_card(&repo_b_pending.id)
            .expect("b final")
            .status,
        CardStatus::Pending,
        "Repo B Pending interview must remain strictly isolated"
    );
}

// =========================================================================
// INV-T1.6: Advisor MCP `dismiss_card` Tool Contract
// =========================================================================

#[tokio::test]
async fn inv_t1_6_advisor_mcp_dismiss_card_tool() {
    if !isolated::rerun("pdd_t1_card_lifecycle::inv_t1_6_advisor_mcp_dismiss_card_tool") {
        return;
    }
    let h = T1Harness::start().await;
    let repo_a = h.hub.register_repo(&h.repo_a).expect("register repo_a");
    let tok_a = h.hub.advisor_token(&repo_a.id).expect("token_a");
    let mcp_a = h.url(&format!("/advisor-mcp/{}", repo_a.id));
    let mut events_rx = h.hub.subscribe_events();

    // Verify `tools/list` advertises `dismiss_card` with `card_type` and `card_id`
    let list_resp = call_advisor_mcp(&h.client, &mcp_a, &tok_a, "tools/list", json!({})).await;
    let tools = list_resp
        .pointer("/result/tools")
        .and_then(Value::as_array)
        .expect("tools array");
    let dismiss_def = tools
        .iter()
        .find(|t| t["name"] == "dismiss_card")
        .expect("advisor MCP tools/list must advertise `dismiss_card`");
    let props = dismiss_def
        .pointer("/inputSchema/properties")
        .and_then(Value::as_object)
        .expect("dismiss_card inputSchema properties");
    assert!(props.contains_key("card_type"));
    assert!(props.contains_key("card_id"));

    let store_a = AdvisorStore::open(&h.repo_a).expect("store_a");

    // Dismiss pending interview via MCP
    let int_card = h
        .hub
        .create_interview_card(&repo_a.id, "MCP Dismiss Int", &sample_questions("m1"))
        .expect("int_card");
    let _ = drain_events(&mut events_rx);

    let res_int = call_advisor_mcp(
        &h.client,
        &mcp_a,
        &tok_a,
        "tools/call",
        json!({
            "name": "dismiss_card",
            "arguments": { "card_type": "interview", "card_id": int_card.id }
        }),
    )
    .await;
    assert_eq!(res_int["result"]["isError"], false);
    assert_eq!(
        store_a
            .get_interview_card(&int_card.id)
            .expect("int after mcp")
            .status,
        CardStatus::Dismissed
    );
    let evs = drain_events(&mut events_rx);
    assert!(evs.iter().any(|ev| matches!(ev, HubEvent::ReposUpdated)));

    // Dismiss pending brief via MCP
    let brief = h
        .hub
        .create_brief_proposal(
            &repo_a.id,
            "MCP Dismiss Brief",
            "Temporary brief",
            &[],
            ProofTier::Contract,
        )
        .expect("brief");
    let res_brief = call_advisor_mcp(
        &h.client,
        &mcp_a,
        &tok_a,
        "tools/call",
        json!({
            "name": "dismiss_card",
            "arguments": { "card_type": "brief", "card_id": brief.id }
        }),
    )
    .await;
    assert_eq!(res_brief["result"]["isError"], false);
    assert_eq!(
        store_a
            .get_brief_proposal(&brief.id)
            .expect("brief after mcp")
            .status,
        BriefStatus::Dismissed
    );

    // Reject Submitted interview via MCP
    let sub_int = h
        .hub
        .create_interview_card(&repo_a.id, "Submitted Int", &sample_questions("m2"))
        .expect("sub_int");
    let sub_resp = h
        .client
        .post(h.url(&format!(
            "/api/repos/{}/interviews/{}/submit",
            repo_a.id, sub_int.id
        )))
        .json(&json!({ "use_recommended": true }))
        .send()
        .await
        .expect("submit");
    assert_eq!(sub_resp.status(), 200);
    wait_advisor_idle(&h, &repo_a.id).await;

    let err_sub = call_advisor_mcp(
        &h.client,
        &mcp_a,
        &tok_a,
        "tools/call",
        json!({
            "name": "dismiss_card",
            "arguments": { "card_type": "interview", "card_id": sub_int.id }
        }),
    )
    .await;
    assert_eq!(
        err_sub["result"]["isError"], true,
        "MCP dismiss_card must reject dismissing a Submitted interview"
    );
    assert_eq!(
        store_a.get_interview_card(&sub_int.id).expect("sub").status,
        CardStatus::Submitted
    );

    // Reject Launched brief via MCP
    let launched = h
        .hub
        .create_brief_proposal(
            &repo_a.id,
            "Launched MCP Brief",
            "Live run goal",
            &[],
            ProofTier::Stateful,
        )
        .expect("launched");
    let _ = h
        .hub
        .launch_brief(&repo_a.id, &launched.id, None, None, None)
        .expect("launch");

    let err_launched = call_advisor_mcp(
        &h.client,
        &mcp_a,
        &tok_a,
        "tools/call",
        json!({
            "name": "dismiss_card",
            "arguments": { "card_type": "brief", "card_id": launched.id }
        }),
    )
    .await;
    assert_eq!(
        err_launched["result"]["isError"], true,
        "MCP dismiss_card must reject dismissing a Launched brief"
    );
    assert_eq!(
        store_a
            .get_brief_proposal(&launched.id)
            .expect("launched")
            .status,
        BriefStatus::Launched
    );

    // Reject invalid card_type and missing card_id
    let err_type = call_advisor_mcp(
        &h.client,
        &mcp_a,
        &tok_a,
        "tools/call",
        json!({
            "name": "dismiss_card",
            "arguments": { "card_type": "bogus", "card_id": brief.id }
        }),
    )
    .await;
    assert_eq!(err_type["result"]["isError"], true);

    let err_missing = call_advisor_mcp(
        &h.client,
        &mcp_a,
        &tok_a,
        "tools/call",
        json!({
            "name": "dismiss_card",
            "arguments": { "card_type": "interview", "card_id": "int-does-not-exist" }
        }),
    )
    .await;
    assert_eq!(err_missing["result"]["isError"], true);

    let _ = h.hub.stop_active_swarm(&repo_a.id);
}
