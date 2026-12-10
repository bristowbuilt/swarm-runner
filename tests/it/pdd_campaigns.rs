//! PDD invariants and end-to-end proof suite for Multi-Ticket Campaigns (`multi-ticket-campaigns`).
//!
//! Covers:
//! - INV-C1: Ticket count (`2..=16`) & unique `brief_id` enforcement + lossless ticket field mapping
//! - INV-C2: DAG acyclicity & valid dependency references (unknown key/target, self-loop, 2/3-node & random cycles)
//! - INV-C3: Strict `ProofTier` elevation (`campaign.proof_tier == max(tickets.proof_tier)`)
//! - INV-C4: Deterministic collision-free `#t1-<slug>..#tn-<slug>` channels (`ChannelName::parse`) & default title
//! - INV-C5: Deterministic `compose_campaign_goal` covering title, tickets, `#channel`, `spec_id`, deps, decisions & rules
//! - INV-C6: `SwarmPlan.tracks` backwards compatibility, omission when empty, 6-status round-trip & MCP schema
//! - INV-C7: Atomic Hub `POST /api/repos/{repo_id}/briefs/launch-group` (channels, `plan.json`, statuses, events, 409/404/400)
//! - INV-C8: Embedded coordinator persona in `PacksLoader` matches `packs/roles/coordinator.md`

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::too_many_lines,
    clippy::similar_names,
    reason = "PDD proof suite assertions use expect/unwrap for direct failure diagnostics"
)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

use swarm_runner::adapters::broker::SwarmBroker;
use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::{AdvisorStore, HubEvent, RunRecord, SwarmHub};
use swarm_runner::adapters::hub_web::build_hub_router;
use swarm_runner::adapters::mcp::build_mcp_router;
use swarm_runner::adapters::packs_loader::PacksLoader;
use swarm_runner::core::advisor::{BriefProposal, BriefStatus};
use swarm_runner::core::campaign::{
    CampaignTicket, MAX_CAMPAIGN_TICKETS, MIN_CAMPAIGN_TICKETS, compose_campaign_goal,
    validate_and_build_campaign,
};
use swarm_runner::core::providers::ModelsConfig;
use swarm_runner::core::types::{
    CampaignTrack, CampaignTrackStatus, ChannelName, MemberName, PlanGoal, PlanThread, ProofTier,
    RoleId, SwarmPlan, WorkflowMode,
};

// Shared Helpers & Independent Oracles
fn make_brief(
    id: &str,
    title: &str,
    goal: &str,
    locked_decisions: Vec<String>,
    proof_tier: ProofTier,
) -> BriefProposal {
    BriefProposal {
        id: id.to_owned(),
        title: title.to_owned(),
        goal: goal.to_owned(),
        locked_decisions,
        proof_tier,
        workflow_mode: swarm_runner::core::types::WorkflowMode::Standard,
        benchmark_required: false,
        status: BriefStatus::Pending,
        launched_run_id: None,
        created_at_utc: "2026-12-01T00:00:00Z".to_owned(),
    }
}

/// Independent Kahn's-algorithm oracle for DAG acyclicity on `0..n`.
fn reference_is_dag(n: usize, edges: &[(usize, usize)]) -> bool {
    let mut adj: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); n];
    let mut indeg = vec![0usize; n];
    for &(u, v) in edges {
        if u == v {
            return false;
        }
        if adj[u].insert(v) {
            indeg[v] += 1;
        }
    }
    let mut q: VecDeque<usize> = (0..n).filter(|&i| indeg[i] == 0).collect();
    let mut visited = 0usize;
    while let Some(u) = q.pop_front() {
        visited += 1;
        for &v in &adj[u] {
            indeg[v] -= 1;
            if indeg[v] == 0 {
                q.push_back(v);
            }
        }
    }
    visited == n
}

fn arb_proof_tier() -> impl Strategy<Value = ProofTier> {
    prop_oneof![
        Just(ProofTier::Fast),
        Just(ProofTier::Standard),
        Just(ProofTier::Formal),
    ]
}

fn arb_tricky_title() -> impl Strategy<Value = String> {
    prop_oneof![
        "[A-Za-z][A-Za-z0-9 _:/.-]{1,40}",
        "[!@#$%^&*()_+=\\[\\]{}|;:',.<>?/~` -]{2,20}",
        Just("🚀 日本語 タイトル ✨".to_owned()),
        Just("Identical Title".to_owned()),
        "[A-Za-z0-9 ]{45,90}",
    ]
}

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
    std::fs::write(dir.join("README.md"), "# campaign test repo\n").expect("write readme");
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

#[derive(Debug, Default)]
struct RecordingNoopExecutor {
    recorded: Mutex<Vec<TurnRequest>>,
}

impl RecordingNoopExecutor {
    fn recorded(&self) -> Vec<TurnRequest> {
        self.recorded.lock().expect("lock recorded").clone()
    }
}

