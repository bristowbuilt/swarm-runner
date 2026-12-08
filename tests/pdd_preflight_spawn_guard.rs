//! PDD Layer 1 proof suite for T4: Honest Spawn Preflight & 3-Strike Spawn-Failure Pause
//! (`campaign-t4-batch-4-5-13-14-honest-spawn`, Proof Tier: `Stateful`).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "PDD proof suite uses expect/unwrap/panic for explicit counterexample diagnostics"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use proptest::{prelude::*, test_runner::RngSeed};
use tempfile::TempDir;
use tokio::sync::watch;

use swarm_runner::adapters::{
    broker::{BrokerEvent, SwarmBroker},
    drivers::{BoxTurnFuture, TurnExecutor, TurnRequest},
    hub::{AdvisorStore, SwarmHub},
    provider::ProviderError,
    providers::{
        SpawnPreflightOutcome, evaluate_provider_preflight, run_spawn_preflight,
        spawn_preflight_fix_hint,
    },
    supervisor::{AttachedRunOptions, SwarmSupervisor},
};
use swarm_runner::core::{
    board::{
        BoardPost, DEFAULT_SPAWN_FAILURE_PAUSE_THRESHOLD, MemberRecord, SpawnFailureAction,
        SpawnFailureSnapshot, SpawnFailureTracker, StallDiagnosis,
        classify_spawn_failure_threshold, diagnose_stall, diagnose_stall_with_spawn_state,
        format_spawn_blocked_summary, parse_spawn_blocked_post,
    },
    escalation::{EscalationCategory, EscalationStatus},
    providers::{ModelsConfig, ProviderId},
    types::{
        ChannelName, MemberName, MemberState, ProofTier, RoleId, Seq, WakeMode, WorkspaceMode,
    },
};

const SEED: RngSeed = RngSeed::Fixed(0x5434_1314_2026_0001);
const FAKE_PATH: &str = "/fake/npm/claude.cmd";
const FAKE_ERR: &str = "batch file arguments are invalid";

fn member_record(name: &str, role: RoleId) -> MemberRecord {
    MemberRecord {
        name: MemberName::parse_any(name).expect("valid member"),
        role,
        parent: (name != "coordinator").then(MemberName::coordinator),
        model: "opus".to_owned(),
        workspace_mode: WorkspaceMode::Inherit,
        workspace_path: "/tmp/ws".to_owned(),
        channels: vec![ChannelName::main()],
        state: MemberState::Waiting,
        wake_mode: WakeMode::Mentions,
        wait_since: Seq::ZERO,
        last_read_seq: Seq::ZERO,
        last_post_seq: Seq::ZERO,
        last_error: None,
        owned_paths: Vec::new(),
    }
}

fn init_git_repo(dir: &Path) {
    let git = |a: &[&str]| {
        assert!(
            Command::new("git")
                .args(a)
                .current_dir(dir)
                .status()
                .expect("git")
                .success()
        );
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "pdd-t4@local"]);
    git(&["config", "user.name", "PDD T4"]);
    std::fs::write(dir.join("README.md"), "# T4\n").expect("readme");
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);
}

struct AlwaysSpawnFailExecutor(AtomicUsize);

