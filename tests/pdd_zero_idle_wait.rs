//! PDD Layer 1 proof suite for Ticket T2 (`opt-03-zero-idle-wait`):
//! - `INV-T2-1`: Worker `tools/list` never exposes `swarm_wait` (0 exposure across all non-coordinator
//!   worker roles); legacy worker `swarm_wait` calls return an immediate non-blocking park notice
//!   without recording busy activity, while internal `SwarmBroker::swarm_wait` still wakes parked
//!   workers concurrently on `@mention`.
//! - `INV-T2-2`: `swarm{action:"add"}` exposes and honors `start_parked: true` so early-added
//!   verifiers (`reviewer`, `qa`) burn 0 idle turns and trigger 0 false stall findings before their
//!   first actionable `@mention`, then wake cleanly on demand; `compose_campaign_goal` aligns with
//!   lazy / parked verifier spawning across all workflow modes and tiers.
//! - `INV-T2-3`: Role-aware `diagnose_premature_park` suppresses false `SilentAfterWork` and
//!   `ProgressFyiOnly` auto-continues on early-spawned verifiers (`reviewer`, `qa`,
//!   `formal-verifier`, `visual-critic`) ONLY when no submitted PDD spec or builder `[done]`
//!   exists yet; once a PDD spec is submitted or a builder posts `[done]`, a verifier that parks
//!   on a progress-only `[fyi]` still receives its premature-park auto-continue.
//! - `INV-T2-4`: Genuine builder premature-park auto-continues (`SilentAfterWork` and
//!   `ProgressFyiOnly`) and deterministic builder / coordinator stall detection continue working
//!   with zero regressions.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "PDD proof suite uses expect/unwrap/panic for explicit counterexample diagnostics"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};

use proptest::{prelude::*, test_runner::RngSeed};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::{Barrier, Notify, watch};

use swarm_runner::adapters::broker::{AddWorkerParams, SwarmBroker};
use swarm_runner::adapters::drivers::{
    ActivityEvent, BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest,
};
use swarm_runner::adapters::mcp::build_mcp_router;
use swarm_runner::adapters::supervisor::{AttachedRunOptions, SwarmSupervisor};
use swarm_runner::core::advisor::{BriefProposal, BriefStatus};
use swarm_runner::core::board::{
    BoardPost, MemberRecord, StallDiagnosis, diagnose_stall, stall_report,
};
use swarm_runner::core::campaign::{compose_campaign_goal, validate_and_build_campaign};
use swarm_runner::core::providers::ModelsConfig;
use swarm_runner::core::types::{
    ChannelName, MemberName, MemberState, ProofTier, RoleId, Seq, WakeMode, WorkflowMode,
    WorkspaceMode,
};

const SEED: RngSeed = RngSeed::Fixed(0x0007_0203_2026_0002);

/// Initializes a cross-platform test git repository with LF line endings pinned in `.git/config`.
fn init_git_repo(dir: &Path) {
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q"]);
    git(&["config", "core.autocrlf", "false"]);
    git(&["config", "core.eol", "lf"]);
    git(&["config", "user.name", "PDD T2"]);
    git(&["config", "user.email", "pdd-t2@local"]);
    fs::write(dir.join("README.md"), "# T2 Zero Idle Wait\n").expect("write README.md");
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);
}

async fn spawn_test_mcp_server(
    broker: Arc<SwarmBroker>,
) -> (String, String, tokio::task::JoinHandle<()>) {
    let app = build_mcp_router(broker);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral localhost port");
    let addr = listener.local_addr().expect("local addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (
        format!("http://{addr}/mcp"),
        format!("http://{addr}/board"),
        server,
    )
}

async fn mcp_rpc(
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
        .expect("MCP HTTP request succeeds");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    resp.json::<Value>().await.expect("valid JSON-RPC payload")
}

async fn mcp_call(
    client: &reqwest::Client,
    url: &str,
    token: &str,
    tool_name: &str,
    arguments: Value,
) -> Value {
    mcp_rpc(
        client,
        url,
        token,
        "tools/call",
        json!({
            "name": tool_name,
            "arguments": arguments,
        }),
    )
    .await
}

fn member_token(broker: &SwarmBroker, name: &str) -> String {
    broker
        .list_members_with_tokens()
        .expect("list members with tokens")
        .into_iter()
        .find(|(m, _)| m.name.as_str() == name)
        .map_or_else(
            || panic!("missing auth token for member '{name}'"),
            |(_, tok)| tok,
        )
}

fn open_test_broker(tmp: &TempDir) -> (Arc<SwarmBroker>, String) {
    let repo = tmp.path().join("repo");
    let run_dir = tmp.path().join("run");
    fs::create_dir_all(&repo).expect("create repo dir");
    fs::create_dir_all(&run_dir).expect("create run dir");
    init_git_repo(&repo);
    let (broker, coord_token) =
        SwarmBroker::open_in_memory_with_models_config(repo, run_dir, ModelsConfig::default())
            .expect("open in-memory broker");
    broker
        .set_inherit_workspace_consent(true)
        .expect("seed inherit consent for fast in-process test");
    (Arc::new(broker), coord_token)
}

// ---------------------------------------------------------------------------
// INV-T2-1: Worker `swarm_wait` tool exposure == 0 & legacy call park notice
// ---------------------------------------------------------------------------