impl TurnExecutor for RecordingNoopExecutor {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        self.recorded.lock().expect("lock recorded").push(req);
        Box::pin(async move {
            // Do NOT post [done] so the launched swarm stays active until explicitly stopped.
            Ok(TurnOutcome {
                session_id: Some("coord-campaign-sess".to_owned()),
                final_text: "end_turn".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

struct CampaignHubHarness {
    _tmp: TempDir,
    repo_a: PathBuf,
    repo_b: PathBuf,
    hub: Arc<SwarmHub<RecordingNoopExecutor>>,
    executor: Arc<RecordingNoopExecutor>,
    base_url: String,
    client: reqwest::Client,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for CampaignHubHarness {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl CampaignHubHarness {
    async fn start() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let hub_home = tmp.path().join("hub-home");
        let repo_a = tmp.path().join("repo-alpha");
        let repo_b = tmp.path().join("repo-beta");
        std::fs::create_dir_all(&repo_a).expect("mkdir repo_a");
        std::fs::create_dir_all(&repo_b).expect("mkdir repo_b");
        init_temp_git_repo(&repo_a);
        init_temp_git_repo(&repo_b);

        let executor = Arc::new(RecordingNoopExecutor::default());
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

    async fn register_repo(&self, path: &Path) -> String {
        let resp = self
            .client
            .post(self.url("/api/repos"))
            .json(&json!({ "path": path }))
            .send()
            .await
            .expect("POST /api/repos");
        assert_eq!(resp.status(), 200);
        let val: Value = resp.json().await.expect("repo json");
        val["id"].as_str().expect("repo id").to_owned()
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
// INV-C1: Ticket Count (2..=16) & Unique Brief IDs
// =========================================================================

#[test]
fn inv_c1_ticket_count_boundaries_and_duplicates() {
    assert_eq!(MIN_CAMPAIGN_TICKETS, 1);
    assert_eq!(MAX_CAMPAIGN_TICKETS, 16);
    let empty_deps = BTreeMap::new();

    // 0 briefs rejected; 1 brief accepted as Batch of 1
    assert!(validate_and_build_campaign(&[], None, &empty_deps).is_err());
    let one = vec![make_brief(
        "b1",
        "Solo",
        "Do solo work",
        vec![],
        ProofTier::Standard,
    )];
    let solo = validate_and_build_campaign(&one, None, &empty_deps)
        .expect("1 brief must succeed as Batch of 1");
    assert_eq!(solo.title, "Solo");
    assert_eq!(solo.tickets.len(), 1);

    // 1..=16 unique briefs accepted with exact order & field preservation
    for n in MIN_CAMPAIGN_TICKETS..=MAX_CAMPAIGN_TICKETS {
        let briefs: Vec<BriefProposal> = (1..=n)
            .map(|i| {
                make_brief(
                    &format!("brief-{i}"),
                    &format!("Feature {i}"),
                    &format!("Implement feature {i} thoroughly"),
                    vec![format!("Decision {i}")],
                    ProofTier::Standard,
                )
            })
            .collect();
        let campaign = validate_and_build_campaign(&briefs, None, &empty_deps)
            .expect("1..=16 unique briefs must succeed");
        assert_eq!(campaign.tickets.len(), n);
        for (idx, ticket) in campaign.tickets.iter().enumerate() {
            let k = idx + 1;
            assert_eq!(ticket.ticket_id, format!("t{k}"));
            assert_eq!(ticket.brief_id, format!("brief-{k}"));
            assert_eq!(ticket.title, format!("Feature {k}"));
            assert_eq!(ticket.goal, format!("Implement feature {k} thoroughly"));
            assert_eq!(ticket.locked_decisions, vec![format!("Decision {k}")]);
            assert_eq!(ticket.proof_tier, ProofTier::Standard);
        }
    }

    // 9 and 12 briefs rejected
    for over in [17usize, 20usize] {
        let briefs: Vec<BriefProposal> = (1..=over)
            .map(|i| {
                make_brief(
                    &format!("brief-{i}"),
                    &format!("Feature {i}"),
                    &format!("Goal {i}"),
                    vec![],
                    ProofTier::Standard,
                )
            })
            .collect();
        assert!(
            validate_and_build_campaign(&briefs, None, &empty_deps).is_err(),
            "{over} briefs must be rejected"
        );
    }

    // Duplicate brief_id rejected (both 2-brief duplicate and duplicate inside 3 briefs)
    let dup2 = vec![
        make_brief("same-id", "First", "Goal 1", vec![], ProofTier::Standard),
        make_brief("same-id", "Second", "Goal 2", vec![], ProofTier::Standard),
    ];
    assert!(validate_and_build_campaign(&dup2, None, &empty_deps).is_err());

    let dup3 = vec![
        make_brief("b1", "First", "Goal 1", vec![], ProofTier::Standard),
        make_brief("b2", "Second", "Goal 2", vec![], ProofTier::Standard),
        make_brief("b1", "Third", "Goal 3", vec![], ProofTier::Standard),
    ];
    assert!(validate_and_build_campaign(&dup3, None, &empty_deps).is_err());

    // Blank brief_id, title, or goal rejected
    let blank_title = vec![
        make_brief("b1", "   ", "Goal 1", vec![], ProofTier::Standard),
        make_brief("b2", "Second", "Goal 2", vec![], ProofTier::Standard),
    ];
    assert!(validate_and_build_campaign(&blank_title, None, &empty_deps).is_err());

    let blank_goal = vec![
        make_brief("b1", "First", "   ", vec![], ProofTier::Standard),
        make_brief("b2", "Second", "Goal 2", vec![], ProofTier::Standard),
    ];
    assert!(validate_and_build_campaign(&blank_goal, None, &empty_deps).is_err());
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 200,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_C001_0001),
        ..ProptestConfig::default()
    })]

    /// INV-C1 Property: Acceptance iff count is in 2..=16 AND all brief_ids are unique.
    #[test]
    fn inv_c1_count_and_uniqueness_proptest(
        raw_ids in prop::collection::vec(0u8..12, 0..=12),
    ) {
        let briefs: Vec<BriefProposal> = raw_ids
            .iter()
            .enumerate()
            .map(|(i, id_num)| {
                make_brief(
                    &format!("b-{id_num}"),
                    &format!("Ticket {i} Title"),
                    &format!("Deliver ticket {i} cleanly"),
                    vec![format!("Lock {i}")],
                    ProofTier::Standard,
                )
            })
            .collect();
        let unique_count = raw_ids.iter().collect::<BTreeSet<_>>().len();
        let expected_ok = (MIN_CAMPAIGN_TICKETS..=MAX_CAMPAIGN_TICKETS).contains(&briefs.len())
            && unique_count == briefs.len();

        let res = validate_and_build_campaign(&briefs, None, &BTreeMap::new());
        prop_assert_eq!(res.is_ok(), expected_ok);

        if let Ok(campaign) = res {
            prop_assert_eq!(campaign.tickets.len(), briefs.len());
            for (idx, (ticket, brief)) in campaign.tickets.iter().zip(briefs.iter()).enumerate() {
                prop_assert_eq!(&ticket.ticket_id, &format!("t{}", idx + 1));
                prop_assert_eq!(&ticket.brief_id, &brief.id);
                prop_assert_eq!(&ticket.title, brief.title.trim());
                prop_assert_eq!(&ticket.goal, brief.goal.trim());
            }
        }
    }
}

// =========================================================================
// INV-C2: DAG Acyclicity & Valid Dependency References
// =========================================================================

#[test]
fn inv_c2_dag_rejection_and_valid_topologies() {
    let briefs = vec![
        make_brief(
            "b1",
            "Core Types",
            "Define types",
            vec![],
            ProofTier::Standard,
        ),
        make_brief("b2", "Adapter API", "Wire API", vec![], ProofTier::Standard),
        make_brief("b3", "Web UI", "Wire UI", vec![], ProofTier::Standard),
        make_brief("b4", "Docs & QA", "Verify e2e", vec![], ProofTier::Fast),
    ];

    // Unknown dependency target rejected
    let unknown_target = BTreeMap::from([("b2".to_owned(), vec!["does-not-exist".to_owned()])]);
    assert!(validate_and_build_campaign(&briefs, None, &unknown_target).is_err());

    // Unknown dependency key rejected
    let unknown_key = BTreeMap::from([("ghost-brief".to_owned(), vec!["b1".to_owned()])]);
    assert!(validate_and_build_campaign(&briefs, None, &unknown_key).is_err());

    // Self-loop rejected
    let self_loop = BTreeMap::from([("b1".to_owned(), vec!["b1".to_owned()])]);
    assert!(validate_and_build_campaign(&briefs, None, &self_loop).is_err());

    // 2-node cycle rejected
    let cycle2 = BTreeMap::from([
        ("b1".to_owned(), vec!["b2".to_owned()]),
        ("b2".to_owned(), vec!["b1".to_owned()]),
    ]);
    assert!(validate_and_build_campaign(&briefs, None, &cycle2).is_err());

    // 3-node cycle rejected (with b4 disconnected)
    let cycle3 = BTreeMap::from([
        ("b1".to_owned(), vec!["b2".to_owned()]),
        ("b2".to_owned(), vec!["b3".to_owned()]),
        ("b3".to_owned(), vec!["b1".to_owned()]),
    ]);
    assert!(validate_and_build_campaign(&briefs, None, &cycle3).is_err());

    // Valid diamond DAG accepted and resolves brief_id deps -> ticket_id deps
    let diamond = BTreeMap::from([
        ("b2".to_owned(), vec!["b1".to_owned()]),
        ("b3".to_owned(), vec!["b1".to_owned()]),
        ("b4".to_owned(), vec!["b2".to_owned(), "b3".to_owned()]),
    ]);
    let campaign =
        validate_and_build_campaign(&briefs, None, &diamond).expect("diamond DAG must be accepted");
    assert_eq!(campaign.tickets[0].depends_on, Vec::<String>::new());
    assert_eq!(campaign.tickets[1].depends_on, vec!["t1"]);
    assert_eq!(campaign.tickets[2].depends_on, vec!["t1"]);
    let t4_deps: BTreeSet<&str> = campaign.tickets[3]
        .depends_on
        .iter()
        .map(String::as_str)
        .collect();
    assert_eq!(t4_deps, BTreeSet::from(["t2", "t3"]));
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_C002_0001),
        ..ProptestConfig::default()
    })]

    /// INV-C2 Property: Arbitrary directed graphs on 2..=16 tickets are accepted IFF acyclic.
    #[test]
    fn inv_c2_random_directed_graph_dag_oracle_proptest(
        n in MIN_CAMPAIGN_TICKETS..=MAX_CAMPAIGN_TICKETS,
        raw_edges in prop::collection::vec((0usize..8, 0usize..8), 0..=16),
    ) {
        let briefs: Vec<BriefProposal> = (0..n)
            .map(|i| {
                make_brief(
                    &format!("brief-{i}"),
                    &format!("Task {i}"),
                    &format!("Goal for task {i}"),
                    vec![],
                    ProofTier::Standard,
                )
            })
            .collect();

        let mut edges: Vec<(usize, usize)> = Vec::new();
        let mut deps: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (u_raw, v_raw) in raw_edges {
            let u = u_raw % n;
            let v = v_raw % n;
            edges.push((u, v));
            deps.entry(format!("brief-{u}"))
                .or_default()
                .push(format!("brief-{v}"));
        }

        let expected_dag = reference_is_dag(n, &edges);
        let res = validate_and_build_campaign(&briefs, None, &deps);
        prop_assert_eq!(
            res.is_ok(),
            expected_dag,
            "DAG validation mismatch for n={}, edges={:?}",
            n,
            edges
        );

        if let Ok(campaign) = res {
            for (u, ticket) in campaign.tickets.iter().enumerate() {
                let expected_deps: BTreeSet<String> = edges
                    .iter()
                    .filter(|&&(src, _)| src == u)
                    .map(|&(_, dst)| format!("t{}", dst + 1))
                    .collect();
                let actual_deps: BTreeSet<String> = ticket.depends_on.iter().cloned().collect();
                prop_assert_eq!(actual_deps, expected_deps);
            }
        }
    }
}

// =========================================================================
// INV-C3: Strict ProofTier Elevation (max across all tickets)
// =========================================================================

#[test]
fn inv_c3_proof_tier_elevation_boundaries() {
    let cases = [
        (vec![ProofTier::Fast, ProofTier::Fast], ProofTier::Fast),
        (
            vec![ProofTier::Fast, ProofTier::Standard],
            ProofTier::Standard,
        ),
        (
            vec![ProofTier::Standard, ProofTier::Standard, ProofTier::Fast],
            ProofTier::Standard,
        ),
        (
            vec![ProofTier::Fast, ProofTier::Formal, ProofTier::Standard],
            ProofTier::Formal,
        ),
    ];
    for (tiers, expected) in cases {
        let briefs: Vec<BriefProposal> = tiers
            .iter()
            .enumerate()
            .map(|(i, &tier)| {
                make_brief(
                    &format!("b-{i}"),
                    &format!("Ticket {i}"),
                    &format!("Goal {i}"),
                    vec![],
                    tier,
                )
            })
            .collect();
        let campaign =
            validate_and_build_campaign(&briefs, None, &BTreeMap::new()).expect("valid campaign");
        assert_eq!(campaign.proof_tier, expected);
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 200,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_C003_0001),
        ..ProptestConfig::default()
    })]

    /// INV-C3 Property: `campaign.proof_tier == max(tickets.proof_tier)` under `None < Contract < Stateful < Formal`.
    #[test]
    fn inv_c3_proof_tier_max_proptest(
        tiers in prop::collection::vec(arb_proof_tier(), MIN_CAMPAIGN_TICKETS..=MAX_CAMPAIGN_TICKETS),
    ) {
        let briefs: Vec<BriefProposal> = tiers
            .iter()
            .enumerate()
            .map(|(i, &tier)| {
                make_brief(
                    &format!("tier-b-{i}"),
                    &format!("Tier Ticket {i}"),
                    &format!("Tier Goal {i}"),
                    vec![],
                    tier,
                )
            })
            .collect();
        let expected_max = *tiers.iter().max().expect("non-empty tiers");
        let campaign = validate_and_build_campaign(&briefs, None, &BTreeMap::new())
            .expect("valid campaign");
        prop_assert_eq!(campaign.proof_tier, expected_max);
        for (ticket, &tier) in campaign.tickets.iter().zip(tiers.iter()) {
            prop_assert_eq!(ticket.proof_tier, tier);
        }
    }
}

