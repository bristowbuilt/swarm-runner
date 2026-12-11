//! PDD Phase 1 executable specification for T4 (`campaign-t4-fix-pdd-sign-off-human-needs`).
//!
//! Universal Laws & Proof Obligations:
//! - INV-T4-1 (Pure Human Sign-Off Decision): `spec_needs_human_signoff` strictly obeys
//!   locked/signed-off dominance, interactive & `@human` escalation dominance, autonomous Phase 1
//!   progress & live-reviewer coverage, roster permutation invariance, killed-member irrelevance,
//!   and escalation monotonicity across seeded property tests.
//! - INV-T4-2 (Autonomous Phase 1 Stays `In Progress`): An active autonomous swarm with unsigned
//!   specs and either a `Working` Phase 1 member (`spec-author`/`spec-challenger`/`reviewer`/
//!   `coordinator`) or a non-killed `reviewer` reports `pending_pdd_approvals == 0`,
//!   `stage` in `{"spec", "reviewing"}` (never `"needs_signoff"`), and board column `"in_progress"`.
//! - INV-T4-3 (Parked Swarm Without Reviewer Escalates to `needs_signoff`): When all members are
//!   parked (`Waiting`/`Stopped`) with an unsigned spec and zero non-killed `reviewer`, `/api/repos`
//!   reports `stage == "needs_signoff"` and `pending_pdd_approvals >= 1`, `/api/board` places the
//!   swarm in `"needs_you"`, and interactive approval via `/api/pdd/approve` clears the blocker.
//! - INV-T4-4 (Actionable `@human` / `@owner` Escalation): An unresolved `@human` or `@owner` post
//!   transitions `stage` to `"needs_human"`, moves the board card to `"needs_you"`, surfaces sender,
//!   `#seq`, and message text preview in BOTH `/api/board` subtitle and `/api/repos` attention
//!   metadata, and clears cleanly once `@owner` replies via `/api/human/post`.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::too_many_lines,
    clippy::similar_names,
    reason = "PDD proof suite assertions use expect/unwrap for direct failure diagnostics"
)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::watch;

use swarm_runner::adapters::broker::AddWorkerParams;
use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::SwarmHub;
use swarm_runner::adapters::hub_web::build_hub_router;
use swarm_runner::core::pdd::{
    MemberStatusSummary, PddSignoffContext, SignOffMode, spec_needs_human_signoff,
};
use swarm_runner::core::types::{MemberName, MemberState, ProofTier, RoleId, WorkspaceMode};

// =========================================================================
// Independent Reference Oracle & Proptest Strategies
// =========================================================================

fn reference_spec_needs_human_signoff(ctx: &PddSignoffContext<'_>) -> bool {
    if ctx.is_locked || ctx.has_sign_off {
        return false;
    }
    if ctx.sign_off_mode == SignOffMode::Interactive || ctx.has_unresolved_human_escalation {
        return true;
    }
    let phase1_working = ctx.members.iter().any(|m| {
        matches!(
            m.role,
            RoleId::SpecAuthor | RoleId::Reviewer | RoleId::Coordinator
        ) && m.state == MemberState::Working
    });
    let has_live_reviewer = ctx
        .members
        .iter()
        .any(|m| m.role == RoleId::Reviewer && m.state != MemberState::Killed);
    !(phase1_working || has_live_reviewer)
}

fn arb_role() -> impl Strategy<Value = RoleId> {
    prop_oneof![
        Just(RoleId::Coordinator),
        Just(RoleId::SpecAuthor),
        Just(RoleId::Builder),
        Just(RoleId::Reviewer),
        Just(RoleId::Qa),
        Just(RoleId::VisualCritic),
        Just(RoleId::FormalVerifier),
        Just(RoleId::Helper),
        Just(RoleId::Scout),
    ]
}

fn arb_member_state() -> impl Strategy<Value = MemberState> {
    prop_oneof![
        Just(MemberState::Waiting),
        Just(MemberState::Working),
        Just(MemberState::Stopped),
        Just(MemberState::Killed),
    ]
}

fn arb_member_summary() -> impl Strategy<Value = MemberStatusSummary> {
    (arb_role(), arb_member_state()).prop_map(|(role, state)| MemberStatusSummary { role, state })
}

fn arb_sign_off_mode() -> impl Strategy<Value = SignOffMode> {
    prop_oneof![
        Just(SignOffMode::Interactive),
        Just(SignOffMode::Autonomous)
    ]
}

// =========================================================================
// INV-T4-1: Seeded Property-Based Proofs on Pure Sign-Off Logic
// =========================================================================

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 512,
        rng_seed: RngSeed::Fixed(0x5434_5044_4453_4947),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn inv_t4_1_pure_human_signoff_oracle_and_algebraic_laws(
        is_locked in any::<bool>(),
        has_sign_off in any::<bool>(),
        sign_off_mode in arb_sign_off_mode(),
        has_unresolved_human_escalation in any::<bool>(),
        members in prop::collection::vec(arb_member_summary(), 0..=12),
        extra_killed_role in arb_role(),
    ) {
        let ctx = PddSignoffContext {
            is_locked,
            has_sign_off,
            sign_off_mode,
            has_unresolved_human_escalation,
            members: &members,
        };
        let actual = spec_needs_human_signoff(&ctx);
        let expected = reference_spec_needs_human_signoff(&ctx);
        prop_assert_eq!(actual, expected, "spec_needs_human_signoff diverged from universal law");

        // Law 1: Locked or signed-off specs NEVER need human sign-off.
        if is_locked || has_sign_off {
            prop_assert!(!actual, "locked or signed-off spec must never require human sign-off");
        }

        // Law 2: Interactive mode or unresolved @human escalation ALWAYS requires human sign-off
        // when the spec is unsigned and unlocked.
        if !is_locked
            && !has_sign_off
            && (sign_off_mode == SignOffMode::Interactive || has_unresolved_human_escalation)
        {
            prop_assert!(
                actual,
                "unsigned unlocked spec under interactive mode or @human escalation must require human sign-off"
            );
        }

        // Law 3: Order invariance — reversing the member roster must never change the decision.
        let reversed: Vec<MemberStatusSummary> = members.iter().copied().rev().collect();
        let rev_ctx = PddSignoffContext {
            members: &reversed,
            ..ctx
        };
        prop_assert_eq!(
            spec_needs_human_signoff(&rev_ctx),
            actual,
            "roster permutation must not alter sign-off decision"
        );

        // Law 4: Killed-member irrelevance — adding any Killed member never alters the decision.
        let mut with_killed = members.clone();
        with_killed.push(MemberStatusSummary {
            role: extra_killed_role,
            state: MemberState::Killed,
        });
        let killed_ctx = PddSignoffContext {
            members: &with_killed,
            ..ctx
        };
        prop_assert_eq!(
            spec_needs_human_signoff(&killed_ctx),
            actual,
            "adding a Killed member must never alter sign-off decision"
        );

        // Law 5: Escalation monotonicity — enabling @human escalation never reduces human need.
        let escalated_ctx = PddSignoffContext {
            has_unresolved_human_escalation: true,
            ..ctx
        };
        if actual {
            prop_assert!(
                spec_needs_human_signoff(&escalated_ctx),
                "unresolved @human escalation must never decrease sign-off need"
            );
        }

        // Law 6: Live Reviewer coverage — in Autonomous mode with no @human escalation, adding
        // a non-Killed Reviewer guarantees autonomous coverage (returns false).
        if sign_off_mode == SignOffMode::Autonomous && !has_unresolved_human_escalation {
            let mut with_reviewer = members.clone();
            with_reviewer.push(MemberStatusSummary {
                role: RoleId::Reviewer,
                state: MemberState::Waiting,
            });
            let rev_covered_ctx = PddSignoffContext {
                members: &with_reviewer,
                ..ctx
            };
            prop_assert!(
                !spec_needs_human_signoff(&rev_covered_ctx),
                "non-killed Reviewer in Autonomous mode without @human escalation must cover sign-off"
            );
        }
    }
}

