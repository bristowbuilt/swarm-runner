//! PDD Contract-tier proof suite for PR #32 final review cleanup:
//! 1. Single shared spawn-blocked hint resolver with generic fallback for unknown `acp` providers.
//! 2. Dedicated 8 s `PREFLIGHT_TIMEOUT` constant and plain preflight error copy.
//! 3. `gc::report` treats `"paused"` identically to `"interrupted"`.
//! 4. Plain non-technical paused-run wording in `broker_progress` and `hub/lifecycle`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "PDD contract suite asserts invariants directly for counterexample diagnostics"
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use chrono::Utc;
use proptest::{prelude::*, test_runner::RngSeed};
use tempfile::TempDir;
use tokio::sync::watch;

use swarm_runner::adapters::{
    broker::{AddWorkerParams, RunState, SwarmBroker, TicketStatus},
    drivers::{BoxTurnFuture, TurnExecutor, TurnRequest},
    hub::{AdvisorStore, RunRecord, SwarmHub},
    provider::ProviderError,
    providers::{
        PREFLIGHT_CANCELLED_ERROR, PREFLIGHT_TIMEOUT, resolve_spawn_fix_hint,
        spawn_preflight_fix_hint,
    },
    supervisor::{AttachedRunOptions, SwarmSupervisor},
};
use swarm_runner::cli::gc;
use swarm_runner::core::{
    board::SpawnFailureSnapshot,
    providers::{ModelsConfig, ProviderId},
    ticket::Ticket,
    types::{MemberName, ProofTier, RoleId, Seq, WorkflowMode, WorkspaceMode},
};

const SEED: RngSeed = RngSeed::Fixed(0x5052_3332_2026_0001);
const FAKE_ERR: &str = "failed to execute tool binary";

fn init_git_repo(dir: &Path) {
    let git = |args: &[&str]| {
        let st = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git");
        assert!(st.success(), "git {args:?} failed");
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "pdd-pr32@local"]);
    git(&["config", "user.name", "PDD PR32"]);
    fs::write(dir.join("README.md"), "# PR32\n").expect("readme");
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);
}

fn synthetic_tool_path(leaf: &str) -> PathBuf {
    PathBuf::from("opt").join("tools").join(leaf)
}

fn run_dir_for(repo: &Path, run_id: &str) -> PathBuf {
    repo.join(".swarm").join("runs").join(run_id)
}

fn seed_run_record(store: &AdvisorStore, run_id: &str, run_dir: &Path, status: &str) {
    let now = Utc::now().to_rfc3339();
    store
        .upsert_run_record(&RunRecord {
            run_id: run_id.to_owned(),
            title: format!("Run {run_id}"),
            goal: "PR32 cleanup contract".to_owned(),
            run_dir: run_dir.display().to_string(),
            proof_tier: ProofTier::Contract,
            workflow_mode: WorkflowMode::Standard,
            status: status.to_owned(),
            started_at_utc: now.clone(),
            finished_at_utc: Some(now),
            summary: String::new(),
        })
        .expect("upsert run record");
}

struct FailingExec(AtomicUsize, String);

impl FailingExec {
    fn new(program_path: String) -> Self {
        Self(AtomicUsize::new(0), program_path)
    }
}

impl TurnExecutor for FailingExec {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        if req.member.as_str() != "advisor" {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
        let member = req.member.to_string();
        let reason = format!("failed to spawn acp (resolved: {}): {FAKE_ERR}", self.1);
        Box::pin(async move { Err(ProviderError::SpawnFailed { member, reason }) })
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
    fn inv_1_shared_hint_resolver_unknown_acp_gets_generic_hint(
        unknown_provider in prop_oneof![
            Just(None),
            Just(Some(String::new())),
            Just(Some("   ".to_owned())),
            Just(Some("custom-acp".to_owned())),
            "[a-z]{3,10}-acp".prop_map(Some),
        ],
        driver in prop_oneof![
            Just(None),
            Just(Some("acp".to_owned())),
            Just(Some("ACP".to_owned())),
            Just(Some("unknown-driver".to_owned())),
        ],
        leaf in "[a-z0-9_-]{3,12}",
        err in prop_oneof![
            Just("batch file arguments are invalid".to_owned()),
            Just("os error 206".to_owned()),
            Just("os error 193".to_owned()),
            Just("no such file or directory".to_owned()),
            Just("permission denied".to_owned()),
            Just("timed out after 8s".to_owned()),
            "[a-zA-Z0-9 :_-]{5,24}",
        ],
    ) {
        let path = synthetic_tool_path(&leaf);
        let hint = resolve_spawn_fix_hint(
            unknown_provider.as_deref(),
            driver.as_deref(),
            &path,
            &err,
        );
        let lower = hint.to_ascii_lowercase();
        let shown = path.display().to_string();
        prop_assert!(!hint.trim().is_empty(), "generic hint must be non-empty");
        prop_assert!(hint.contains(&shown), "hint must include `{shown}`: {hint}");
        prop_assert!(!lower.contains("antigravity"), "unknown/acp must not get Antigravity hint: {hint}");
        prop_assert!(!lower.contains("launch preflight"), "must not mention 'launch preflight': {hint}");
    }