// =========================================================================
// INV-C4: Deterministic Collision-Free Channels & Default Title
// =========================================================================

#[test]
fn inv_c4_identical_punctuation_unicode_and_long_titles() {
    let tricky = vec![
        make_brief("b1", "!!! ??? ---", "Goal 1", vec![], ProofTier::Standard),
        make_brief("b2", "!!! ??? ---", "Goal 2", vec![], ProofTier::Standard),
        make_brief(
            "b3",
            "🚀 日本語 テスト",
            "Goal 3",
            vec![],
            ProofTier::Standard,
        ),
        make_brief(
            "b4",
            "An extraordinarily long ticket title with UPPERCASE, punctuation!! and many extra words exceeding 32 chars",
            "Goal 4",
            vec![],
            ProofTier::Standard,
        ),
        make_brief("b5", "Same Title", "Goal 5", vec![], ProofTier::Standard),
        make_brief("b6", "Same Title", "Goal 6", vec![], ProofTier::Standard),
    ];

    let c1 = validate_and_build_campaign(&tricky, None, &BTreeMap::new())
        .expect("tricky titles must produce valid channels");
    let c2 =
        validate_and_build_campaign(&tricky, None, &BTreeMap::new()).expect("determinism replay");
    assert_eq!(c1, c2, "validate_and_build_campaign must be deterministic");

    assert_eq!(c1.title, "Batch (6 tickets): !!! ??? --- + 5 more");

    // Blank title override falls back to default; non-empty override wins (trimmed)
    let c_blank = validate_and_build_campaign(&tricky, Some("   "), &BTreeMap::new())
        .expect("blank override falls back to default");
    assert_eq!(c_blank.title, c1.title);

    let c_custom = validate_and_build_campaign(&tricky, Some("  Q4 Launch  "), &BTreeMap::new())
        .expect("custom title");
    assert_eq!(c_custom.title, "Q4 Launch");

    let mut seen_channels = BTreeSet::new();
    let mut seen_specs = BTreeSet::new();
    for (idx, t) in c1.tickets.iter().enumerate() {
        let prefix = format!("t{}-", idx + 1);
        assert!(
            t.channel.starts_with(&prefix),
            "channel '{}' must start with '{prefix}'",
            t.channel
        );
        assert!(
            t.channel.len() > prefix.len() && t.channel.len() <= ChannelName::MAX_LEN,
            "channel '{}' must have non-empty slug and len <= {}",
            t.channel,
            ChannelName::MAX_LEN
        );
        assert!(
            ChannelName::parse(&t.channel).is_ok(),
            "channel '{}' must pass ChannelName::parse",
            t.channel
        );
        assert!(seen_channels.insert(t.channel.clone()));
        assert_ne!(t.spec_id, "");
        assert!(
            t.spec_id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_'),
            "spec_id '{}' must be lowercase ASCII identifier-safe",
            t.spec_id
        );
        assert!(seen_specs.insert(t.spec_id.clone()));
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 200,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_C004_0001),
        ..ProptestConfig::default()
    })]

    /// INV-C4 Property: Channels always pass `ChannelName::parse`, are pairwise unique,
    /// start with `t{k}-`, and default title matches `Batch (N tickets): <T1 title> + N-1 more`.
    #[test]
    fn inv_c4_channels_and_default_title_proptest(
        titles in prop::collection::vec(arb_tricky_title(), MIN_CAMPAIGN_TICKETS..=MAX_CAMPAIGN_TICKETS),
        override_title in prop::option::of("[A-Za-z][A-Za-z0-9 _-]{1,24}"),
    ) {
        let briefs: Vec<BriefProposal> = titles
            .iter()
            .enumerate()
            .map(|(i, t)| {
                make_brief(
                    &format!("b-{i}"),
                    t,
                    &format!("Goal body for {i}"),
                    vec![],
                    ProofTier::Standard,
                )
            })
            .collect();

        let first = validate_and_build_campaign(&briefs, override_title.as_deref(), &BTreeMap::new())
            .expect("valid briefs");
        let second = validate_and_build_campaign(&briefs, override_title.as_deref(), &BTreeMap::new())
            .expect("deterministic replay");
        prop_assert_eq!(&first, &second);

        let expected_title = match override_title.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(custom) => custom.to_owned(),
            None if briefs.len() == 1 => briefs[0].title.trim().to_owned(),
            None => format!(
                "Batch ({} tickets): {} + {} more",
                briefs.len(),
                briefs[0].title.trim(),
                briefs.len() - 1
            ),
        };
        prop_assert_eq!(&first.title, &expected_title);

        let mut seen_ch = BTreeSet::new();
        let mut seen_spec = BTreeSet::new();
        for (idx, ticket) in first.tickets.iter().enumerate() {
            let prefix = format!("t{}-", idx + 1);
            prop_assert!(
                ticket.channel.starts_with(&prefix),
                "channel '{}' missing prefix '{}'",
                ticket.channel,
                prefix
            );
            prop_assert!(ticket.channel.len() > prefix.len());
            prop_assert!(ticket.channel.len() <= ChannelName::MAX_LEN);
            prop_assert!(
                ChannelName::parse(&ticket.channel).is_ok(),
                "channel '{}' failed ChannelName::parse",
                ticket.channel
            );
            prop_assert!(seen_ch.insert(ticket.channel.clone()));
            prop_assert!(!ticket.spec_id.is_empty());
            prop_assert!(seen_spec.insert(ticket.spec_id.clone()));
        }
    }
}

