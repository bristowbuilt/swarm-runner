//! PDD Layer 1 executable specification for Ticket 01 (`opt/01-hub-check-jobs`):
//! - Persistent broker-owned `CheckJobRegistry` in acyclic `src/adapters/check_jobs.rs`
//! - Async (`tokio::sync::watch`) + blocking (`Condvar`) waiter deduplication
//! - Panic/drop-safe RAII cleanup clearing `in_flight` and marking completion before waking waiters
//! - Bounded completed-job retention (`MAX_RETAINED_COMPLETED_JOBS = 128`) eviction invariants
//! - Hub HTTP proxy `/runs/{repo_id}/{run_id}/mcp` `job_id` persistence & cross-path dedup
//!   (MCP `run_check` <-> synchronous `record_signoff` / `run_checks_with_options`)
//! - Joined `CodeFailure`, joined `HEAD`-moved without double-prefixing `CoreError::InvalidConfig`,
//!   `force=true` bypass, same-actor dedup, scout & cross-builder `job_id` refusal
//! - Cold-cache concurrent `SwarmHub::resolve_run_broker` single-instance (`Arc::ptr_eq`) invariant
//! - Zero intra-layer `ModuleCycle` findings across `src/adapters/**`

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::similar_names,
    reason = "PDD specification tests assert failure diagnostics and invariants explicitly"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Barrier as StdBarrier, mpsc};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::oneshot;
use tower::ServiceExt;

use swarm_runner::adapters::broker::{AddWorkerParams, BrokerError, SwarmBroker};
use swarm_runner::adapters::check_jobs::{
    CheckJobClaim, CheckJobError, CheckJobRegistry, MAX_RETAINED_COMPLETED_JOBS,
};
use swarm_runner::adapters::config::ModelsConfig;
use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::SwarmHub;
use swarm_runner::adapters::hub_web::build_hub_router;
use swarm_runner::adapters::jigs::{CheckStatus, CheckSuiteReport};
use swarm_runner::core::check_mode::CheckMode;
use swarm_runner::core::checks::{
    BlastRadiusFootprint, BoundaryConfig, FindingKind, LayerSpec, SourceFile,
    check_intra_layer_modules,
};
use swarm_runner::core::completion::{ProofDetail, ProofKind};
use swarm_runner::core::error::CoreError;
use swarm_runner::core::types::{MemberName, RoleId, WorkspaceMode};

const BOUNDED_WAIT: Duration = Duration::from_secs(5);
const SHORT_WAIT: Duration = Duration::from_millis(40);

#[derive(Debug, Default)]
struct NoopExecutor;

impl TurnExecutor for NoopExecutor {
    fn execute_turn(&self, _req: TurnRequest) -> BoxTurnFuture<'_> {
        Box::pin(async move {
            Ok(TurnOutcome {
                session_id: Some("pdd-cj-noop".to_owned()),
                final_text: "ok".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

/// Ensures any gated jig script is released on drop even if a test panics mid-flight,
/// preventing leaked child shell processes or hanging background threads.
struct ReleaseOnDrop(PathBuf);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        let _ = fs::write(&self.0, "release\n");
    }
}

fn synthetic_report(status: CheckStatus) -> CheckSuiteReport {
    CheckSuiteReport {
        status,
        mode: CheckMode::Full,
        static_findings: Vec::new(),
        locked_spec_violations: Vec::new(),
        jig_steps: Vec::new(),
        blast_radius: BlastRadiusFootprint::default(),
    }
}

fn member(name: &str) -> MemberName {
    MemberName::parse_any(name).expect("valid member name")
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=pdd-check-jobs",
            "-c",
            "user.email=pdd@test.local",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} in {} failed: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn wait_for_condition(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    pred()
}

async fn wait_for_condition_async(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    pred()
}

fn count_lines(path: &Path) -> usize {
    fs::read_to_string(path)
        .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count())
        .unwrap_or(0)
}

struct GatedHubFixture {
    _tmp: TempDir,
    _hub: Arc<SwarmHub<NoopExecutor>>,
    router: Router,
    repo_id: String,
    run_id: String,
    broker: Arc<SwarmBroker>,
    builder1_ws: PathBuf,
    tokens: BTreeMap<String, String>,
    started_file: PathBuf,
    release_file: PathBuf,
    runs_file: PathBuf,
    _release_guard: ReleaseOnDrop,
}

impl GatedHubFixture {
    fn new(run_id: &str, jig_exit_code: i32) -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let hub_home = crate::with_saved_models(tmp.path().join("hub-home"));
        let repo_dir = tmp.path().join("repo");
        let started_file = tmp.path().join("jig.started");
        let release_file = tmp.path().join("jig.release");
        let runs_file = tmp.path().join("jig.runs");

        fs::create_dir_all(repo_dir.join(".swarm/jigs/gate")).expect("mkdir jigs");
        let jig_path = repo_dir.join(".swarm/jigs/gate/check");
        // Bounded 6s cap inside the shell script ensures no orphaned process even on hard kill.
        let script = format!(
            "#!/bin/sh\necho run >> \"{}\"\n: > \"{}\"\ni=0\nwhile [ ! -f \"{}\" ] && [ \"$i\" -lt 300 ]; do\n  sleep 0.02\n  i=$((i + 1))\ndone\nexit {jig_exit_code}\n",
            runs_file.display(),
            started_file.display(),
            release_file.display(),
        );
        fs::write(&jig_path, script).expect("write jig");
        let mut perms = fs::metadata(&jig_path).expect("jig meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&jig_path, perms).expect("chmod +x jig");

        fs::write(
            repo_dir.join(".swarm.toml"),
            "[project]\nname = \"hub-check-jobs-test\"\nproof_tier = \"standard\"\njigs = [\"gate\"]\n",
        )
        .expect("write .swarm.toml");
        fs::write(repo_dir.join("README.md"), "# initial\n").expect("write README");

        git(&repo_dir, &["init", "-q"]);
        git(&repo_dir, &["add", "-A"]);
        git(&repo_dir, &["commit", "-q", "-m", "init"]);

        let run_dir = repo_dir.join(".swarm/runs").join(run_id);
        fs::create_dir_all(&run_dir).expect("mkdir run_dir");

        let tokens = {
            let (setup_broker, _) = SwarmBroker::open_with_models_config(
                repo_dir.clone(),
                run_dir,
                ModelsConfig::default(),
            )
            .expect("open setup broker");
            let coord = MemberName::coordinator();
            for (name, role, ws) in [
                ("builder-1", RoleId::Builder, WorkspaceMode::Share),
                ("builder-2", RoleId::Builder, WorkspaceMode::Share),
                ("reviewer-1", RoleId::Reviewer, WorkspaceMode::Inherit),
                ("qa-1", RoleId::Qa, WorkspaceMode::Inherit),
                ("scout-1", RoleId::Scout, WorkspaceMode::Inherit),
            ] {
                setup_broker
                    .add_worker(
                        &coord,
                        AddWorkerParams {
                            name: name.to_owned(),
                            role,
                            brief: format!("brief for {name}"),
                            model: None,
                            workspace: ws,
                            channels: vec!["main".to_owned()],
                            fork: None,
                            owned_paths: Vec::new(),
                        },
                    )
                    .expect("add worker");
            }
            let b1_ws = setup_broker
                .member_workspace_path(&member("builder-1"))
                .expect("builder-1 workspace");
            assert_ne!(
                b1_ws, repo_dir,
                "builder-1 must have its own Share worktree so record_signoff runs check_builder_commit"
            );
            fs::write(b1_ws.join("feature.txt"), "clean work v1\n").expect("write feature");
            git(&b1_ws, &["add", "feature.txt"]);
            git(&b1_ws, &["commit", "-q", "-m", "builder-1 work"]);

            setup_broker
                .list_members_with_tokens()
                .expect("member tokens")
                .into_iter()
                .map(|(m, tok)| (m.name.as_str().to_owned(), tok))
                .collect::<BTreeMap<_, _>>()
        };

        let hub = Arc::new(SwarmHub::open(hub_home, Arc::new(NoopExecutor)).expect("open hub"));
        let registered = hub.register_repo(&repo_dir).expect("register repo");
        let broker = hub
            .resolve_run_broker(&registered.id, run_id)
            .expect("resolve run broker");
        let builder1_ws = broker
            .member_workspace_path(&member("builder-1"))
            .expect("builder-1 ws");
        let router = build_hub_router(Arc::clone(&hub));

        Self {
            _tmp: tmp,
            _hub: hub,
            router,
            repo_id: registered.id,
            run_id: run_id.to_owned(),
            broker,
            builder1_ws,
            tokens,
            started_file,
            release_file: release_file.clone(),
            runs_file,
            _release_guard: ReleaseOnDrop(release_file),
        }
    }

    fn mcp_uri(&self) -> String {
        format!("/runs/{}/{}/mcp", self.repo_id, self.run_id)
    }

    fn token(&self, actor: &str) -> String {
        self.tokens
            .get(actor)
            .unwrap_or_else(|| panic!("missing token for '{actor}'"))
            .clone()
    }

    fn release_jig(&self) {
        fs::write(&self.release_file, "go\n").expect("write release file");
    }

    fn reset_gate(&self) {
        let _ = fs::remove_file(&self.started_file);
        let _ = fs::remove_file(&self.release_file);
    }

    fn jig_runs(&self) -> usize {
        count_lines(&self.runs_file)
    }
}

async fn hub_mcp_call(
    router: &Router,
    uri: &str,
    token: &str,
    tool: &str,
    args: Value,
) -> (bool, Value, String) {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": tool, "arguments": args }
    });
    let req = Request::post(uri)
        .header(header::HOST, "127.0.0.1:7742")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("build request");
    let resp = router
        .clone()
        .oneshot(req)
        .await
        .expect("hub router oneshot");
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "Hub MCP proxy must return 200 OK for authenticated JSON-RPC call"
    );
    let bytes = axum::body::to_bytes(resp.into_body(), 4 << 20)
        .await
        .expect("read body");
    let envelope: Value = serde_json::from_slice(&bytes).expect("parse JSON-RPC response");
    assert!(
        envelope.get("error").is_none(),
        "unexpected JSON-RPC protocol error: {envelope}"
    );
    let result = envelope.get("result").expect("JSON-RPC result").clone();
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let text = result
        .pointer("/content/0/text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let structured = result
        .get("structuredContent")
        .cloned()
        .unwrap_or(Value::Null);
    (is_error, structured, text)
}