    #[test]
    fn inv_1_shared_hint_resolver_known_providers_and_opencode_acp(
        pidx in 0usize..6,
        leaf in "[a-z0-9_-]{3,12}",
        err in prop_oneof![
            Just("os error 2".to_owned()),
            Just("permission denied".to_owned()),
            Just("timed out after 8s".to_owned()),
            Just("unexpected exit status 1".to_owned()),
        ],
    ) {
        let provider = ProviderId::ALL[pidx];
        let path = synthetic_tool_path(&leaf);
        let expected = spawn_preflight_fix_hint(provider, &path, &err);

        let via_provider = resolve_spawn_fix_hint(
            Some(&format!(" {} ", provider.as_str().to_ascii_uppercase())),
            Some(provider.default_driver()),
            &path,
            &err,
        );
        prop_assert_eq!(via_provider, expected.clone());

        if provider != ProviderId::Antigravity {
            let via_driver = resolve_spawn_fix_hint(None, Some(provider.as_str()), &path, &err);
            prop_assert_eq!(via_driver, expected);
        }

        let opencode_hint = resolve_spawn_fix_hint(Some("opencode"), Some("acp"), &path, &err);
        prop_assert_eq!(&opencode_hint, &spawn_preflight_fix_hint(ProviderId::Opencode, &path, &err));
        prop_assert!(!opencode_hint.to_ascii_lowercase().contains("antigravity"));
    }

    #[test]
    fn inv_2_preflight_timeout_is_8s_and_error_copy_is_plain(
        pidx in 0usize..6,
        leaf in "[a-z0-9_-]{3,12}",
        secs in 1u64..30,
    ) {
        prop_assert_eq!(PREFLIGHT_TIMEOUT, Duration::from_secs(8));
        prop_assert_eq!(PREFLIGHT_CANCELLED_ERROR, "couldn't check this tool");
        prop_assert!(!PREFLIGHT_CANCELLED_ERROR.to_ascii_lowercase().contains("preflight"));

        let path = synthetic_tool_path(&leaf);
        let timeout_err = format!("timed out after {secs}s");
        let hint = spawn_preflight_fix_hint(ProviderId::ALL[pidx], &path, &timeout_err);
        let lower = hint.to_ascii_lowercase();
        prop_assert!(lower.contains("timed out while checking it starts"), "plain wording: {hint}");
        prop_assert!(!lower.contains("launch preflight"), "no 'launch preflight': {hint}");
    }
}

#[tokio::test]
async fn inv_1_supervisor_unknown_acp_spawn_blocked_never_suggests_antigravity() {
    let tmp = TempDir::new().expect("tempdir");
    let (repo_dir, run_dir) = (tmp.path().join("repo"), tmp.path().join("run"));
    fs::create_dir_all(&repo_dir).expect("mkdir");
    init_git_repo(&repo_dir);

    let mut cfg = ModelsConfig::default();
    cfg.defaults.driver = "acp".to_owned();
    cfg.defaults.provider = "custom-acp".to_owned();
    cfg.defaults.model = "default".to_owned();

    let (broker, tok) =
        SwarmBroker::open_with_models_config(repo_dir, run_dir, cfg).expect("broker");
    let broker = Arc::new(broker);
    let fake_bin = synthetic_tool_path("opencode").display().to_string();
    let exec = Arc::new(FailingExec::new(fake_bin.clone()));
    let (_tx, rx) = watch::channel(false);
    let opts = AttachedRunOptions {
        goal: "Verify generic hint on unknown ACP driver".to_owned(),
        mcp_url: "http://127.0.0.1:0/mcp".to_owned(),
        board_url: "http://127.0.0.1:0/board".to_owned(),
        coord_token: tok,
        driver_override: Some("acp".to_owned()),
        model_override: Some("default".to_owned()),
        watchdog_interval: Duration::from_secs(60),
        resume: false,
    };
    let sup = SwarmSupervisor::new(Arc::clone(&exec));
    let summary = tokio::time::timeout(
        Duration::from_secs(15),
        sup.run_attached(Arc::clone(&broker), opts, rx),
    )
    .await
    .expect("pause within 15s");
    assert!(summary.spawn_paused.is_some());
    assert_eq!(exec.0.load(Ordering::SeqCst), 3);

    let posts = broker
        .read_board(&MemberName::coordinator(), Seq::ZERO, Some("*"), 200)
        .expect("board");
    let post = posts
        .iter()
        .find(|p| p.text.contains("[spawn-blocked]"))
        .expect("expected [spawn-blocked] board post");
    assert!(
        post.text.contains("Suggested fix:") && post.text.contains(&fake_bin),
        "board post must include suggested fix and binary path:\n{}",
        post.text
    );
    assert!(
        !post.text.to_ascii_lowercase().contains("antigravity"),
        "supervisor spawn-blocked note for unknown/opencode acp must never mention Antigravity:\n{}",
        post.text
    );
}

#[cfg(unix)]
#[test]
fn inv_2_unix_preflight_tolerates_4s_cold_launch_under_8s_timeout() {
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt;
    use swarm_runner::adapters::providers::run_spawn_preflight;

    let tmp = TempDir::new().expect("tempdir");
    let slow_cli = tmp.path().join("slow-cold-claude");
    fs::write(
        &slow_cli,
        "#!/bin/sh\nsleep 4\necho \"claude 1.0.0\"\nexit 0\n",
    )
    .expect("write");
    fs::set_permissions(&slow_cli, fs::Permissions::from_mode(0o755)).expect("chmod");

    let out = run_spawn_preflight(ProviderId::Claude, &slow_cli, &BTreeMap::new());
    assert!(
        out.is_ready(),
        "4s cold launch must succeed under 8s PREFLIGHT_TIMEOUT (not fail at 3s PROBE_TIMEOUT): {out:?}"
    );
}

#[test]
fn inv_3_gc_treats_paused_identically_to_interrupted() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir");
    // git reports long paths; a Windows TEMP can be 8.3 (`RUNNER~1`), so compare in long form.
    let repo = swarm_runner::adapters::platform::canonicalize(&repo).expect("canonicalize");
    init_git_repo(&repo);