// =========================================================================
// INV-C5: Deterministic `compose_campaign_goal`
// =========================================================================

fn assert_goal_satisfies_inv_c5(goal: &str, title: &str, tickets: &[CampaignTicket]) {
    let lower = goal.to_ascii_lowercase();
    assert!(
        goal.contains(title.trim()),
        "composed goal missing campaign title '{title}'"
    );
    for t in tickets {
        assert!(
            lower.contains(&t.ticket_id.to_ascii_lowercase()),
            "composed goal missing ticket_id '{}'",
            t.ticket_id
        );
        let hash_ch = format!("#{}", t.channel);
        assert!(
            goal.contains(&hash_ch),
            "composed goal missing channel '{hash_ch}'"
        );
        assert!(
            goal.contains(&t.spec_id),
            "composed goal missing spec_id '{}'",
            t.spec_id
        );
        assert!(
            goal.contains(t.title.trim()),
            "composed goal missing ticket title '{}'",
            t.title
        );
        assert!(
            goal.contains(t.goal.trim()),
            "composed goal missing ticket goal '{}'",
            t.goal
        );
        for dec in &t.locked_decisions {
            if !dec.trim().is_empty() {
                assert!(
                    goal.contains(dec.trim()),
                    "composed goal missing locked decision '{dec}'"
                );
            }
        }
        for dep in &t.depends_on {
            assert!(
                lower.contains(&dep.to_ascii_lowercase()),
                "composed goal missing dependency edge '{dep}'"
            );
        }
    }
    // Coordination & safety rules
    assert!(
        lower.contains("parallel") && (lower.contains("worktree") || lower.contains("owned_paths")),
        "composed goal must document parallel execution rules (parallel + worktree/owned_paths)"
    );
    assert!(
        lower.contains("merge queue") && lower.contains("never merge by hand"),
        "composed goal must say tickets land through the merge queue, never by hand"
    );
    if tickets.len() >= 2 {
        assert!(
            goal.contains("@reviewer") && goal.contains("whole_run:true"),
            "composed goal must document @reviewer whole-campaign audit rule"
        );
    } else {
        assert!(
            !goal.contains("whole_run:true") && goal.contains("record_blast_radius"),
            "single-brief goal must omit whole-campaign audit rule and document Step-4 blast radius"
        );
    }
    assert!(
        lower.contains("tracks") || lower.contains("plan.json"),
        "composed goal must reference live plan.json / tracks updates"
    );
}

