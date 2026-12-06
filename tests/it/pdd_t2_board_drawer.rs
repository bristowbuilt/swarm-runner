//! PDD Phase 1 executable proof suite for T2 (`campaign-t2-in-board-brief-preview-interv`):
//! In-Board Brief Preview & Interview Drawer + Full Plan Payload Embedding on `/api/board`.
//!
//! Universal invariants covered:
//! - INV-T2.1: `GET /api/board` embeds the full `brief` object (`id`, `title`, `goal`,
//!   `locked_decisions`, `proof_tier`, `status`, `created_at_utc`) on `plan` cards with
//!   `kind == "brief"`, preserves all existing `HubBoardCard` fields, and omits `interview`.
//! - INV-T2.2: `GET /api/board` embeds the full `interview` object (`id`, `title`, `questions`,
//!   `status`, `answers`, `created_at_utc`) on `plan` cards with `kind == "interview"`, preserves
//!   all existing `HubBoardCard` fields, and omits `brief`.
//! - INV-T2.3: Non-plan cards (`in_progress` swarm, `needs_you` interrupted/blocked run, `done`
//!   completed/stopped run) strictly omit BOTH `brief` and `interview` keys from JSON output
//!   (`skip_serializing_if = "Option::is_none"`), keeping `HubBoardCard` backward-compatible.
//! - INV-T2.4: Seeded property tests prove arbitrary valid `BriefProposal` and `InterviewCard`
//!   payloads (multi-line Markdown, locked decisions, all 4 `ProofTier` values, 1..=4 questions)
//!   round-trip losslessly through `GET /api/board`.
//! - INV-T2.5: Launching or dismissing a brief immediately removes it from `column == "plan"` on
//!   `GET /api/board` and emits `HubEvent::ReposUpdated`.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::too_many_lines,
    clippy::similar_names,
    reason = "PDD proof suite assertions use expect/unwrap for direct failure diagnostics"
)]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use proptest::prelude::*;
use proptest::test_runner::{Config as ProptestConfig, RngSeed};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::broadcast;
use tower::ServiceExt;

use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::{AdvisorStore, HubBoardCard, HubEvent, RunRecord, SwarmHub};
use swarm_runner::adapters::hub_web::build_hub_router;
use swarm_runner::core::advisor::{
    BriefProposal, BriefStatus, CardStatus, InterviewCard, InterviewOption, InterviewQuestion,
};
use swarm_runner::core::types::ProofTier;

fn init_temp_git_repo(dir: &Path) {
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "pdd-t2@test.local"][..],
        &["config", "user.name", "PDD T2"][..],
    ] {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git init");
        assert!(status.success());
    }
    std::fs::write(dir.join("README.md"), "# t2 board drawer repo\n").expect("write readme");
    for args in [&["add", "."][..], &["commit", "-q", "-m", "initial"][..]] {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git commit");
        assert!(status.success());
    }
}

#[derive(Debug, Default)]
struct StubExecutor;