#[test]
fn inv_t4_1_boundary_cases_pure_human_signoff() {
    // 1. Empty roster, unsigned & unlocked -> needs human sign-off
    let empty_ctx = PddSignoffContext {
        is_locked: false,
        has_sign_off: false,
        sign_off_mode: SignOffMode::Autonomous,
        has_unresolved_human_escalation: false,
        members: &[],
    };
    assert!(spec_needs_human_signoff(&empty_ctx));

    // 2. Working spec-author in Autonomous mode -> autonomous Phase 1 in progress (false)
    let working_author = [MemberStatusSummary {
        role: RoleId::SpecAuthor,
        state: MemberState::Working,
    }];
    assert!(!spec_needs_human_signoff(&PddSignoffContext {
        members: &working_author,
        ..empty_ctx
    }));

    // 3. Working coordinator in Autonomous mode -> autonomous Phase 1 in progress (false)
    let working_coordinator = [MemberStatusSummary {
        role: RoleId::Coordinator,
        state: MemberState::Working,
    }];
    assert!(!spec_needs_human_signoff(&PddSignoffContext {
        members: &working_coordinator,
        ..empty_ctx
    }));

    // 4. Parked Waiting Reviewer in Autonomous mode -> Reviewer covers sign-off (false)
    let waiting_reviewer = [MemberStatusSummary {
        role: RoleId::Reviewer,
        state: MemberState::Waiting,
    }];
    assert!(!spec_needs_human_signoff(&PddSignoffContext {
        members: &waiting_reviewer,
        ..empty_ctx
    }));

    // 5. Killed Reviewer + parked SpecAuthor -> no live Reviewer, no Phase 1 working -> true
    let killed_reviewer = [
        MemberStatusSummary {
            role: RoleId::SpecAuthor,
            state: MemberState::Waiting,
        },
        MemberStatusSummary {
            role: RoleId::Reviewer,
            state: MemberState::Killed,
        },
    ];
    assert!(spec_needs_human_signoff(&PddSignoffContext {
        members: &killed_reviewer,
        ..empty_ctx
    }));

    // 6. Working Builder alone with parked SpecAuthor & no Reviewer -> Phase 1 stalled -> true
    let working_builder_only = [
        MemberStatusSummary {
            role: RoleId::SpecAuthor,
            state: MemberState::Waiting,
        },
        MemberStatusSummary {
            role: RoleId::Builder,
            state: MemberState::Working,
        },
    ];
    assert!(spec_needs_human_signoff(&PddSignoffContext {
        members: &working_builder_only,
        ..empty_ctx
    }));

    // 7. Interactive mode overrides working SpecAuthor -> true
    assert!(spec_needs_human_signoff(&PddSignoffContext {
        sign_off_mode: SignOffMode::Interactive,
        members: &working_author,
        ..empty_ctx
    }));

    // 8. Locked spec overrides Interactive mode & @human escalation -> false
    assert!(!spec_needs_human_signoff(&PddSignoffContext {
        is_locked: true,
        has_sign_off: false,
        sign_off_mode: SignOffMode::Interactive,
        has_unresolved_human_escalation: true,
        members: &[],
    }));
}

// =========================================================================
// Shared E2E Hub Harness with Controllable Turn Gate
// =========================================================================

fn init_temp_git_repo(dir: &Path) {
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "pdd-t4@test.local"][..],
        &["config", "user.name", "PDD T4 Test"][..],
    ] {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git init");
        assert!(status.success());
    }
    std::fs::write(dir.join("README.md"), "# t4 pdd banner test repo\n").expect("write readme");
    for args in [&["add", "."][..], &["commit", "-q", "-m", "initial"][..]] {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git commit");
        assert!(status.success());
    }
}

/// Deterministic executor that can hold named members inside `execute_turn`
/// (authentically `MemberState::Working` in the live supervisor) until released.
#[derive(Debug, Default)]
struct GatedExecutor {
    gates: Mutex<BTreeMap<String, watch::Sender<bool>>>,
}

impl GatedExecutor {
    fn hold_member(&self, name: &str) {
        let (tx, _rx) = watch::channel(false);
        self.gates
            .lock()
            .expect("lock gates")
            .insert(name.to_owned(), tx);
    }

    fn release_member(&self, name: &str) {
        if let Some(tx) = self.gates.lock().expect("lock gates").get(name) {
            let _ = tx.send(true);
        }
    }

    fn release_all(&self) {
        for tx in self.gates.lock().expect("lock gates").values() {
            let _ = tx.send(true);
        }
    }
}

