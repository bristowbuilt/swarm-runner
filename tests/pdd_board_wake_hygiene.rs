//! PDD Phase 1 executable specification for Ticket T1 (`opt-08-board-wake-hygiene`):
//! Board-Wake Hygiene — Mid-Body `[fyi]` Fix, Piggyback Unread Mentions, Auto-Wake Coordinator,
//! and Channel Escalation Hold.
//!
//! Universal Laws & Acceptance Gates:
//! - `INV-WAKE-1` (Mid-Body / Trailing `[fyi]` Fix): Seeded property + live broker proofs over
//!   `parse_post_signals` and `should_wake_member` proving an explicitly addressed `@member` post
//!   with a mid-body or trailing `[fyi]` / `[no-wake]` / `[info]` / `[status]` footnote ALWAYS has
//!   `informational == false` and wakes the addressed member 100% of the time, while leading
//!   `[fyi]` / `Ack` / `Status:` / `@member FYI:` posts remain `informational == true` and never
//!   wake anyone.
//! - `INV-WAKE-2` (Auto-Wake `@coordinator` on `approve_invariants` & Batch Ticket Merge):
//!   Parked `@coordinator` wakes in `< 500ms` (0 missed wakes) when `approve_invariants_as_member`
//!   or `approve_invariants` completes and when a batch ticket finishes merging via the merge
//!   queue, with zero duplicate wake spam on repeated no-op `merge_ready()` calls.
//! - `INV-WAKE-3` (Piggyback Unread Messages on `post_message`): `handle_post_message` piggybacks
//!   concise `unread_in_channel` / `unread_mentions` (posts newer than `last_read_seq` in the
//!   posted channel, excluding self and unrelated channels) while preserving backwards-compatible
//!   `BoardPost` fields, reducing crossed-message ping-pong turns in a simulated 2-worker race by
//!   `>= 60%`.
//! - `INV-WAKE-4` (Escalation Channel Hold & Locked-Spec Contradiction Routing): While an
//!   escalation is open (`PendingAdvisor` or `AwaitingUser`) on a ticket channel, non-coordinator
//!   workers on that channel fire `0` new turns while unrelated channels and `@coordinator`
//!   continue waking normally; resolving the escalation (by Advisor or owner) cleanly resumes
//!   workers on that channel. Locked-spec mutation refusals remain immutable and route guidance
//!   explicitly to `@coordinator`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::significant_drop_tightening,
    reason = "PDD proof suite assertions use expect/unwrap/panic for direct failure diagnostics"
)]

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::{Barrier, Notify};

use swarm_runner::adapters::broker::{AddWorkerParams, SwarmBroker};
use swarm_runner::adapters::config::save_global_models_config;
use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::SwarmHub;
use swarm_runner::adapters::hub_web::build_hub_router;
use swarm_runner::adapters::mcp::build_mcp_router;
use swarm_runner::core::board::{BoardPost, MemberRecord, should_wake_member};
use swarm_runner::core::escalation::EscalationOption;
use swarm_runner::core::mentions::parse_post_signals;
use swarm_runner::core::pdd::{
    InvariantSignOff, PddSpec, SignOffMode, authorize_unlocked_spec_mutation,
};
use swarm_runner::core::providers::ModelsConfig;
use swarm_runner::core::ticket::Ticket;
use swarm_runner::core::types::{
    ChannelName, CoreError, MemberName, MemberState, ProofTier, RoleId, Seq, WakeMode,
    WorkflowMode, WorkspaceMode,
};

// =========================================================================
// Shared Cross-Platform Helpers
// =========================================================================

fn member(raw: &str) -> MemberName {
    MemberName::parse_any(raw).expect("valid member name")
}

fn make_member_record(name: &str, role: RoleId, channels: &[&str]) -> MemberRecord {
    let parsed_channels = if channels.is_empty() {
        vec![ChannelName::main()]
    } else {
        channels
            .iter()
            .map(|ch| ChannelName::parse(ch).expect("valid channel"))
            .collect()
    };
    MemberRecord {
        name: member(name),
        role,
        parent: if name == "coordinator" {
            None
        } else {
            Some(MemberName::coordinator())
        },
        model: "test-model".to_owned(),
        workspace_mode: WorkspaceMode::Inherit,
        workspace_path: ".".to_owned(),
        channels: parsed_channels,
        state: MemberState::Waiting,
        wake_mode: WakeMode::Mentions,
        wait_since: Seq::ZERO,
        last_read_seq: Seq::ZERO,
        last_post_seq: Seq::ZERO,
        last_error: None,
        owned_paths: Vec::new(),
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=pdd-wake",
            "-c",
            "user.email=pdd-wake@test.local",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Cross-platform temp git repo initializer: always persists `core.autocrlf false` and
/// `core.eol lf` in `.git/config` so Windows and macOS behave identically.
fn init_cross_platform_git_repo(dir: &Path) {
    fs::create_dir_all(dir).expect("mkdir repo");
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["config", "core.autocrlf", "false"]);
    git(dir, &["config", "core.eol", "lf"]);
    git(dir, &["config", "user.name", "pdd-wake"]);
    git(dir, &["config", "user.email", "pdd-wake@test.local"]);
    fs::write(dir.join("README.md"), "# opt-08 board wake hygiene\n").expect("write README");
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", "initial commit"]);
}

async fn wait_until_member_waiting(broker: &SwarmBroker, target: &MemberName, timeout: Duration) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if broker
            .list_members()
            .unwrap_or_default()
            .into_iter()
            .any(|m| &m.name == target && m.state == MemberState::Waiting)
        {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for @{target} to enter MemberState::Waiting"
        );
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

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
        .expect("MCP HTTP request succeeds");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    resp.json::<Value>().await.expect("valid JSON response")
}

fn member_token(broker: &SwarmBroker, name: &str) -> String {
    broker
        .list_members_with_tokens()
        .expect("list_members_with_tokens")
        .into_iter()
        .find(|(m, _)| m.name.as_str() == name)
        .map_or_else(
            || panic!("missing token for member '{name}'"),
            |(_, tok)| tok,
        )
}

/// Extracts piggybacked unread post summaries from a `post_message` MCP response's
/// `structuredContent` across `unread_in_channel` and `unread_mentions`, keyed by `seq`.
fn extract_piggybacked_unread(resp: &Value) -> BTreeMap<u64, Value> {
    let mut by_seq = BTreeMap::new();
    let Some(sc) = resp.pointer("/result/structuredContent") else {
        return by_seq;
    };
    for key in ["unread_in_channel", "unread_mentions"] {
        if let Some(arr) = sc.get(key).and_then(Value::as_array) {
            for item in arr {
                let seq = item
                    .get("seq")
                    .and_then(|v| {
                        v.as_u64().or_else(|| {
                            v.as_str()
                                .and_then(|s| s.trim_start_matches('#').parse::<u64>().ok())
                        })
                    })
                    .unwrap_or(0);
                if seq > 0 {
                    by_seq.entry(seq).or_insert_with(|| item.clone());
                }
            }
        }
    }
    by_seq
}

// =========================================================================
// INV-WAKE-1: Mid-Body / Trailing `[fyi]` Never Suppresses Addressed Wake
// =========================================================================

fn arb_worker_handle() -> impl Strategy<Value = String> {
    "[a-z][a-z0-9_-]{2,14}".prop_filter("exclude reserved handles", |s| {
        s != "all" && s != "human" && s != "owner" && !s.starts_with("coordinator")
    })
}