    let open_and_branch = |run_id: &str, worker: &str| {
        let rdir = run_dir_for(&repo, run_id);
        let (broker, _) = SwarmBroker::open_with_models_config(
            repo.clone(),
            rdir.clone(),
            ModelsConfig::default(),
        )
        .expect("open broker");
        let added = broker
            .add_worker(
                &MemberName::coordinator(),
                AddWorkerParams {
                    name: worker.to_owned(),
                    role: RoleId::Builder,
                    brief: "work".to_owned(),
                    model: None,
                    workspace: WorkspaceMode::Share,
                    owned_paths: Vec::new(),
                    channels: Vec::new(),
                    fork: None,
                },
            )
            .expect("add worker");
        let wt = PathBuf::from(added.workspace_path);
        let branch_out = Command::new("git")
            .args(["symbolic-ref", "--short", "HEAD"])
            .current_dir(&wt)
            .output()
            .expect("git symbolic-ref");
        assert!(branch_out.status.success(), "git symbolic-ref failed");
        let branch = String::from_utf8_lossy(&branch_out.stdout)
            .trim()
            .to_owned();
        (rdir, wt, branch)
    };

    let (paused_dir, paused_wt, paused_branch) = open_and_branch("run-paused", "w-paused");
    let (int_dir, int_wt, int_branch) = open_and_branch("run-interrupted", "w-interrupted");

    let store = AdvisorStore::open(&repo).expect("store");
    seed_run_record(&store, "run-paused", &paused_dir, "paused");
    seed_run_record(&store, "run-interrupted", &int_dir, "interrupted");

    let report = gc::report(&repo).expect("gc report");
    let paused_wt_str = paused_wt.display().to_string();
    let int_wt_str = int_wt.display().to_string();
    for (label, needle) in [
        ("paused worktree", paused_wt_str.as_str()),
        ("paused branch", paused_branch.as_str()),
        ("interrupted worktree", int_wt_str.as_str()),
        ("interrupted branch", int_branch.as_str()),
    ] {
        let item = report
            .items
            .iter()
            // git lists worktree paths with `/` on Windows too.
            .find(|it| {
                it.what
                    .replace('\\', "/")
                    .contains(&needle.replace('\\', "/"))
            })
            .unwrap_or_else(|| panic!("missing gc item {needle:?} in {:?}", report.items));
        let lower = item.why.to_ascii_lowercase();
        assert!(!item.safe, "{label} must be kept: {item:?}");
        assert!(
            !lower.contains("does not recognise") && !lower.contains("does not recognize"),
            "{label} must be a recognised resumable status, got: {}",
            item.why
        );
        assert!(
            lower.contains("can be resumed"),
            "{label} must explain it can be resumed, got: {}",
            item.why
        );
    }
}