#[tokio::test]
async fn inv_t2_1_worker_tools_list_exposes_zero_swarm_wait() {
    let tmp = TempDir::new().expect("tempdir");
    let (broker, _coord_token) = open_test_broker(&tmp);
    let (mcp_url, _board_url, server) = spawn_test_mcp_server(Arc::clone(&broker)).await;
    let client = reqwest::Client::new();

    // Every non-coordinator role allowed in Standard mode must have 0 `swarm_wait` exposure.
    for (idx, &role) in WorkflowMode::Standard.allowed_roles().iter().enumerate() {
        let name = format!("w-{idx}-{}", role.as_str());
        let added = broker
            .add_worker(
                &MemberName::coordinator(),
                AddWorkerParams {
                    name: name.clone(),
                    role,
                    brief: format!("Check tools/list for {}", role.as_str()),
                    model: None,
                    workspace: WorkspaceMode::Inherit,
                    channels: vec!["main".to_owned()],
                    fork: None,
                    owned_paths: Vec::new(),
                },
            )
            .expect("add worker");

        let list = mcp_rpc(
            &client,
            &mcp_url,
            &added.auth_token,
            "tools/list",
            json!({}),
        )
        .await;
        let tools = list["result"]["tools"]
            .as_array()
            .expect("worker tools array");
        assert!(
            !tools.is_empty(),
            "worker role '{}' must still receive core board tools",
            role.as_str()
        );
        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        assert!(
            names.contains(&"post_message") && names.contains(&"read_board"),
            "worker role '{}' missing essential board tools: {names:?}",
            role.as_str()
        );
        assert!(
            !names.contains(&"swarm_wait"),
            "worker role '{}' must have 0 `swarm_wait` tool exposure, got: {names:?}",
            role.as_str()
        );
    }

    server.abort();
}

#[tokio::test]
async fn inv_t2_1_legacy_worker_swarm_wait_returns_immediate_park_notice_and_broker_wait_still_wakes()
 {
    let tmp = TempDir::new().expect("tempdir");
    let (broker, _coord_token) = open_test_broker(&tmp);
    let (mcp_url, _board_url, server) = spawn_test_mcp_server(Arc::clone(&broker)).await;
    let client = reqwest::Client::new();

    let rev = broker
        .add_worker(
            &MemberName::coordinator(),
            AddWorkerParams {
                name: "rev-legacy".to_owned(),
                role: RoleId::Reviewer,
                brief: "Review when ready".to_owned(),
                model: None,
                workspace: WorkspaceMode::Inherit,
                channels: vec!["main".to_owned()],
                fork: None,
                owned_paths: Vec::new(),
            },
        )
        .expect("add reviewer");
    let builder = broker
        .add_worker(
            &MemberName::coordinator(),
            AddWorkerParams {
                name: "builder-legacy".to_owned(),
                role: RoleId::Builder,
                brief: "Implement feature".to_owned(),
                model: None,
                workspace: WorkspaceMode::Inherit,
                channels: vec!["main".to_owned()],
                fork: None,
                owned_paths: Vec::new(),
            },
        )
        .expect("add builder");

    // 1. Legacy worker MCP `swarm_wait` with a 10s timeout must return immediately (< 1.5s) with a
    //    park / end-turn notice and must NOT record busy turn activity.
    let latest = broker.latest_seq().expect("latest seq").as_u64();
    for worker in [&rev, &builder] {
        let start = Instant::now();
        let resp = tokio::time::timeout(
            Duration::from_millis(1500),
            mcp_call(
                &client,
                &mcp_url,
                &worker.auth_token,
                "swarm_wait",
                json!({
                    "since": latest,
                    "mentions_only": true,
                    "timeout_ms": 10_000,
                }),
            ),
        )
        .await
        .unwrap_or_else(|_| {
            panic!(
                "legacy worker MCP `swarm_wait` for @{} blocked instead of returning immediately",
                worker.name
            )
        });
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "legacy worker `swarm_wait` for @{} took {:?}, expected immediate non-blocking return",
            worker.name,
            start.elapsed()
        );
        assert!(
            resp.get("error").is_none(),
            "legacy worker `swarm_wait` must return a tool result notice, not a JSON-RPC protocol error: {resp}"
        );
        let text = resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_ascii_lowercase();
        assert!(
            text.contains("park") || (text.contains("end") && text.contains("turn")),
            "legacy worker `swarm_wait` for @{} must instruct ending the turn to park, got: {resp}",
            worker.name
        );
        assert_eq!(
            broker.last_member_activity(&worker.name),
            None,
            "legacy `swarm_wait` must not record busy turn activity for @{}",
            worker.name
        );
    }

    // 2. Internal Rust `SwarmBroker::swarm_wait` (used by `supervisor_actor.rs` to park workers at
    //    $0 cost) must still wake concurrently on `@mention` under a synchronization barrier.
    let barrier = Arc::new(Barrier::new(2));
    let waiter_broker = Arc::clone(&broker);
    let waiter_name = rev.name.clone();
    let waiter_barrier = Arc::clone(&barrier);
    let cursor = broker.latest_seq().expect("cursor");
    let waiter = tokio::spawn(async move {
        let wait_fut =
            waiter_broker.swarm_wait(&waiter_name, cursor, true, Some(Duration::from_secs(5)));
        tokio::pin!(wait_fut);
        waiter_barrier.wait().await;
        wait_fut.await
    });

    tokio::time::timeout(Duration::from_secs(5), barrier.wait())
        .await
        .expect("barrier reached");
    broker
        .post_message(
            &builder.name,
            Some("main"),
            "@rev-legacy [done] ready for review",
        )
        .expect("post wakeup mention");

    let woke = tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .expect("internal broker.swarm_wait woke before timeout")
        .expect("waiter task joined")
        .expect("broker.swarm_wait ok");
    assert_eq!(woke.len(), 1);
    assert_eq!(woke[0].sender, builder.name);

    server.abort();
}

// ---------------------------------------------------------------------------
// INV-T2-2: `start_parked: true` zero idle verifier turns + campaign alignment
// ---------------------------------------------------------------------------