#[test]
fn inv_c5_compose_campaign_goal_deterministic_and_complete() {
    let tickets = vec![
        CampaignTicket {
            ticket_id: "t1".to_owned(),
            brief_id: "brief-auth".to_owned(),
            title: "OAuth PKCE Flow".to_owned(),
            goal: "Implement PKCE token exchange with zero panics.".to_owned(),
            locked_decisions: vec!["Use S256 code challenge".to_owned()],
            channel: "t1-oauth-pkce".to_owned(),
            spec_id: "campaign-t1-oauth-pkce".to_owned(),
            proof_tier: ProofTier::Standard,
            workflow_mode: WorkflowMode::Standard,
            depends_on: Vec::new(),
        },
        CampaignTicket {
            ticket_id: "t2".to_owned(),
            brief_id: "brief-ui".to_owned(),
            title: "Session Drawer UI".to_owned(),
            goal: "Render active login sessions and revoke button.".to_owned(),
            locked_decisions: vec![
                "Zero external CDN assets".to_owned(),
                "Confirm before revoke".to_owned(),
            ],
            channel: "t2-session-drawer".to_owned(),
            spec_id: "campaign-t2-session-drawer".to_owned(),
            proof_tier: ProofTier::Standard,
            workflow_mode: WorkflowMode::QuickFix,
            depends_on: vec!["t1".to_owned()],
        },
    ];

    let out1 = compose_campaign_goal("Auth Refresh Campaign", &tickets);
    let out2 = compose_campaign_goal("Auth Refresh Campaign", &tickets);
    assert_eq!(out1, out2, "compose_campaign_goal must be deterministic");
    assert_goal_satisfies_inv_c5(&out1, "Auth Refresh Campaign", &tickets);
    let t1_section = &out1[out1.find("### T1").unwrap()..out1.find("### T2").unwrap()];
    let t2_section = &out1[out1.find("### T2").unwrap()..];
    assert!(t1_section.contains("- Mode: `standard`"), "{t1_section}");
    // The coordinator is told the finish gate holds a Batch to its final review.
    assert!(
        out1.contains("The broker refuses `[done]` without that whole-run approval at HEAD"),
        "{out1}"
    );
    assert!(t2_section.contains("- Mode: `quick_fix`"), "{t2_section}");

    // Also verify validate_and_build_campaign populates composed_goal identically
    let briefs = vec![
        make_brief(
            "brief-auth",
            "OAuth PKCE Flow",
            "Implement PKCE token exchange with zero panics.",
            vec!["Use S256 code challenge".to_owned()],
            ProofTier::Standard,
        ),
        make_brief(
            "brief-ui",
            "Session Drawer UI",
            "Render active login sessions and revoke button.",
            vec!["Zero external CDN assets".to_owned()],
            ProofTier::Standard,
        ),
    ];
    let deps = BTreeMap::from([("brief-ui".to_owned(), vec!["brief-auth".to_owned()])]);
    let campaign = validate_and_build_campaign(&briefs, Some("Auth Refresh Campaign"), &deps)
        .expect("valid campaign");
    assert_eq!(
        campaign.composed_goal,
        compose_campaign_goal(&campaign.title, &campaign.tickets)
    );
    assert_goal_satisfies_inv_c5(&campaign.composed_goal, &campaign.title, &campaign.tickets);
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 96,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_C005_0001),
        ..ProptestConfig::default()
    })]

    /// INV-C5 Property: Any validated campaign's composed goal is deterministic and preserves
    /// campaign title, every ticket's metadata, locked decisions, dependency edges, and rules.
    #[test]
    fn inv_c5_compose_campaign_goal_proptest(
        n in MIN_CAMPAIGN_TICKETS..=MAX_CAMPAIGN_TICKETS,
        seed_tag in "[a-z0-9]{4,10}",
    ) {
        let briefs: Vec<BriefProposal> = (0..n)
            .map(|i| {
                make_brief(
                    &format!("b-{seed_tag}-{i}"),
                    &format!("Ticket {seed_tag} #{i}"),
                    &format!("Deliver feature {seed_tag}-{i} end to end"),
                    vec![format!("LockedRule-{seed_tag}-{i}")],
                    if i % 2 == 0 { ProofTier::Standard } else { ProofTier::Fast },
                )
            })
            .collect();
        // Chain t2 -> t1 when n >= 2 so multi-ticket cases always carry a dependency edge
        let deps = if n >= 2 {
            BTreeMap::from([(format!("b-{seed_tag}-1"), vec![format!("b-{seed_tag}-0")])])
        } else {
            BTreeMap::new()
        };
        let campaign = validate_and_build_campaign(&briefs, None, &deps).expect("valid campaign");
        let recomposed = compose_campaign_goal(&campaign.title, &campaign.tickets);
        prop_assert_eq!(&campaign.composed_goal, &recomposed);
        assert_goal_satisfies_inv_c5(&campaign.composed_goal, &campaign.title, &campaign.tickets);
    }
}

// =========================================================================
// INV-C6: `SwarmPlan.tracks` Backwards Compatibility & MCP Schema
// =========================================================================