impl AlwaysSpawnFailExecutor {
    fn new() -> Self {
        Self(AtomicUsize::new(0))
    }
    fn swarm_attempts(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

impl TurnExecutor for AlwaysSpawnFailExecutor {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        if req.member.as_str() != "advisor" {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
        let member = req.member.to_string();
        let reason = format!("failed to spawn claude (resolved: {FAKE_PATH}): {FAKE_ERR}");
        Box::pin(async move { Err(ProviderError::SpawnFailed { member, reason }) })
    }
}

// INV-T4-1..3 seeded property tests
proptest! {
    #![proptest_config(ProptestConfig { rng_seed: SEED, cases: 96, failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn inv_t4_1_classify_threshold_monotonic_and_zero_retryable(
        a in 0u32..64, b in 0u32..64, threshold in 0u32..16,
    ) {
        prop_assert_eq!(DEFAULT_SPAWN_FAILURE_PAUSE_THRESHOLD, 3);
        prop_assert_eq!(classify_spawn_failure_threshold(0, threshold), SpawnFailureAction::Retryable);
        let eff = threshold.max(1);
        let (lo, hi) = (a.min(b), a.max(b));
        let lo_act = classify_spawn_failure_threshold(lo, threshold);
        let hi_act = classify_spawn_failure_threshold(hi, threshold);
        let want = if lo < eff { SpawnFailureAction::Retryable } else { SpawnFailureAction::PauseAndEscalate };
        prop_assert_eq!(lo_act, want);
        if lo_act == SpawnFailureAction::PauseAndEscalate {
            prop_assert_eq!(hi_act, SpawnFailureAction::PauseAndEscalate);
        }
    }

    #[test]
    fn inv_t4_1_tracker_resets_on_success_and_claims_once(
        events in proptest::collection::vec((any::<bool>(), 0usize..3), 1..40),
    ) {
        let members = [
            MemberName::coordinator(),
            MemberName::parse_any("builder-1").expect("b1"),
            MemberName::parse_any("reviewer-1").expect("r1"),
        ];
        let mut tracker = SpawnFailureTracker::with_default_threshold();
        let (mut model_global, mut model_per) = (0u32, BTreeMap::<MemberName, u32>::new());
        for (is_fail, idx) in events {
            let member = members[idx].clone();
            if is_fail {
                model_global = model_global.saturating_add(1);
                let per = model_per.entry(member.clone()).or_insert(0);
                *per = per.saturating_add(1);
                let eff = (*per).max(model_global);
                let act = tracker.record_spawn_failure(member.clone(), FAKE_PATH, FAKE_ERR);
                let want = if eff < 3 { SpawnFailureAction::Retryable } else { SpawnFailureAction::PauseAndEscalate };
                prop_assert_eq!(act, want);
                prop_assert_eq!(tracker.consecutive_spawn_failures, model_global);
                prop_assert_eq!(tracker.consecutive_failures_for(&member), *per);
                if want == SpawnFailureAction::PauseAndEscalate {
                    prop_assert!(tracker.is_blocked());
                    let first = tracker.claim_escalation_once();
                    prop_assert!(tracker.claim_escalation_once().is_none());
                    if let Some(snap) = first {
                        prop_assert_eq!(snap.failures, eff);
                    }
                }
            } else {
                model_global = 0;
                model_per.remove(&member);
                tracker.record_success(&member);
                prop_assert_eq!((tracker.consecutive_spawn_failures, tracker.consecutive_failures_for(&member)), (0, 0));
            }
        }
    }

    #[test]
    fn inv_t4_2_diagnose_stall_returns_spawn_blocked_never_global_idle(
        failures in 3u32..12, include_worker in any::<bool>(),
    ) {
        let mut members = vec![member_record("coordinator", RoleId::Coordinator)];
        if include_worker { members.push(member_record("builder-1", RoleId::Builder)); }
        let member = if include_worker {
            MemberName::parse_any("builder-1").expect("b1")
        } else {
            MemberName::coordinator()
        };
        let path = r"C:\Users\me\AppData\Roaming\npm\claude.cmd";
        let mut tracker = SpawnFailureTracker::with_default_threshold();
        for _ in 0..failures { tracker.record_spawn_failure(member.clone(), path, FAKE_ERR); }
        let expected = StallDiagnosis::SpawnBlocked {
            member, program_path: path.to_owned(), error: FAKE_ERR.to_owned(), failures,
        };
        prop_assert_eq!(
            diagnose_stall_with_spawn_state(&members, &[], &BTreeSet::new(), Some(&tracker)),
            expected.clone()
        );
        let snap = tracker.blocked_snapshot().expect("snapshot").clone();
        let summary = format_spawn_blocked_summary(&snap);
        prop_assert_eq!(parse_spawn_blocked_post(&summary), Some(snap));
        let post = BoardPost::new(
            Seq(1), "2026-12-08T00:00:00Z".to_owned(), ChannelName::main(),
            MemberName::coordinator(), format!("[escalation:unrecoverable_failure] {summary}"),
        );
        let board_diag = diagnose_stall(&members, &[post]);
        prop_assert!(!matches!(board_diag, StallDiagnosis::GlobalIdle { .. }), "got {board_diag:?}");
        prop_assert_eq!(board_diag, expected);
    }

    #[test]
    fn inv_t4_3_evaluate_provider_preflight_requires_auth_and_spawn_ready(
        provider_idx in 0usize..6, auth_ready in any::<bool>(), preflight_ok in any::<bool>(),
        leaf in "[a-z0-9_-]{3,16}", err_msg in "[a-zA-Z0-9 :_-]{5,32}",
    ) {
        let provider = ProviderId::ALL[provider_idx];
        let path = PathBuf::from(format!("/opt/tools/{leaf}"));
        let hint = "Reinstall CLI or update PATH in Settings.";
        let preflight = if preflight_ok {
            SpawnPreflightOutcome::Ready { resolved_path: path.clone() }
        } else {
            SpawnPreflightOutcome::Failed {
                resolved_path: path.clone(), error: err_msg.clone(), fix_hint: hint.to_owned(),
            }
        };
        let (ready, detail) =
            evaluate_provider_preflight(provider, auth_ready, &preflight, "ready", "sign in");
        prop_assert_eq!(ready, auth_ready && preflight_ok);
        if !preflight_ok {
            prop_assert!(!ready);
            prop_assert!(detail.contains(path.to_string_lossy().as_ref()));
            prop_assert!(detail.contains(&err_msg));
            prop_assert!(detail.contains(hint));
        }
    }
}

#[test]
fn inv_t4_1_mixed_provider_worker_pauses_despite_coordinator_success() {
    let (coord, builder) = (
        MemberName::coordinator(),
        MemberName::parse_any("builder-1").expect("b1"),
    );
    let mut tracker = SpawnFailureTracker::with_default_threshold();
    for _ in 0..2 {
        assert_eq!(
            tracker.record_spawn_failure(builder.clone(), r"C:\npm\claude.cmd", "os error 206"),
            SpawnFailureAction::Retryable
        );
    }
    tracker.record_success(&coord);
    assert_eq!(tracker.consecutive_failures_for(&builder), 2);
    assert_eq!(
        tracker.record_spawn_failure(builder.clone(), r"C:\npm\claude.cmd", "os error 206"),
        SpawnFailureAction::PauseAndEscalate
    );
    let claimed = tracker.claim_escalation_once().expect("first claim");
    assert_eq!((claimed.member, claimed.failures), (builder, 3));
    assert!(tracker.claim_escalation_once().is_none());
}

#[test]
fn inv_t4_3_fix_hints_and_real_preflight_reject_missing_executable() {
    let p = Path::new(r"C:\Users\me\AppData\Roaming\npm\claude.cmd");
    for err in [
        FAKE_ERR,
        "os error 206: The filename or extension is too long",
        "os error 193: %1 is not a valid Win32 application",
        "No such file or directory (os error 2)",
        "Permission denied (os error 13)",
    ] {
        let hint = spawn_preflight_fix_hint(ProviderId::Claude, p, err);
        assert_ne!(hint.trim(), "");
    }
    let tmp = TempDir::new().expect("tempdir");
    let missing = tmp.path().join("definitely-missing-claude-binary");
    let out = run_spawn_preflight(ProviderId::Claude, &missing, &BTreeMap::new());
    let SpawnPreflightOutcome::Failed {
        resolved_path,
        error,
        fix_hint,
    } = &out
    else {
        panic!("missing binary must fail preflight");
    };
    assert!(
        resolved_path
            .to_string_lossy()
            .contains("definitely-missing-claude-binary")
    );
    assert_ne!(error.trim(), "");
    assert_ne!(fix_hint.trim(), "");
    let (ready, detail) =
        evaluate_provider_preflight(ProviderId::Claude, true, &out, "ready", "auth");
    assert!(!ready && detail.contains("definitely-missing-claude-binary"));
}

#[cfg(unix)]
#[test]
fn inv_t4_3_unix_preflight_distinguishes_runnable_from_non_executable() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().expect("tempdir");
    let (non_exec, runnable) = (
        tmp.path().join("non-exec-claude"),
        tmp.path().join("runnable-claude"),
    );
    std::fs::write(&non_exec, "#!/bin/sh\necho ok\n").expect("write");
    std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644)).expect("644");
    assert!(!run_spawn_preflight(ProviderId::Claude, &non_exec, &BTreeMap::new()).is_ready());
    std::fs::write(&runnable, "#!/bin/sh\necho \"claude 1.0.0\"\nexit 0\n").expect("write");
    std::fs::set_permissions(&runnable, std::fs::Permissions::from_mode(0o755)).expect("755");
    assert!(run_spawn_preflight(ProviderId::Claude, &runnable, &BTreeMap::new()).is_ready());
}