fn arb_actionable_prose() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("Blocking review finding: fix missing error handling in parser.".to_owned()),
        Just("Please address test failure on #12 before merge.".to_owned()),
        Just("Changes requested: return typed Result instead of unwrap.".to_owned()),
        Just("[done] Spec locked; proceed with implementation.".to_owned()),
        Just("Review complete — 2 blocking issues remain.".to_owned()),
    ]
}

fn arb_no_wake_marker() -> impl Strategy<Value = &'static str> {
    prop_oneof![
        Just("[fyi]"),
        Just("[FYI]"),
        Just("[no-wake]"),
        Just("[info]"),
        Just("[status]"),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        rng_seed: RngSeed::Fixed(0x5741_4B45_0008_0001),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn inv_wake_1_proptest_trailing_or_midbody_fyi_never_suppresses_addressed_wake(
        target in arb_worker_handle(),
        finding in arb_actionable_prose(),
        marker in arb_no_wake_marker(),
        blank_line_before_footnote in any::<bool>(),
        follow_with_more_prose in any::<bool>(),
        leading_screenshot in any::<bool>(),
    ) {
        let target_rec = make_member_record(&target, RoleId::Builder, &["main"]);
        let sender = member("reviewer-1");

        // 1. Addressed `@target` post with a mid-body or trailing `[fyi]` / `[no-wake]` /
        //    `[info]` / `[status]` footnote MUST remain non-informational and MUST wake `target`.
        let sep = if blank_line_before_footnote { "\n\n" } else { "\n" };
        let mut addressed_text = format!("@{target} {finding}{sep}{marker} Not blocking: minor style note.");
        if follow_with_more_prose {
            addressed_text.push_str("\nAlso add a regression test for empty input.");
        }

        let sig = parse_post_signals(&addressed_text);
        prop_assert!(
            !sig.informational,
            "addressed post with mid-body/trailing {marker} must NOT be informational: {addressed_text:?} -> {sig:?}"
        );
        prop_assert!(
            sig.addressed_members.iter().any(|m| m == &target),
            "addressed_members must retain '@{target}': {sig:?}"
        );
        let post = BoardPost::new(
            Seq(10),
            "2026-12-12T00:00:00Z".to_owned(),
            ChannelName::main(),
            sender.clone(),
            addressed_text.clone(),
        );
        prop_assert!(
            should_wake_member(&target_rec, &post, Seq::ZERO, true),
            "addressed member '@{target}' MUST wake on post with trailing/mid-body {marker}: {addressed_text:?}"
        );

        // 2. Leading `[fyi]` / `[no-wake]` / `[info]` / `[status]` (even after a Screenshot line)
        //    MUST remain `informational == true` and MUST NOT wake `target`.
        let leading_text = if leading_screenshot {
            format!("Screenshot: /tmp/preview.png | Preview\n{marker} @{target} status update only.")
        } else {
            format!("{marker} @{target} status update only.")
        };
        let leading_sig = parse_post_signals(&leading_text);
        prop_assert!(
            leading_sig.informational,
            "leading {marker} post must remain informational: {leading_text:?} -> {leading_sig:?}"
        );
        let leading_post = BoardPost::new(
            Seq(11),
            "2026-12-12T00:00:00Z".to_owned(),
            ChannelName::main(),
            sender,
            leading_text,
        );
        prop_assert!(
            !should_wake_member(&target_rec, &leading_post, Seq::ZERO, true),
            "leading {marker} post must NOT wake '@{target}'"
        );
    }
}

#[tokio::test]
async fn inv_wake_1_live_broker_wakes_on_addressed_post_with_trailing_fyi_footnote() {
    let tmp = TempDir::new().expect("tempdir");
    let (broker, _token) = SwarmBroker::open_in_memory_with_models_config(
        tmp.path().to_path_buf(),
        tmp.path().join("run"),
        ModelsConfig::default(),
    )
    .expect("open broker");
    let broker = Arc::new(broker);
    let coord = MemberName::coordinator();

    broker
        .add_worker(
            &coord,
            AddWorkerParams {
                name: "builder-t1".to_owned(),
                role: RoleId::Builder,
                brief: "Implement T1".to_owned(),
                model: None,
                workspace: WorkspaceMode::Inherit,
                channels: vec!["t1".to_owned()],
                fork: None,
                owned_paths: Vec::new(),
            },
        )
        .expect("add builder-t1");
    broker
        .add_worker(
            &coord,
            AddWorkerParams {
                name: "builder-t2".to_owned(),
                role: RoleId::Builder,
                brief: "Implement T2".to_owned(),
                model: None,
                workspace: WorkspaceMode::Inherit,
                channels: vec!["t2".to_owned()],
                fork: None,
                owned_paths: Vec::new(),
            },
        )
        .expect("add builder-t2");
    broker
        .add_worker(
            &coord,
            AddWorkerParams {
                name: "reviewer-t1".to_owned(),
                role: RoleId::Reviewer,
                brief: "Review T1".to_owned(),
                model: None,
                workspace: WorkspaceMode::Inherit,
                channels: vec!["t1".to_owned()],
                fork: None,
                owned_paths: Vec::new(),
            },
        )
        .expect("add reviewer-t1");

    let b1 = member("builder-t1");
    let b2 = member("builder-t2");
    let rev = member("reviewer-t1");

    // 1. Leading `[fyi]` post must NOT wake `builder-t1`.
    let before_fyi = broker.latest_seq().expect("latest_seq");
    broker
        .post_message(
            &rev,
            Some("t1"),
            "[fyi] @builder-t1 reviewing your diff now, no action needed yet.",
        )
        .expect("post leading fyi");
    let no_wake = broker
        .swarm_wait(&b1, before_fyi, true, Some(Duration::from_millis(60)))
        .await
        .expect("swarm_wait leading fyi");
    assert!(
        no_wake.is_empty(),
        "leading [fyi] must not wake @builder-t1, got {no_wake:?}"
    );

    // 2. Addressed `@builder-t1` blocking review post with trailing `[fyi]` footnote MUST wake
    //    parked `builder-t1` in `< 500ms` (reproduces Batch a76a7d6f silent stall).
    let cursor = broker.latest_seq().expect("latest_seq");
    let barrier = Arc::new(Barrier::new(2));
    let wait_broker = Arc::clone(&broker);
    let wait_b1 = b1.clone();
    let wait_barrier = Arc::clone(&barrier);
    let waiter = tokio::spawn(async move {
        wait_barrier.wait().await;
        wait_broker
            .swarm_wait(&wait_b1, cursor, true, Some(Duration::from_secs(2)))
            .await
    });

    tokio::time::timeout(Duration::from_secs(5), barrier.wait())
        .await
        .expect("barrier sync");
    wait_until_member_waiting(&broker, &b1, Duration::from_secs(2)).await;

    let started = Instant::now();
    let review_post = broker
        .post_message(
            &rev,
            Some("t1"),
            "@builder-t1 Blocking finding: handle empty channel cleanly in foo.rs.\n\n[fyi] Not blocking: consider renaming helper later.",
        )
        .expect("post blocking review with trailing fyi");
    assert!(
        !review_post.signals.informational,
        "addressed post with trailing [fyi] footnote must have informational == false"
    );

    let woken = tokio::time::timeout(Duration::from_millis(500), waiter)
        .await
        .expect("addressed @builder-t1 with trailing [fyi] MUST wake within 500ms")
        .expect("waiter task join")
        .expect("swarm_wait ok");
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "wake latency exceeded 500ms: {:?}",
        started.elapsed()
    );
    assert!(
        woken.iter().any(|p| p.seq == review_post.seq),
        "expected review post #{} to wake @builder-t1, got {woken:?}",
        review_post.seq
    );

    // Sibling `builder-t2` must NOT wake on `@builder-t1`'s post.
    let b2_wake = broker
        .swarm_wait(&b2, cursor, true, Some(Duration::from_millis(40)))
        .await
        .expect("b2 swarm_wait");
    assert!(
        b2_wake.is_empty(),
        "unaddressed sibling @builder-t2 must not wake, got {b2_wake:?}"
    );
}