#[tokio::test]
async fn inv_c6_swarm_plan_tracks_compat_roundtrip_and_mcp_schema() {
    // 1. Legacy plan.json without `tracks` deserializes with empty `tracks`
    let legacy_json = json!({
        "goal": { "title": "Legacy Goal", "line": "No tracks field present" },
        "tasks": { "t1": "Build core" },
        "threads": [{
            "id": "th-1",
            "title": "Core",
            "goal": "Ship core",
            "tasks": ["t1"]
        }]
    });
    let legacy_plan: SwarmPlan =
        serde_json::from_value(legacy_json).expect("legacy plan.json must deserialize cleanly");
    assert_eq!(legacy_plan.tracks, Vec::<CampaignTrack>::new());

    // 2. Empty `tracks` is omitted when serialized
    let serialized_empty = serde_json::to_value(&legacy_plan).expect("serialize empty tracks");
    assert!(
        serialized_empty.get("tracks").is_none(),
        "empty SwarmPlan.tracks must be omitted from JSON: {serialized_empty}"
    );

    // 3. Populated `tracks` round-trips all 6 CampaignTrackStatus variants + Option spec_id omission
    let all_statuses = [
        (CampaignTrackStatus::Spec, "spec"),
        (CampaignTrackStatus::Signoff, "signoff"),
        (CampaignTrackStatus::Building, "building"),
        (CampaignTrackStatus::Reviewing, "reviewing"),
        (CampaignTrackStatus::Merged, "merged"),
        (CampaignTrackStatus::Blocked, "blocked"),
    ];
    let tracks: Vec<CampaignTrack> = all_statuses
        .iter()
        .enumerate()
        .map(|(idx, (status, _))| CampaignTrack {
            ticket_id: format!("t{}", idx + 1),
            brief_id: format!("brief-{}", idx + 1),
            title: format!("Track {}", idx + 1),
            channel: format!("t{}-track-{}", idx + 1, idx + 1),
            status: *status,
            workers: vec![format!("builder-{}", idx + 1)],
            spec_id: if idx == 0 {
                None
            } else {
                Some(format!("spec-t{}", idx + 1))
            },
            depends_on: if idx == 0 {
                Vec::new()
            } else {
                vec![format!("t{idx}")]
            },
        })
        .collect();

    let populated = SwarmPlan {
        goal: PlanGoal {
            title: "Multi-Ticket Campaign".to_owned(),
            line: "6 tracks".to_owned(),
        },
        tasks: BTreeMap::from([("t1".to_owned(), "Track 1".to_owned())]),
        threads: vec![PlanThread {
            id: "campaign".to_owned(),
            title: "Campaign".to_owned(),
            goal: "Ship all tracks".to_owned(),
            tasks: vec!["t1".to_owned()],
        }],
        tracks,
    };

    let val = serde_json::to_value(&populated).expect("serialize populated plan");
    let raw_tracks = val["tracks"].as_array().expect("tracks array serialized");
    assert_eq!(raw_tracks.len(), 6);
    for (idx, (_, expected_snake)) in all_statuses.iter().enumerate() {
        assert_eq!(raw_tracks[idx]["status"], *expected_snake);
    }
    assert!(
        raw_tracks[0].get("spec_id").is_none(),
        "spec_id: None must be omitted"
    );
    assert_eq!(raw_tracks[1]["spec_id"], "spec-t2");

    let roundtripped: SwarmPlan =
        serde_json::from_value(val).expect("populated plan must round-trip");
    assert_eq!(roundtripped, populated);

    // 4. Broker set_plan + MCP `tools/list` (`tool_descriptors()`) exposes `tracks` on `swarm` `plan` schema
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    init_temp_git_repo(&repo);
    let run_dir = tmp.path().join("run-c6");
    let (broker, coord_token) =
        SwarmBroker::open_with_models_config(repo, run_dir, ModelsConfig::default())
            .expect("open broker");
    let broker = Arc::new(broker);

    let saved = broker
        .set_plan(&MemberName::coordinator(), populated.clone())
        .expect("set_plan with tracks");
    assert_eq!(saved, populated);

    let mcp_app = build_mcp_router(Arc::clone(&broker));
    let rpc_req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("authorization", format!("Bearer {coord_token}"))
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/list",
                "params": {}
            }))
            .expect("encode rpc"),
        ))
        .expect("build req");
    let resp = mcp_app.oneshot(rpc_req).await.expect("mcp tools/list");
    assert_eq!(resp.status(), StatusCode::OK);
    let body_bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .expect("read body");
    let listed: Value = serde_json::from_slice(&body_bytes).expect("parse tools/list");
    let tools = listed["result"]["tools"].as_array().expect("tools array");
    let swarm_tool = tools
        .iter()
        .find(|t| t["name"] == "swarm")
        .expect("swarm tool descriptor");
    let plan_props = &swarm_tool["inputSchema"]["properties"]["plan"]["properties"];
    let tracks_schema = plan_props
        .get("tracks")
        .expect("swarm.inputSchema.properties.plan.properties MUST expose 'tracks'");
    assert_eq!(tracks_schema["type"], "array");
    let item_props = tracks_schema["items"]["properties"]
        .as_object()
        .expect("tracks.items.properties must be an object");
    for field in [
        "ticket_id",
        "brief_id",
        "title",
        "channel",
        "status",
        "workers",
        "spec_id",
        "depends_on",
    ] {
        assert!(
            item_props.contains_key(field),
            "tracks.items.properties missing '{field}': {item_props:?}"
        );
    }
    let status_enum = item_props["status"]["enum"]
        .as_array()
        .expect("tracks.items.properties.status.enum must list all 6 CampaignTrackStatus variants");
    for variant in [
        "spec",
        "signoff",
        "building",
        "reviewing",
        "merged",
        "blocked",
    ] {
        assert!(
            status_enum.iter().any(|v| v == variant),
            "tracks status enum missing '{variant}': {status_enum:?}"
        );
    }
}

// =========================================================================
// INV-C7: Atomic Hub `POST /api/repos/{repo_id}/briefs/launch-group`
// =========================================================================