struct StartParkedScript {
    client: reqwest::Client,
    turns: Mutex<BTreeMap<String, Vec<String>>>,
    coord_turns: AtomicUsize,
    spec_started: Arc<Notify>,
    release_spec_mention: Arc<Notify>,
    active_started: Arc<Notify>,
    rev_woke: Arc<Notify>,
    release_rev_handoff: Arc<Notify>,
    qa_woke: Arc<Notify>,
}

impl StartParkedScript {
    fn new() -> Self {
        Self {
            client: reqwest::Client::new(),
            turns: Mutex::new(BTreeMap::new()),
            coord_turns: AtomicUsize::new(0),
            spec_started: Arc::new(Notify::new()),
            release_spec_mention: Arc::new(Notify::new()),
            active_started: Arc::new(Notify::new()),
            rev_woke: Arc::new(Notify::new()),
            release_rev_handoff: Arc::new(Notify::new()),
            qa_woke: Arc::new(Notify::new()),
        }
    }

    fn turn_count(&self, member: &str) -> usize {
        self.turns
            .lock()
            .expect("lock turns")
            .get(member)
            .map_or(0, Vec::len)
    }

    fn messages(&self, member: &str) -> Vec<String> {
        self.turns
            .lock()
            .expect("lock turns")
            .get(member)
            .cloned()
            .unwrap_or_default()
    }
}

impl TurnExecutor for StartParkedScript {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        self.turns
            .lock()
            .expect("lock turns")
            .entry(req.member.as_str().to_owned())
            .or_default()
            .push(req.user_message.clone());