// =========================================================================
// INV-WAKE-2: Auto-Wake `@coordinator` on `approve_invariants` & Ticket Merge
// =========================================================================

#[tokio::test]
async fn inv_wake_2_approve_invariants_auto_wakes_coordinator_under_500ms() {
    let tmp = TempDir::new().expect("tempdir");
    let (broker, _token) = SwarmBroker::open_in_memory_with_models_config(
        tmp.path().to_path_buf(),
        tmp.path().join("run"),
        ModelsConfig::default(),
    )
    .expect("open broker");
    broker
        .set_workflow_mode(WorkflowMode::Standard)
        .expect("mode");
    broker.set_proof_tier(ProofTier::Standard).expect("tier");
    let broker = Arc::new(broker);
    let coord = MemberName::coordinator();

    broker
        .add_worker(
            &coord,
            AddWorkerParams {
                name: "spec-t1".to_owned(),
                role: RoleId::SpecAuthor,
                brief: "Author T1 spec".to_owned(),
                model: None,
                workspace: WorkspaceMode::Inherit,
                channels: vec!["t1".to_owned()],
                fork: None,
                owned_paths: Vec::new(),
            },
        )
        .expect("add spec-t1");
    broker
        .add_worker(
            &coord,
            AddWorkerParams {
                name: "rev-t1".to_owned(),
                role: RoleId::Reviewer,
                brief: "Review T1 spec".to_owned(),
                model: None,
                workspace: WorkspaceMode::Inherit,
                channels: vec!["t1".to_owned()],
                fork: None,
                owned_paths: Vec::new(),
            },
        )
        .expect("add rev-t1");

    let author = member("spec-t1");
    let rev = member("rev-t1");
    let coord_rec = make_member_record("coordinator", RoleId::Coordinator, &["main"]);

    // Case A: Autonomous reviewer approval via `approve_invariants_as_member`.
    broker
        .submit_pdd_spec(
            &author,
            "wake-spec-1".to_owned(),
            vec!["INV-1: auto wake coordinator".to_owned()],
            vec!["tests/wake_1.rs".to_owned()],
            Some(ProofTier::Standard),
            Some("cargo test --test wake_1".to_owned()),
            None,
        )
        .expect("submit wake-spec-1");

    let cursor_a = broker.latest_seq().expect("latest_seq");
    let barrier_a = Arc::new(Barrier::new(2));
    let wait_broker_a = Arc::clone(&broker);
    let wait_barrier_a = Arc::clone(&barrier_a);
    let waiter_a = tokio::spawn(async move {
        wait_barrier_a.wait().await;
        wait_broker_a
            .swarm_wait(
                &MemberName::coordinator(),
                cursor_a,
                true,
                Some(Duration::from_secs(2)),
            )
            .await
    });

    tokio::time::timeout(Duration::from_secs(5), barrier_a.wait())
        .await
        .expect("barrier_a sync");
    wait_until_member_waiting(&broker, &coord, Duration::from_secs(2)).await;

    let started_a = Instant::now();
    broker
        .approve_invariants_as_member(&rev, "wake-spec-1")
        .expect("approve_invariants_as_member");

    let woke_a = tokio::time::timeout(Duration::from_millis(500), waiter_a)
        .await
        .expect("approve_invariants_as_member MUST auto-wake @coordinator within 500ms")
        .expect("waiter_a join")
        .expect("swarm_wait ok");
    let latency_a = started_a.elapsed();
    assert!(
        latency_a < Duration::from_millis(500),
        "coordinator wake latency on approve_invariants_as_member was {latency_a:?} (>= 500ms)"
    );
    assert!(
        woke_a.iter().any(|p| {
            !p.signals.informational
                && coord_rec.is_addressed_by(p)
                && p.text.contains("wake-spec-1")
        }),
        "expected non-informational @coordinator wake post mentioning 'wake-spec-1', got {woke_a:?}"
    );

    // Case B: Interactive owner approval via `approve_invariants`.
    broker
        .submit_pdd_spec(
            &author,
            "wake-spec-2".to_owned(),
            vec!["INV-2: interactive approval auto wakes coordinator".to_owned()],
            vec!["tests/wake_2.rs".to_owned()],
            Some(ProofTier::Standard),
            Some("cargo test --test wake_2".to_owned()),
            None,
        )
        .expect("submit wake-spec-2");

    let cursor_b = broker.latest_seq().expect("latest_seq");
    let barrier_b = Arc::new(Barrier::new(2));
    let wait_broker_b = Arc::clone(&broker);
    let wait_barrier_b = Arc::clone(&barrier_b);
    let waiter_b = tokio::spawn(async move {
        wait_barrier_b.wait().await;
        wait_broker_b
            .swarm_wait(
                &MemberName::coordinator(),
                cursor_b,
                true,
                Some(Duration::from_secs(2)),
            )
            .await
    });

    tokio::time::timeout(Duration::from_secs(5), barrier_b.wait())
        .await
        .expect("barrier_b sync");
    wait_until_member_waiting(&broker, &coord, Duration::from_secs(2)).await;

    let started_b = Instant::now();
    broker
        .approve_invariants("wake-spec-2", SignOffMode::Interactive, "owner".to_owned())
        .expect("approve_invariants interactive");

    let woke_b = tokio::time::timeout(Duration::from_millis(500), waiter_b)
        .await
        .expect("approve_invariants (interactive) MUST auto-wake @coordinator within 500ms")
        .expect("waiter_b join")
        .expect("swarm_wait ok");
    let latency_b = started_b.elapsed();
    assert!(
        latency_b < Duration::from_millis(500),
        "coordinator wake latency on interactive approve_invariants was {latency_b:?} (>= 500ms)"
    );
    assert!(
        woke_b.iter().any(|p| {
            !p.signals.informational
                && coord_rec.is_addressed_by(p)
                && p.text.contains("wake-spec-2")
        }),
        "expected non-informational @coordinator wake post mentioning 'wake-spec-2', got {woke_b:?}"
    );
}