impl TurnExecutor for StubExecutor {
    fn execute_turn(&self, _req: TurnRequest) -> BoxTurnFuture<'_> {
        Box::pin(async move {
            Ok(TurnOutcome {
                session_id: Some("t2-sess".to_owned()),
                final_text: "end_turn".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

struct T2Harness {
    _tmp: TempDir,
    repo_a: PathBuf,
    hub: Arc<SwarmHub<StubExecutor>>,
    base_url: String,
    client: reqwest::Client,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for T2Harness {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl T2Harness {
    async fn start() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let hub_home = tmp.path().join("hub-home");
        let repo_a = tmp.path().join("repo-board");
        std::fs::create_dir_all(&repo_a).expect("mkdir repo_a");
        init_temp_git_repo(&repo_a);

        let hub = Arc::new(
            SwarmHub::open(crate::with_saved_models(hub_home), Arc::new(StubExecutor))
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
            repo_a,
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

fn assert_common_board_fields(card: &Value, expected_col: &str, expected_kind: &str) {
    let obj = card.as_object().expect("board card must be JSON object");
    for field in [
        "id",
        "column",
        "kind",
        "repo_id",
        "repo_name",
        "title",
        "subtitle",
        "badge",
        "target_tab",
        "timestamp_utc",
    ] {
        assert!(
            obj.get(field).is_some_and(Value::is_string),
            "board card must preserve string field '{field}', got {card}"
        );
    }
    assert_eq!(card["column"], expected_col);
    assert_eq!(card["kind"], expected_kind);
}

fn proof_tier_strategy() -> impl Strategy<Value = ProofTier> {
    prop_oneof![
        Just(ProofTier::Stateful),
        Just(ProofTier::Formal),
        Just(ProofTier::Contract),
        Just(ProofTier::None),
    ]
}

// =========================================================================
// INV-T2.1, INV-T2.2, INV-T2.3: Full Plan Embedding & Non-Plan Omission
// =========================================================================

#[tokio::test]
async fn inv_t2_1_t2_2_t2_3_board_embeds_full_brief_and_interview_and_omits_on_non_plan() {
    let h = T2Harness::start().await;
    let repo = h.hub.register_repo(&h.repo_a).expect("register repo");

    let questions = vec![
        InterviewQuestion {
            id: "q_auth".to_owned(),
            prompt: "Which token format should we use?".to_owned(),
            multi_select: false,
            options: vec![
                InterviewOption {
                    label: "Signed JWT (Ed25519)".to_owned(),
                    recommended: true,
                },
                InterviewOption {
                    label: "Opaque session token".to_owned(),
                    recommended: false,
                },
            ],
        },
        InterviewQuestion {
            id: "q_scopes".to_owned(),
            prompt: "Which scopes should be enabled initially?".to_owned(),
            multi_select: true,
            options: vec![
                InterviewOption {
                    label: "read:repos".to_owned(),
                    recommended: true,
                },
                InterviewOption {
                    label: "write:runs".to_owned(),
                    recommended: false,
                },
                InterviewOption {
                    label: "admin:settings".to_owned(),
                    recommended: false,
                },
            ],
        },
    ];
    let created_int = h
        .hub
        .create_interview_card(&repo.id, "Auth & Scope Decisions", &questions)
        .expect("create interview");

    let decisions = vec![
        "Strictly self-contained HTML".to_owned(),
        "Zero external CDN assets".to_owned(),
    ];
    let created_brief = h
        .hub
        .create_brief_proposal(
            &repo.id,
            "Build In-Board Drawer",
            "## Scope\n- Render Markdown preview in drawer\n- Allow editing title, goal, and tier",
            &decisions,
            ProofTier::Formal,
        )
        .expect("create brief");

    // Re-create a Pending interview after brief creation in case T1 auto-supersede is active:
    // creating a newer interview keeps BOTH a Pending brief AND a Pending interview on `plan`.
    let active_int = h
        .hub
        .create_interview_card(&repo.id, "Follow-up Design Questions", &questions)
        .expect("create active interview");
    let _ = created_int;

    // Seed non-plan cards: completed ("done"), interrupted ("needs_you"), and active ("in_progress")
    let store = AdvisorStore::open(&h.repo_a).expect("open store");
    let run_dir = |id: &str| h.repo_a.join(".swarm/runs").join(id).display().to_string();
    store
        .upsert_run_record(&RunRecord {
            run_id: "run-done-01".to_owned(),
            title: "Completed Migration".to_owned(),
            goal: "Migrate schema".to_owned(),
            run_dir: run_dir("run-done-01"),
            proof_tier: ProofTier::Contract,
            workflow_mode: swarm_runner::core::types::WorkflowMode::Standard,
            status: "completed".to_owned(),
            started_at_utc: "2026-12-01T10:00:00Z".to_owned(),
            finished_at_utc: Some("2026-12-01T10:15:00Z".to_owned()),
            summary: "All tests green.".to_owned(),
        })
        .expect("upsert completed run");
    store
        .upsert_run_record(&RunRecord {
            run_id: "run-int-02".to_owned(),
            title: "Interrupted Refactor".to_owned(),
            goal: "Refactor parser".to_owned(),
            run_dir: run_dir("run-int-02"),
            proof_tier: ProofTier::Stateful,
            workflow_mode: swarm_runner::core::types::WorkflowMode::Standard,
            status: "interrupted".to_owned(),
            started_at_utc: "2026-12-01T11:00:00Z".to_owned(),
            finished_at_utc: Some("2026-12-01T11:05:00Z".to_owned()),
            summary: "Interrupted by restart.".to_owned(),
        })
        .expect("upsert interrupted run");

    let running_brief = h
        .hub
        .create_brief_proposal(
            &repo.id,
            "Active Running Swarm",
            "Run live swarm card test",
            &[],
            ProofTier::Stateful,
        )
        .expect("create running brief");
    let _running_rec = h
        .hub
        .launch_brief(&repo.id, &running_brief.id, None, None, None)
        .expect("launch running brief");

    // Re-create active interview AFTER launch_brief (in case launch or create_brief superseded it)
    let pending_int = if store
        .get_interview_card(&active_int.id)
        .expect("get active_int")
        .status
        == CardStatus::Pending
    {
        active_int
    } else {
        h.hub
            .create_interview_card(&repo.id, "Follow-up Design Questions", &questions)
            .expect("recreate pending interview")
    };

    let board: Value = h
        .client
        .get(h.url("/api/board"))
        .send()
        .await
        .expect("GET /api/board")
        .json()
        .await
        .expect("board json");
    let cards = board["cards"].as_array().expect("cards array");

    // Backward compatibility: every card still deserializes cleanly into `HubBoardCard`
    for c in cards {
        let parsed: HubBoardCard =
            serde_json::from_value(c.clone()).expect("HubBoardCard must remain deserializable");
        assert_ne!(parsed.id, "");
    }

    // INV-T2.1: Plan brief card embeds full `brief` object and omits `interview`
    let brief_card = cards
        .iter()
        .find(|c| c["id"] == created_brief.id)
        .expect("pending brief must appear in /api/board");
    assert_common_board_fields(brief_card, "plan", "brief");
    assert_eq!(brief_card["repo_id"], repo.id);
    assert_eq!(brief_card["title"], created_brief.title);
    let brief_obj = brief_card
        .get("brief")
        .expect("plan brief card MUST embed full `brief` object");
    let decoded_brief: BriefProposal = serde_json::from_value(brief_obj.clone())
        .expect("embedded `brief` must decode as BriefProposal");
    assert_eq!(decoded_brief.id, created_brief.id);
    assert_eq!(decoded_brief.title, created_brief.title);
    assert_eq!(decoded_brief.goal, created_brief.goal);
    assert_eq!(
        decoded_brief.locked_decisions,
        created_brief.locked_decisions
    );
    assert_eq!(decoded_brief.proof_tier, ProofTier::Formal);
    assert_eq!(decoded_brief.status, BriefStatus::Pending);
    assert_eq!(decoded_brief.created_at_utc, created_brief.created_at_utc);
    assert!(
        !brief_card
            .as_object()
            .expect("obj")
            .contains_key("interview"),
        "brief card must omit `interview` key in JSON"
    );

    // INV-T2.2: Plan interview card embeds full `interview` object and omits `brief`
    let int_card = cards
        .iter()
        .find(|c| c["id"] == pending_int.id)
        .expect("pending interview must appear in /api/board");
    assert_common_board_fields(int_card, "plan", "interview");
    assert_eq!(int_card["repo_id"], repo.id);
    let int_obj = int_card
        .get("interview")
        .expect("plan interview card MUST embed full `interview` object");
    let decoded_int: InterviewCard = serde_json::from_value(int_obj.clone())
        .expect("embedded `interview` must decode as InterviewCard");
    assert_eq!(decoded_int.id, pending_int.id);
    assert_eq!(decoded_int.title, pending_int.title);
    assert_eq!(decoded_int.questions, questions);
    assert_eq!(decoded_int.status, CardStatus::Pending);
    assert_eq!(decoded_int.created_at_utc, pending_int.created_at_utc);
    assert!(
        !int_card.as_object().expect("obj").contains_key("brief"),
        "interview card must omit `brief` key in JSON"
    );

    // INV-T2.3: Non-plan cards strictly omit BOTH `brief` and `interview`
    let non_plan: Vec<&Value> = cards.iter().filter(|c| c["column"] != "plan").collect();
    assert!(
        non_plan.iter().any(|c| c["column"] == "in_progress"),
        "expected an in_progress swarm card"
    );
    assert!(
        non_plan.iter().any(|c| c["column"] == "needs_you"),
        "expected a needs_you interrupted run card"
    );
    assert!(
        non_plan.iter().any(|c| c["column"] == "done"),
        "expected a done run card"
    );
    for card in non_plan {
        let obj = card.as_object().expect("non-plan card object");
        assert!(
            !obj.contains_key("brief"),
            "non-plan card ({}/{}) must omit `brief` in JSON",
            card["column"],
            card["kind"]
        );
        assert!(
            !obj.contains_key("interview"),
            "non-plan card ({}/{}) must omit `interview` in JSON",
            card["column"],
            card["kind"]
        );
    }

    let _ = h.hub.stop_active_swarm(&repo.id);
}

// =========================================================================
// INV-T2.4: Seeded Proptest Lossless Round-Trip Through `GET /api/board`
// =========================================================================

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 24,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_7201_0001),
        ..ProptestConfig::default()
    })]

    /// INV-T2.4a: Arbitrary valid `BriefProposal` payloads round-trip losslessly via `GET /api/board`.
    #[test]
    fn inv_t2_4_brief_payload_lossless_roundtrip_on_board(
        title in "[A-Za-z0-9][A-Za-z0-9 _-]{2,40}",
        goal_lines in prop::collection::vec("[A-Za-z0-9][A-Za-z0-9 *`.,:_/-]{3,60}", 1..=5),
        decisions in prop::collection::vec("[A-Za-z0-9][A-Za-z0-9 _:-]{2,40}", 0..=4),
        tier in proof_tier_strategy(),
    ) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio rt");
        rt.block_on(async {
            let tmp = TempDir::new().expect("tempdir");
            let repo_dir = tmp.path().join("prop-repo");
            std::fs::create_dir_all(&repo_dir).expect("mkdir");
            let hub = Arc::new(
                SwarmHub::open(crate::with_saved_models(tmp.path().join("hub")), Arc::new(StubExecutor)).expect("open hub"),
            );
            let reg = hub.register_repo(&repo_dir).expect("register");
            let goal = goal_lines.join("\n- ");
            let created = hub
                .create_brief_proposal(&reg.id, &title, &goal, &decisions, tier)
                .expect("create brief");

            let router = build_hub_router(Arc::clone(&hub));
            let resp = router
                .oneshot(
                    Request::builder()
                        .uri("/api/board")
                        .body(Body::empty())
                        .expect("req"),
                )
                .await
                .expect("oneshot");
            assert_eq!(resp.status(), StatusCode::OK);
            let body = to_bytes(resp.into_body(), 2 * 1024 * 1024)
                .await
                .expect("body");
            let board: Value = serde_json::from_slice(&body).expect("json");
            let card = board["cards"]
                .as_array()
                .expect("cards")
                .iter()
                .find(|c| c["id"] == created.id)
                .expect("brief card present");

            assert_eq!(card["column"], "plan");
            assert_eq!(card["kind"], "brief");
            let embedded = card
                .get("brief")
                .expect("plan brief card must embed `brief` object");
            let decoded: BriefProposal =
                serde_json::from_value(embedded.clone()).expect("decode embedded brief");
            assert_eq!(decoded, created);
            assert!(!card.as_object().expect("obj").contains_key("interview"));
        });
    }

    /// INV-T2.4b: Arbitrary valid `InterviewCard` payloads round-trip losslessly via `GET /api/board`.
    #[test]
    fn inv_t2_4_interview_payload_lossless_roundtrip_on_board(
        title in "[A-Za-z0-9][A-Za-z0-9 _-]{2,36}",
        q_count in 1usize..=4,
        opt_count in 2usize..=5,
        multi in any::<bool>(),
    ) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio rt");
        rt.block_on(async {
            let tmp = TempDir::new().expect("tempdir");
            let repo_dir = tmp.path().join("prop-int-repo");
            std::fs::create_dir_all(&repo_dir).expect("mkdir");
            let hub = Arc::new(
                SwarmHub::open(crate::with_saved_models(tmp.path().join("hub")), Arc::new(StubExecutor)).expect("open hub"),
            );
            let reg = hub.register_repo(&repo_dir).expect("register");
            let questions: Vec<InterviewQuestion> = (0..q_count)
                .map(|qi| InterviewQuestion {
                    id: format!("q{qi}"),
                    prompt: format!("Decision question #{qi}?"),
                    multi_select: multi && qi % 2 == 0,
                    options: (0..opt_count)
                        .map(|oi| InterviewOption {
                            label: format!("Choice {qi}-{oi}"),
                            recommended: oi == 0,
                        })
                        .collect(),
                })
                .collect();
            let created = hub
                .create_interview_card(&reg.id, &title, &questions)
                .expect("create interview");

            let router = build_hub_router(Arc::clone(&hub));
            let resp = router
                .oneshot(
                    Request::builder()
                        .uri("/api/board")
                        .body(Body::empty())
                        .expect("req"),
                )
                .await
                .expect("oneshot");
            assert_eq!(resp.status(), StatusCode::OK);
            let body = to_bytes(resp.into_body(), 2 * 1024 * 1024)
                .await
                .expect("body");
            let board: Value = serde_json::from_slice(&body).expect("json");
            let card = board["cards"]
                .as_array()
                .expect("cards")
                .iter()
                .find(|c| c["id"] == created.id)
                .expect("interview card present");

            assert_eq!(card["column"], "plan");
            assert_eq!(card["kind"], "interview");
            let embedded = card
                .get("interview")
                .expect("plan interview card must embed `interview` object");
            let decoded: InterviewCard =
                serde_json::from_value(embedded.clone()).expect("decode embedded interview");
            assert_eq!(decoded, created);
            assert!(!card.as_object().expect("obj").contains_key("brief"));
        });
    }
}

// =========================================================================
// INV-T2.5: Launching or Dismissing a Brief Removes It from Plan + Emits ReposUpdated
// =========================================================================

#[tokio::test]
async fn inv_t2_5_launch_or_dismiss_brief_removes_from_plan_and_emits_repos_updated() {
    let h = T2Harness::start().await;
    let repo = h.hub.register_repo(&h.repo_a).expect("register repo");
    let mut events_rx = h.hub.subscribe_events();

    let b_dismiss = h
        .hub
        .create_brief_proposal(
            &repo.id,
            "Brief To Dismiss",
            "Dismissed brief goal",
            &["Drop this".to_owned()],
            ProofTier::Contract,
        )
        .expect("b_dismiss");
    let b_launch = h
        .hub
        .create_brief_proposal(
            &repo.id,
            "Brief To Launch",
            "Launched brief goal",
            &["Ship cleanly".to_owned()],
            ProofTier::Stateful,
        )
        .expect("b_launch");

    let board0: Value = h
        .client
        .get(h.url("/api/board"))
        .send()
        .await
        .expect("board0")
        .json()
        .await
        .expect("json");
    let plan_ids0: Vec<&str> = board0["cards"]
        .as_array()
        .expect("cards")
        .iter()
        .filter(|c| c["column"] == "plan")
        .filter_map(|c| c["id"].as_str())
        .collect();
    assert!(plan_ids0.contains(&b_dismiss.id.as_str()));
    assert!(plan_ids0.contains(&b_launch.id.as_str()));

    // Dismiss `b_dismiss` -> immediately removed from `plan` + `ReposUpdated` emitted
    let _ = drain_events(&mut events_rx);
    let resp_dismiss = h
        .client
        .post(h.url(&format!(
            "/api/repos/{}/briefs/{}/dismiss",
            repo.id, b_dismiss.id
        )))
        .send()
        .await
        .expect("dismiss");
    assert_eq!(resp_dismiss.status(), 200);
    let evs_dismiss = drain_events(&mut events_rx);
    assert!(
        evs_dismiss
            .iter()
            .any(|ev| matches!(ev, HubEvent::ReposUpdated)),
        "dismissing a brief must emit HubEvent::ReposUpdated so the Kanban board refreshes immediately"
    );

    let board1: Value = h
        .client
        .get(h.url("/api/board"))
        .send()
        .await
        .expect("board1")
        .json()
        .await
        .expect("json");
    let plan_ids1: Vec<&str> = board1["cards"]
        .as_array()
        .expect("cards")
        .iter()
        .filter(|c| c["column"] == "plan")
        .filter_map(|c| c["id"].as_str())
        .collect();
    assert!(
        !plan_ids1.contains(&b_dismiss.id.as_str()),
        "dismissed brief must immediately disappear from `plan` on /api/board"
    );
    assert!(plan_ids1.contains(&b_launch.id.as_str()));

    // Launch `b_launch` -> immediately removed from `plan` + `ReposUpdated` emitted
    let _ = drain_events(&mut events_rx);
    let resp_launch = h
        .client
        .post(h.url(&format!(
            "/api/repos/{}/briefs/{}/launch",
            repo.id, b_launch.id
        )))
        .json(&json!({}))
        .send()
        .await
        .expect("launch");
    assert_eq!(resp_launch.status(), 200);
    let evs_launch = drain_events(&mut events_rx);
    assert!(
        evs_launch
            .iter()
            .any(|ev| matches!(ev, HubEvent::ReposUpdated)),
        "launching a brief must emit HubEvent::ReposUpdated"
    );

    let board2: Value = h
        .client
        .get(h.url("/api/board"))
        .send()
        .await
        .expect("board2")
        .json()
        .await
        .expect("json");
    let plan_ids2: Vec<&str> = board2["cards"]
        .as_array()
        .expect("cards")
        .iter()
        .filter(|c| c["column"] == "plan")
        .filter_map(|c| c["id"].as_str())
        .collect();
    assert!(
        !plan_ids2.contains(&b_launch.id.as_str()),
        "launched brief must immediately disappear from `plan` on /api/board"
    );

    let _ = h.hub.stop_active_swarm(&repo.id);
}