#[tokio::test]
async fn inv_c7_atomic_launch_group_success_conflict_and_fail_closed_rejections() {
    let h = CampaignHubHarness::start().await;
    let repo_a_id = h.register_repo(&h.repo_a).await;
    let repo_b_id = h.register_repo(&h.repo_b).await;

    // Create 3 pending briefs on repo_a with mixed ProofTiers (`None`, `Contract`, `Formal`)
    let b1 = h
        .hub
        .create_brief_proposal(
            &repo_a_id,
            "Core Auth Engine",
            "Implement token verification core.",
            &["Constant-time compare".to_owned()],
            ProofTier::Standard,
        )
        .expect("b1");
    let b2 = h
        .hub
        .create_brief_proposal(
            &repo_a_id,
            "Session API Endpoints",
            "Expose login and logout REST routes.",
            &["HttpOnly cookies".to_owned()],
            ProofTier::Formal,
        )
        .expect("b2");
    let b3 = h
        .hub
        .create_brief_proposal(
            &repo_a_id,
            "Login UI Polish",
            "Render session list and errors cleanly.",
            &["No CDN imports".to_owned()],
            ProofTier::Fast,
        )
        .expect("b3");

    let mut events_rx = h.hub.subscribe_events();

    // Launch all 3 briefs atomically with dependency b2 -> b1, b3 -> b2
    let launch_resp = h
        .client
        .post(h.url(&format!("/api/repos/{repo_a_id}/briefs/launch-group")))
        .json(&json!({
            "brief_ids": [b1.id, b2.id, b3.id],
            "title": "Auth Campaign v1",
            "depends_on": {
                b2.id.clone(): [b1.id.clone()],
                b3.id.clone(): [b2.id.clone()]
            }
        }))
        .send()
        .await
        .expect("POST launch-group");
    assert_eq!(
        launch_resp.status(),
        200,
        "valid 3-brief launch-group must return 200"
    );
    let run: RunRecord = launch_resp.json().await.expect("RunRecord JSON");
    assert_eq!(run.title, "Auth Campaign v1");
    assert_eq!(
        run.proof_tier,
        ProofTier::Formal,
        "proof_tier must elevate to max (Formal)"
    );
    assert_eq!(run.status, "running");
    assert!(h.hub.has_active_swarm(&repo_a_id));

    // Verify pre-created channels on active SwarmBroker: `#main` + `#t1-...`, `#t2-...`, `#t3-...`
    let broker = h
        .hub
        .resolve_run_broker(&repo_a_id, &run.run_id)
        .expect("resolve active broker");
    let channels = broker.list_channels().expect("list_channels");
    let channel_map: BTreeMap<String, String> = channels
        .iter()
        .map(|c| (c.name.as_str().to_owned(), c.topic.clone()))
        .collect();
    assert!(channel_map.contains_key("main"), "broker must keep #main");
    let expected_titles = [
        ("t1-", "Core Auth Engine"),
        ("t2-", "Session API Endpoints"),
        ("t3-", "Login UI Polish"),
    ];
    for (prefix, title) in expected_titles {
        let found = channels
            .iter()
            .find(|c| c.name.as_str().starts_with(prefix));
        assert!(
            found.is_some(),
            "expected pre-created channel starting with '{prefix}', found: {channel_map:?}"
        );
        let ch = found.expect("pre-created channel present");
        assert_eq!(
            ch.topic, title,
            "channel '{}' topic must equal ticket title '{title}'",
            ch.name
        );
    }

    // Verify seeded `plan.json` on disk and via `/runs/{repo_id}/{run_id}/api/plan`
    let plan_path = PathBuf::from(&run.run_dir).join("plan.json");
    assert!(
        plan_path.is_file(),
        "plan.json must be seeded on disk at {}",
        plan_path.display()
    );
    let disk_plan: SwarmPlan =
        serde_json::from_slice(&std::fs::read(&plan_path).expect("read plan.json"))
            .expect("valid SwarmPlan");
    assert_eq!(disk_plan.tracks.len(), 3);
    let expected_briefs = [&b1, &b2, &b3];
    for (idx, (track, brief)) in disk_plan
        .tracks
        .iter()
        .zip(expected_briefs.iter())
        .enumerate()
    {
        let k = idx + 1;
        assert!(
            track.ticket_id.eq_ignore_ascii_case(&format!("t{k}")),
            "track {idx} ticket_id '{}' should be t{k}",
            track.ticket_id
        );
        assert_eq!(track.brief_id, brief.id);
        assert_eq!(track.title, brief.title);
        assert_eq!(track.status, CampaignTrackStatus::Spec);
        assert!(
            channel_map.contains_key(&track.channel),
            "track channel '{}' must match a pre-created broker channel",
            track.channel
        );
        assert!(
            track.spec_id.as_deref().is_some_and(|s| !s.is_empty()),
            "seeded track must carry a non-empty spec_id"
        );
    }
    assert_eq!(disk_plan.tracks[0].depends_on, Vec::<String>::new());
    assert_eq!(disk_plan.tracks[1].depends_on, vec!["t1"]);
    assert_eq!(disk_plan.tracks[2].depends_on, vec!["t2"]);

    let api_plan_resp = h
        .client
        .get(h.url(&format!("/runs/{repo_a_id}/{}/api/plan", run.run_id)))
        .send()
        .await
        .expect("GET /api/plan");
    assert_eq!(api_plan_resp.status(), 200);
    let api_plan: SwarmPlan = api_plan_resp.json().await.expect("api plan");
    assert_eq!(api_plan, disk_plan);

    // Verify all 3 briefs are marked Launched pointing to the same `run_id`
    let store_a = AdvisorStore::open(&h.repo_a).expect("open store_a");
    let persisted_briefs = store_a.list_brief_proposals().expect("list briefs");
    for bid in [&b1.id, &b2.id, &b3.id] {
        let b = persisted_briefs
            .iter()
            .find(|x| &x.id == bid)
            .expect("brief exists");
        assert_eq!(b.status, BriefStatus::Launched);
        assert_eq!(b.launched_run_id.as_deref(), Some(run.run_id.as_str()));
    }

    // Verify HubEvents: BriefUpdated for all 3 briefs + SwarmStatusChanged + ReposUpdated
    let mut updated_brief_ids = BTreeSet::new();
    let mut saw_status_running = false;
    let mut saw_repos_updated = false;
    while let Ok(ev) = events_rx.try_recv() {
        match ev {
            HubEvent::BriefUpdated { repo_id, brief } if repo_id == repo_a_id => {
                if brief.status == BriefStatus::Launched
                    && brief.launched_run_id.as_deref() == Some(run.run_id.as_str())
                {
                    updated_brief_ids.insert(brief.id);
                }
            }
            HubEvent::SwarmStatusChanged {
                repo_id,
                run_id,
                status,
            } if repo_id == repo_a_id && run_id == run.run_id && status == "running" => {
                saw_status_running = true;
            }
            HubEvent::ReposUpdated => {
                saw_repos_updated = true;
            }
            _ => {}
        }
    }
    assert_eq!(
        updated_brief_ids,
        BTreeSet::from([b1.id.clone(), b2.id.clone(), b3.id.clone()]),
        "must emit BriefUpdated(Launched) for every brief in the campaign"
    );
    assert!(saw_status_running, "must emit SwarmStatusChanged(running)");
    assert!(saw_repos_updated, "must emit ReposUpdated");

    // Verify coordinator turn received the composed campaign goal (once spawned)
    wait_until(Duration::from_secs(5), || {
        let exec = Arc::clone(&h.executor);
        async move { !exec.recorded().is_empty() }
    })
    .await;
    let first_turn = &h.executor.recorded()[0];
    assert!(
        first_turn.user_message.contains("Auth Campaign v1")
            || first_turn.system_prompt.contains("Auth Campaign v1")
    );

    // Concurrent/duplicate launch on repo_a while swarm is active -> 409 Conflict
    let b4 = h
        .hub
        .create_brief_proposal(&repo_a_id, "Extra 1", "Goal 4", &[], ProofTier::Standard)
        .expect("b4");
    let b5 = h
        .hub
        .create_brief_proposal(&repo_a_id, "Extra 2", "Goal 5", &[], ProofTier::Standard)
        .expect("b5");
    let conflict_resp = h
        .client
        .post(h.url(&format!("/api/repos/{repo_a_id}/briefs/launch-group")))
        .json(&json!({ "brief_ids": [b4.id, b5.id] }))
        .send()
        .await
        .expect("conflict launch-group");
    assert_eq!(
        conflict_resp.status(),
        409,
        "concurrent launch-group on repo with active swarm must return 409 Conflict"
    );
    // b4 and b5 must remain untouched Pending
    let after_conflict = store_a.list_brief_proposals().expect("list briefs");
    for bid in [&b4.id, &b5.id] {
        let b = after_conflict.iter().find(|x| &x.id == bid).expect("brief");
        assert_eq!(b.status, BriefStatus::Pending);
        assert_eq!(b.launched_run_id, None);
    }

    // Stop active swarm on repo_a cleanly, then verify launching a previously-Launched brief fails with 400
    h.hub.stop_active_swarm(&repo_a_id).expect("stop repo_a");
    wait_until(Duration::from_secs(5), || {
        let hub = Arc::clone(&h.hub);
        let id = repo_a_id.clone();
        async move { !hub.has_active_swarm(&id) }
    })
    .await;

    let launched_mix = h
        .client
        .post(h.url(&format!("/api/repos/{repo_a_id}/briefs/launch-group")))
        .json(&json!({ "brief_ids": [b1.id, b4.id] }))
        .send()
        .await
        .expect("launched mix");
    assert_eq!(
        launched_mix.status(),
        400,
        "including an already-Launched brief must return 400 Bad Request"
    );
    assert!(!h.hub.has_active_swarm(&repo_a_id));
    assert_eq!(store_a.list_run_records().expect("runs").len(), 1);
    let b4_after = store_a
        .list_brief_proposals()
        .expect("briefs")
        .into_iter()
        .find(|x| x.id == b4.id)
        .expect("b4");
    assert_eq!(b4_after.status, BriefStatus::Pending);
    assert_eq!(b4_after.launched_run_id, None);

    // ---------------------------------------------------------------------
    // Atomic fail-closed error matrix on clean repo_b (zero runs, zero mutations)
    // ---------------------------------------------------------------------
    let mut rb_pending = Vec::new();
    for i in 1..=17 {
        let bp = h
            .hub
            .create_brief_proposal(
                &repo_b_id,
                &format!("Beta Ticket {i}"),
                &format!("Deliver beta ticket {i}"),
                &[],
                ProofTier::Standard,
            )
            .expect("create beta brief");
        rb_pending.push(bp);
    }
    let rb_dismissed = h
        .hub
        .create_brief_proposal(
            &repo_b_id,
            "Dismissed Ticket",
            "Should not launch",
            &[],
            ProofTier::Standard,
        )
        .expect("create dismissed");
    h.hub
        .dismiss_brief(&repo_b_id, &rb_dismissed.id)
        .expect("dismiss brief");

    let error_cases: Vec<(&str, Value, u16)> = vec![
        (
            "missing brief_id -> 404",
            json!({ "brief_ids": [rb_pending[0].id, "missing-brief-999"] }),
            404,
        ),
        ("0 briefs -> 400", json!({ "brief_ids": [] }), 400),
        (
            "17 briefs -> 400",
            json!({ "brief_ids": rb_pending.iter().map(|b| &b.id).collect::<Vec<_>>() }),
            400,
        ),
        (
            "duplicate brief_id -> 400",
            json!({ "brief_ids": [rb_pending[0].id, rb_pending[0].id] }),
            400,
        ),
        (
            "dismissed brief -> 400",
            json!({ "brief_ids": [rb_pending[0].id, rb_dismissed.id] }),
            400,
        ),
        (
            "cyclic depends_on -> 400",
            json!({
                "brief_ids": [rb_pending[0].id, rb_pending[1].id],
                "depends_on": {
                    rb_pending[0].id.clone(): [rb_pending[1].id.clone()],
                    rb_pending[1].id.clone(): [rb_pending[0].id.clone()]
                }
            }),
            400,
        ),
        (
            "unknown depends_on -> 400",
            json!({
                "brief_ids": [rb_pending[0].id, rb_pending[1].id],
                "depends_on": {
                    rb_pending[1].id.clone(): ["nonexistent-dep"]
                }
            }),
            400,
        ),
    ];

    let store_b = AdvisorStore::open(&h.repo_b).expect("open store_b");
    for (label, payload, expected_status) in error_cases {
        let resp = h
            .client
            .post(h.url(&format!("/api/repos/{repo_b_id}/briefs/launch-group")))
            .json(&payload)
            .send()
            .await
            .expect("launch-group rejection HTTP request");
        assert_eq!(
            resp.status().as_u16(),
            expected_status,
            "case '{label}' expected HTTP {expected_status}, got {}",
            resp.status()
        );
        // Atomicity check: zero active swarm, zero RunRecord, zero mutated brief statuses
        assert!(
            !h.hub.has_active_swarm(&repo_b_id),
            "case '{label}' must leave zero active swarm"
        );
        assert!(
            store_b.list_run_records().expect("runs").is_empty(),
            "case '{label}' must leave zero RunRecords"
        );
        let briefs_now = store_b.list_brief_proposals().expect("briefs");
        for orig in &rb_pending {
            let cur = briefs_now
                .iter()
                .find(|x| x.id == orig.id)
                .expect("pending brief intact");
            assert_eq!(
                cur.status,
                BriefStatus::Pending,
                "case '{label}' mutated pending brief {}",
                orig.id
            );
            assert_eq!(cur.launched_run_id, None);
        }
        let dis = briefs_now
            .iter()
            .find(|x| x.id == rb_dismissed.id)
            .expect("dismissed brief intact");
        assert_eq!(dis.status, BriefStatus::Dismissed);
    }
}

// =========================================================================
// INV-C8: Embedded Coordinator Persona Matches `packs/roles/coordinator.md`
// =========================================================================

#[test]
fn inv_c8_coordinator_playbook_documents_multi_ticket_campaigns() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let disk_path = manifest_dir.join("packs/roles/coordinator.md");
    let disk_prompt =
        std::fs::read_to_string(&disk_path).expect("packs/roles/coordinator.md must exist");

    // Force Tier-3 embedded fallback by passing a nonexistent packs_root and empty target dir
    let empty_tmp = TempDir::new().expect("tempdir");
    let loader = PacksLoader::new(empty_tmp.path().join("no-packs-here"));
    let embedded_prompt = loader.load_role_persona(empty_tmp.path(), RoleId::Coordinator);

    assert_eq!(
        disk_prompt, embedded_prompt,
        "embedded coordinator persona in PacksLoader must match packs/roles/coordinator.md"
    );
}