impl TurnExecutor for GatedExecutor {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        let maybe_rx = self
            .gates
            .lock()
            .expect("lock gates")
            .get(req.member.as_str())
            .map(watch::Sender::subscribe);
        Box::pin(async move {
            if let Some(mut rx) = maybe_rx {
                while !*rx.borrow() {
                    if rx.changed().await.is_err() {
                        break;
                    }
                }
            }
            Ok(TurnOutcome {
                session_id: Some(format!("sess-{}", req.member)),
                final_text: "end_turn".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

struct T4HubHarness {
    _tmp: TempDir,
    repo_dir: PathBuf,
    hub: Arc<SwarmHub<GatedExecutor>>,
    executor: Arc<GatedExecutor>,
    base_url: String,
    client: reqwest::Client,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for T4HubHarness {
    fn drop(&mut self) {
        self.executor.release_all();
        self.server.abort();
    }
}

impl T4HubHarness {
    async fn start() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let hub_home = tmp.path().join("hub-home");
        let repo_dir = tmp.path().join("repo-t4");
        std::fs::create_dir_all(&repo_dir).expect("mkdir repo_dir");
        init_temp_git_repo(&repo_dir);

        let executor = Arc::new(GatedExecutor::default());
        let hub = Arc::new(
            SwarmHub::open(crate::with_saved_models(hub_home), Arc::clone(&executor))
                .expect("open SwarmHub"),
        );
        let app = build_hub_router(Arc::clone(&hub));
        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("bind loopback");
        let bound = listener.local_addr().expect("local addr");
        let base_url = format!("http://{bound}");
        hub.set_base_url(base_url.clone());

        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        Self {
            _tmp: tmp,
            repo_dir,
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

    async fn register_and_launch(&self, title: &str) -> (String, String) {
        let resp = self
            .client
            .post(self.url("/api/repos"))
            .json(&json!({ "path": self.repo_dir }))
            .send()
            .await
            .expect("POST /api/repos");
        assert_eq!(resp.status(), 200);
        let repo_val: Value = resp.json().await.expect("repo json");
        let repo_id = repo_val["id"].as_str().expect("repo id").to_owned();

        let brief = self
            .hub
            .create_brief_proposal(
                &repo_id,
                title,
                "Execute PDD T4 verification scenario",
                &[],
                ProofTier::Standard,
            )
            .expect("create brief");
        let rec = self
            .hub
            .launch_brief(&repo_id, &brief.id, None, None, None)
            .expect("launch_brief");

        // Wait for coordinator to complete its initial turn and park in Waiting.
        wait_until(Duration::from_secs(5), || async {
            let Some(active) = self.hub.active_swarm(&repo_id) else {
                return false;
            };
            active
                .broker
                .list_members()
                .unwrap_or_default()
                .iter()
                .any(|m| m.name.is_coordinator() && m.state == MemberState::Waiting)
        })
        .await;

        (repo_id, rec.run_id)
    }

    async fn fetch_repo_attention(&self, repo_id: &str) -> Value {
        let resp = self
            .client
            .get(self.url("/api/repos"))
            .send()
            .await
            .expect("GET /api/repos");
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.expect("/api/repos json");
        body["repos"]
            .as_array()
            .expect("repos array")
            .iter()
            .find(|r| r["id"].as_str() == Some(repo_id))
            .expect("registered repo entry")["attention"]
            .clone()
    }

    async fn fetch_swarm_board_card(&self, repo_id: &str) -> Value {
        let resp = self
            .client
            .get(self.url("/api/board"))
            .send()
            .await
            .expect("GET /api/board");
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.expect("/api/board json");
        body["cards"]
            .as_array()
            .expect("cards array")
            .iter()
            .find(|c| c["repo_id"].as_str() == Some(repo_id) && c["kind"].as_str() == Some("swarm"))
            .expect("active swarm board card")
            .clone()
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
            "timed out waiting for expected swarm state"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn json_contains_str_fragment(val: &Value, needle: &str) -> bool {
    match val {
        Value::String(s) => s.contains(needle),
        Value::Array(items) => items.iter().any(|v| json_contains_str_fragment(v, needle)),
        Value::Object(map) => map.values().any(|v| json_contains_str_fragment(v, needle)),
        _ => false,
    }
}

// =========================================================================
// INV-T4-2: Active Autonomous Phase 1 Stays `In Progress`
// =========================================================================

#[tokio::test]
async fn inv_t4_2_autonomous_phase1_stays_in_progress_not_needs_signoff() {
    let h = T4HubHarness::start().await;
    let (repo_id, _run_id) = h.register_and_launch("Autonomous Phase 1").await;
    let active = h.hub.active_swarm(&repo_id).expect("active swarm");

    // Hold spec-author inside execute_turn so it is authentically Working.
    h.executor.hold_member("spec-author");
    active
        .broker
        .add_worker(
            &MemberName::coordinator(),
            AddWorkerParams {
                name: "spec-author".to_owned(),
                role: RoleId::SpecAuthor,
                brief: "Author PDD Phase 1 invariants".to_owned(),
                model: None,
                workspace: WorkspaceMode::Inherit,
                fork: None,
                channels: vec!["main".to_owned()],
                owned_paths: vec![],
            },
        )
        .expect("add spec-author");

    wait_until(Duration::from_secs(5), || async {
        active
            .broker
            .list_members()
            .unwrap_or_default()
            .iter()
            .any(|m| m.name.as_str() == "spec-author" && m.state == MemberState::Working)
    })
    .await;

    // Submit an unsigned, unlocked Stateful spec while spec-author is Working.
    active
        .broker
        .submit_pdd_spec(
            &MemberName::parse_any("spec-author").unwrap(),
            "t4-auto-spec".to_owned(),
            vec!["Autonomous Phase 1 must stay in progress".to_owned()],
            vec!["tests/pdd_t4_pdd_banner.rs".to_owned()],
            Some(ProofTier::Standard),
            Some("false".to_owned()),
            None,
        )
        .expect("submit_pdd_spec");

    // Subcase A: Working spec-author (no reviewer yet, no @human mention) -> In Progress!
    let att_working = h.fetch_repo_attention(&repo_id).await;
    assert_eq!(
        att_working["pending_pdd_approvals"].as_u64(),
        Some(0),
        "working autonomous Phase 1 must report pending_pdd_approvals == 0, got {att_working}"
    );
    let stage_working = att_working["stage"].as_str().unwrap_or("");
    assert!(
        stage_working == "spec" || stage_working == "reviewing",
        "working autonomous Phase 1 stage must be 'spec' or 'reviewing', got '{stage_working}'"
    );
    let card_working = h.fetch_swarm_board_card(&repo_id).await;
    assert_eq!(
        card_working["column"].as_str(),
        Some("in_progress"),
        "working autonomous Phase 1 board card must be in 'in_progress', got {card_working}"
    );

    // Subcase B: Release spec-author so it parks, AND add a non-killed Reviewer (also parked).
    h.executor.release_member("spec-author");
    active
        .broker
        .add_worker(
            &MemberName::coordinator(),
            AddWorkerParams {
                name: "reviewer".to_owned(),
                role: RoleId::Reviewer,
                brief: "Review and sign off PDD spec autonomously".to_owned(),
                model: None,
                workspace: WorkspaceMode::Inherit,
                fork: None,
                channels: vec!["main".to_owned()],
                owned_paths: vec![],
            },
        )
        .expect("add reviewer");

    wait_until(Duration::from_secs(5), || async {
        let members = active.broker.list_members().unwrap_or_default();
        members
            .iter()
            .any(|m| m.name.as_str() == "reviewer" && m.state == MemberState::Waiting)
            && members.iter().all(|m| m.state == MemberState::Waiting)
    })
    .await;

    let att_reviewer = h.fetch_repo_attention(&repo_id).await;
    assert_eq!(
        att_reviewer["pending_pdd_approvals"].as_u64(),
        Some(0),
        "non-killed Reviewer on swarm must keep pending_pdd_approvals == 0, got {att_reviewer}"
    );
    let stage_reviewer = att_reviewer["stage"].as_str().unwrap_or("");
    assert!(
        stage_reviewer == "spec" || stage_reviewer == "reviewing",
        "autonomous swarm with live Reviewer must stay in 'spec' or 'reviewing', got '{stage_reviewer}'"
    );
    let card_reviewer = h.fetch_swarm_board_card(&repo_id).await;
    assert_eq!(
        card_reviewer["column"].as_str(),
        Some("in_progress"),
        "autonomous swarm with live Reviewer must stay in 'in_progress', got {card_reviewer}"
    );
}

// =========================================================================
// INV-T4-3: Parked Swarm Without Reviewer Escalates to `needs_signoff`
// =========================================================================

#[tokio::test]
async fn inv_t4_3_parked_swarm_without_reviewer_transitions_to_needs_signoff() {
    let h = T4HubHarness::start().await;
    let (repo_id, run_id) = h.register_and_launch("Parked Needs Sign-Off").await;
    let active = h.hub.active_swarm(&repo_id).expect("active swarm");

    active
        .broker
        .add_worker(
            &MemberName::coordinator(),
            AddWorkerParams {
                name: "spec-author".to_owned(),
                role: RoleId::SpecAuthor,
                brief: "Author spec and park for human sign-off".to_owned(),
                model: None,
                workspace: WorkspaceMode::Inherit,
                fork: None,
                channels: vec!["main".to_owned()],
                owned_paths: vec![],
            },
        )
        .expect("add spec-author");

    wait_until(Duration::from_secs(5), || async {
        let members = active.broker.list_members().unwrap_or_default();
        members.len() >= 2 && members.iter().all(|m| m.state == MemberState::Waiting)
    })
    .await;

    active
        .broker
        .submit_pdd_spec(
            &MemberName::parse_any("spec-author").unwrap(),
            "t4-needs-human-spec".to_owned(),
            vec!["Parked swarm with no reviewer requires human sign-off".to_owned()],
            vec!["tests/pdd_t4_pdd_banner.rs".to_owned()],
            Some(ProofTier::Standard),
            Some("false".to_owned()),
            None,
        )
        .expect("submit_pdd_spec");

    // Parked swarm with NO reviewer -> needs_signoff & needs_you.
    let att_parked = h.fetch_repo_attention(&repo_id).await;
    assert_eq!(
        att_parked["stage"].as_str(),
        Some("needs_signoff"),
        "parked swarm without reviewer must transition to 'needs_signoff', got {att_parked}"
    );
    assert!(
        att_parked["pending_pdd_approvals"].as_u64().unwrap_or(0) >= 1,
        "parked swarm without reviewer must report pending_pdd_approvals >= 1, got {att_parked}"
    );
    let card_parked = h.fetch_swarm_board_card(&repo_id).await;
    assert_eq!(
        card_parked["column"].as_str(),
        Some("needs_you"),
        "parked swarm needing sign-off must appear in 'needs_you', got {card_parked}"
    );

    // Interactive human sign-off via /api/pdd/approve clears the sign-off blocker.
    let approve_resp = h
        .client
        .post(h.url(&format!("/runs/{repo_id}/{run_id}/api/pdd/approve")))
        .json(&json!({ "spec_id": "t4-needs-human-spec" }))
        .send()
        .await
        .expect("POST /api/pdd/approve");
    assert_eq!(approve_resp.status(), 200);

    let att_after = h.fetch_repo_attention(&repo_id).await;
    assert_eq!(
        att_after["pending_pdd_approvals"].as_u64(),
        Some(0),
        "approving spec must clear pending_pdd_approvals, got {att_after}"
    );
    assert_ne!(
        att_after["stage"].as_str(),
        Some("needs_signoff"),
        "approving spec must exit 'needs_signoff', got {att_after}"
    );
    let card_after = h.fetch_swarm_board_card(&repo_id).await;
    assert_eq!(
        card_after["column"].as_str(),
        Some("in_progress"),
        "approving spec must return board card to 'in_progress', got {card_after}"
    );
}

// =========================================================================
// INV-T4-4: Structured Escalations Surface Decision Card & Raw `@human` Is Ignored
// =========================================================================

#[tokio::test]
async fn inv_t4_4_unresolved_human_or_owner_mention_surfaces_context_and_clears_on_reply() {
    use swarm_runner::core::escalation::{EscalationCategory, EscalationOption};

    let h = T4HubHarness::start().await;
    let (repo_id, run_id) = h.register_and_launch("Structured Escalation Banner").await;
    let active = h.hub.active_swarm(&repo_id).expect("active swarm");

    active
        .broker
        .add_worker(
            &MemberName::coordinator(),
            AddWorkerParams {
                name: "spec-author".to_owned(),
                role: RoleId::SpecAuthor,
                brief: "Escalate through Coordinator only".to_owned(),
                model: None,
                workspace: WorkspaceMode::Inherit,
                fork: None,
                channels: vec!["main".to_owned()],
                owned_paths: vec![],
            },
        )
        .expect("add spec-author");

    wait_until(Duration::from_secs(5), || async {
        let members = active.broker.list_members().unwrap_or_default();
        members.len() >= 2 && members.iter().all(|m| m.state == MemberState::Waiting)
    })
    .await;

    // 1. Raw `@human` / `@owner` board posts produce zero alerts (INV-ESC-5).
    let worker = MemberName::parse_any("spec-author").unwrap();
    active
        .broker
        .post_message(
            &worker,
            Some("main"),
            "@human Raw board ping must not alert",
        )
        .expect("post raw @human");
    active
        .broker
        .post_message(
            &worker,
            Some("main"),
            "@owner Raw owner ping must not alert",
        )
        .expect("post raw @owner");
    let att_raw = h.fetch_repo_attention(&repo_id).await;
    assert_eq!(att_raw["pending_escalations"].as_u64(), Some(0));
    assert_eq!(att_raw["pending_human_mentions"].as_u64(), Some(0));
    assert_ne!(att_raw["stage"].as_str(), Some("needs_human"));
    let card_raw = h.fetch_swarm_board_card(&repo_id).await;
    assert_eq!(card_raw["column"].as_str(), Some("in_progress"));

    // 2. Advisor-curated `AwaitingUser` escalation surfaces Decision Card in `needs_you`.
    let (_, store) = h.hub.open_store(&repo_id).expect("open store");
    let created = store
        .create_escalation(
            &run_id,
            "main",
            EscalationCategory::ProductAmbiguity,
            "Cache TTL preference before finalizing",
            None,
        )
        .expect("create escalation");
    let title = "Choose Cache TTL";
    h.hub
        .escalate_to_user(
            &repo_id,
            &created.id,
            title,
            "Pick the session cache TTL for staging.",
            &[
                EscalationOption {
                    label: "300s TTL".to_owned(),
                    recommended: true,
                },
                EscalationOption {
                    label: "60s TTL".to_owned(),
                    recommended: false,
                },
            ],
        )
        .expect("escalate_to_user");

    let att = h.fetch_repo_attention(&repo_id).await;
    assert_eq!(att["stage"].as_str(), Some("needs_human"));
    assert_eq!(att["pending_escalations"].as_u64(), Some(1));
    assert_eq!(att["pending_human_mentions"].as_u64(), Some(1));
    assert!(json_contains_str_fragment(&att, title));

    let card = h.fetch_swarm_board_card(&repo_id).await;
    assert_eq!(card["column"].as_str(), Some("needs_you"));
    assert_eq!(card["badge"].as_str(), Some("Decision"));
    assert!(card["subtitle"].as_str().unwrap_or("").contains(title));

    // 3. Resolving via Hub HTTP clears attention and returns card to `in_progress`.
    let resolve_resp = h
        .client
        .post(h.url(&format!(
            "/api/repos/{repo_id}/escalations/{}/resolve",
            created.id
        )))
        .json(&json!({ "use_recommended": true }))
        .send()
        .await
        .expect("POST /escalations/{id}/resolve");
    assert_eq!(resolve_resp.status(), 200);

    let att_cleared = h.fetch_repo_attention(&repo_id).await;
    assert_eq!(att_cleared["pending_escalations"].as_u64(), Some(0));
    assert_eq!(att_cleared["pending_human_mentions"].as_u64(), Some(0));
    assert_ne!(att_cleared["stage"].as_str(), Some("needs_human"));
    let card_cleared = h.fetch_swarm_board_card(&repo_id).await;
    assert_eq!(card_cleared["column"].as_str(), Some("in_progress"));
}

// =========================================================================
// GH #36 (`campaign-t2-fix-gh-36-hide-stale-pdd-revi`):
// Hide stale Phase 1 PDD review banners on ended/inactive runs and skip
// superseded specs in `ui/hub/js/04_blocker_banner.js`.
// =========================================================================

mod gh36_banner_harness {
    use std::io::{BufRead, BufReader, Write};
    use std::path::PathBuf;
    use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
    use std::sync::{Mutex, OnceLock};

    use serde_json::Value;

    const BANNER_VM_HARNESS_JS: &str = r"
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const rl = require('node:readline');

const jsDir = process.argv[1];
const elements = new Map();
function makeEl(id = '') {
  const listeners = new Map();
  const classes = new Set();
  const attrs = new Map();
  const el = {
    id,
    tagName: 'DIV',
    dataset: {},
    style: {},
    disabled: false,
    value: '',
    textContent: '',
    innerHTML: '',
    get className() { return Array.from(classes).join(' '); },
    set className(v) {
      classes.clear();
      String(v || '').split(/\s+/).filter(Boolean).forEach(c => classes.add(c));
    },
    classList: {
      add: (...cs) => cs.forEach(c => classes.add(c)),
      remove: (...cs) => cs.forEach(c => classes.delete(c)),
      toggle: (c, force) => {
        const on = force === undefined ? !classes.has(c) : Boolean(force);
        if (on) classes.add(c); else classes.delete(c);
        return on;
      },
      contains: c => classes.has(c),
    },
    setAttribute: (k, v) => attrs.set(String(k), String(v)),
    getAttribute: k => (attrs.has(String(k)) ? attrs.get(String(k)) : null),
    addEventListener: (type, fn) => {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(fn);
    },
    _listeners: listeners,
    contains: () => false,
    querySelector: () => null,
    querySelectorAll: () => [],
    closest: () => null,
    focus: () => {},
    blur: () => {},
  };
  return el;
}

function getEl(id) {
  if (!elements.has(id)) elements.set(id, makeEl(id));
  return elements.get(id);
}

const fetchCalls = [];
const toasts = [];
const storage = new Map();

const ctxObj = {
  document: {
    documentElement: makeEl('html'),
    activeElement: null,
    getElementById: getEl,
    querySelector: () => null,
    querySelectorAll: () => [],
    addEventListener: () => {},
  },
  localStorage: {
    getItem: k => (storage.has(k) ? storage.get(k) : null),
    setItem: (k, v) => storage.set(String(k), String(v)),
    removeItem: k => storage.delete(k),
  },
  navigator: { platform: 'MacIntel', userAgent: 'node-test' },
  fetch: async (url, opts = {}) => {
    let body = null;
    if (opts && typeof opts.body === 'string') {
      try { body = JSON.parse(opts.body); } catch { body = opts.body; }
    }
    fetchCalls.push({ url: String(url), method: String(opts.method || 'GET'), body });
    return { ok: true, status: 200, text: async () => 'ok', json: async () => ({}) };
  },
  wireDecisionCardActions: () => {},
  loadRunBoard: async () => {},
  loadRepos: async () => {},
  loadBoardCards: async () => {},
  loadRepoState: async () => {},
  renderRepos: () => {},
  setTimeout: () => 0,
  clearTimeout: () => {},
  console,
  URL,
  URLSearchParams,
  Map,
  Set,
  Array,
  Object,
  String,
  Number,
  Boolean,
  RegExp,
  JSON,
  Math,
  Date,
  Promise,
  Error,
  encodeURIComponent,
  decodeURIComponent,
};
ctxObj.window = ctxObj;
ctxObj.globalThis = ctxObj;

const ctx = vm.createContext(ctxObj);
for (const file of ['01_state_utils.js', '04b_decision_cards.js', '04_blocker_banner.js']) {
  const full = path.join(jsDir, file);
  vm.runInContext(fs.readFileSync(full, 'utf8'), ctx, { filename: full });
}
vm.runInContext(`
  globalThis.__gh36 = {
    isPending: (spec) => isPendingPddSpec(spec),
    applyState: (s) => {
      selectedRepoId = s.selectedRepoId !== undefined ? s.selectedRepoId : 'repo-1';
      selectedRunId = s.selectedRunId !== undefined ? s.selectedRunId : null;
      activeTab = s.activeTab !== undefined ? s.activeTab : 'overview';
      repoSnap = s.repoSnap !== undefined ? s.repoSnap : null;
      runBoard = s.runBoard !== undefined ? s.runBoard : null;
    },
    render: () => {
      renderBlockerBanner();
      const el = $('blocker-banner');
      return { className: el.className, innerHTML: el.innerHTML };
    },
  };
`, ctx);

rl.createInterface({ input: process.stdin, crlfDelay: Infinity }).on('line', async (line) => {
  if (!line.trim()) return;
  try {
    const req = JSON.parse(line);
    const api = ctx.__gh36;
    if (req.op === 'is_pending') {
      const value = req.missing ? api.isPending(undefined) : api.isPending(req.spec);
      process.stdout.write(JSON.stringify({ ok: true, value }) + '\n');
    } else if (req.op === 'render') {
      api.applyState(req);
      const out = api.render();
      process.stdout.write(JSON.stringify({ ok: true, ...out }) + '\n');
    } else if (req.op === 'approve_all') {
      fetchCalls.length = 0;
      toasts.length = 0;
      api.applyState(req);
      const rendered = api.render();
      const bannerEl = getEl('blocker-banner');
      const fakeBtn = {
        disabled: false,
        textContent: '',
        closest: (sel) => (sel === '[data-approve-all-specs]' ? fakeBtn : null),
      };
      const clickHandlers = bannerEl._listeners.get('click') || [];
      for (const fn of clickHandlers) {
        await fn({ target: fakeBtn, preventDefault() {}, stopPropagation() {} });
      }
      process.stdout.write(JSON.stringify({
        ok: true,
        className: rendered.className,
        innerHTML: rendered.innerHTML,
        fetchCalls: fetchCalls.slice(),
      }) + '\n');
    } else {
      process.stdout.write(JSON.stringify({ ok: false, error: 'unknown op' }) + '\n');
    }
  } catch (err) {
    process.stdout.write(JSON.stringify({ ok: false, error: String(err && err.stack || err) }) + '\n');
  }
});
";

    struct BannerNodeSandbox {
        _child: Child,
        stdin: ChildStdin,
        stdout: BufReader<ChildStdout>,
    }

    impl BannerNodeSandbox {
        fn start() -> Self {
            let js_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui/hub/js");
            let mut child = Command::new("node")
                .args(["-e", BANNER_VM_HARNESS_JS])
                .arg(&js_dir)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .expect("spawn node banner sandbox");
            let stdin = child.stdin.take().expect("node stdin");
            let stdout = BufReader::new(child.stdout.take().expect("node stdout"));
            Self {
                _child: child,
                stdin,
                stdout,
            }
        }

        fn call(&mut self, req: &Value) -> Value {
            writeln!(
                self.stdin,
                "{}",
                serde_json::to_string(req).expect("serialize request")
            )
            .expect("write stdin");
            self.stdin.flush().expect("flush stdin");
            let mut line = String::new();
            assert!(
                self.stdout.read_line(&mut line).expect("read stdout") > 0,
                "node banner sandbox exited unexpectedly"
            );
            let val: Value =
                serde_json::from_str(&line).expect("invalid JSON from node banner sandbox");
            assert_eq!(
                val["ok"].as_bool(),
                Some(true),
                "node banner sandbox error: {val}"
            );
            val
        }
    }

    pub(super) fn call(req: &Value) -> Value {
        static SANDBOX: OnceLock<Mutex<BannerNodeSandbox>> = OnceLock::new();
        SANDBOX
            .get_or_init(|| Mutex::new(BannerNodeSandbox::start()))
            .lock()
            .expect("lock banner sandbox")
            .call(req)
    }

    pub(super) fn is_pending_1arg(spec: &Value) -> bool {
        call(&serde_json::json!({ "op": "is_pending", "spec": spec }))["value"]
            .as_bool()
            .expect("boolean result")
    }

    pub(super) fn is_pending_undefined() -> bool {
        call(&serde_json::json!({ "op": "is_pending", "missing": true }))["value"]
            .as_bool()
            .expect("boolean result")
    }

    pub(super) fn render_banner(state: Value) -> (String, String) {
        let mut req = state;
        req["op"] = Value::String("render".to_owned());
        let res = call(&req);
        (
            res["className"].as_str().unwrap_or("").to_owned(),
            res["innerHTML"].as_str().unwrap_or("").to_owned(),
        )
    }

    pub(super) fn click_approve_all(state: Value) -> (String, String, Vec<Value>) {
        let mut req = state;
        req["op"] = Value::String("approve_all".to_owned());
        let res = call(&req);
        (
            res["className"].as_str().unwrap_or("").to_owned(),
            res["innerHTML"].as_str().unwrap_or("").to_owned(),
            res["fetchCalls"].as_array().cloned().unwrap_or_default(),
        )
    }
}

#[test]
fn inv_gh36_1_inactive_runs_hide_phase1_spec_banners_preserving_resume_and_decisions() {
    let stale_specs = json!([
        {
            "spec_id": "stale-unlocked-spec",
            "locked_commit": null,
            "sign_off": null,
            "tier": "standard",
            "author": "spec-t2",
            "invariants_summary": ["Stale spec must not show after run ends"],
            "locked_paths": ["tests/it/pdd_t4_pdd_banner.rs"]
        }
    ]);

    // 1. Ended/inactive runs (completed, stopped, failed, interrupted, paused) with no active run
    //    must hide both Autonomous Phase 1 and Waiting for PDD Sign-Off banners.
    for status in ["completed", "stopped", "failed", "interrupted", "paused"] {
        for pending_pdd_approvals in [0_u64, 1_u64] {
            let (cls, html) = gh36_banner_harness::render_banner(json!({
                "selectedRepoId": "repo-1",
                "selectedRunId": "run-ended",
                "activeTab": "overview",
                "repoSnap": {
                    "attention": {
                        "active_run_id": null,
                        "interrupted_run_id": null,
                        "pending_pdd_approvals": pending_pdd_approvals,
                        "pending_escalations": 0,
                        "triaging_escalations": 0
                    },
                    "runs": [{ "run_id": "run-ended", "status": status, "title": "Ended Run" }],
                    "escalations": []
                },
                "runBoard": { "pdd_specs": stale_specs }
            }));
            assert_eq!(
                cls, "blocker-banner",
                "inactive status={status} (pending_pdd_approvals={pending_pdd_approvals}) must hide banner, got class='{cls}' html='{html}'"
            );
            assert!(
                !html.contains("Autonomous review in progress")
                    && !html.contains("Waiting for PDD Sign-Off")
                    && !html.contains("stale-unlocked-spec"),
                "inactive status={status} leaked Phase 1 spec banner: {html}"
            );
        }
    }

    // 2. Historical run selected while a DIFFERENT run is active must hide Phase 1 spec banners.
    for pending_pdd_approvals in [0_u64, 1_u64] {
        let (cls, html) = gh36_banner_harness::render_banner(json!({
            "selectedRepoId": "repo-1",
            "selectedRunId": "run-old",
            "activeTab": "overview",
            "repoSnap": {
                "attention": {
                    "active_run_id": "run-live",
                    "interrupted_run_id": null,
                    "pending_pdd_approvals": pending_pdd_approvals,
                    "pending_escalations": 0,
                    "triaging_escalations": 0
                },
                "runs": [
                    { "run_id": "run-live", "status": "running", "title": "Live Run" },
                    { "run_id": "run-old", "status": "completed", "title": "Old Run" }
                ],
                "escalations": []
            },
            "runBoard": { "pdd_specs": stale_specs }
        }));
        assert_eq!(
            cls, "blocker-banner",
            "non-active selectedRunId must hide Phase 1 banner, got class='{cls}' html='{html}'"
        );
        assert!(
            !html.contains("Autonomous review in progress")
                && !html.contains("Waiting for PDD Sign-Off"),
            "non-active selectedRunId leaked Phase 1 banner: {html}"
        );
    }

    // 3. Explicit inactive status overrides stale active_run_id match.
    for status in ["completed", "stopped", "failed", "interrupted", "paused"] {
        let (cls, html) = gh36_banner_harness::render_banner(json!({
            "selectedRepoId": "repo-1",
            "selectedRunId": "run-stale-att",
            "activeTab": "overview",
            "repoSnap": {
                "attention": {
                    "active_run_id": "run-stale-att",
                    "interrupted_run_id": null,
                    "pending_pdd_approvals": 1,
                    "pending_escalations": 0,
                    "triaging_escalations": 0
                },
                "runs": [{ "run_id": "run-stale-att", "status": status, "title": "Ended" }],
                "escalations": []
            },
            "runBoard": { "pdd_specs": stale_specs }
        }));
        assert_eq!(
            cls, "blocker-banner",
            "explicit inactive status={status} must suppress Phase 1 banner even with stale active_run_id, got '{html}'"
        );
    }

    // 4. Interrupted and paused runs keep the Resume Swarm banner working normally.
    for (status, stage, expected_heading) in [
        ("interrupted", "interrupted", "Swarm interrupted:"),
        ("paused", "paused", "Paused"),
    ] {
        let (cls, html) = gh36_banner_harness::render_banner(json!({
            "selectedRepoId": "repo-1",
            "selectedRunId": "run-int",
            "activeTab": "overview",
            "repoSnap": {
                "attention": {
                    "active_run_id": null,
                    "interrupted_run_id": "run-int",
                    "stage": stage,
                    "pending_pdd_approvals": 1,
                    "pending_escalations": 0,
                    "triaging_escalations": 0
                },
                "runs": [{
                    "run_id": "run-int",
                    "status": status,
                    "title": "Interrupted Run",
                    "summary": "Paused after 3 consecutive spawn failures for claude (program: /usr/local/bin/claude)"
                }],
                "escalations": []
            },
            "runBoard": { "pdd_specs": stale_specs }
        }));
        assert!(
            cls.contains("show"),
            "{status} run must still show Resume Swarm banner, got class='{cls}'"
        );
        assert!(
            html.contains("Resume Swarm") && html.contains(expected_heading),
            "{status} run missing Resume Swarm banner content: {html}"
        );
        assert!(
            !html.contains("Autonomous review in progress")
                && !html.contains("Waiting for PDD Sign-Off"),
            "{status} run must not render Phase 1 spec banner alongside Resume Swarm: {html}"
        );
    }

    // 5. Decision Needed escalation cards still render on inactive runs while Phase 1 spec banner
    //    stays hidden.
    let (cls, html) = gh36_banner_harness::render_banner(json!({
        "selectedRepoId": "repo-1",
        "selectedRunId": "run-ended",
        "activeTab": "advisor",
        "repoSnap": {
            "attention": {
                "active_run_id": null,
                "interrupted_run_id": null,
                "pending_pdd_approvals": 1,
                "pending_escalations": 1,
                "triaging_escalations": 0
            },
            "runs": [{ "run_id": "run-ended", "status": "completed", "title": "Completed Run" }],
            "escalations": [{
                "id": "esc-1",
                "run_id": "advisor",
                "status": "awaiting_user",
                "category": "product_ambiguity",
                "user_title": "Choose deployment target",
                "user_summary": "Pick staging or production.",
                "options": [{ "label": "Staging", "recommended": true }]
            }]
        },
        "runBoard": { "pdd_specs": stale_specs }
    }));
    assert!(
        cls.contains("show"),
        "Decision Needed card must remain visible on inactive run, got class='{cls}'"
    );
    assert!(
        html.contains("Decision Needed") && html.contains("Choose deployment target"),
        "Decision Needed card content missing on inactive run: {html}"
    );
    assert!(
        !html.contains("Waiting for PDD Sign-Off")
            && !html.contains("Autonomous review in progress")
            && !html.contains("stale-unlocked-spec"),
        "Phase 1 spec banner must remain hidden alongside Decision Needed on inactive run: {html}"
    );
}

#[test]
fn inv_gh36_2_superseded_specs_excluded_and_1arg_compat() {
    // 1. Backwards-compatible 1-arg `isPendingPddSpec(s)` contract (including verification pack ctl).
    assert!(gh36_banner_harness::is_pending_1arg(&json!({
        "locked_commit": null,
        "sign_off": null
    })));
    assert!(!gh36_banner_harness::is_pending_1arg(&json!({
        "locked_commit": null,
        "sign_off": { "approver": "rev-1" }
    })));
    assert!(!gh36_banner_harness::is_pending_1arg(&json!({
        "locked_commit": "abc1234",
        "sign_off": null
    })));
    assert!(!gh36_banner_harness::is_pending_1arg(&Value::Null));
    assert!(!gh36_banner_harness::is_pending_undefined());

    // 2. Explicit `superseded_by` / `superseded` flags must return false.
    assert!(!gh36_banner_harness::is_pending_1arg(&json!({
        "spec_id": "m3a-identity-v1",
        "locked_commit": null,
        "sign_off": null,
        "superseded_by": "m3a-identity-v2"
    })));
    assert!(!gh36_banner_harness::is_pending_1arg(&json!({
        "spec_id": "m3a-identity-v1",
        "locked_commit": null,
        "sign_off": null,
        "superseded": true
    })));
    assert!(gh36_banner_harness::is_pending_1arg(&json!({
        "spec_id": "m3a-identity-v2",
        "locked_commit": null,
        "sign_off": null,
        "superseded_by": null,
        "superseded": false
    })));

    // 3. Active run where ALL unlocked specs are superseded (explicitly or by higher -vN sibling,
    //    including multi-digit numeric v2 < v10) must NOT show any Phase 1 spec banner.
    let all_superseded_specs = json!([
        { "spec_id": "m3a-identity-v1", "locked_commit": null, "sign_off": null },
        { "spec_id": "m3a-identity-v2", "locked_commit": "deadbeef", "sign_off": { "approver": "rev-1" } },
        { "spec_id": "m3b2-verify-v1", "locked_commit": null, "sign_off": null },
        { "spec_id": "m3b2-verify-v2", "locked_commit": null, "sign_off": null },
        { "spec_id": "m3b2-verify-v3", "locked_commit": "cafebabe", "sign_off": { "approver": "rev-1" } },
        { "spec_id": "scale-v2", "locked_commit": null, "sign_off": null },
        { "spec_id": "scale-v10", "locked_commit": "1234abcd", "sign_off": { "approver": "rev-1" } },
        { "spec_id": "explicit-old", "locked_commit": null, "sign_off": null, "superseded_by": "explicit-new" },
        { "spec_id": "bool-old", "locked_commit": null, "sign_off": null, "superseded": true }
    ]);
    for pending_pdd_approvals in [0_u64, 2_u64] {
        let (cls, html) = gh36_banner_harness::render_banner(json!({
            "selectedRepoId": "repo-1",
            "selectedRunId": "run-live",
            "activeTab": "overview",
            "repoSnap": {
                "attention": {
                    "active_run_id": "run-live",
                    "interrupted_run_id": null,
                    "pending_pdd_approvals": pending_pdd_approvals,
                    "pending_escalations": 0,
                    "triaging_escalations": 0
                },
                "runs": [{ "run_id": "run-live", "status": "running", "title": "Live Run" }],
                "escalations": []
            },
            "runBoard": { "pdd_specs": all_superseded_specs }
        }));
        assert_eq!(
            cls, "blocker-banner",
            "all-superseded specs on active run must hide banner (pending_pdd_approvals={pending_pdd_approvals}), got class='{cls}' html='{html}'"
        );
        assert!(
            !html.contains("Autonomous review in progress")
                && !html.contains("Waiting for PDD Sign-Off"),
            "all-superseded specs leaked Phase 1 banner: {html}"
        );
    }

    // 4. Active run with MIXED genuine pending + superseded specs renders ONLY genuine specs,
    //    does not conflate distinct prefixes (alpha-v1 vs beta-v2), and Approve All only approves
    //    the non-superseded pending specs.
    let mixed_specs = json!([
        { "spec_id": "m3a-identity-v1", "locked_commit": null, "sign_off": null },
        { "spec_id": "m3a-identity-v2", "locked_commit": "deadbeef", "sign_off": { "approver": "rev-1" } },
        { "spec_id": "explicit-old", "locked_commit": null, "sign_off": null, "superseded_by": "explicit-new" },
        { "spec_id": "flag-old", "locked_commit": null, "sign_off": null, "superseded": true },
        { "spec_id": "draft-v1", "locked_commit": null, "sign_off": null },
        { "spec_id": "draft-v2", "locked_commit": null, "sign_off": null, "author": "spec-t2" },
        { "spec_id": "alpha-v1", "locked_commit": null, "sign_off": null, "author": "spec-t2" },
        { "spec_id": "beta-v2", "locked_commit": "beefcafe", "sign_off": { "approver": "rev-1" } }
    ]);

    let (calm_cls, calm_html) = gh36_banner_harness::render_banner(json!({
        "selectedRepoId": "repo-1",
        "selectedRunId": "run-live",
        "activeTab": "overview",
        "repoSnap": {
            "attention": {
                "active_run_id": "run-live",
                "interrupted_run_id": null,
                "pending_pdd_approvals": 0,
                "pending_escalations": 0,
                "triaging_escalations": 0
            },
            "runs": [{ "run_id": "run-live", "status": "running", "title": "Live Run" }],
            "escalations": []
        },
        "runBoard": { "pdd_specs": mixed_specs }
    }));
    assert!(
        calm_cls.contains("show") && calm_cls.contains("calm"),
        "expected calm Phase 1 banner for 2 genuine specs, got class='{calm_cls}'"
    );
    assert!(
        calm_html.contains("Autonomous review in progress")
            && calm_html.contains("2 specs in Phase 1")
            && calm_html.contains("<code>draft-v2</code>")
            && calm_html.contains("<code>alpha-v1</code>"),
        "mixed calm banner missing genuine specs or wrong count: {calm_html}"
    );
    for hidden in ["m3a-identity-v1", "explicit-old", "flag-old", "draft-v1"] {
        assert!(
            !calm_html.contains(hidden),
            "superseded spec '{hidden}' must be omitted from calm banner: {calm_html}"
        );
    }

    let (urg_cls, urg_html, fetch_calls) = gh36_banner_harness::click_approve_all(json!({
        "selectedRepoId": "repo-1",
        "selectedRunId": "run-live",
        "activeTab": "overview",
        "repoSnap": {
            "attention": {
                "active_run_id": "run-live",
                "interrupted_run_id": null,
                "pending_pdd_approvals": 2,
                "pending_escalations": 0,
                "triaging_escalations": 0
            },
            "runs": [{ "run_id": "run-live", "status": "running", "title": "Live Run" }],
            "escalations": []
        },
        "runBoard": { "pdd_specs": mixed_specs }
    }));
    assert!(
        urg_cls.contains("show") && urg_cls.contains("multi") && !urg_cls.contains("calm"),
        "expected urgent sign-off banner, got class='{urg_cls}'"
    );
    assert!(
        urg_html.contains("Waiting for PDD Sign-Off (2 specs)")
            && urg_html.contains("Approve All Ready (2)")
            && urg_html.contains("<code>draft-v2</code>")
            && urg_html.contains("<code>alpha-v1</code>"),
        "mixed urgent banner missing genuine specs or wrong count: {urg_html}"
    );
    for hidden in ["m3a-identity-v1", "explicit-old", "flag-old", "draft-v1"] {
        assert!(
            !urg_html.contains(hidden),
            "superseded spec '{hidden}' must be omitted from urgent sign-off banner: {urg_html}"
        );
    }
    let approved_ids: Vec<&str> = fetch_calls
        .iter()
        .filter_map(|c| c["body"]["spec_id"].as_str())
        .collect();
    assert_eq!(
        approved_ids,
        vec!["draft-v2", "alpha-v1"],
        "Approve All handler must only approve non-superseded pending specs, got {fetch_calls:?}"
    );
}

#[test]
fn inv_gh36_3_active_running_swarm_renders_phase1_banners_and_inv_a7() {
    let active_spec = json!([
        {
            "spec_id": "campaign-t2-live-spec",
            "locked_commit": null,
            "sign_off": null,
            "tier": "standard",
            "author": "spec-t2",
            "invariants_summary": ["Active running swarm shows Phase 1 banner"],
            "locked_paths": ["tests/it/pdd_t4_pdd_banner.rs"]
        }
    ]);

    // 1. Autonomous Phase 1 banner on active running swarm.
    let (calm_cls, calm_html) = gh36_banner_harness::render_banner(json!({
        "selectedRepoId": "repo-1",
        "selectedRunId": "run-active",
        "activeTab": "overview",
        "repoSnap": {
            "attention": {
                "active_run_id": "run-active",
                "interrupted_run_id": null,
                "pending_pdd_approvals": 0,
                "pending_escalations": 0,
                "triaging_escalations": 0
            },
            "runs": [{ "run_id": "run-active", "status": "running", "title": "Active Swarm" }],
            "escalations": []
        },
        "runBoard": { "pdd_specs": active_spec }
    }));
    assert!(
        calm_cls.contains("show") && calm_cls.contains("calm"),
        "active running swarm must show calm Phase 1 banner, got class='{calm_cls}'"
    );
    assert!(
        calm_html.contains("Autonomous review in progress")
            && calm_html.contains("1 spec in Phase 1")
            && calm_html.contains("<code>campaign-t2-live-spec</code>")
            && calm_html.contains("@spec-t2"),
        "active calm Phase 1 banner missing expected content: {calm_html}"
    );

    // 2. Waiting for PDD Sign-Off banner on active running swarm when pending_pdd_approvals > 0.
    let (urg_cls, urg_html) = gh36_banner_harness::render_banner(json!({
        "selectedRepoId": "repo-1",
        "selectedRunId": "run-active",
        "activeTab": "overview",
        "repoSnap": {
            "attention": {
                "active_run_id": "run-active",
                "interrupted_run_id": null,
                "pending_pdd_approvals": 1,
                "pending_escalations": 0,
                "triaging_escalations": 0
            },
            "runs": [{ "run_id": "run-active", "status": "running", "title": "Active Swarm" }],
            "escalations": []
        },
        "runBoard": { "pdd_specs": active_spec }
    }));
    assert!(
        urg_cls.contains("show") && urg_cls.contains("multi") && !urg_cls.contains("calm"),
        "active running swarm needing sign-off must show urgent banner, got class='{urg_cls}'"
    );
    assert!(
        urg_html.contains("Waiting for PDD Sign-Off (1 spec)")
            && urg_html.contains("Approve &amp; Lock")
            && urg_html.contains("Request Changes")
            && urg_html.contains("<code>campaign-t2-live-spec</code>"),
        "active urgent sign-off banner missing expected content: {urg_html}"
    );

    // 3. INV-A7: zero forbidden external URLs / @import / cdn. in ui/hub/js/04_blocker_banner.js
    //    and valid JS syntax via `node --check`.
    let banner_js =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui/hub/js/04_blocker_banner.js");
    let raw = std::fs::read_to_string(&banner_js).expect("read 04_blocker_banner.js");
    for forbidden in ["http://", "https://", "@import", "cdn."] {
        assert!(
            !raw.contains(forbidden),
            "INV-A7 violation in ui/hub/js/04_blocker_banner.js: found '{forbidden}'"
        );
    }
    let check = Command::new("node")
        .arg("--check")
        .arg(&banner_js)
        .output()
        .expect("run node --check");
    assert!(
        check.status.success(),
        "node --check failed on 04_blocker_banner.js: {}",
        String::from_utf8_lossy(&check.stderr)
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SupersededMarker {
    None,
    SupersededBy,
    SupersededBool,
    Both,
}

#[derive(Debug, Clone)]
struct SpecSpecGen {
    family: &'static str,
    version: u8,
    locked: bool,
    signed_off: bool,
    marker: SupersededMarker,
}

fn arb_superseded_marker() -> impl Strategy<Value = SupersededMarker> {
    prop_oneof![
        Just(SupersededMarker::None),
        Just(SupersededMarker::SupersededBy),
        Just(SupersededMarker::SupersededBool),
        Just(SupersededMarker::Both),
    ]
}

fn arb_run_status() -> impl Strategy<Value = &'static str> {
    prop_oneof![
        Just("running"),
        Just("completed"),
        Just("stopped"),
        Just("failed"),
        Just("interrupted"),
        Just("paused"),
    ]
}

fn arb_spec_family(family: &'static str) -> impl Strategy<Value = Vec<SpecSpecGen>> {
    prop::collection::btree_set(1_u8..=12, 0..=4).prop_flat_map(move |versions| {
        let len = versions.len();
        let vers: Vec<u8> = versions.into_iter().collect();
        prop::collection::vec((any::<bool>(), any::<bool>(), arb_superseded_marker()), len)
            .prop_map(move |flags| {
                vers.iter()
                    .zip(flags)
                    .map(|(&version, (locked, signed_off, marker))| SpecSpecGen {
                        family,
                        version,
                        locked,
                        signed_off,
                        marker,
                    })
                    .collect()
            })
    })
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        rng_seed: RngSeed::Fixed(0x4748_3336_5044_4432),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn inv_gh36_proptest_banner_run_activity_and_superseding_laws(
        run_status in arb_run_status(),
        active_matches in any::<bool>(),
        pending_pdd_approvals in 0_u64..=2,
        fam_a in arb_spec_family("fam-a"),
        fam_b in arb_spec_family("fam-b"),
    ) {
        let mut all_gen = fam_a;
        all_gen.extend(fam_b);

        let mut max_ver: BTreeMap<&'static str, u8> = BTreeMap::new();
        for g in &all_gen {
            max_ver
                .entry(g.family)
                .and_modify(|m| *m = (*m).max(g.version))
                .or_insert(g.version);
        }

        let specs_json: Vec<Value> = all_gen
            .iter()
            .map(|g| {
                let id = format!("{}-v{}", g.family, g.version);
                let mut obj = json!({
                    "spec_id": id,
                    "locked_commit": if g.locked { Value::String("deadbeef".to_owned()) } else { Value::Null },
                    "sign_off": if g.signed_off { json!({ "approver": "rev" }) } else { Value::Null },
                    "author": "spec-t2"
                });
                if matches!(g.marker, SupersededMarker::SupersededBy | SupersededMarker::Both) {
                    obj["superseded_by"] = Value::String(format!("{}-v{}", g.family, g.version + 1));
                }
                if matches!(g.marker, SupersededMarker::SupersededBool | SupersededMarker::Both) {
                    obj["superseded"] = Value::Bool(true);
                }
                obj
            })
            .collect();

        let expected_pending_ids: Vec<String> = all_gen
            .iter()
            .filter(|g| {
                !g.locked
                    && !g.signed_off
                    && g.marker == SupersededMarker::None
                    && max_ver.get(g.family).copied() == Some(g.version)
            })
            .map(|g| format!("{}-v{}", g.family, g.version))
            .collect();

        let active_run_id = if active_matches {
            Value::String("run-sel".to_owned())
        } else {
            Value::Null
        };

        let (_cls, html) = gh36_banner_harness::render_banner(json!({
            "selectedRepoId": "repo-1",
            "selectedRunId": "run-sel",
            "activeTab": "overview",
            "repoSnap": {
                "attention": {
                    "active_run_id": active_run_id,
                    "interrupted_run_id": null,
                    "pending_pdd_approvals": pending_pdd_approvals,
                    "pending_escalations": 0,
                    "triaging_escalations": 0
                },
                "runs": [{ "run_id": "run-sel", "status": run_status, "title": "Prop Run" }],
                "escalations": []
            },
            "runBoard": { "pdd_specs": specs_json }
        }));

        let run_is_active = run_status == "running" && active_matches;

        // Law A: Inactive runs NEVER render Phase 1 spec banners.
        if !run_is_active {
            prop_assert!(
                !html.contains("Autonomous review in progress")
                    && !html.contains("Waiting for PDD Sign-Off"),
                "inactive run (status={}, active_matches={}) leaked Phase 1 banner: {}",
                run_status,
                active_matches,
                html
            );
        } else if expected_pending_ids.is_empty() {
            // Law B: Active run with zero genuine non-superseded pending specs hides Phase 1 banner.
            prop_assert!(
                !html.contains("Autonomous review in progress")
                    && !html.contains("Waiting for PDD Sign-Off"),
                "active run with only locked/superseded specs leaked Phase 1 banner: {}",
                html
            );
        } else {
            // Law C: Active run with genuine pending specs renders exact mode & exact spec set.
            if pending_pdd_approvals > 0 {
                prop_assert!(
                    html.contains("Waiting for PDD Sign-Off")
                        && !html.contains("Autonomous review in progress"),
                    "expected Waiting for PDD Sign-Off banner, got: {}",
                    html
                );
            } else {
                prop_assert!(
                    html.contains("Autonomous review in progress")
                        && !html.contains("Waiting for PDD Sign-Off"),
                    "expected Autonomous review in progress banner, got: {}",
                    html
                );
            }
            for g in &all_gen {
                let id = format!("{}-v{}", g.family, g.version);
                let tag = format!("<code>{id}</code>");
                let should_show = expected_pending_ids.contains(&id);
                prop_assert_eq!(
                    html.contains(&tag),
                    should_show,
                    "spec {} visibility mismatch (expected {}) in: {}",
                    id,
                    should_show,
                    html
                );
            }
        }
    }
}