#[tokio::test]
async fn inv_wake_2_batch_ticket_merge_auto_wakes_coordinator_under_500ms_without_spam() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    let run_dir = tmp.path().join("run");
    init_cross_platform_git_repo(&repo);

    let (broker, _token) = SwarmBroker::open_in_memory_with_models_config(
        repo.clone(),
        run_dir,
        ModelsConfig::default(),
    )
    .expect("open broker");
    broker
        .set_workflow_mode(WorkflowMode::Standard)
        .expect("mode");
    broker.set_proof_tier(ProofTier::Fast).expect("tier");
    broker
        .set_tickets(&[
            Ticket::new("t1", "Ticket One", WorkflowMode::Standard, Vec::new()),
            Ticket::new(
                "t2",
                "Ticket Two",
                WorkflowMode::Standard,
                vec!["t1".to_owned()],
            ),
        ])
        .expect("set tickets");

    let coord = MemberName::coordinator();
    for (name_s, role, ws, ch, ticket) in [
        ("b1", RoleId::Builder, WorkspaceMode::Share, "t1", "t1"),
        ("r1", RoleId::Reviewer, WorkspaceMode::Inherit, "t1", "t1"),
        ("b2", RoleId::Builder, WorkspaceMode::Share, "t2", "t2"),
        ("r2", RoleId::Reviewer, WorkspaceMode::Inherit, "t2", "t2"),
    ] {
        broker
            .add_worker_on_ticket(
                &coord,
                AddWorkerParams {
                    name: name_s.to_owned(),
                    role,
                    brief: format!("Work on {ticket}"),
                    model: None,
                    workspace: ws,
                    channels: vec![ch.to_owned()],
                    fork: None,
                    owned_paths: Vec::new(),
                },
                Some(ticket),
            )
            .expect("add worker on ticket");
    }

    // Commit one disjoint file in each builder's worktree.
    for (builder_name, file_name, content) in [("b1", "t1.txt", "one\n"), ("b2", "t2.txt", "two\n")]
    {
        let wt = broker
            .member_workspace_path(&member(builder_name))
            .expect("worktree path");
        fs::write(wt.join(file_name), content).expect("write file");
        git(&wt, &["add", "."]);
        git(&wt, &["commit", "-q", "-m", file_name]);
    }

    let broker = Arc::new(broker);
    let coord_rec = make_member_record("coordinator", RoleId::Coordinator, &["main"]);

    // Approve b2 first: t2 depends on t1, so nothing merges yet.
    let (_, rep_wait) = broker
        .record_signoff_and_merge(
            &member("r2"),
            Some(&member("b2")),
            false,
            true,
            "t2 ready",
            "",
            Vec::new(),
        )
        .expect("approve b2");
    assert!(
        rep_wait
            .expect("merge report")
            .builders
            .iter()
            .any(|b| b.builder.as_str() == "b2" && b.status == "waiting"),
        "b2 must wait on t1 before merging"
    );

    // Park @coordinator on swarm_wait before approving b1 (which merges t1 AND unblocks+merges t2).
    let cursor = broker.latest_seq().expect("latest_seq");
    let barrier = Arc::new(Barrier::new(2));
    let wait_broker = Arc::clone(&broker);
    let wait_barrier = Arc::clone(&barrier);
    let waiter = tokio::spawn(async move {
        wait_barrier.wait().await;
        wait_broker
            .swarm_wait(
                &MemberName::coordinator(),
                cursor,
                true,
                Some(Duration::from_secs(15)),
            )
            .await
    });

    tokio::time::timeout(Duration::from_secs(5), barrier.wait())
        .await
        .expect("barrier sync");
    wait_until_member_waiting(&broker, &coord, Duration::from_secs(2)).await;

    let (_, rep_merged) = broker
        .record_signoff_and_merge(
            &member("r1"),
            Some(&member("b1")),
            false,
            true,
            "t1 ready",
            "",
            Vec::new(),
        )
        .expect("approve b1 and merge");
    let started = Instant::now();
    let report = rep_merged.expect("merge report after b1 approval");
    assert!(
        report.builders.iter().all(|b| b.status == "merged"),
        "both b1 and b2 must merge cleanly: {report:?}"
    );

    let woke = tokio::time::timeout(Duration::from_millis(500), waiter)
        .await
        .expect("ticket merge MUST auto-wake @coordinator within 500ms")
        .expect("waiter join")
        .expect("swarm_wait ok");
    let latency = started.elapsed();
    assert!(
        latency < Duration::from_millis(500),
        "coordinator wake latency on ticket merge was {latency:?} (>= 500ms)"
    );

    let post_merge_posts = broker
        .read_board(&coord, cursor, Some("*"), 50)
        .expect("read board after merge");
    let coord_wakes: Vec<&BoardPost> = post_merge_posts
        .iter()
        .filter(|p| !p.signals.informational && coord_rec.is_addressed_by(p))
        .collect();
    assert!(
        !coord_wakes.is_empty() && woke.iter().any(|p| coord_rec.is_addressed_by(p)),
        "merge completion must emit waking @coordinator post(s); woke={woke:?}, posts={post_merge_posts:?}"
    );
    assert!(
        coord_wakes
            .iter()
            .any(|p| p.text.contains("t1") || p.text.contains("b1")),
        "coordinator wake post(s) must cover merged ticket t1/b1: {coord_wakes:?}"
    );
    assert!(
        coord_wakes
            .iter()
            .any(|p| p.text.contains("t2") || p.text.contains("b2")),
        "coordinator wake post(s) must cover merged ticket t2/b2: {coord_wakes:?}"
    );

    // No-spam invariant: calling `merge_ready()` again with nothing new to merge emits 0 extra posts.
    let seq_after_merge = broker.latest_seq().expect("seq after merge");
    let noop = broker.merge_ready().expect("second merge_ready");
    assert!(noop.stopped.is_none());
    assert_eq!(
        broker.latest_seq().expect("seq after noop merge_ready"),
        seq_after_merge,
        "repeated no-op merge_ready() must not spam extra coordinator wake posts"
    );
}

// =========================================================================
// INV-WAKE-3: `handle_post_message` Piggybacks Unread Posts & Cuts Race Ping-Pong
// =========================================================================