#[cfg(windows)]
#[test]
fn inv_t4_3_windows_preflight_reports_failed_shim_and_missing_exe() {
    let tmp = TempDir::new().expect("tempdir");
    let missing_out = run_spawn_preflight(
        ProviderId::Claude,
        &tmp.path().join("missing-claude.exe"),
        &BTreeMap::new(),
    );
    assert!(!missing_out.is_ready());
    let (r1, d1) =
        evaluate_provider_preflight(ProviderId::Claude, true, &missing_out, "ok", "auth");
    assert!(!r1 && d1.contains("missing-claude.exe"));

    let shim = tmp.path().join("broken-claude.cmd");
    std::fs::write(
        &shim,
        "@ECHO off\r\n\"%dp0%\\node_modules\\missing\\claude.exe\" %*\r\n",
    )
    .expect("shim");
    let shim_out = run_spawn_preflight(ProviderId::Claude, &shim, &BTreeMap::new());
    let SpawnPreflightOutcome::Failed {
        resolved_path,
        error,
        fix_hint,
    } = &shim_out
    else {
        panic!("broken .cmd shim must fail preflight");
    };
    assert_ne!(resolved_path.as_os_str(), "");
    assert_ne!(error.trim(), "");
    assert_ne!(fix_hint.trim(), "");
    let (r2, d2) = evaluate_provider_preflight(ProviderId::Claude, true, &shim_out, "ok", "auth");
    assert!(!r2 && (d2.contains("broken-claude.cmd") || d2.contains("claude.exe")));
}