#[test]
fn inv_4_plain_paused_wording_in_broker_progress_and_hub_lifecycle() {
    let tmp = TempDir::new().expect("tempdir");
    let (hub_home, repo_dir) = (tmp.path().join("hub-home"), tmp.path().join("repo"));
    fs::create_dir_all(&hub_home).expect("hub_home");
    fs::create_dir_all(&repo_dir).expect("repo_dir");
    init_git_repo(&repo_dir);
    fs::write(
        hub_home.join("models.toml"),
        "[defaults]\ndriver = \"acp\"\nprovider = \"custom-acp\"\nmodel = \"default\"\n",
    )
    .expect("models.toml");

    let run_id = "run-paused-copy";
    let rdir = run_dir_for(&repo_dir, run_id);
    let (broker, _) = SwarmBroker::open_with_models_config(
        repo_dir.clone(),
        rdir.clone(),
        ModelsConfig::default(),
    )
    .expect("broker");
    broker
        .set_tickets(&[Ticket::new(
            "t1",
            "Ticket One",
            WorkflowMode::Standard,
            Vec::new(),
        )])
        .expect("set_tickets");

    let now = Utc::now();
    let paused = broker
        .run_progress(&[], &RunState::ended("paused", Some(now)), now)
        .expect("paused progress");
    let t1 = paused.tickets.iter().find(|t| t.id == "t1").expect("t1");
    assert_eq!(t1.status, TicketStatus::Stopped);
    let reason = t1.reason.as_deref().unwrap_or("");
    let reason_lo = reason.to_ascii_lowercase();
    assert_ne!(reason, "The run ended before this ticket was finished");
    assert!(
        !reason_lo.contains("ended before") && !reason_lo.contains("consecutive spawn"),
        "paused ticket reason must use plain paused wording: {reason:?}"
    );
    assert!(
        reason_lo.contains("paused"),
        "paused ticket reason must explain that the run is paused: {reason:?}"
    );

    let stopped = broker
        .run_progress(&[], &RunState::ended("stopped", Some(now)), now)
        .expect("stopped progress");
    assert_eq!(
        stopped.tickets[0].reason.as_deref(),
        Some("The run ended before this ticket was finished")
    );
    let interrupted = broker
        .run_progress(&[], &RunState::ended("interrupted", Some(now)), now)
        .expect("interrupted progress");
    assert_eq!(
        interrupted.tickets[0].reason.as_deref(),
        Some("The run was interrupted before this ticket was finished; you can resume it")
    );

    let tool_path = synthetic_tool_path("opencode").display().to_string();
    let hub =
        SwarmHub::open(hub_home, Arc::new(FailingExec::new(tool_path.clone()))).expect("open hub");
    let reg = hub.register_repo(&repo_dir).expect("register repo");
    let store = AdvisorStore::open(&repo_dir).expect("store");
    seed_run_record(&store, run_id, &rdir, "paused");

    let snap = SpawnFailureSnapshot {
        member: MemberName::parse_any("builder-1").expect("builder-1"),
        program_path: tool_path.clone(),
        error: FAKE_ERR.to_owned(),
        failures: 3,
    };
    let esc = hub
        .ensure_spawn_blocked_escalation(&reg.id, run_id, &snap)
        .expect("ensure_spawn_blocked_escalation");

    let title = esc.user_title.as_deref().unwrap_or("");
    let title_lo = title.to_ascii_lowercase();
    assert!(
        title.starts_with("Paused — can't start ") && title.len() > "Paused — can't start ".len(),
        "expected 'Paused — can't start <tool>', got: {title:?}"
    );
    assert!(
        !title_lo.contains("consecutive spawn")
            && !title_lo.contains("process spawn")
            && !title.contains("Swarm interrupted"),
        "escalation title must use plain wording: {title:?}"
    );

    let summary = esc.user_summary.as_deref().unwrap_or("");
    let summary_lo = summary.to_ascii_lowercase();
    assert!(
        summary.contains("Couldn't start builder-1 3 times in a row"),
        "expected plain 'Couldn't start builder-1 3 times in a row' in summary:\n{summary}"
    );
    assert!(
        !summary_lo.contains("consecutive spawn")
            && !summary_lo.contains("consecutive process spawn"),
        "escalation summary must not contain technical spawn-failure jargon:\n{summary}"
    );
    assert!(
        summary.contains(&tool_path) && summary.contains(FAKE_ERR),
        "escalation summary must include executable path and error:\n{summary}"
    );
    assert!(
        !summary_lo.contains("antigravity"),
        "unknown acp escalation summary must never mention Antigravity:\n{summary}"
    );
}