        Box::pin(async move {
            match req.member.as_str() {
                "coordinator" if self.coord_turns.fetch_add(1, Ordering::SeqCst) == 0 => {
                    let add_rev = mcp_call(
                        &self.client,
                        &req.mcp_url,
                        &req.mcp_token,
                        "swarm",
                        json!({
                            "action": "add",
                            "name": "rev-parked",
                            "role": "reviewer",
                            "channels": ["t2-zero-idle"],
                            "start_parked": true,
                            "brief": "Review T2 spec and code once submitted"
                        }),
                    )
                    .await;
                    assert_eq!(
                        add_rev["result"]["isError"], false,
                        "swarm.add with start_parked:true failed: {add_rev}"
                    );
                    let add_qa = mcp_call(
                        &self.client,
                        &req.mcp_url,
                        &req.mcp_token,
                        "swarm",
                        json!({
                            "action": "add",
                            "name": "qa-parked",
                            "role": "qa",
                            "channels": ["main"],
                            "start_parked": true,
                            "brief": "Run QA once reviewer approves"
                        }),
                    )
                    .await;
                    assert_eq!(
                        add_qa["result"]["isError"], false,
                        "swarm.add qa with start_parked:true failed: {add_qa}"
                    );
                    let add_spec = mcp_call(
                        &self.client,
                        &req.mcp_url,
                        &req.mcp_token,
                        "swarm",
                        json!({
                            "action": "add",
                            "name": "spec-auth",
                            "role": "spec-author",
                            "channels": ["t2-zero-idle"],
                            "brief": "Author T2 spec and notify rev-parked"
                        }),
                    )
                    .await;
                    assert_eq!(add_spec["result"]["isError"], false);
                    let add_active = mcp_call(
                        &self.client,
                        &req.mcp_url,
                        &req.mcp_token,
                        "swarm",
                        json!({
                            "action": "add",
                            "name": "scout-active",
                            "role": "scout",
                            "channels": ["main"],
                            "start_parked": false,
                            "brief": "Verify explicit start_parked:false launches immediately"
                        }),
                    )
                    .await;
                    assert_eq!(add_active["result"]["isError"], false);
                }
                "scout-active" => {
                    let _ = mcp_call(
                        &self.client,
                        &req.mcp_url,
                        &req.mcp_token,
                        "post_message",
                        json!({
                            "channel": "main",
                            "text": "[fyi] scout active turn ran"
                        }),
                    )
                    .await;
                    self.active_started.notify_one();
                }
                "spec-auth" => {
                    let _ = mcp_call(
                        &self.client,
                        &req.mcp_url,
                        &req.mcp_token,
                        "post_message",
                        json!({
                            "channel": "t2-zero-idle",
                            "text": "[fyi] authoring spec before tagging reviewer"
                        }),
                    )
                    .await;
                    self.spec_started.notify_one();
                    tokio::time::timeout(
                        Duration::from_secs(5),
                        self.release_spec_mention.notified(),
                    )
                    .await
                    .expect("release_spec_mention signaled");
                    let _ = mcp_call(
                        &self.client,
                        &req.mcp_url,
                        &req.mcp_token,
                        "post_message",
                        json!({
                            "channel": "t2-zero-idle",
                            "text": "@rev-parked [done] spec submitted for review"
                        }),
                    )
                    .await;
                }
                "rev-parked" => {
                    self.rev_woke.notify_one();
                    let _ = tokio::time::timeout(
                        Duration::from_secs(5),
                        self.release_rev_handoff.notified(),
                    )
                    .await;
                    let _ = mcp_call(
                        &self.client,
                        &req.mcp_url,
                        &req.mcp_token,
                        "post_message",
                        json!({
                            "channel": "main",
                            "text": "@qa-parked [done] approved; ready for QA"
                        }),
                    )
                    .await;
                }
                "qa-parked" => {
                    let _ = mcp_call(
                        &self.client,
                        &req.mcp_url,
                        &req.mcp_token,
                        "post_message",
                        json!({
                            "channel": "main",
                            "text": "@coordinator [done] QA complete"
                        }),
                    )
                    .await;
                    self.qa_woke.notify_one();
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
async fn inv_t2_2_start_parked_verifiers_burn_zero_idle_turns_until_mentioned_then_wake() {
    let tmp = TempDir::new().expect("tempdir");
    let (broker, coord_token) = open_test_broker(&tmp);
    let (mcp_url, board_url, server) = spawn_test_mcp_server(Arc::clone(&broker)).await;

    // Coordinator's `tools/list` must advertise optional `start_parked: boolean` on `swarm`.
    let client = reqwest::Client::new();
    let coord_list = mcp_rpc(&client, &mcp_url, &coord_token, "tools/list", json!({})).await;
    let coord_tools = coord_list["result"]["tools"]
        .as_array()
        .expect("coordinator tools array");
    let swarm_props = coord_tools
        .iter()
        .find(|t| t["name"] == "swarm")
        .and_then(|t| t["inputSchema"]["properties"].as_object())
        .expect("swarm inputSchema properties");
    let start_parked = swarm_props
        .get("start_parked")
        .expect("swarm tool schema must advertise 'start_parked' for swarm.add");
    assert_eq!(
        start_parked["type"], "boolean",
        "swarm.add 'start_parked' schema must be boolean: {start_parked}"
    );

    let exec = Arc::new(StartParkedScript::new());
    let supervisor = SwarmSupervisor::new(Arc::clone(&exec));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let sup_broker = Arc::clone(&broker);
    let sup_handle = tokio::spawn(async move {
        supervisor
            .run_attached(
                sup_broker,
                AttachedRunOptions {
                    goal: "T2 zero idle wait verification".to_owned(),
                    mcp_url,
                    board_url,
                    coord_token,
                    driver_override: None,
                    model_override: None,
                    watchdog_interval: Duration::from_secs(60),
                    resume: false,
                },
                shutdown_rx,
            )
            .await
    });

    tokio::time::timeout(Duration::from_secs(5), exec.spec_started.notified())
        .await
        .expect("spec-auth started immediately");
    tokio::time::timeout(Duration::from_secs(5), exec.active_started.notified())
        .await
        .expect("scout-active (start_parked:false) started immediately");

    // Give any buggy eager spawn path a moment to manifest before asserting 0 idle turns.
    tokio::time::sleep(Duration::from_millis(300)).await;

    assert_eq!(
        exec.turn_count("rev-parked"),
        0,
        "start_parked:true reviewer must burn 0 turns before first actionable @mention"
    );
    assert_eq!(
        exec.turn_count("qa-parked"),
        0,
        "start_parked:true QA must burn 0 turns before first actionable @mention"
    );

    // Parked verifiers must report `Waiting` and must NOT be flagged as `stuck` by stall detection.
    let members = broker.list_members().expect("list members");
    for parked_name in ["rev-parked", "qa-parked"] {
        let rec = members
            .iter()
            .find(|m| m.name.as_str() == parked_name)
            .unwrap_or_else(|| panic!("missing member '{parked_name}'"));
        assert_eq!(
            rec.state,
            MemberState::Waiting,
            "start_parked member '@{parked_name}' must sit in Waiting state while parked"
        );
    }
    let stall = broker
        .stall_report_with_window(Duration::ZERO)
        .expect("stall report");
    assert!(
        !stall
            .stuck
            .iter()
            .any(|s| matches!(s.target.as_str(), "rev-parked" | "qa-parked")),
        "start_parked verifiers waiting for first submission must not appear in stall.stuck: {:?}",
        stall.stuck
    );

    // Phase 2: `@spec-auth` mentions `@rev-parked` -> `@rev-parked` wakes cleanly; `@qa-parked` stays at 0.
    exec.release_spec_mention.notify_one();
    tokio::time::timeout(Duration::from_secs(5), exec.rev_woke.notified())
        .await
        .expect("rev-parked woke on actionable @mention");
    assert_eq!(exec.turn_count("rev-parked"), 1);
    assert!(
        exec.messages("rev-parked")
            .first()
            .is_some_and(|m| m.contains("spec submitted for review")),
        "rev-parked first woken turn must carry the triggering post: {:?}",
        exec.messages("rev-parked")
    );
    assert_eq!(
        exec.turn_count("qa-parked"),
        0,
        "qa-parked must still have 0 turns before it is mentioned"
    );

    // Phase 3: `@rev-parked` mentions `@qa-parked` -> `@qa-parked` wakes cleanly.
    exec.release_rev_handoff.notify_one();
    tokio::time::timeout(Duration::from_secs(5), exec.qa_woke.notified())
        .await
        .expect("qa-parked woke on actionable @mention");
    assert_eq!(exec.turn_count("qa-parked"), 1);
    assert!(
        exec.messages("qa-parked")
            .first()
            .is_some_and(|m| m.contains("approved; ready for QA")),
        "qa-parked first woken turn must carry the triggering post: {:?}",
        exec.messages("qa-parked")
    );

    let _ = shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), sup_handle)
        .await
        .expect("supervisor shuts down cleanly");
    server.abort();
}

// ---------------------------------------------------------------------------
// INV-T2-3 & INV-T2-4: Role-aware `diagnose_premature_park`
// ---------------------------------------------------------------------------

struct PrematureParkScript {
    client: reqwest::Client,
    turn1_sync: Arc<Barrier>,
    turns: Mutex<BTreeMap<String, Vec<String>>>,
    builder_silent_continued: Arc<Notify>,
    builder_fyi_continued: Arc<Notify>,
    coord_turns: AtomicUsize,
}

impl PrematureParkScript {
    fn new() -> Self {
        Self {
            client: reqwest::Client::new(),
            // Synchronize all 6 workers (2 builders + 4 verifier roles) at end of turn 1 so their
            // auto-continue windows start at the same instant with 0 specs and 0 `[done]` posts.
            turn1_sync: Arc::new(Barrier::new(6)),
            turns: Mutex::new(BTreeMap::new()),
            builder_silent_continued: Arc::new(Notify::new()),
            builder_fyi_continued: Arc::new(Notify::new()),
            coord_turns: AtomicUsize::new(0),
        }
    }

    fn turn_count(&self, member: &str) -> usize {
        self.turns
            .lock()
            .expect("lock turns")
            .get(member)
            .map_or(0, Vec::len)
    }

    fn messages(&self, member: &str) -> Vec<String> {
        self.turns
            .lock()
            .expect("lock turns")
            .get(member)
            .cloned()
            .unwrap_or_default()
    }
}

impl TurnExecutor for PrematureParkScript {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        let turn_idx = {
            let mut map = self.turns.lock().expect("lock turns");
            let entry = map.entry(req.member.as_str().to_owned()).or_default();
            entry.push(req.user_message.clone());
            entry.len()
        };

        Box::pin(async move {
            match req.member.as_str() {
                "coordinator" => {
                    if self.coord_turns.fetch_add(1, Ordering::SeqCst) == 0 {
                        // Spawn 2 builders + all 4 verifier roles upfront (without start_parked)
                        // while 0 specs and 0 builder `[done]` posts exist on the board.
                        for (name, role, brief) in [
                            ("builder-silent", "builder", "Implement ticket A"),
                            ("builder-fyi", "builder", "Implement ticket B"),
                            ("rev-silent", "reviewer", "Review ticket A when ready"),
                            ("qa-fyi", "qa", "Verify ticket B when builder is done"),
                            (
                                "fv-silent",
                                "formal-verifier",
                                "Model-check ticket A once built",
                            ),
                            (
                                "vc-fyi",
                                "visual-critic",
                                "Check UI once builder posts done",
                            ),
                        ] {
                            let res = mcp_call(
                                &self.client,
                                &req.mcp_url,
                                &req.mcp_token,
                                "swarm",
                                json!({
                                    "action": "add",
                                    "name": name,
                                    "role": role,
                                    "brief": brief
                                }),
                            )
                            .await;
                            assert_eq!(
                                res["result"]["isError"], false,
                                "failed to add {name} ({role}): {res}"
                            );
                        }
                    }
                }
                "builder-silent" | "rev-silent" | "fv-silent" => {
                    if turn_idx == 1 {
                        // Trigger `had_activity = true` and exit silently without posting
                        // (the `SilentAfterWork` path).
                        if let Some(tx) = &req.activity_tx {
                            let _ = tx.send(ActivityEvent {
                                kind: "tool".to_owned(),
                                summary: "read_board".to_owned(),
                            });
                        }
                        let _ = mcp_call(
                            &self.client,
                            &req.mcp_url,
                            &req.mcp_token,
                            "read_board",
                            json!({ "since": 0 }),
                        )
                        .await;
                        tokio::time::timeout(Duration::from_secs(5), self.turn1_sync.wait())
                            .await
                            .expect("turn1_sync barrier reached");
                    } else if req.member.as_str() == "builder-silent" {
                        self.builder_silent_continued.notify_one();
                    }
                }
                "builder-fyi" | "qa-fyi" | "vc-fyi" => {
                    if turn_idx == 1 {
                        // Post a progress-only `[fyi]` with no `[done]` and no `@mention`
                        // (the `ProgressFyiOnly` path).
                        let _ = mcp_call(
                            &self.client,
                            &req.mcp_url,
                            &req.mcp_token,
                            "post_message",
                            json!({
                                "text": format!("[fyi] {} standing by / in progress", req.member)
                            }),
                        )
                        .await;
                        tokio::time::timeout(Duration::from_secs(5), self.turn1_sync.wait())
                            .await
                            .expect("turn1_sync barrier reached");
                    } else if req.member.as_str() == "builder-fyi" {
                        self.builder_fyi_continued.notify_one();
                    }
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
async fn inv_t2_3_and_4_role_aware_premature_park_suppresses_early_verifiers_and_recovers_builders()
{
    let tmp = TempDir::new().expect("tempdir");
    let (broker, coord_token) = open_test_broker(&tmp);
    let (mcp_url, board_url, server) = spawn_test_mcp_server(Arc::clone(&broker)).await;
    let exec = Arc::new(PrematureParkScript::new());
    let supervisor = SwarmSupervisor::new(Arc::clone(&exec));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let sup_broker = Arc::clone(&broker);
    let sup_handle = tokio::spawn(async move {
        supervisor
            .run_attached(
                sup_broker,
                AttachedRunOptions {
                    goal: "T2 role-aware premature park verification".to_owned(),
                    mcp_url,
                    board_url,
                    coord_token,
                    driver_override: None,
                    model_override: None,
                    watchdog_interval: Duration::from_secs(60),
                    resume: false,
                },
                shutdown_rx,
            )
            .await
    });

    // Wait for BOTH builders to receive their genuine premature-park auto-continues.
    // Because all 6 workers exited turn 1 together at `turn1_sync`, both builders hitting turn 2
    // causally proves the `DEFAULT_AUTO_CONTINUE_DELAY_MS` window has elapsed.
    tokio::time::timeout(
        Duration::from_secs(10),
        exec.builder_silent_continued.notified(),
    )
    .await
    .expect("genuine builder SilentAfterWork premature park must auto-continue");
    tokio::time::timeout(
        Duration::from_secs(10),
        exec.builder_fyi_continued.notified(),
    )
    .await
    .expect("genuine builder ProgressFyiOnly premature park must auto-continue");

    // Short grace margin past the builder auto-continues so any false verifier auto-continue fires.
    tokio::time::sleep(Duration::from_millis(600)).await;

    let _ = shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), sup_handle)
        .await
        .expect("supervisor shuts down cleanly");
    server.abort();

    // INV-T2-4: Genuine builder premature-park recovery preserved for both SilentAfterWork & ProgressFyiOnly.
    assert!(
        exec.turn_count("builder-silent") >= 2,
        "builder-silent must auto-continue after silent park"
    );
    assert!(
        exec.messages("builder-silent")[1]
            .to_ascii_lowercase()
            .contains("previous turn ended"),
        "builder-silent turn 2 must carry premature-park continuation prompt: {:?}",
        exec.messages("builder-silent")
    );
    assert!(
        exec.turn_count("builder-fyi") >= 2,
        "builder-fyi must auto-continue after progress-only [fyi] park"
    );
    assert!(
        exec.messages("builder-fyi")[1]
            .to_ascii_lowercase()
            .contains("[fyi]"),
        "builder-fyi turn 2 must carry [fyi] premature-park continuation prompt: {:?}",
        exec.messages("builder-fyi")
    );

    // INV-T2-3: 0 false premature-park auto-continues across all 4 verifier roles before submission.
    for verifier in ["rev-silent", "qa-fyi", "fv-silent", "vc-fyi"] {
        assert_eq!(
            exec.turn_count(verifier),
            1,
            "early-spawned verifier '@{verifier}' with no submitted spec or builder [done] must have 0 false auto-continues (expected 1 turn, got {}; messages={:?})",
            exec.turn_count(verifier),
            exec.messages(verifier)
        );
    }

    // Sanity check: tokens for all members remain resolvable in broker state.
    let _ = member_token(&broker, "rev-silent");
}

struct VerifierNegativeControlScript {
    client: reqwest::Client,
    verifier_name: String,
    verifier_role: String,
    verifier_brief: String,
    trigger_token: String,
    trigger_post: String,
    spec_to_submit: Option<String>,
    work_posted: Arc<Notify>,
    verifier_continued: Arc<Notify>,
    coord_turns: AtomicUsize,
    turns: Mutex<BTreeMap<String, Vec<String>>>,
}

impl VerifierNegativeControlScript {
    fn new(
        verifier_name: &str,
        verifier_role: &str,
        verifier_brief: &str,
        trigger_token: String,
        trigger_post: String,
        spec_to_submit: Option<String>,
    ) -> Self {
        Self {
            client: reqwest::Client::new(),
            verifier_name: verifier_name.to_owned(),
            verifier_role: verifier_role.to_owned(),
            verifier_brief: verifier_brief.to_owned(),
            trigger_token,
            trigger_post,
            spec_to_submit,
            work_posted: Arc::new(Notify::new()),
            verifier_continued: Arc::new(Notify::new()),
            coord_turns: AtomicUsize::new(0),
            turns: Mutex::new(BTreeMap::new()),
        }
    }

    fn turn_count(&self, member: &str) -> usize {
        self.turns
            .lock()
            .expect("lock turns")
            .get(member)
            .map_or(0, Vec::len)
    }

    fn messages(&self, member: &str) -> Vec<String> {
        self.turns
            .lock()
            .expect("lock turns")
            .get(member)
            .cloned()
            .unwrap_or_default()
    }
}

impl TurnExecutor for VerifierNegativeControlScript {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        let turn_idx = {
            let mut map = self.turns.lock().expect("lock turns");
            let entry = map.entry(req.member.as_str().to_owned()).or_default();
            entry.push(req.user_message.clone());
            entry.len()
        };

        Box::pin(async move {
            if req.member.as_str() == "coordinator"
                && self.coord_turns.fetch_add(1, Ordering::SeqCst) == 0
            {
                let add_res = mcp_call(
                    &self.client,
                    &req.mcp_url,
                    &req.mcp_token,
                    "swarm",
                    json!({
                        "action": "add",
                        "name": self.verifier_name,
                        "role": self.verifier_role,
                        "brief": self.verifier_brief
                    }),
                )
                .await;
                assert_eq!(
                    add_res["result"]["isError"], false,
                    "failed to add verifier {}: {add_res}",
                    self.verifier_name
                );

                if let Some(spec_id) = &self.spec_to_submit {
                    let submit_res = mcp_call(
                        &self.client,
                        &req.mcp_url,
                        &self.trigger_token,
                        "pdd",
                        json!({
                            "action": "submit_spec",
                            "spec_id": spec_id,
                            "invariants": ["Submitted spec requires reviewer verification"],
                            "locked_paths": ["tests/neg_ctrl.rs"],
                            "test_command": "cargo test --test neg_ctrl"
                        }),
                    )
                    .await;
                    assert_eq!(
                        submit_res["result"]["isError"], false,
                        "failed to submit spec {spec_id}: {submit_res}"
                    );
                }

                let post_res = mcp_call(
                    &self.client,
                    &req.mcp_url,
                    &self.trigger_token,
                    "post_message",
                    json!({ "text": self.trigger_post }),
                )
                .await;
                assert_eq!(
                    post_res["result"]["isError"], false,
                    "failed to post actionable trigger: {post_res}"
                );
                self.work_posted.notify_one();
            } else if req.member.as_str() == self.verifier_name {
                if turn_idx == 1 {
                    tokio::time::timeout(Duration::from_secs(5), self.work_posted.notified())
                        .await
                        .expect("actionable work posted before verifier reads board");
                    // Advance cursor past the actionable submission post so auto-continue tests
                    // `diagnose_premature_park` rather than waking on an unread mention.
                    let _ = mcp_call(
                        &self.client,
                        &req.mcp_url,
                        &req.mcp_token,
                        "read_board",
                        json!({ "since": 0 }),
                    )
                    .await;
                    // Park after a progress-only `[fyi]` with no `[done]` and no `@mention`.
                    let _ = mcp_call(
                        &self.client,
                        &req.mcp_url,
                        &req.mcp_token,
                        "post_message",
                        json!({
                            "text": format!("[fyi] {} reviewing submitted work", req.member)
                        }),
                    )
                    .await;
                } else {
                    self.verifier_continued.notify_one();
                }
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
async fn inv_t2_3_negative_control_reviewer_with_submitted_spec_still_auto_continues() {
    let tmp = TempDir::new().expect("tempdir");
    let (broker, coord_token) = open_test_broker(&tmp);
    let spec_auth = broker
        .add_worker(
            &MemberName::coordinator(),
            AddWorkerParams {
                name: "spec-auth".to_owned(),
                role: RoleId::SpecAuthor,
                brief: "Submit PDD spec for negative control".to_owned(),
                model: None,
                workspace: WorkspaceMode::Inherit,
                channels: vec!["main".to_owned()],
                fork: None,
                owned_paths: Vec::new(),
            },
        )
        .expect("add spec-auth");

    let (mcp_url, board_url, server) = spawn_test_mcp_server(Arc::clone(&broker)).await;
    let exec = Arc::new(VerifierNegativeControlScript::new(
        "rev-active",
        "reviewer",
        "Review neg-ctrl-spec once submitted",
        spec_auth.auth_token,
        "@rev-active neg-ctrl-spec submitted; please review invariants".to_owned(),
        Some("neg-ctrl-spec".to_owned()),
    ));
    let supervisor = SwarmSupervisor::new(Arc::clone(&exec));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let sup_broker = Arc::clone(&broker);
    let sup_handle = tokio::spawn(async move {
        supervisor
            .run_attached(
                sup_broker,
                AttachedRunOptions {
                    goal: "T2 negative control: submitted PDD spec".to_owned(),
                    mcp_url,
                    board_url,
                    coord_token,
                    driver_override: None,
                    model_override: None,
                    watchdog_interval: Duration::from_secs(60),
                    resume: false,
                },
                shutdown_rx,
            )
            .await
    });

    tokio::time::timeout(
        Duration::from_secs(10),
        exec.verifier_continued.notified(),
    )
    .await
    .expect(
        "reviewer with a submitted PDD spec who parks on progress-only [fyi] must still auto-continue (no blanket verifier exemption)",
    );

    let _ = shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), sup_handle)
        .await
        .expect("supervisor shuts down cleanly");
    server.abort();

    assert!(exec.turn_count("rev-active") >= 2);
    let turn2 = exec.messages("rev-active")[1].to_ascii_lowercase();
    assert!(
        turn2.contains("previous turn ended") && turn2.contains("[fyi]"),
        "rev-active turn 2 must carry premature-park continuation prompt: {:?}",
        exec.messages("rev-active")
    );
}

#[tokio::test]
async fn inv_t2_3_negative_control_qa_with_builder_done_still_auto_continues() {
    let tmp = TempDir::new().expect("tempdir");
    let (broker, coord_token) = open_test_broker(&tmp);
    let builder = broker
        .add_worker(
            &MemberName::coordinator(),
            AddWorkerParams {
                name: "builder-done".to_owned(),
                role: RoleId::Builder,
                brief: "Implement feature and post done".to_owned(),
                model: None,
                workspace: WorkspaceMode::Inherit,
                channels: vec!["main".to_owned()],
                fork: None,
                owned_paths: Vec::new(),
            },
        )
        .expect("add builder-done");

    let (mcp_url, board_url, server) = spawn_test_mcp_server(Arc::clone(&broker)).await;
    let exec = Arc::new(VerifierNegativeControlScript::new(
        "qa-active",
        "qa",
        "Verify builder-done once ready",
        builder.auth_token,
        "@qa-active [done] implementation ready for review and QA".to_owned(),
        None,
    ));
    let supervisor = SwarmSupervisor::new(Arc::clone(&exec));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let sup_broker = Arc::clone(&broker);
    let sup_handle = tokio::spawn(async move {
        supervisor
            .run_attached(
                sup_broker,
                AttachedRunOptions {
                    goal: "T2 negative control: builder [done]".to_owned(),
                    mcp_url,
                    board_url,
                    coord_token,
                    driver_override: None,
                    model_override: None,
                    watchdog_interval: Duration::from_secs(60),
                    resume: false,
                },
                shutdown_rx,
            )
            .await
    });

    tokio::time::timeout(
        Duration::from_secs(10),
        exec.verifier_continued.notified(),
    )
    .await
    .expect(
        "QA woken by a builder [done] who parks on progress-only [fyi] must still auto-continue (no blanket verifier exemption)",
    );

    let _ = shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), sup_handle)
        .await
        .expect("supervisor shuts down cleanly");
    server.abort();

    assert!(exec.turn_count("qa-active") >= 2);
    let turn2 = exec.messages("qa-active")[1].to_ascii_lowercase();
    assert!(
        turn2.contains("previous turn ended") && turn2.contains("[fyi]"),
        "qa-active turn 2 must carry premature-park continuation prompt: {:?}",
        exec.messages("qa-active")
    );
}

// ---------------------------------------------------------------------------
// Seeded Property Tests (INV-T2-2 campaign alignment & INV-T2-4 stall detection)
// ---------------------------------------------------------------------------

fn sample_brief(
    id: &str,
    title: &str,
    goal: &str,
    mode: WorkflowMode,
    tier: ProofTier,
) -> BriefProposal {
    BriefProposal {
        id: id.to_owned(),
        title: title.to_owned(),
        goal: goal.to_owned(),
        locked_decisions: vec![format!("Decision for {id}")],
        proof_tier: tier,
        workflow_mode: mode,
        benchmark_required: false,
        status: BriefStatus::Pending,
        launched_run_id: None,
        created_at_utc: "2026-12-12T00:00:00Z".to_owned(),
    }
}

fn rule2_guides_lazy_or_parked_reviewer(rule2_line: &str) -> bool {
    let lower = rule2_line.to_ascii_lowercase();
    [
        "start_parked",
        "only when",
        "when there is",
        "ready to review",
        "ready to check",
        "wait until",
        "once a spec",
        "once spec",
        "once code",
        "once work",
        "once builder",
        "lazy",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn make_member(name: &str, role: RoleId, state: MemberState, last_post_seq: Seq) -> MemberRecord {
    MemberRecord {
        name: MemberName::parse_any(name).expect("valid member name"),
        role,
        parent: (!name.eq("coordinator")).then(MemberName::coordinator),
        model: "test-model".to_owned(),
        workspace_mode: WorkspaceMode::Inherit,
        workspace_path: ".".to_owned(),
        channels: vec![ChannelName::main()],
        state,
        wake_mode: match state {
            MemberState::Working => WakeMode::Working,
            MemberState::Waiting | MemberState::Stopped | MemberState::Killed => WakeMode::Mentions,
        },
        wait_since: Seq::ZERO,
        last_read_seq: Seq::ZERO,
        last_post_seq,
        last_error: None,
        owned_paths: Vec::new(),
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        rng_seed: SEED,
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn inv_t2_2_proptest_campaign_goal_never_prompts_upfront_active_reviewer(
        ticket_count in 1usize..=8,
        mode in prop_oneof![
            Just(WorkflowMode::Standard),
            Just(WorkflowMode::QuickFix),
            Just(WorkflowMode::DesignIteration),
        ],
        tier in prop_oneof![
            Just(ProofTier::Fast),
            Just(ProofTier::Standard),
            Just(ProofTier::Formal),
        ],
    ) {
        let briefs: Vec<BriefProposal> = (1..=ticket_count)
            .map(|i| {
                sample_brief(
                    &format!("b{i}"),
                    &format!("Ticket {i} Feature"),
                    &format!("Implement ticket {i} cleanly"),
                    mode,
                    tier,
                )
            })
            .collect();
        let deps = BTreeMap::new();
        let campaign = validate_and_build_campaign(&briefs, None, &deps)
            .expect("valid campaign builds");
        prop_assert_eq!(
            &campaign.composed_goal,
            &compose_campaign_goal(&campaign.title, &campaign.tickets)
        );

        let rule2 = campaign
            .composed_goal
            .lines()
            .find(|line| line.trim_start().starts_with("2. "))
            .expect("campaign goal must contain rule 2");
        prop_assert!(
            rule2.contains("@reviewer"),
            "rule 2 must still govern per-ticket @reviewer assignment: {rule2}"
        );
        prop_assert!(
            rule2_guides_lazy_or_parked_reviewer(rule2),
            "campaign goal rule 2 for mode={mode:?} must instruct `start_parked` or lazy verifier spawning instead of burning upfront idle turns: {rule2}"
        );
    }

    #[test]
    fn inv_t2_4_proptest_builder_and_coordinator_stall_detection_preserved(
        builder_suffix in "[a-z0-9]{1,8}",
        prior_posts in 0u64..8,
        builder_replied in any::<bool>(),
    ) {
        let builder_handle = format!("b-{builder_suffix}");
        let mention_seq = Seq(prior_posts + 1);
        let reply_seq = Seq(prior_posts + 2);

        let coord = make_member("coordinator", RoleId::Coordinator, MemberState::Waiting, Seq::ZERO);
        let builder = make_member(
            &builder_handle,
            RoleId::Builder,
            MemberState::Waiting,
            if builder_replied { reply_seq } else { Seq(prior_posts) },
        );

        let mut posts = Vec::new();
        for i in 1..=prior_posts {
            posts.push(BoardPost::new(
                Seq(i),
                "2026-12-12T00:00:00Z".to_owned(),
                ChannelName::main(),
                MemberName::coordinator(),
                format!("[fyi] setup note {i}"),
            ));
        }
        posts.push(BoardPost::new(
            mention_seq,
            "2026-12-12T00:00:01Z".to_owned(),
            ChannelName::main(),
            MemberName::coordinator(),
            format!("@{builder_handle} implement the assigned ticket now"),
        ));
        if builder_replied {
            posts.push(BoardPost::new(
                reply_seq,
                "2026-12-12T00:00:02Z".to_owned(),
                ChannelName::main(),
                builder.name.clone(),
                "@coordinator [done] implemented and tested".to_owned(),
            ));
        }

        let members = vec![coord, builder.clone()];
        let report = stall_report(&members, &posts, &BTreeSet::new());
        let diag = diagnose_stall(&members, &posts);

        if builder_replied {
            prop_assert!(
                report.stuck.is_empty(),
                "builder that replied at {reply_seq} must not be flagged stuck: {:?}",
                report.stuck
            );
            prop_assert_eq!(
                diag,
                StallDiagnosis::CoordinatorUnread {
                    unread_seqs: vec![reply_seq],
                },
                "parked coordinator with unread builder post must trigger CoordinatorUnread"
            );
        } else {
            prop_assert_eq!(report.stuck.len(), 1);
            prop_assert_eq!(&report.stuck[0].target, &builder.name);
            prop_assert_eq!(report.stuck[0].mention_seq, mention_seq);
            prop_assert_eq!(
                diag,
                StallDiagnosis::UnansweredMention {
                    target: builder.name,
                    mention_seq,
                    channel: ChannelName::main(),
                    had_error: false,
                }
            );
        }
    }
}
