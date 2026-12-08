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
            RoleId::SpecAuthor | RoleId::SpecChallenger | RoleId::Reviewer | RoleId::Coordinator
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
        Just(RoleId::SpecChallenger),
        Just(RoleId::Builder),
        Just(RoleId::Tester),
        Just(RoleId::Reviewer),
        Just(RoleId::SeamReviewer),
        Just(RoleId::Challenger),
        Just(RoleId::VisualCritic),
        Just(RoleId::Helper),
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

    // 3. Working spec-challenger in Autonomous mode -> autonomous Phase 1 in progress (false)
    let working_challenger = [MemberStatusSummary {
        role: RoleId::SpecChallenger,
        state: MemberState::Working,
    }];
    assert!(!spec_needs_human_signoff(&PddSignoffContext {
        members: &working_challenger,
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
                ProofTier::Stateful,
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
            Some(ProofTier::Stateful),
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
            Some(ProofTier::Stateful),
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