// ---------------------------------------------------------------------------
// INV-CJ-1: CheckJobRegistry async (watch) + blocking (Condvar) waiter dedup
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inv_cj1_registry_async_and_blocking_waiter_dedup_under_barrier() {
    let registry = Arc::new(CheckJobRegistry::new());
    let builder = member("builder-1");
    let reviewer = member("reviewer-1");
    let coordinator = MemberName::coordinator();

    let claim = registry
        .join_or_start(&builder, builder.clone(), Some("clean-key-1"))
        .expect("starter claim");
    let (job_id, mut starter_waiter, mut guard) = match claim {
        CheckJobClaim::Started {
            job_id,
            waiter,
            guard,
            ..
        } => (job_id, waiter, guard),
        CheckJobClaim::Joined { .. } => panic!("first claim must be Started"),
    };
    assert_eq!(guard.job_id(), job_id);
    assert_eq!(registry.in_flight_count(), 1);
    assert_eq!(registry.completed_count(), 0);

    // Bounded wait while still in-flight must return None (in-progress) on both paths.
    assert!(
        starter_waiter.wait_async(SHORT_WAIT).await.is_none(),
        "async waiter must time out to None while job is in flight"
    );
    assert!(
        starter_waiter.wait_blocking_timeout(SHORT_WAIT).is_none(),
        "blocking waiter must time out to None while job is in flight"
    );

    // Bounded handshakes (never hang if a broken implementation panics before joining).
    let (async_ready_tx, async_ready_rx) = oneshot::channel::<()>();
    let (blocking_ready_tx, blocking_ready_rx) = mpsc::sync_channel::<()>(0);

    let reg_async = Arc::clone(&registry);
    let rev_name = reviewer.clone();
    let bld_name = builder.clone();
    let expected_id = job_id.clone();
    let async_task = tokio::spawn(async move {
        let joined = reg_async
            .join_or_start(&rev_name, bld_name, Some("clean-key-1"))
            .expect("async join");
        let (joined_id, mut waiter) = match joined {
            CheckJobClaim::Joined { job_id, waiter, .. } => (job_id, waiter),
            CheckJobClaim::Started { .. } => panic!("concurrent joiner must receive Joined"),
        };
        assert_eq!(joined_id, expected_id);
        let lookup = reg_async
            .lookup_job(&joined_id, &rev_name)
            .expect("lookup joined job");
        assert!(lookup.is_participant);
        assert_eq!(lookup.effective_member, member("builder-1"));
        let _ = async_ready_tx.send(());
        waiter
            .wait_async(BOUNDED_WAIT)
            .await
            .expect("async waiter must receive completed outcome within timeout")
    });

    let reg_block = Arc::clone(&registry);
    let coord_name = coordinator.clone();
    let bld_name_2 = builder.clone();
    let expected_id_2 = job_id.clone();
    let blocking_thread = std::thread::spawn(move || {
        let joined = reg_block
            .join_or_start(&coord_name, bld_name_2, Some("clean-key-1"))
            .expect("blocking join");
        let (joined_id, waiter) = match joined {
            CheckJobClaim::Joined { job_id, waiter, .. } => (job_id, waiter),
            CheckJobClaim::Started { .. } => {
                panic!("concurrent blocking joiner must receive Joined")
            }
        };
        assert_eq!(joined_id, expected_id_2);
        blocking_ready_tx
            .send(())
            .expect("main must receive blocking joiner ready signal");
        waiter
            .wait_blocking_timeout(BOUNDED_WAIT)
            .expect("blocking Condvar waiter must wake within timeout")
    });

    tokio::time::timeout(BOUNDED_WAIT, async_ready_rx)
        .await
        .expect("main async ready handshake timed out")
        .expect("async joiner task dropped/panicked before joining");
    blocking_ready_rx
        .recv_timeout(BOUNDED_WAIT)
        .expect("blocking joiner ready handshake timed out or panicked before joining");

    // finish_in_flight clears in_flight and returns distinct joined actors (!= origin_actor).
    let joined_actors: BTreeSet<MemberName> = guard.finish_in_flight().into_iter().collect();
    assert_eq!(
        joined_actors,
        BTreeSet::from([reviewer.clone(), coordinator.clone()]),
        "finish_in_flight must return all distinct joined actors excluding origin_actor"
    );
    assert_eq!(
        registry.in_flight_count(),
        0,
        "finish_in_flight must clear in_flight immediately"
    );

    guard.complete(Ok(synthetic_report(CheckStatus::Pass)));

    let async_outcome = tokio::time::timeout(BOUNDED_WAIT, async_task)
        .await
        .expect("async task join timeout")
        .expect("async task panicked");
    assert_eq!(async_outcome.expect("async pass").status, CheckStatus::Pass);

    let blocking_outcome = blocking_thread.join().expect("blocking thread panicked");
    assert_eq!(
        blocking_outcome.expect("blocking pass").status,
        CheckStatus::Pass
    );

    // Starter's own waiter also observes completed result immediately on both async and blocking paths.
    let starter_outcome = starter_waiter
        .wait_async(BOUNDED_WAIT)
        .await
        .expect("starter waiter completed");
    assert_eq!(
        starter_outcome.expect("starter pass").status,
        CheckStatus::Pass
    );
    let starter_blocking = starter_waiter.wait_blocking();
    assert_eq!(
        starter_blocking.expect("starter blocking pass").status,
        CheckStatus::Pass
    );
    assert_eq!(registry.completed_count(), 1);
    assert_eq!(registry.in_flight_count(), 0);

    // join_key == None (force=true / dirty tree) must NEVER deduplicate.
    let unkeyed_1 = registry
        .join_or_start(&builder, builder.clone(), None)
        .expect("unkeyed 1");
    let unkeyed_2 = registry
        .join_or_start(&builder, builder.clone(), None)
        .expect("unkeyed 2");
    match (unkeyed_1, unkeyed_2) {
        (
            CheckJobClaim::Started {
                job_id: id1,
                guard: g1,
                ..
            },
            CheckJobClaim::Started {
                job_id: id2,
                guard: g2,
                ..
            },
        ) => {
            assert_ne!(id1, id2, "unkeyed jobs must have distinct job_ids");
            g1.complete(Ok(synthetic_report(CheckStatus::Pass)));
            g2.complete(Ok(synthetic_report(CheckStatus::Pass)));
        }
        other => panic!("join_key=None must always return Started, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// INV-CJ-2: Panic/drop-safe RAII cleanup clears in_flight BEFORE waking waiters
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inv_cj2_raii_drop_and_panic_cleanup_clears_in_flight_before_waking_and_allows_retry() {
    let registry = Arc::new(CheckJobRegistry::new());
    let builder = member("builder-1");
    let reviewer = member("reviewer-1");
    let coordinator = MemberName::coordinator();

    for (case_idx, (case_label, trigger_panic)) in [("early_drop", false), ("producer_panic", true)]
        .into_iter()
        .enumerate()
    {
        let key = format!("key-{case_label}");
        let expected_before = 2 * case_idx;
        let expected_after_abort = expected_before + 1;
        assert_eq!(
            registry.completed_count(),
            expected_before,
            "{case_label}: unexpected baseline completed_count"
        );
        let claim = registry
            .join_or_start(&builder, builder.clone(), Some(&key))
            .expect("starter claim");
        let (first_job_id, guard) = match claim {
            CheckJobClaim::Started { job_id, guard, .. } => (job_id, guard),
            CheckJobClaim::Joined { .. } => panic!("{case_label}: expected Started"),
        };

        // Bounded handshakes so a broken joiner cannot hang the test runner.
        let (async_ready_tx, async_ready_rx) = oneshot::channel::<()>();
        let (blocking_ready_tx, blocking_ready_rx) = mpsc::sync_channel::<()>(0);

        let reg_async = Arc::clone(&registry);
        let key_a = key.clone();
        let rev_a = reviewer.clone();
        let bld_a = builder.clone();
        let job_id_a = first_job_id.clone();
        let async_waiter = tokio::spawn(async move {
            let mut waiter = match reg_async
                .join_or_start(&rev_a, bld_a.clone(), Some(&key_a))
                .expect("async join")
            {
                CheckJobClaim::Joined { waiter, .. } => waiter,
                CheckJobClaim::Started { .. } => panic!("expected Joined"),
            };
            let _ = async_ready_tx.send(());
            let outcome = waiter
                .wait_async(BOUNDED_WAIT)
                .await
                .expect("async waiter must wake immediately on drop/panic");
            // Critical ordering invariant: in_flight MUST be cleared AND completion MUST be
            // marked BEFORE waking async waiters.
            assert_eq!(
                reg_async.in_flight_count(),
                0,
                "{case_label}: in_flight must be cleared BEFORE waking async waiters"
            );
            assert_eq!(
                reg_async.completed_count(),
                expected_after_abort,
                "{case_label}: job must be marked completed BEFORE waking async waiters"
            );
            assert!(
                reg_async.lookup_job(&job_id_a, &bld_a).is_ok(),
                "{case_label}: terminated job '{job_id_a}' must remain lookable when async waiter wakes"
            );
            outcome
        });

        let reg_block = Arc::clone(&registry);
        let key_b = key.clone();
        let coord_b = coordinator.clone();
        let bld_b = builder.clone();
        let job_id_b = first_job_id.clone();
        let blocking_waiter = std::thread::spawn(move || {
            let waiter = match reg_block
                .join_or_start(&coord_b, bld_b.clone(), Some(&key_b))
                .expect("blocking join")
            {
                CheckJobClaim::Joined { waiter, .. } => waiter,
                CheckJobClaim::Started { .. } => panic!("expected Joined"),
            };
            blocking_ready_tx
                .send(())
                .expect("main must receive blocking waiter ready signal");
            let outcome = waiter
                .wait_blocking_timeout(BOUNDED_WAIT)
                .expect("blocking Condvar waiter must wake immediately on drop/panic");
            assert_eq!(
                reg_block.in_flight_count(),
                0,
                "{case_label}: in_flight must be cleared BEFORE waking blocking waiters"
            );
            assert_eq!(
                reg_block.completed_count(),
                expected_after_abort,
                "{case_label}: job must be marked completed BEFORE waking blocking waiters"
            );
            assert!(
                reg_block.lookup_job(&job_id_b, &bld_b).is_ok(),
                "{case_label}: terminated job '{job_id_b}' must remain lookable when blocking waiter wakes"
            );
            outcome
        });

        tokio::time::timeout(BOUNDED_WAIT, async_ready_rx)
            .await
            .expect("main async ready handshake timed out")
            .expect("async waiter dropped/panicked before joining");
        blocking_ready_rx
            .recv_timeout(BOUNDED_WAIT)
            .expect("blocking waiter ready handshake timed out or panicked before joining");

        if trigger_panic {
            let producer = std::thread::spawn(move || {
                let _owned_guard = guard;
                panic!("simulated producer panic while holding CheckJobGuard");
            });
            assert!(
                producer.join().is_err(),
                "simulated producer thread must have panicked"
            );
        } else {
            drop(guard);
        }

        let async_out = tokio::time::timeout(BOUNDED_WAIT, async_waiter)
            .await
            .expect("async waiter join timeout")
            .expect("async waiter task panicked");
        assert!(
            matches!(async_out, Err(CheckJobError::Other(_))),
            "{case_label}: async waiter must receive termination error, got {async_out:?}"
        );

        let block_out = blocking_waiter.join().expect("blocking waiter panicked");
        assert!(
            matches!(block_out, Err(CheckJobError::Other(_))),
            "{case_label}: blocking waiter must receive termination error, got {block_out:?}"
        );

        assert_eq!(registry.in_flight_count(), 0);
        assert_eq!(registry.completed_count(), expected_after_abort);

        // Immediate retry on the exact same join_key must start a fresh job and succeed.
        let retry_claim = registry
            .join_or_start(&builder, builder.clone(), Some(&key))
            .expect("retry claim after drop/panic");
        match retry_claim {
            CheckJobClaim::Started {
                job_id: retry_id,
                waiter: retry_waiter,
                guard: retry_guard,
                ..
            } => {
                assert_ne!(
                    retry_id, first_job_id,
                    "{case_label}: retry must get new job_id"
                );
                retry_guard.complete(Ok(synthetic_report(CheckStatus::Pass)));
                let retry_res = retry_waiter
                    .wait_blocking_timeout(BOUNDED_WAIT)
                    .expect("retry completed");
                assert_eq!(retry_res.expect("retry pass").status, CheckStatus::Pass);
            }
            CheckJobClaim::Joined { .. } => {
                panic!("{case_label}: retry after drop/panic must NOT join dead job");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// INV-CJ-3: >128 completed-job eviction & lifecycle property tests
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum RegistryOp {
    StartKeyed(u8),
    StartUnkeyed,
    CompleteOldestPass,
    CompleteOldestErr,
    DropOldest,
}

fn arb_registry_op() -> impl Strategy<Value = RegistryOp> {
    prop_oneof![
        4 => (0u8..8).prop_map(RegistryOp::StartKeyed),
        3 => Just(RegistryOp::StartUnkeyed),
        4 => Just(RegistryOp::CompleteOldestPass),
        2 => Just(RegistryOp::CompleteOldestErr),
        2 => Just(RegistryOp::DropOldest),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 48,
        rng_seed: RngSeed::Fixed(0x01C0_FFEE_2026_0001),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// Seeded property test verifying bounded completed-job retention (<= 128),
    /// non-eviction of active in-flight jobs, unique job IDs, and exact in_flight accounting.
    #[test]
    fn inv_cj3_proptest_completed_job_eviction_and_lifecycle_invariants(
        ops in prop::collection::vec(arb_registry_op(), 150..210),
    ) {
        let registry = CheckJobRegistry::new();
        let builder = member("builder-1");
        let reviewer = member("reviewer-1");

        let mut active: Vec<(String, Option<String>, swarm_runner::adapters::check_jobs::CheckJobGuard)> =
            Vec::new();
        let mut active_keys: BTreeSet<String> = BTreeSet::new();
        let mut all_job_ids: BTreeSet<String> = BTreeSet::new();
        let mut last_completed_id: Option<String> = None;

        for op in ops {
            match op {
                RegistryOp::StartKeyed(k) => {
                    let key = format!("k-{k}");
                    let claim = registry
                        .join_or_start(&reviewer, builder.clone(), Some(&key))
                        .expect("join_or_start keyed");
                    match claim {
                        CheckJobClaim::Started { job_id, guard, .. } => {
                            prop_assert!(!active_keys.contains(&key));
                            prop_assert!(all_job_ids.insert(job_id.clone()));
                            active_keys.insert(key.clone());
                            active.push((job_id, Some(key), guard));
                        }
                        CheckJobClaim::Joined { job_id, .. } => {
                            prop_assert!(active_keys.contains(&key));
                            prop_assert!(all_job_ids.contains(&job_id));
                        }
                    }
                }
                RegistryOp::StartUnkeyed => {
                    let claim = registry
                        .join_or_start(&builder, builder.clone(), None)
                        .expect("join_or_start unkeyed");
                    match claim {
                        CheckJobClaim::Started { job_id, guard, .. } => {
                            prop_assert!(all_job_ids.insert(job_id.clone()));
                            active.push((job_id, None, guard));
                        }
                        CheckJobClaim::Joined { .. } => {
                            prop_assert!(false, "unkeyed start must never join");
                        }
                    }
                }
                RegistryOp::CompleteOldestPass => {
                    if !active.is_empty() {
                        let (job_id, key, guard) = active.remove(0);
                        if let Some(k) = key {
                            active_keys.remove(&k);
                        }
                        guard.complete(Ok(synthetic_report(CheckStatus::Pass)));
                        last_completed_id = Some(job_id);
                    }
                }
                RegistryOp::CompleteOldestErr => {
                    if !active.is_empty() {
                        let (job_id, key, guard) = active.remove(0);
                        if let Some(k) = key {
                            active_keys.remove(&k);
                        }
                        guard.complete(Err(CheckJobError::InvalidConfig("moved".to_owned())));
                        last_completed_id = Some(job_id);
                    }
                }
                RegistryOp::DropOldest => {
                    if !active.is_empty() {
                        let (job_id, key, guard) = active.remove(0);
                        if let Some(k) = key {
                            active_keys.remove(&k);
                        }
                        drop(guard);
                        last_completed_id = Some(job_id);
                    }
                }
            }

            prop_assert!(
                registry.completed_count() <= MAX_RETAINED_COMPLETED_JOBS,
                "completed_count {} exceeded cap {}",
                registry.completed_count(),
                MAX_RETAINED_COMPLETED_JOBS
            );
            prop_assert_eq!(registry.in_flight_count(), active_keys.len());
            prop_assert_eq!(
                registry.retained_job_count(),
                active.len() + registry.completed_count()
            );

            // Active in-flight jobs must NEVER be evicted.
            for (active_id, _, _) in &active {
                prop_assert!(
                    registry.lookup_job(active_id, &builder).is_ok(),
                    "active job '{active_id}' was unexpectedly evicted"
                );
            }
            // Most recently completed job must ALWAYS remain lookable.
            if let Some(ref recent_id) = last_completed_id {
                prop_assert!(
                    registry.lookup_job(recent_id, &builder).is_ok(),
                    "most recently completed job '{recent_id}' must not be evicted"
                );
            }
        }

        // Drain all remaining active guards via drop and verify complete cleanup.
        drop(active);
        prop_assert_eq!(registry.in_flight_count(), 0);
        prop_assert!(registry.completed_count() <= MAX_RETAINED_COMPLETED_JOBS);
    }
}

#[test]
fn inv_cj3_boundary_evicts_oldest_completed_beyond_128() {
    let registry = CheckJobRegistry::new();
    let builder = member("builder-1");

    // Hold 1 active in-flight job throughout the burst.
    let (pinned_id, pinned_guard) = match registry
        .join_or_start(&builder, builder.clone(), Some("pinned-active"))
        .expect("pinned start")
    {
        CheckJobClaim::Started { job_id, guard, .. } => (job_id, guard),
        CheckJobClaim::Joined { .. } => panic!("expected Started"),
    };

    let total_completed = MAX_RETAINED_COMPLETED_JOBS + 22; // 150
    let mut completed_ids = Vec::with_capacity(total_completed);
    for i in 0..total_completed {
        let key = format!("burst-{i}");
        let (job_id, guard) = match registry
            .join_or_start(&builder, builder.clone(), Some(&key))
            .expect("burst start")
        {
            CheckJobClaim::Started { job_id, guard, .. } => (job_id, guard),
            CheckJobClaim::Joined { .. } => panic!("expected Started for unique key"),
        };
        guard.complete(Ok(synthetic_report(CheckStatus::Pass)));
        completed_ids.push(job_id);
    }

    assert_eq!(registry.completed_count(), MAX_RETAINED_COMPLETED_JOBS);
    assert_eq!(registry.in_flight_count(), 1);
    assert_eq!(
        registry.retained_job_count(),
        MAX_RETAINED_COMPLETED_JOBS + 1
    );

    // Pinned active job must still be retained.
    assert!(
        registry.lookup_job(&pinned_id, &builder).is_ok(),
        "active in-flight job must never be evicted"
    );

    // Oldest 22 completed jobs must be evicted; newest 128 must remain retained.
    for evicted_id in &completed_ids[..22] {
        let err = registry
            .lookup_job(evicted_id, &builder)
            .expect_err("oldest completed job beyond 128 must be evicted");
        assert!(
            err.contains("unknown check job_id"),
            "expected unknown check job_id error for '{evicted_id}', got '{err}'"
        );
    }
    for retained_id in &completed_ids[22..] {
        assert!(
            registry.lookup_job(retained_id, &builder).is_ok(),
            "newest 128 completed job '{retained_id}' must remain retained"
        );
    }

    pinned_guard.complete(Ok(synthetic_report(CheckStatus::Pass)));
    assert_eq!(registry.in_flight_count(), 0);
    assert_eq!(registry.completed_count(), MAX_RETAINED_COMPLETED_JOBS);
}

// ---------------------------------------------------------------------------
// INV-CJ-4: Hub proxy job_id resume + concurrent builder/reviewer/signoff dedup
//           + scout & cross-builder job_id refusal + proof attribution
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inv_cj4_hub_proxy_job_id_resume_and_concurrent_builder_reviewer_signoff_dedup() {
    let fx = GatedHubFixture::new("run-inv-cj4", 0);
    let uri = fx.mcp_uri();
    let tok_b1 = fx.token("builder-1");
    let tok_b2 = fx.token("builder-2");
    let tok_rev = fx.token("reviewer-1");
    let tok_qa = fx.token("qa-1");
    let tok_scout = fx.token("scout-1");

    // 1. Builder-1 starts run_check via Hub proxy.
    let router_b1 = fx.router.clone();
    let uri_b1 = uri.clone();
    let tok_b1_start = tok_b1.clone();
    let b1_start = tokio::spawn(async move {
        hub_mcp_call(
            &router_b1,
            &uri_b1,
            &tok_b1_start,
            "run_check",
            json!({ "mode": "full", "wait_secs": 1 }),
        )
        .await
    });

    assert!(
        wait_for_condition_async(BOUNDED_WAIT, || fx.started_file.is_file()).await,
        "builder-1 jig never started"
    );

    // 2. While in-flight, reviewer-1 calls run_check AND qa-1 calls verify{record_signoff} via Hub proxy.
    let router_rev = fx.router.clone();
    let uri_rev = uri.clone();
    let tok_rev_join = tok_rev.clone();
    let rev_join = tokio::spawn(async move {
        hub_mcp_call(
            &router_rev,
            &uri_rev,
            &tok_rev_join,
            "run_check",
            json!({ "mode": "full", "member": "builder-1", "wait_secs": 1 }),
        )
        .await
    });

    let router_qa = fx.router.clone();
    let uri_qa = uri.clone();
    let qa_signoff = tokio::spawn(async move {
        hub_mcp_call(
            &router_qa,
            &uri_qa,
            &tok_qa,
            "verify",
            json!({
                "action": "record_signoff",
                "member": "builder-1",
                "approved": true,
                "summary": "Verified clean builder commit",
                "evidence": "All checks passing",
            }),
        )
        .await
    });

    let (b1_err, b1_body, b1_text) = tokio::time::timeout(BOUNDED_WAIT, b1_start)
        .await
        .expect("builder-1 start timeout")
        .expect("builder-1 task panic");
    assert!(!b1_err, "builder-1 start failed: {b1_text}");
    assert_eq!(b1_body["status"], "in_progress");
    let job_id = b1_body["job_id"]
        .as_str()
        .expect("builder-1 job_id")
        .to_owned();

    let (rev_err, rev_body, rev_text) = tokio::time::timeout(BOUNDED_WAIT, rev_join)
        .await
        .expect("reviewer-1 join timeout")
        .expect("reviewer-1 task panic");
    assert!(!rev_err, "reviewer-1 join failed: {rev_text}");
    assert_eq!(rev_body["status"], "in_progress");
    assert_eq!(
        rev_body["job_id"], job_id,
        "reviewer-1 must join builder-1's in-flight job_id across separate Hub proxy requests"
    );

    // Wait deterministically until qa-1's record_signoff (which delegates check_builder_commit
    // as coordinator) has joined the same in-flight job_id before releasing the jig.
    let coord = MemberName::coordinator();
    assert!(
        wait_for_condition_async(BOUNDED_WAIT, || {
            fx.broker
                .check_jobs()
                .lookup_job(&job_id, &coord)
                .is_ok_and(|h| h.is_participant)
        })
        .await,
        "record_signoff must join the in-flight check job on broker.check_jobs()"
    );

    // 3. Authorization invariants while job is in flight:
    //    - scout-1 must be refused job_id polling
    //    - unrelated builder-2 must be refused builder-1's job_id
    let (scout_err, _, scout_text) = hub_mcp_call(
        &fx.router,
        &uri,
        &tok_scout,
        "run_check",
        json!({ "job_id": job_id, "wait_secs": 1 }),
    )
    .await;
    assert!(
        scout_err,
        "scout must be refused run_check{{job_id}}, got ok: {scout_text}"
    );

    let (b2_err, _, b2_text) = hub_mcp_call(
        &fx.router,
        &uri,
        &tok_b2,
        "run_check",
        json!({ "job_id": job_id, "wait_secs": 1 }),
    )
    .await;
    assert!(
        b2_err,
        "unrelated builder-2 must be refused builder-1's job_id, got ok: {b2_text}"
    );

    // 4. Release the jig and verify all three callers complete with ZERO unknown_job_id errors and 1 jig run.
    fx.release_jig();

    let (b1_done_err, b1_done, b1_done_text) = hub_mcp_call(
        &fx.router,
        &uri,
        &tok_b1,
        "run_check",
        json!({ "job_id": job_id, "wait_secs": 10 }),
    )
    .await;
    assert!(
        !b1_done_err,
        "builder-1 Hub proxy job_id resume failed: {b1_done_text}"
    );
    assert_eq!(b1_done["status"], "pass");

    let (rev_done_err, rev_done, rev_done_text) = hub_mcp_call(
        &fx.router,
        &uri,
        &tok_rev,
        "run_check",
        json!({ "job_id": job_id, "wait_secs": 10 }),
    )
    .await;
    assert!(
        !rev_done_err,
        "reviewer-1 Hub proxy job_id resume failed: {rev_done_text}"
    );
    assert_eq!(rev_done["status"], "pass");

    let (qa_err, qa_body, qa_text) = tokio::time::timeout(BOUNDED_WAIT, qa_signoff)
        .await
        .expect("qa signoff timeout")
        .expect("qa signoff task panic");
    assert!(!qa_err, "qa-1 record_signoff failed: {qa_text}");
    assert_eq!(qa_body["approved"], true);

    assert_eq!(
        fx.jig_runs(),
        1,
        "builder-1 + reviewer-1 + qa-1 record_signoff must deduplicate to exactly 1 jig run"
    );

    // Verify proof attribution for builder-1 and reviewer-1.
    let ledger = fx.broker.get_verification_ledger().expect("ledger");
    let full_passes: BTreeSet<MemberName> = ledger
        .proofs
        .iter()
        .filter(|r| {
            r.kind == ProofKind::FullCheck
                && r.passed
                && matches!(
                    r.detail,
                    ProofDetail::FullCheck {
                        mode: CheckMode::Full,
                        clean_commit: true,
                        ..
                    }
                )
        })
        .map(|r| r.runner.clone())
        .collect();
    assert!(
        full_passes.contains(&member("builder-1")),
        "builder-1 must receive FullCheck proof attribution: {full_passes:?}"
    );
    assert!(
        full_passes.contains(&member("reviewer-1")),
        "joined reviewer-1 must receive FullCheck proof attribution: {full_passes:?}"
    );
}

// ---------------------------------------------------------------------------
// INV-CJ-5: Reverse sync-starts / MCP-joins AND same-actor dedup via Hub proxy
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inv_cj5a_reverse_sync_record_signoff_starts_and_mcp_run_check_joins() {
    let fx = GatedHubFixture::new("run-inv-cj5a", 0);
    let uri = fx.mcp_uri();
    let tok_b1 = fx.token("builder-1");

    // 1. Synchronous record_signoff starts first on a blocking thread.
    let sync_broker = Arc::clone(&fx.broker);
    let sync_handle = std::thread::spawn(move || {
        sync_broker.record_signoff_with_proofs(
            &member("qa-1"),
            Some(&member("builder-1")),
            false,
            true,
            "Sync signoff started first",
            "direct sync proof",
            Vec::new(),
            Vec::new(),
        )
    });

    assert!(
        wait_for_condition_async(BOUNDED_WAIT, || fx.started_file.is_file()).await,
        "sync record_signoff jig never started"
    );

    // 2. While sync check is in-flight, builder-1 calls MCP run_check via Hub proxy and joins it.
    let (mcp_err, mcp_body, mcp_text) = hub_mcp_call(
        &fx.router,
        &uri,
        &tok_b1,
        "run_check",
        json!({ "mode": "full", "wait_secs": 1 }),
    )
    .await;
    assert!(!mcp_err, "MCP join of sync check failed: {mcp_text}");
    assert_eq!(mcp_body["status"], "in_progress");
    let job_id = mcp_body["job_id"]
        .as_str()
        .expect("joined job_id")
        .to_owned();

    // 3. Release gate and verify both succeed with exactly 1 jig run.
    fx.release_jig();

    let (done_err, done_body, done_text) = hub_mcp_call(
        &fx.router,
        &uri,
        &tok_b1,
        "run_check",
        json!({ "job_id": job_id, "wait_secs": 10 }),
    )
    .await;
    assert!(!done_err, "MCP resume after sync start failed: {done_text}");
    assert_eq!(done_body["status"], "pass");

    let (signoff, _) = sync_handle
        .join()
        .expect("sync thread panicked")
        .expect("sync record_signoff must succeed");
    assert!(signoff.approved);

    assert_eq!(
        fx.jig_runs(),
        1,
        "sync record_signoff + joined MCP run_check must execute jig exactly once"
    );

    // Joined MCP caller (builder-1) must receive FullCheck proof attribution in the ledger
    // even when the synchronous record_signoff path started the shared check job.
    let ledger = fx.broker.get_verification_ledger().expect("ledger");
    let full_passes: BTreeSet<MemberName> = ledger
        .proofs
        .iter()
        .filter(|r| {
            r.kind == ProofKind::FullCheck
                && r.passed
                && matches!(
                    r.detail,
                    ProofDetail::FullCheck {
                        mode: CheckMode::Full,
                        clean_commit: true,
                        ..
                    }
                )
        })
        .map(|r| r.runner.clone())
        .collect();
    assert!(
        full_passes.contains(&member("builder-1")),
        "joined MCP builder-1 must receive FullCheck proof attribution when sync record_signoff starts the job: {full_passes:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inv_cj5b_same_actor_concurrent_hub_proxy_dedup() {
    let fx = GatedHubFixture::new("run-inv-cj5b", 0);
    let uri = fx.mcp_uri();
    let tok_b1 = fx.token("builder-1");

    let r1 = fx.router.clone();
    let u1 = uri.clone();
    let t1 = tok_b1.clone();
    let call_1 = tokio::spawn(async move {
        hub_mcp_call(
            &r1,
            &u1,
            &t1,
            "run_check",
            json!({ "mode": "full", "wait_secs": 1 }),
        )
        .await
    });

    assert!(
        wait_for_condition_async(BOUNDED_WAIT, || fx.started_file.is_file()).await,
        "first same-actor jig never started"
    );

    let r2 = fx.router.clone();
    let u2 = uri.clone();
    let t2 = tok_b1.clone();
    let call_2 = tokio::spawn(async move {
        hub_mcp_call(
            &r2,
            &u2,
            &t2,
            "run_check",
            json!({ "mode": "full", "wait_secs": 1 }),
        )
        .await
    });

    let (e1, b1, txt1) = tokio::time::timeout(BOUNDED_WAIT, call_1)
        .await
        .expect("call 1 timeout")
        .expect("call 1 panic");
    let (e2, b2, txt2) = tokio::time::timeout(BOUNDED_WAIT, call_2)
        .await
        .expect("call 2 timeout")
        .expect("call 2 panic");
    assert!(!e1, "call 1 failed: {txt1}");
    assert!(!e2, "call 2 failed: {txt2}");
    assert_eq!(b1["status"], "in_progress");
    assert_eq!(b2["status"], "in_progress");
    assert_eq!(
        b1["job_id"], b2["job_id"],
        "same actor calling run_check concurrently must deduplicate onto the same job_id"
    );
    let job_id = b1["job_id"].as_str().expect("job_id").to_owned();

    fx.release_jig();
    let (done_err, done_body, done_text) = hub_mcp_call(
        &fx.router,
        &uri,
        &tok_b1,
        "run_check",
        json!({ "job_id": job_id, "wait_secs": 10 }),
    )
    .await;
    assert!(!done_err, "same-actor resume failed: {done_text}");
    assert_eq!(done_body["status"], "pass");
    assert_eq!(
        fx.jig_runs(),
        1,
        "same-actor dedup must execute jig exactly once"
    );
}

// ---------------------------------------------------------------------------
// INV-CJ-6: Joined CodeFailure AND joined HEAD-moved without double-prefix
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inv_cj6a_joined_code_failure_propagates_to_mcp_and_signoff_with_single_jig_run() {
    let fx = GatedHubFixture::new("run-inv-cj6a", 1);
    let uri = fx.mcp_uri();
    let tok_b1 = fx.token("builder-1");
    let tok_qa = fx.token("qa-1");

    let r1 = fx.router.clone();
    let u1 = uri.clone();
    let t1 = tok_b1.clone();
    let b1_start = tokio::spawn(async move {
        hub_mcp_call(
            &r1,
            &u1,
            &t1,
            "run_check",
            json!({ "mode": "full", "wait_secs": 1 }),
        )
        .await
    });

    assert!(
        wait_for_condition_async(BOUNDED_WAIT, || fx.started_file.is_file()).await,
        "failing jig never started"
    );

    let r_qa = fx.router.clone();
    let u_qa = uri.clone();
    let qa_signoff = tokio::spawn(async move {
        hub_mcp_call(
            &r_qa,
            &u_qa,
            &tok_qa,
            "verify",
            json!({
                "action": "record_signoff",
                "member": "builder-1",
                "approved": true,
                "summary": "Attempt signoff on failing commit",
            }),
        )
        .await
    });

    let (start_err, start_body, start_text) = tokio::time::timeout(BOUNDED_WAIT, b1_start)
        .await
        .expect("b1 start timeout")
        .expect("b1 start panic");
    assert!(!start_err, "b1 start failed: {start_text}");
    let job_id = start_body["job_id"].as_str().expect("job_id").to_owned();

    let coord = MemberName::coordinator();
    assert!(
        wait_for_condition_async(BOUNDED_WAIT, || {
            fx.broker
                .check_jobs()
                .lookup_job(&job_id, &coord)
                .is_ok_and(|h| h.is_participant)
        })
        .await,
        "qa record_signoff must join the failing in-flight check"
    );

    fx.release_jig();

    let (done_err, done_body, done_text) = hub_mcp_call(
        &fx.router,
        &uri,
        &tok_b1,
        "run_check",
        json!({ "job_id": job_id, "wait_secs": 10 }),
    )
    .await;
    assert!(
        !done_err,
        "code_failure report should serialize cleanly: {done_text}"
    );
    assert_eq!(done_body["status"], "code_failure");

    let (qa_err, _, qa_text) = tokio::time::timeout(BOUNDED_WAIT, qa_signoff)
        .await
        .expect("qa signoff timeout")
        .expect("qa signoff panic");
    assert!(
        qa_err,
        "record_signoff must fail when joined check returns CodeFailure, got ok: {qa_text}"
    );
    assert_eq!(
        fx.jig_runs(),
        1,
        "joined CodeFailure must still execute jig exactly once"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inv_cj6b_joined_head_moved_preserves_invalid_config_without_double_prefix() {
    let fx = GatedHubFixture::new("run-inv-cj6b", 0);
    let uri = fx.mcp_uri();
    let tok_b1 = fx.token("builder-1");
    let tok_qa = fx.token("qa-1");

    // 1. Builder-1 starts check via Hub proxy.
    let r1 = fx.router.clone();
    let u1 = uri.clone();
    let t1 = tok_b1.clone();
    let b1_start = tokio::spawn(async move {
        hub_mcp_call(
            &r1,
            &u1,
            &t1,
            "run_check",
            json!({ "mode": "full", "wait_secs": 1 }),
        )
        .await
    });

    assert!(
        wait_for_condition_async(BOUNDED_WAIT, || fx.started_file.is_file()).await,
        "head-moved jig never started"
    );

    // 2. Reviewer-1 joins synchronously (run_checks_with_options) and qa-1 joins via MCP Hub proxy.
    let sync_broker = Arc::clone(&fx.broker);
    let sync_join = std::thread::spawn(move || {
        sync_broker.run_checks_with_options(
            &member("reviewer-1"),
            None,
            true,
            Some(&member("builder-1")),
            CheckMode::Full,
            false,
        )
    });

    let r_qa = fx.router.clone();
    let u_qa = uri.clone();
    let t_qa = tok_qa.clone();
    let qa_join = tokio::spawn(async move {
        hub_mcp_call(
            &r_qa,
            &u_qa,
            &t_qa,
            "run_check",
            json!({ "mode": "full", "member": "builder-1", "wait_secs": 1 }),
        )
        .await
    });

    let (b1_err, b1_body, b1_text) = tokio::time::timeout(BOUNDED_WAIT, b1_start)
        .await
        .expect("b1 start timeout")
        .expect("b1 start panic");
    assert!(!b1_err, "b1 start failed: {b1_text}");
    let job_id = b1_body["job_id"].as_str().expect("job_id").to_owned();

    let (qa_j_err, qa_j_body, qa_j_text) = tokio::time::timeout(BOUNDED_WAIT, qa_join)
        .await
        .expect("qa join timeout")
        .expect("qa join panic");
    assert!(!qa_j_err, "qa join failed: {qa_j_text}");
    assert_eq!(qa_j_body["job_id"], job_id);

    // Wait deterministically until blocking reviewer-1 has joined the in-flight job.
    let rev_name = member("reviewer-1");
    assert!(
        wait_for_condition_async(BOUNDED_WAIT, || {
            fx.broker
                .check_jobs()
                .lookup_job(&job_id, &rev_name)
                .is_ok_and(|h| h.is_participant)
        })
        .await,
        "blocking reviewer-1 must join the in-flight job before HEAD moves"
    );

    // 3. Move HEAD in builder-1's worktree while the shared check is still running.
    fs::write(
        fx.builder1_ws.join("moved.txt"),
        "new commit while checking\n",
    )
    .expect("write moved.txt");
    git(&fx.builder1_ws, &["add", "moved.txt"]);
    git(
        &fx.builder1_ws,
        &["commit", "-q", "-m", "move HEAD mid-check"],
    );

    fx.release_jig();

    // 4. Blocking joined caller must receive BrokerError::Core(CoreError::InvalidConfig(_))
    //    with NO double `"invalid configuration:"` prefix.
    let sync_err = sync_join
        .join()
        .expect("sync reviewer thread panicked")
        .expect_err("HEAD-moved check must fail for joined blocking caller");
    let sync_rendered = sync_err.to_string();
    assert!(
        matches!(sync_err, BrokerError::Core(CoreError::InvalidConfig(ref inner)) if !inner.contains("invalid configuration:")),
        "joined blocking caller must preserve CoreError::InvalidConfig without double-prefixing; got {sync_err:?} ('{sync_rendered}')"
    );
    assert_eq!(
        sync_rendered.matches("invalid configuration:").count(),
        1,
        "rendered error must contain 'invalid configuration:' exactly once, got '{sync_rendered}'"
    );

    // 5. MCP joined callers must observe the HEAD-moved error without double-prefixing.
    for (label, tok) in [("builder-1", &tok_b1), ("qa-1", &tok_qa)] {
        let (is_err, _, text) = hub_mcp_call(
            &fx.router,
            &uri,
            tok,
            "run_check",
            json!({ "job_id": job_id, "wait_secs": 10 }),
        )
        .await;
        assert!(
            is_err,
            "{label} must receive HEAD-moved error, got ok: {text}"
        );
        assert!(
            text.contains("changed from"),
            "{label} error must report commit change, got: {text}"
        );
        assert!(
            text.matches("invalid configuration:").count() <= 1,
            "{label} error must NOT double-prefix 'invalid configuration:', got: {text}"
        );
    }

    assert_eq!(
        fx.jig_runs(),
        1,
        "HEAD-moved shared check must still execute jig exactly once"
    );
}

// ---------------------------------------------------------------------------
// INV-CJ-7: force=true bypasses both in-flight deduplication and clean-commit cache
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inv_cj7_force_true_bypasses_in_flight_and_cache() {
    let fx = GatedHubFixture::new("run-inv-cj7", 0);
    let uri = fx.mcp_uri();
    let tok_b1 = fx.token("builder-1");

    // 1. Start normal (force=false) check via Hub proxy.
    let r1 = fx.router.clone();
    let u1 = uri.clone();
    let t1 = tok_b1.clone();
    let normal_start = tokio::spawn(async move {
        hub_mcp_call(
            &r1,
            &u1,
            &t1,
            "run_check",
            json!({ "mode": "full", "force": false, "wait_secs": 1 }),
        )
        .await
    });

    assert!(
        wait_for_condition_async(BOUNDED_WAIT, || fx.started_file.is_file()).await,
        "normal check jig never started"
    );

    // 2. While normal check is in-flight, start force=true check via Hub proxy.
    let r2 = fx.router.clone();
    let u2 = uri.clone();
    let t2 = tok_b1.clone();
    let forced_start = tokio::spawn(async move {
        hub_mcp_call(
            &r2,
            &u2,
            &t2,
            "run_check",
            json!({ "mode": "full", "force": true, "wait_secs": 1 }),
        )
        .await
    });

    let (e1, b1, txt1) = tokio::time::timeout(BOUNDED_WAIT, normal_start)
        .await
        .expect("normal start timeout")
        .expect("normal start panic");
    let (e2, b2, txt2) = tokio::time::timeout(BOUNDED_WAIT, forced_start)
        .await
        .expect("forced start timeout")
        .expect("forced start panic");
    assert!(!e1, "normal start failed: {txt1}");
    assert!(!e2, "forced start failed: {txt2}");
    let id1 = b1["job_id"].as_str().expect("id1").to_owned();
    let id2 = b2["job_id"].as_str().expect("id2").to_owned();
    assert_ne!(
        id1, id2,
        "force=true must NOT join an in-flight clean-commit job"
    );

    fx.release_jig();

    let (de1, db1, dt1) = hub_mcp_call(
        &fx.router,
        &uri,
        &tok_b1,
        "run_check",
        json!({ "job_id": id1, "wait_secs": 10 }),
    )
    .await;
    let (de2, db2, dt2) = hub_mcp_call(
        &fx.router,
        &uri,
        &tok_b1,
        "run_check",
        json!({ "job_id": id2, "wait_secs": 10 }),
    )
    .await;
    assert!(!de1, "normal resume failed: {dt1}");
    assert!(!de2, "forced resume failed: {dt2}");
    assert_eq!(db1["status"], "pass");
    assert_eq!(db2["status"], "pass");
    assert_eq!(
        fx.jig_runs(),
        2,
        "normal + concurrent force=true must run jig twice"
    );

    // 3. Cached clean commit: force=false hits SQLite cache (stays at 2), force=true re-runs (3).
    let (ce, cb, ct) = hub_mcp_call(
        &fx.router,
        &uri,
        &tok_b1,
        "run_check",
        json!({ "mode": "full", "force": false, "wait_secs": 10 }),
    )
    .await;
    assert!(!ce, "cached check failed: {ct}");
    assert_eq!(cb["status"], "pass");
    assert_eq!(fx.jig_runs(), 2, "force=false must hit clean-commit cache");

    fx.reset_gate();
    fx.release_jig();
    let (fe, fb, ft) = hub_mcp_call(
        &fx.router,
        &uri,
        &tok_b1,
        "run_check",
        json!({ "mode": "full", "force": true, "wait_secs": 10 }),
    )
    .await;
    assert!(!fe, "forced post-cache check failed: {ft}");
    assert_eq!(fb["status"], "pass");
    assert_eq!(
        fx.jig_runs(),
        3,
        "force=true must bypass clean-commit cache and run jig again"
    );
}

// ---------------------------------------------------------------------------
// INV-CJ-8: Cold-cache SwarmHub::resolve_run_broker concurrent single-instance
// ---------------------------------------------------------------------------

#[test]
fn inv_cj8_cold_resolve_run_broker_concurrent_single_instance() {
    let tmp = TempDir::new().expect("tempdir");
    let hub_home = crate::with_saved_models(tmp.path().join("hub-home"));
    let repo_dir = tmp.path().join("repo");
    fs::create_dir_all(&repo_dir).expect("mkdir repo");
    fs::write(repo_dir.join("README.md"), "# cold resolve test\n").expect("write README");
    git(&repo_dir, &["init", "-q"]);
    git(&repo_dir, &["add", "-A"]);
    git(&repo_dir, &["commit", "-q", "-m", "init"]);

    // Prepare 5 distinct cold historical runs on disk before opening the Hub.
    let run_ids: Vec<String> = (0..5).map(|i| format!("cold-run-{i}")).collect();
    for run_id in &run_ids {
        let run_dir = repo_dir.join(".swarm/runs").join(run_id);
        fs::create_dir_all(&run_dir).expect("mkdir run_dir");
        let _ = SwarmBroker::open_with_models_config(
            repo_dir.clone(),
            run_dir,
            ModelsConfig::default(),
        )
        .expect("seed run.db");
    }

    let hub = Arc::new(SwarmHub::open(hub_home, Arc::new(NoopExecutor)).expect("open hub"));
    let registered = hub.register_repo(&repo_dir).expect("register repo");

    const THREADS: usize = 8;
    for run_id in &run_ids {
        let barrier = Arc::new(StdBarrier::new(THREADS));
        let mut handles = Vec::with_capacity(THREADS);
        for _ in 0..THREADS {
            let h = Arc::clone(&hub);
            let b = Arc::clone(&barrier);
            let repo_id = registered.id.clone();
            let rid = run_id.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                h.resolve_run_broker(&repo_id, &rid)
            }));
        }

        let mut brokers = Vec::with_capacity(THREADS);
        for handle in handles {
            let broker = handle
                .join()
                .expect("resolve_run_broker thread panicked")
                .expect("cold resolve_run_broker must succeed");
            brokers.push(broker);
        }

        let first = &brokers[0];
        for (idx, other) in brokers.iter().enumerate().skip(1) {
            assert!(
                Arc::ptr_eq(first, other),
                "cold resolve_run_broker({run_id}) thread {idx} returned a distinct Arc<SwarmBroker>; concurrent callers must share one broker instance"
            );
            assert!(
                Arc::ptr_eq(first.check_jobs(), other.check_jobs()),
                "cold resolve_run_broker({run_id}) thread {idx} must share the exact same CheckJobRegistry"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// INV-CJ-9: Acyclic src/adapters/** module DAG & stable broker-owned registry
// ---------------------------------------------------------------------------

fn collect_rs_files(root: &Path, dir: &Path) -> Vec<SourceFile> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return out;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            out.extend(collect_rs_files(root, &path));
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let content = fs::read_to_string(&path).expect("read rs file");
            out.push(SourceFile { path: rel, content });
        }
    }
    out
}

#[test]
fn inv_cj9_adapters_module_dag_acyclic_and_broker_owns_stable_registry() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let files = collect_rs_files(&root, &root.join("src/adapters"));
    let cfg = BoundaryConfig {
        layers: vec![LayerSpec {
            name: "adapters".to_owned(),
            paths: vec!["src/adapters/**".to_owned()],
            pure: false,
        }],
        allowed_edges: Vec::new(),
        forbidden_edges: Vec::new(),
        forbidden_core_imports: Vec::new(),
        max_module_fan_out: None,
        forbidden_manifest_deps: BTreeMap::new(),
    };
    let cycles: Vec<_> = check_intra_layer_modules(&cfg, &files)
        .into_iter()
        .filter(|f| f.kind == FindingKind::ModuleCycle)
        .collect();
    assert!(
        cycles.is_empty(),
        "src/adapters/** must have ZERO intra-layer module cycles (including broker <-> check_jobs): {cycles:?}"
    );

    // SwarmBroker owns one stable Arc<CheckJobRegistry> shared across clones.
    let tmp = TempDir::new().expect("tempdir");
    let (broker, _) = SwarmBroker::open_in_memory_with_models_config(
        tmp.path().to_path_buf(),
        tmp.path().to_path_buf(),
        ModelsConfig::default(),
    )
    .expect("open in-memory broker");
    let cloned = broker.clone();
    assert!(
        Arc::ptr_eq(broker.check_jobs(), cloned.check_jobs()),
        "cloned SwarmBroker must share the exact same Arc<CheckJobRegistry>"
    );

    // Helper sanity check: wait_for_condition returns promptly when already true.
    assert!(wait_for_condition(SHORT_WAIT, || true));
}