// INV-T4-4: Supervisor 3-strike pause & single deduplicated `Needs You`
#[tokio::test]
async fn inv_t4_4_supervisor_pauses_after_three_spawn_failures_and_escalates_once() {
    let tmp = TempDir::new().expect("tempdir");
    let (repo_dir, run_dir) = (tmp.path().join("repo"), tmp.path().join("run"));
    std::fs::create_dir_all(&repo_dir).expect("mkdir");
    init_git_repo(&repo_dir);
    let (broker, coord_token) =
        SwarmBroker::open_with_models_config(repo_dir, run_dir, ModelsConfig::default())
            .expect("broker");
    let broker = Arc::new(broker);
    let mut events_rx = broker.subscribe_events();
    let executor = Arc::new(AlwaysSpawnFailExecutor::new());
    let supervisor = SwarmSupervisor::new(Arc::clone(&executor));
    let (_tx, rx) = watch::channel(false);

    let summary = tokio::time::timeout(
        Duration::from_secs(10),
        supervisor.run_attached(
            Arc::clone(&broker),
            AttachedRunOptions {
                goal: "Test 3-strike spawn guard".to_owned(),
                mcp_url: "http://127.0.0.1:0/mcp".to_owned(),
                board_url: "http://127.0.0.1:0/board".to_owned(),
                coord_token,
                driver_override: Some("claude".to_owned()),
                model_override: Some("opus".to_owned()),
                watchdog_interval: Duration::from_secs(60),
                resume: false,
            },
            rx,
        ),
    )
    .await
    .expect("must pause promptly after 3 consecutive spawn failures");

    assert!(!summary.completed && executor.swarm_attempts() == 3);
    let paused = summary.spawn_paused.expect("spawn_paused must be Some");
    assert_eq!(paused.failures, 3);
    assert!(paused.program_path.contains(FAKE_PATH) && paused.error.contains(FAKE_ERR));
    let posts = broker
        .read_board(&MemberName::coordinator(), Seq::ZERO, Some("*"), 200)
        .expect("board");
    let turn_errs = posts
        .iter()
        .filter(|p| p.text.contains("turn error:"))
        .count();
    assert!(turn_errs <= 1);
    let mut escs = Vec::new();
    while let Ok(ev) = events_rx.try_recv() {
        if let BrokerEvent::EscalationRequested(req) = ev {
            escs.push(req);
        }
    }
    assert_eq!(escs.len(), 1);
    assert_eq!(escs[0].category, EscalationCategory::UnrecoverableFailure);
    let text = format!(
        "{}\n{}",
        escs[0].summary,
        escs[0].details.as_deref().unwrap_or("")
    );
    assert!(text.contains(FAKE_PATH) && text.contains(FAKE_ERR));
    let diag = broker.check_stall().expect("stall");
    assert!(
        matches!(diag, StallDiagnosis::SpawnBlocked { failures: 3, .. }),
        "{diag:?}"
    );
}