#[tokio::test]
async fn inv_wake_3_post_message_piggybacks_unread_channel_and_mention_posts() {
    let tmp = TempDir::new().expect("tempdir");
    let (broker, coord_token) = SwarmBroker::open_in_memory_with_models_config(
        tmp.path().to_path_buf(),
        tmp.path().join("run"),
        ModelsConfig::default(),
    )
    .expect("open broker");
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
    let client = reqwest::Client::new();

    for (name_s, role, ch) in [
        ("worker-a", "spec-author", "t1"),
        ("worker-b", "reviewer", "t1"),
        ("worker-c", "spec-author", "t2"),
    ] {
        let add = mcp_call(
            &client,
            &mcp_url,
            &coord_token,
            "swarm",
            json!({
                "action": "add",
                "name": name_s,
                "role": role,
                "channels": [ch],
                "brief": format!("Work on {ch}"),
            }),
        )
        .await;
        assert_eq!(add["result"]["isError"], false, "add {name_s}: {add}");
    }

    let tok_a = member_token(&broker, "worker-a");
    let tok_b = member_token(&broker, "worker-b");
    let tok_c = member_token(&broker, "worker-c");

    // Sync everyone's `last_read_seq` past the initial briefs.
    for tok in [&tok_a, &tok_b, &tok_c] {
        let rb = mcp_call(&client, &mcp_url, tok, "read_board", json!({"since": 0})).await;
        assert_eq!(rb["result"]["isError"], false);
    }

    // 1. Unrelated post on `t2` must NOT leak into `worker-b`'s `t1` piggyback.
    let c_post = mcp_call(
        &client,
        &mcp_url,
        &tok_c,
        "post_message",
        json!({"channel": "t2", "text": "Unrelated chatter on channel t2"}),
    )
    .await;
    assert_eq!(c_post["result"]["isError"], false);
    let c_seq = c_post["result"]["structuredContent"]["seq"]
        .as_u64()
        .expect("c_seq");

    // 2. `worker-a` posts both a direct `@worker-b` mention and a sibling update on `t1`
    //    while `worker-b` is mid-turn (has not called `read_board` yet).
    let a_mention = mcp_call(
        &client,
        &mcp_url,
        &tok_a,
        "post_message",
        json!({"channel": "t1", "text": "@worker-b Please use struct Foo instead of Bar"}),
    )
    .await;
    assert_eq!(a_mention["result"]["isError"], false);
    let a_mention_seq = a_mention["result"]["structuredContent"]["seq"]
        .as_u64()
        .expect("a_mention_seq");

    let a_sibling = mcp_call(
        &client,
        &mcp_url,
        &tok_a,
        "post_message",
        json!({"channel": "t1", "text": "Schema v2 committed on t1"}),
    )
    .await;
    assert_eq!(a_sibling["result"]["isError"], false);
    let a_sibling_seq = a_sibling["result"]["structuredContent"]["seq"]
        .as_u64()
        .expect("a_sibling_seq");

    // 3. `worker-b` posts on `t1` without reading first -> MUST receive crossed posts piggybacked!
    let b_post = mcp_call(
        &client,
        &mcp_url,
        &tok_b,
        "post_message",
        json!({"channel": "t1", "text": "@worker-a Starting review assuming Bar"}),
    )
    .await;
    assert_eq!(b_post["result"]["isError"], false, "b_post: {b_post}");

    // Backwards-compatible BoardPost fields must stay intact at top-level of structuredContent.
    let sc = &b_post["result"]["structuredContent"];
    let b_seq = sc["seq"].as_u64().expect("b_post top-level seq");
    assert_eq!(sc["channel"].as_str(), Some("t1"));
    assert_eq!(sc["sender"].as_str(), Some("worker-b"));
    assert!(sc["text"].is_string());

    let unread = extract_piggybacked_unread(&b_post);
    assert!(
        unread.contains_key(&a_mention_seq),
        "expected crossed mention #{a_mention_seq} in piggybacked unread_in_channel/unread_mentions, got {b_post}"
    );
    assert!(
        unread.contains_key(&a_sibling_seq),
        "expected crossed same-channel post #{a_sibling_seq} in piggybacked unread_in_channel/unread_mentions, got {b_post}"
    );
    assert!(
        !unread.contains_key(&b_seq),
        "actor's own just-posted #{b_seq} must never be piggybacked as unread: {b_post}"
    );
    assert!(
        !unread.contains_key(&c_seq),
        "unrelated channel t2 post #{c_seq} must NOT leak into t1 piggyback: {b_post}"
    );

    // Check concise entry fidelity (sender + text present on the crossed mention).
    let mention_entry = &unread[&a_mention_seq];
    assert_eq!(
        mention_entry.get("sender").and_then(Value::as_str),
        Some("worker-a"),
        "piggybacked entry must identify sender: {mention_entry}"
    );
    assert!(
        mention_entry.to_string().contains("struct Foo"),
        "piggybacked entry must carry concise message content: {mention_entry}"
    );

    // 4. Subsequent post by `worker-b` with no new peer posts must NOT re-deliver already-seen
    //    `a_mention_seq` or `a_sibling_seq`.
    let b_followup = mcp_call(
        &client,
        &mcp_url,
        &tok_b,
        "post_message",
        json!({"channel": "t1", "text": "@worker-a Saw your note; switching to Foo now."}),
    )
    .await;
    assert_eq!(b_followup["result"]["isError"], false);
    let unread_followup = extract_piggybacked_unread(&b_followup);
    assert!(
        !unread_followup.contains_key(&a_mention_seq)
            && !unread_followup.contains_key(&a_sibling_seq),
        "already-piggybacked posts must not repeat on follow-up post_message: {b_followup}"
    );

    // 5. Cross-channel mention safety: a `@worker-b` mention on `main` while `worker-b` posts on
    //    `t1` must either be piggybacked in `unread_mentions` OR remain deliverable by `swarm_wait`
    //    (never silently swallowed by advancing `last_read_seq` past it).
    let seq_before_main_ping = broker.latest_seq().expect("seq before main ping");
    let main_ping = mcp_call(
        &client,
        &mcp_url,
        &tok_c,
        "post_message",
        json!({"channel": "main", "text": "@worker-b Cross-channel urgent check"}),
    )
    .await;
    let main_ping_seq = main_ping["result"]["structuredContent"]["seq"]
        .as_u64()
        .expect("main_ping_seq");
    let b_t1_post = mcp_call(
        &client,
        &mcp_url,
        &tok_b,
        "post_message",
        json!({"channel": "t1", "text": "Continuing on t1"}),
    )
    .await;
    let piggybacked_main = extract_piggybacked_unread(&b_t1_post).contains_key(&main_ping_seq);
    if !piggybacked_main {
        let member_rec = broker
            .list_members()
            .expect("list members")
            .into_iter()
            .find(|m| m.name.as_str() == "worker-b")
            .expect("worker-b");
        assert!(
            member_rec.last_read_seq.as_u64() < main_ping_seq,
            "if cross-channel mention #{main_ping_seq} was not piggybacked, last_read_seq ({}) must NOT advance past it",
            member_rec.last_read_seq
        );
        let still_wakes = broker
            .swarm_wait(
                &member("worker-b"),
                seq_before_main_ping,
                true,
                Some(Duration::from_millis(100)),
            )
            .await
            .expect("swarm_wait cross-channel mention");
        assert!(
            still_wakes.iter().any(|p| p.seq.as_u64() == main_ping_seq),
            "cross-channel mention #{main_ping_seq} must not be lost"
        );
    }

    server.abort();
}

#[tokio::test]
async fn inv_wake_3_simulated_two_worker_race_reduces_ping_pong_turns_by_at_least_60_pct() {
    let tmp = TempDir::new().expect("tempdir");
    let (broker, coord_token) = SwarmBroker::open_in_memory_with_models_config(
        tmp.path().to_path_buf(),
        tmp.path().join("run"),
        ModelsConfig::default(),
    )
    .expect("open broker");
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
    let client = reqwest::Client::new();

    for (name_s, role) in [("race-a", "spec-author"), ("race-b", "reviewer")] {
        let add = mcp_call(
            &client,
            &mcp_url,
            &coord_token,
            "swarm",
            json!({
                "action": "add",
                "name": name_s,
                "role": role,
                "channels": ["t1"],
                "brief": "Collaborate on t1",
            }),
        )
        .await;
        assert_eq!(add["result"]["isError"], false);
    }

    let tok_a = member_token(&broker, "race-a");
    let tok_b = member_token(&broker, "race-b");

    // Simulate 5 concurrent 2-worker crossed-message race rounds on `t1`.
    // In each round, both workers read the board at the same cursor (synchronized via Barrier),
    // then race to post conflicting proposals.
    // - Blind baseline (no piggyback): the second poster ends its turn blind to the crossed post,
    //   requiring 3 extra ping-pong wake turns to reconcile (A wakes on B's conflict -> posts
    //   correction -> B wakes and adopts -> A wakes on confirmation).
    // - With piggyback: the second poster immediately receives the first poster's crossed message
    //   in its `post_message` response and reconciles in-turn (0 extra ping-pong turns).
    let rounds = 5usize;
    let baseline_ping_pong_turns = rounds * 3;
    let mut piggyback_ping_pong_turns = 0usize;

    for round in 0..rounds {
        // Sync both workers' cursors before the concurrent race starts.
        for tok in [&tok_a, &tok_b] {
            let rb = mcp_call(&client, &mcp_url, tok, "read_board", json!({"since": 0})).await;
            assert_eq!(rb["result"]["isError"], false);
        }

        let start_barrier = Arc::new(Barrier::new(2));
        let (first_done_tx, first_done_rx) = tokio::sync::oneshot::channel::<u64>();

        let (first_tok, second_tok, first_name, second_name) = if round % 2 == 0 {
            (tok_a.clone(), tok_b.clone(), "race-a", "race-b")
        } else {
            (tok_b.clone(), tok_a.clone(), "race-b", "race-a")
        };

        let c1 = client.clone();
        let u1 = mcp_url.clone();
        let b1 = Arc::clone(&start_barrier);
        let first_task = tokio::spawn(async move {
            b1.wait().await;
            let resp = mcp_call(
                &c1,
                &u1,
                &first_tok,
                "post_message",
                json!({
                    "channel": "t1",
                    "text": format!("@{second_name} Round {round}: adopting protocol-alpha")
                }),
            )
            .await;
            let seq = resp["result"]["structuredContent"]["seq"]
                .as_u64()
                .expect("first poster seq");
            let _ = first_done_tx.send(seq);
            seq
        });

        let c2 = client.clone();
        let u2 = mcp_url.clone();
        let b2 = Arc::clone(&start_barrier);
        let second_task = tokio::spawn(async move {
            b2.wait().await;
            // Deterministic crossing: second worker posts immediately after first worker commits,
            // before second worker ever calls `read_board`.
            let first_seq = first_done_rx.await.expect("first poster seq");
            let resp = mcp_call(
                &c2,
                &u2,
                &second_tok,
                "post_message",
                json!({
                    "channel": "t1",
                    "text": format!("@{first_name} Round {round}: starting protocol-beta")
                }),
            )
            .await;
            let unread = extract_piggybacked_unread(&resp);
            let saw_crossed = unread.contains_key(&first_seq);
            if saw_crossed {
                // Reconcile immediately inside the SAME turn (0 extra ping-pong wake turns).
                let _ = mcp_call(
                    &c2,
                    &u2,
                    &second_tok,
                    "post_message",
                    json!({
                        "channel": "t1",
                        "text": format!("@{first_name} Reconciled in-turn per #{first_seq}: adopting protocol-alpha")
                    }),
                )
                .await;
                (true, 0usize)
            } else {
                // Blind fallback requires the full 3-turn ping-pong recovery.
                (false, 3usize)
            }
        });

        let (first_res, second_res) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(first_task, second_task)
        })
        .await
        .expect("2-worker race round must complete within 5s");

        let _first_seq = first_res.expect("first task join");
        let (saw_crossed, extra_turns) = second_res.expect("second task join");
        assert!(
            saw_crossed,
            "round {round}: second poster must receive crossed peer post via post_message piggyback"
        );
        piggyback_ping_pong_turns += extra_turns;
    }

    let reduction_pct = (baseline_ping_pong_turns.saturating_sub(piggyback_ping_pong_turns) * 100)
        / baseline_ping_pong_turns;
    assert!(
        reduction_pct >= 60,
        "expected >= 60% reduction in crossed-message ping-pong turns, got {reduction_pct}% (baseline={baseline_ping_pong_turns}, piggyback={piggyback_ping_pong_turns})"
    );

    server.abort();
}

// =========================================================================
// INV-WAKE-4: Escalation Channel Hold + Locked-Spec Contradiction Routing
// =========================================================================

#[derive(Default)]
struct EscalationHoldExecutor {
    turns: Mutex<HashMap<String, usize>>,
    messages: Mutex<HashMap<String, Vec<String>>>,
    member_notifiers: Mutex<HashMap<String, Arc<Notify>>>,
    advisor_entered: Arc<Notify>,
    advisor_release: Arc<Notify>,
    hold_advisor: std::sync::atomic::AtomicBool,
    advisor_entries: AtomicUsize,
}

impl EscalationHoldExecutor {
    fn new() -> Self {
        Self {
            turns: Mutex::new(HashMap::new()),
            messages: Mutex::new(HashMap::new()),
            member_notifiers: Mutex::new(HashMap::new()),
            advisor_entered: Arc::new(Notify::new()),
            advisor_release: Arc::new(Notify::new()),
            hold_advisor: std::sync::atomic::AtomicBool::new(true),
            advisor_entries: AtomicUsize::new(0),
        }
    }

    fn turns_for(&self, member_name: &str) -> usize {
        self.turns
            .lock()
            .expect("turns lock")
            .get(member_name)
            .copied()
            .unwrap_or(0)
    }

    fn saw_message(&self, member_name: &str, needle: &str) -> bool {
        self.messages
            .lock()
            .expect("messages lock")
            .get(member_name)
            .is_some_and(|msgs| msgs.iter().any(|m| m.contains(needle)))
    }

    fn notifier_for(&self, member_name: &str) -> Arc<Notify> {
        let mut map = self.member_notifiers.lock().expect("notifiers lock");
        Arc::clone(
            map.entry(member_name.to_owned())
                .or_insert_with(|| Arc::new(Notify::new())),
        )
    }

    async fn wait_for_turns(&self, member_name: &str, target_turns: usize, timeout: Duration) {
        let notify = self.notifier_for(member_name);
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = notify.notified();
            if self.turns_for(member_name) >= target_turns {
                return;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for @{member_name} to reach {target_turns} turns (currently {})",
                self.turns_for(member_name)
            );
            let _ = tokio::time::timeout(remaining, notified).await;
        }
    }

    async fn wait_for_message(&self, member_name: &str, needle: &str, timeout: Duration) {
        let notify = self.notifier_for(member_name);
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = notify.notified();
            if self.saw_message(member_name, needle) {
                return;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for @{member_name} to receive message containing '{needle}'"
            );
            let _ = tokio::time::timeout(remaining, notified).await;
        }
    }

    async fn wait_for_advisor_entry(&self, target_entries: usize, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.advisor_entered.notified();
            if self.advisor_entries.load(Ordering::SeqCst) >= target_entries {
                return;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for Advisor triage entry #{target_entries}"
            );
            let _ = tokio::time::timeout(remaining, notified).await;
        }
    }

    fn release_advisor_once(&self) {
        self.advisor_release.notify_one();
    }

    fn release_all_advisor(&self) {
        self.hold_advisor.store(false, Ordering::SeqCst);
        self.advisor_release.notify_waiters();
    }
}