#[tokio::test]
async fn inv_t4_4_hub_pauses_run_and_deduplicates_single_needs_you_escalation() {
    let tmp = TempDir::new().expect("tempdir");
    let (hub_home, repo_dir) = (tmp.path().join("hub-home"), tmp.path().join("repo"));
    std::fs::create_dir_all(&repo_dir).expect("mkdir repo");
    std::fs::create_dir_all(&hub_home).expect("mkdir hub");
    std::fs::write(
        hub_home.join("models.toml"),
        "[defaults]\ndriver = \"claude\"\nprovider = \"claude\"\nmodel = \"opus\"\n",
    )
    .expect("models.toml");
    init_git_repo(&repo_dir);

    let executor = Arc::new(AlwaysSpawnFailExecutor::new());
    let hub = Arc::new(SwarmHub::open(hub_home, Arc::clone(&executor)).expect("open hub"));
    let reg = hub.register_repo(&repo_dir).expect("register");
    let rec = hub
        .launch_swarm_direct(
            &reg.id,
            &reg,
            "Spawn guard",
            "Verify pause",
            ProofTier::Stateful,
        )
        .expect("launch");

    let store = AdvisorStore::open(&repo_dir).expect("store");
    let run_escs_of = || -> Vec<_> {
        store
            .list_escalations()
            .expect("escs")
            .into_iter()
            .filter(|e| e.run_id == rec.run_id)
            .collect()
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let (mut status, mut run_escs) = (String::new(), Vec::new());
    while tokio::time::Instant::now() < deadline {
        if let Ok(runs) = store.list_run_records()
            && let Some(r) = runs.into_iter().find(|r| r.run_id == rec.run_id)
        {
            status = r.status;
        }
        run_escs = run_escs_of();
        if status == "paused"
            && run_escs
                .iter()
                .any(|e| e.status == EscalationStatus::AwaitingUser)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    assert_eq!(
        (status.as_str(), executor.swarm_attempts(), run_escs.len()),
        ("paused", 3, 1)
    );
    assert_eq!(run_escs[0].status, EscalationStatus::AwaitingUser);
    let card = format!(
        "{}\n{}\n{}\n{}",
        run_escs[0].user_title.as_deref().unwrap_or(""),
        run_escs[0].user_summary.as_deref().unwrap_or(""),
        run_escs[0].coordinator_summary,
        run_escs[0].coordinator_details.as_deref().unwrap_or(""),
    );
    assert!(card.contains(FAKE_PATH) && card.contains(FAKE_ERR));
    let snap = SpawnFailureSnapshot {
        member: MemberName::coordinator(),
        program_path: FAKE_PATH.to_owned(),
        error: FAKE_ERR.to_owned(),
        failures: 3,
    };
    let dedup = hub
        .ensure_spawn_blocked_escalation(&reg.id, &rec.run_id, &snap)
        .expect("dedup");
    assert_eq!(
        (dedup.id, dedup.status),
        (run_escs[0].id.clone(), EscalationStatus::AwaitingUser)
    );
    assert_eq!(run_escs_of().len(), 1);
}