impl TurnExecutor for EscalationHoldExecutor {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        Box::pin(async move {
            let name = req.member.as_str().to_owned();
            if name == "advisor" {
                self.advisor_entries.fetch_add(1, Ordering::SeqCst);
                self.advisor_entered.notify_waiters();
                if self.hold_advisor.load(Ordering::SeqCst) {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(10),
                        self.advisor_release.notified(),
                    )
                    .await;
                }
                return Ok(TurnOutcome {
                    session_id: Some("advisor-sess".to_owned()),
                    final_text: "triage complete".to_owned(),
                    quota_exhausted: false,
                });
            }

            {
                let mut counts = self.turns.lock().expect("turns lock");
                *counts.entry(name.clone()).or_insert(0) += 1;
            }
            {
                let mut msgs = self.messages.lock().expect("messages lock");
                msgs.entry(name.clone())
                    .or_default()
                    .push(req.user_message.clone());
            }
            self.notifier_for(&name).notify_waiters();

            Ok(TurnOutcome {
                session_id: Some(format!("sess-{name}")),
                final_text: "ok".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

struct EscalationHoldHarness {
    _tmp: TempDir,
    hub: Arc<SwarmHub<EscalationHoldExecutor>>,
    executor: Arc<EscalationHoldExecutor>,
    base_url: String,
    client: reqwest::Client,
    server: tokio::task::JoinHandle<()>,
    repo_id: Option<String>,
}

impl Drop for EscalationHoldHarness {
    fn drop(&mut self) {
        self.executor.release_all_advisor();
        if let Some(repo_id) = &self.repo_id {
            let _ = self.hub.stop_active_swarm(repo_id);
        }
        self.server.abort();
    }
}

impl EscalationHoldHarness {
    async fn start() -> (Self, String, String, String, Arc<SwarmBroker>) {
        let tmp = TempDir::new().expect("tempdir");
        let hub_home = tmp.path().join("hub-home");
        let repo_dir = tmp.path().join("repo-hold");
        init_cross_platform_git_repo(&repo_dir);
        save_global_models_config(&hub_home, &ModelsConfig::default())
            .expect("save default models config");

        let executor = Arc::new(EscalationHoldExecutor::new());
        let hub = Arc::new(SwarmHub::open(hub_home, Arc::clone(&executor)).expect("open SwarmHub"));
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

        let client = reqwest::Client::new();
        let resp = client
            .post(format!("{base_url}/api/repos"))
            .json(&json!({ "path": repo_dir }))
            .send()
            .await
            .expect("POST /api/repos");
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let repo_val: Value = resp.json().await.expect("repo json");
        let repo_id = repo_val["id"].as_str().expect("repo id").to_owned();

        let brief = hub
            .create_brief_proposal(
                &repo_id,
                "Escalation Hold Test",
                "Verify channel hold while escalation is open",
                &[],
                ProofTier::Standard,
            )
            .expect("create brief");
        let rec = hub
            .launch_brief(&repo_id, &brief.id, None, None, None)
            .expect("launch brief");

        executor
            .wait_for_turns("coordinator", 1, Duration::from_secs(5))
            .await;
        let active = hub.active_swarm(&repo_id).expect("active swarm");
        let broker = Arc::clone(&active.broker);
        wait_until_member_waiting(&broker, &MemberName::coordinator(), Duration::from_secs(5))
            .await;
        let coord_token = member_token(&broker, "coordinator");

        let harness = Self {
            _tmp: tmp,
            hub,
            executor,
            base_url,
            client,
            server,
            repo_id: Some(repo_id.clone()),
        };
        (harness, repo_id, rec.run_id, coord_token, broker)
    }

    async fn fetch_open_escalation_id(&self, repo_id: &str, summary_substr: &str) -> String {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let resp = self
                .client
                .get(format!("{}/api/repos/{repo_id}/state", self.base_url))
                .send()
                .await
                .expect("GET repo state");
            assert_eq!(resp.status(), reqwest::StatusCode::OK);
            let body: Value = resp.json().await.expect("state json");
            if let Some(id) = body["escalations"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|e| {
                    e["coordinator_summary"]
                        .as_str()
                        .is_some_and(|s| s.contains(summary_substr))
                })
                .and_then(|e| e["id"].as_str())
            {
                return id.to_owned();
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for persisted escalation matching '{summary_substr}'"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

#[tokio::test]
async fn inv_wake_4_escalation_holds_channel_workers_until_resolved_and_resumes_cleanly() {
    let (h, repo_id, run_id, coord_token, broker) = EscalationHoldHarness::start().await;
    let mcp_url = format!("{}/runs/{repo_id}/{run_id}/mcp", h.base_url);
    let coord = MemberName::coordinator();

    // Add workers on two separate ticket channels: `t1` (will be escalated) and `t2` (unaffected).
    for (name_s, role, ch) in [
        ("worker-t1", "spec-author", "t1"),
        ("peer-t1", "reviewer", "t1"),
        ("worker-t2", "spec-author", "t2"),
    ] {
        let add = mcp_call(
            &h.client,
            &mcp_url,
            &coord_token,
            "swarm",
            json!({
                "action": "add",
                "name": name_s,
                "role": role,
                "channels": [ch],
                "brief": format!("Stand by on {ch}"),
            }),
        )
        .await;
        assert_eq!(add["result"]["isError"], false, "add {name_s}: {add}");
    }

    // Wait for all workers to complete their initial spawn turn and park cleanly.
    for w in ["worker-t1", "peer-t1", "worker-t2"] {
        h.executor
            .wait_for_turns(w, 1, Duration::from_secs(5))
            .await;
        wait_until_member_waiting(&broker, &member(w), Duration::from_secs(5)).await;
    }

    // ---- Phase 1: PendingAdvisor escalation on `t1` holds `worker-t1`, not `worker-t2` or `@coordinator` ----
    let t1_turns_before = h.executor.turns_for("worker-t1");

    let esc1 = mcp_call(
        &h.client,
        &mcp_url,
        &coord_token,
        "escalate",
        json!({
            "category": "product_ambiguity",
            "summary": "Locked spec contradiction on channel t1",
            "details": "Hold t1 workers until Advisor resolves.",
            "channel": "t1",
        }),
    )
    .await;
    assert_eq!(esc1["result"]["isError"], false, "escalate t1: {esc1}");

    // Confirm escalation is persisted and Advisor triage is actively open (held on Notify).
    let esc1_id = h
        .fetch_open_escalation_id(&repo_id, "Locked spec contradiction on channel t1")
        .await;
    h.executor
        .wait_for_advisor_entry(1, Duration::from_secs(5))
        .await;

    // While escalation on `t1` is OPEN:
    // 1. Attempt to wake `worker-t1` on paused channel `t1`.
    broker
        .post_message(
            &member("peer-t1"),
            Some("t1"),
            "@worker-t1 Please rush a -v2 spec right now!",
        )
        .expect("post to held worker-t1");
    // 2. Wake `worker-t2` on unaffected channel `t2` (posted AFTER `@worker-t1` so once `worker-t2`
    //    finishes its turn, the full supervisor debounce window has deterministically elapsed!).
    broker
        .post_message(&coord, Some("t2"), "@worker-t2 Continue t2 work now.")
        .expect("post to worker-t2");
    // 3. Wake `@coordinator` (coordinator must NEVER be held by a channel escalation).
    broker
        .post_message(
            &member("peer-t1"),
            Some("t1"),
            "@coordinator Status check while t1 escalation is open.",
        )
        .expect("post to coordinator");

    h.executor
        .wait_for_message("worker-t2", "Continue t2 work now.", Duration::from_secs(5))
        .await;
    h.executor
        .wait_for_message(
            "coordinator",
            "Status check while t1 escalation is open.",
            Duration::from_secs(5),
        )
        .await;
    wait_until_member_waiting(&broker, &coord, Duration::from_secs(5)).await;

    assert_eq!(
        h.executor.turns_for("worker-t1"),
        t1_turns_before,
        "worker-t1 on paused channel t1 MUST fire 0 new turns while PendingAdvisor escalation is open"
    );

    // Resolve escalation #1 by Advisor -> releases hold on `t1`.
    h.hub
        .resolve_escalation_by_advisor(
            &repo_id,
            &esc1_id,
            "Keep locked spec v1; coordinator will direct next step.",
            None,
        )
        .expect("resolve_escalation_by_advisor");
    h.executor.release_advisor_once();

    h.executor
        .wait_for_message(
            "coordinator",
            "Keep locked spec v1; coordinator will direct next step.",
            Duration::from_secs(5),
        )
        .await;
    wait_until_member_waiting(&broker, &coord, Duration::from_secs(5)).await;

    // Resolving the escalation MUST deliver the held mention to `worker-t1` (never drop it),
    // and subsequent posts on `t1` must also wake `worker-t1` cleanly.
    h.executor
        .wait_for_message(
            "worker-t1",
            "Please rush a -v2 spec right now!",
            Duration::from_secs(5),
        )
        .await;
    wait_until_member_waiting(&broker, &member("worker-t1"), Duration::from_secs(5)).await;

    broker
        .post_message(
            &coord,
            Some("t1"),
            "@worker-t1 Escalation resolved; continue with locked spec v1.",
        )
        .expect("post resume to worker-t1");
    h.executor
        .wait_for_message(
            "worker-t1",
            "Escalation resolved; continue with locked spec v1.",
            Duration::from_secs(5),
        )
        .await;
    wait_until_member_waiting(&broker, &member("worker-t1"), Duration::from_secs(5)).await;

    // ---- Phase 2: AwaitingUser Decision Card on `t1` holds `worker-t1`, resumes on user answer ----
    let t1_turns_phase2 = h.executor.turns_for("worker-t1");

    let esc2 = mcp_call(
        &h.client,
        &mcp_url,
        &coord_token,
        "escalate",
        json!({
            "category": "product_ambiguity",
            "summary": "Owner choice required on channel t1",
            "channel": "t1",
        }),
    )
    .await;
    assert_eq!(esc2["result"]["isError"], false, "escalate #2: {esc2}");

    let esc2_id = h
        .fetch_open_escalation_id(&repo_id, "Owner choice required on channel t1")
        .await;
    h.executor
        .wait_for_advisor_entry(2, Duration::from_secs(5))
        .await;

    // Advisor promotes escalation #2 to an AwaitingUser Decision Card (still OPEN!).
    h.hub
        .escalate_to_user(
            &repo_id,
            &esc2_id,
            "Choose t1 behavior",
            "Pick option A or B for t1.",
            &[
                EscalationOption {
                    label: "Option A".to_owned(),
                    recommended: true,
                },
                EscalationOption {
                    label: "Option B".to_owned(),
                    recommended: false,
                },
            ],
        )
        .expect("escalate_to_user");
    h.executor.release_advisor_once();

    // Post to `worker-t1` on `t1` and `worker-t2` on `t2` while AwaitingUser is open.
    broker
        .post_message(
            &member("peer-t1"),
            Some("t1"),
            "@worker-t1 Do not wait for the owner!",
        )
        .expect("post to worker-t1 during AwaitingUser");
    broker
        .post_message(&coord, Some("t2"), "@worker-t2 Second turn on t2.")
        .expect("post to worker-t2 during AwaitingUser");

    h.executor
        .wait_for_message("worker-t2", "Second turn on t2.", Duration::from_secs(5))
        .await;
    assert_eq!(
        h.executor.turns_for("worker-t1"),
        t1_turns_phase2,
        "worker-t1 on paused channel t1 MUST fire 0 new turns while AwaitingUser escalation is open"
    );

    // Owner resolves the Decision Card -> channel `t1` resumes cleanly, delivering the held
    // mention without dropping it, followed by fresh post-resolution traffic.
    h.hub
        .resolve_escalation_by_user(&repo_id, &esc2_id, None, None, None, true)
        .expect("resolve_escalation_by_user");
    h.executor
        .wait_for_message(
            "worker-t1",
            "Do not wait for the owner!",
            Duration::from_secs(5),
        )
        .await;
    wait_until_member_waiting(&broker, &member("worker-t1"), Duration::from_secs(5)).await;
    broker
        .post_message(
            &coord,
            Some("t1"),
            "@worker-t1 Owner picked Option A; proceed.",
        )
        .expect("post resume after user answer");
    h.executor
        .wait_for_message(
            "worker-t1",
            "Owner picked Option A; proceed.",
            Duration::from_secs(5),
        )
        .await;
}

#[test]
fn inv_wake_4_locked_spec_contradiction_routes_guidance_to_coordinator() {
    let mut locked = PddSpec::new(
        "opt-08-locked".to_owned(),
        ProofTier::Standard,
        member("spec-t1"),
        vec!["INV-1".to_owned()],
        vec!["tests/opt_08.rs".to_owned()],
    );
    locked
        .record_sign_off(InvariantSignOff {
            mode: SignOffMode::Autonomous,
            approver: "rev-t1".to_owned(),
            approved_at_utc: "2026-12-12T00:00:00Z".to_owned(),
        })
        .expect("sign off");
    locked
        .lock("deadbeef1234567890abcdef1234567890abcdef".to_owned())
        .expect("lock");

    // 1. Core `authorize_unlocked_spec_mutation` must reject locked-spec mutation AND route
    //    contradiction guidance explicitly to `@coordinator` (preventing orphan `-v2` specs).
    for (actor_name, role) in [
        ("spec-t1", Some(RoleId::SpecAuthor)),
        ("builder-t1", Some(RoleId::Builder)),
    ] {
        for action in ["revise_spec", "supersede_spec", "withdraw_spec"] {
            let err = authorize_unlocked_spec_mutation(&locked, &member(actor_name), role, action)
                .expect_err("locked spec must remain immutable");
            match err {
                CoreError::InvalidConfig(msg) => {
                    assert!(
                        msg.contains("deadbeef"),
                        "error must still report lock commit SHA: {msg}"
                    );
                    assert!(
                        msg.to_ascii_lowercase().contains("@coordinator"),
                        "locked-spec mutation guidance for {actor_name}/{action} must route cleanly to @coordinator, got: {msg}"
                    );
                }
                other => panic!("expected CoreError::InvalidConfig, got {other:?}"),
            }
        }
    }

    // 2. Broker-level `withdraw_pdd_spec` and in-place `submit_pdd_spec` on a locked spec must
    //    likewise stay immutable and surface `@coordinator` guidance.
    let tmp = TempDir::new().expect("tempdir");
    let repo: PathBuf = tmp.path().join("repo");
    init_cross_platform_git_repo(&repo);
    let head = git(&repo, &["rev-parse", "HEAD"]);
    let (broker, _tok) = SwarmBroker::open_in_memory_with_models_config(
        repo,
        tmp.path().join("run"),
        ModelsConfig::default(),
    )
    .expect("open broker");
    broker
        .set_workflow_mode(WorkflowMode::Standard)
        .expect("mode");
    broker.set_proof_tier(ProofTier::Fast).expect("tier");
    let coord = MemberName::coordinator();
    broker
        .add_worker(
            &coord,
            AddWorkerParams {
                name: "spec-t1".to_owned(),
                role: RoleId::SpecAuthor,
                brief: "Spec".to_owned(),
                model: None,
                workspace: WorkspaceMode::Inherit,
                channels: vec!["t1".to_owned()],
                fork: None,
                owned_paths: Vec::new(),
            },
        )
        .expect("add spec-t1");
    broker
        .add_worker(
            &coord,
            AddWorkerParams {
                name: "rev-t1".to_owned(),
                role: RoleId::Reviewer,
                brief: "Rev".to_owned(),
                model: None,
                workspace: WorkspaceMode::Inherit,
                channels: vec!["t1".to_owned()],
                fork: None,
                owned_paths: Vec::new(),
            },
        )
        .expect("add rev-t1");

    broker
        .submit_pdd_spec(
            &member("spec-t1"),
            "locked-spec-1".to_owned(),
            vec!["INV-1".to_owned()],
            vec!["tests/locked_spec_1.rs".to_owned()],
            None,
            None,
            None,
        )
        .expect("submit");
    broker
        .approve_invariants_as_member(&member("rev-t1"), "locked-spec-1")
        .expect("approve");
    broker
        .lock_pdd_spec(&coord, "locked-spec-1", Some(head))
        .expect("lock");

    let withdraw_err = broker
        .withdraw_pdd_spec(&member("spec-t1"), "locked-spec-1")
        .expect_err("locked spec cannot be withdrawn")
        .to_string();
    assert!(
        withdraw_err.to_ascii_lowercase().contains("@coordinator"),
        "broker withdraw_pdd_spec on locked spec must route guidance to @coordinator, got: {withdraw_err}"
    );
}
