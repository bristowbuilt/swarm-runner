//! PDD Specification for Ticket T2 (`feat-eval-layer1`):
//! Zero-Cost Longitudinal Swarm Telemetry Rollup (`swarm-runner eval`).
//!
//! Invariants:
//! - INV-EV-1 (Runtime Truth Stamps): `SwarmBroker::open_with_models_config` stamps
//!   `meta["swarm_runner_version"] = env!("CARGO_PKG_VERSION")`, RFC3339
//!   `meta["started_at_utc"]`, `meta["premature_parks"] = "0"`, and
//!   `meta["spec_revisions"] = "{}"` idempotently (preserving prior values on cold reopen so
//!   clean instrumented runs record real zeros without skewing medians, while pre-T2 legacy runs
//!   stay `None`); in-place `submit_pdd_spec_with_supersedes` revisions increment per-`spec_id`
//!   counts in `meta["spec_revisions"]` (`BTreeMap<String, u64>`) without counting initial
//!   submissions or rejected mutations; `SwarmBroker::record_run_finished(outcome)` stamps
//!   `meta["finished_at_utc"]` and `meta["run_outcome"]` (`completed | interrupted | stopped | failed`)
//!   and rejects invalid outcomes without clobbering prior state; and live `SwarmSupervisor`
//!   wiring increments `meta["premature_parks"]` inside `maybe_auto_continue` and stamps
//!   `record_run_finished` on completion and stop.
//! - INV-EV-2 (Read-Only Legacy Resilience & Advisor Join): `scan_repo_eval_snapshots` and
//!   `scan_repo_eval_snapshots_with_warnings` open every `<repo>/.swarm/runs/*/run.db`
//!   strictly read-only (never creating tables, running migrations, creating `-wal`/`-shm`
//!   when absent, or creating a 3rd SQLite DB), survive pre-v0.2 databases lacking
//!   `council_*`, `jev_receipts`, `pdd_specs`, `members.owned_paths_json`, or `advisor.db`,
//!   emit `None` (NEVER fake `0`/`0.0`) for unrecorded gates, derive `wall_clock_secs` from
//!   `messages.timestamp_utc` on legacy runs, preserve real observed zeros (`Some(0)`) for
//!   `premature_parks`, `spec_revisions_total`, and `human_escalations` on modern instrumented
//!   runs (and when `advisor.db` has `swarm_escalations`), accurately extract all 30
//!   `RunEvalSnapshot` fields + `advisor.db` left-joins (`run_records`, `swarm_escalations`,
//!   `pr_babysit_state`), and isolate corrupt `run.db` files with visible warnings while
//!   preserving all healthy runs.
//! - INV-EV-3 (Pure Rollup, Quantiles & Formatting): `quantile`, `summarize_optional_f64`,
//!   `is_spec_repin_id`, `build_eval_report`, and `format_eval_report_table` in `src/core/eval.rs`
//!   are 100% pure and deterministic: `None` observations never pull medians/p90s toward `0.0`,
//!   all-`None` series yield `None`, `--by-version` groups unversioned runs under `"unknown"`
//!   (ordered last), `--workflow-mode`, `--since-days`, and `--last` filter accurately, and
//!   table formatting renders missing metrics as `"-"` without fabricating zeros.
//! - INV-EV-4 (CLI & Desktop Dispatch): `swarm-runner eval [--target] [--by-version]
//!   [--workflow-mode] [--since-days] [--last] [--json]` is wired in `src/cli/mod.rs` and
//!   `classify_desktop_launch(&["eval"]) == DesktopLaunchMode::HeadlessCli`; `--json` emits
//!   valid `EvalReport` JSON strictly to `stdout` (with `null` for unrecorded fields) while
//!   corrupt-DB diagnostics go to `stderr`, and invalid targets or workflow modes exit `2`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::float_cmp,
    reason = "PDD acceptance specification asserts exact pass and fail paths explicitly"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use chrono::DateTime;
use clap::Parser;
use proptest::prelude::*;
use proptest::test_runner::{Config as ProptestConfig, RngSeed};
use rusqlite::{Connection, OpenFlags, params};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::{Barrier, watch};

use swarm_runner::adapters::broker::{AddWorkerParams, SwarmBroker};
use swarm_runner::adapters::config::ModelsConfig;
use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::eval::{
    scan_repo_eval_snapshots, scan_repo_eval_snapshots_with_warnings,
};
use swarm_runner::adapters::hub::{AdvisorStore, RunRecord};
use swarm_runner::adapters::mcp::build_mcp_router;
use swarm_runner::adapters::store::BoardStore;
use swarm_runner::adapters::supervisor::{AttachedRunOptions, SwarmSupervisor};
use swarm_runner::cli::{Cli, Commands};
use swarm_runner::core::council::{
    CouncilFinalVerdict, CouncilFindingView, CouncilJudgeSummary, CouncilRemediationDelta,
    CouncilRoundRecord, CouncilRoundSummary, CouncilRunSummary, CouncilTriageCounts,
    CouncilVerdict, FindingSeverity, Rule5Tag, SpecCouncilAdvisory, SpecCouncilState,
    SpecCouncilStatus, TriageDisposition,
};
use swarm_runner::core::desktop::{DesktopLaunchMode, classify_desktop_launch};
use swarm_runner::core::escalation::EscalationCategory;
use swarm_runner::core::eval::{
    EvalReport, EvalReportOptions, FINISHED_AT_UTC_META_KEY, PREMATURE_PARKS_META_KEY,
    RUN_OUTCOME_META_KEY, RunEvalSnapshot, SPEC_REVISIONS_META_KEY, STARTED_AT_UTC_META_KEY,
    SWARM_RUNNER_VERSION_META_KEY, build_eval_report, format_eval_report_table, is_spec_repin_id,
    normalize_workflow_mode_filter, quantile, summarize_optional_f64, validate_run_outcome,
};
use swarm_runner::core::jev::{JevDecisionReceipt, JevPhase};
use swarm_runner::core::pdd::PddSpec;
use swarm_runner::core::pr_babysit::{
    MergeStateStatus, PrBabysitMode, PrBabysitState, PrBabysitStatus, PrWatcherKey,
};
use swarm_runner::core::providers::ModelFamily;
use swarm_runner::core::ticket::Ticket;
use swarm_runner::core::types::{MemberName, ProofTier, RoleId, WorkflowMode, WorkspaceMode};
use swarm_runner::core::verification::{ProofDetail, ProofKind, ProofRecord, VerificationLedger};

fn fixed_proptest_config(seed: u64) -> ProptestConfig {
    ProptestConfig {
        cases: 256,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(seed),
        ..ProptestConfig::default()
    }
}

fn member(name: &str) -> MemberName {
    MemberName::parse_any(name).expect("valid member name")
}

/// Initializes a minimal git repository with cross-platform LF line-ending hygiene.
fn init_git_repo(dir: &Path) {
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git command should run");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-q"]);
    run_git(&["config", "core.autocrlf", "false"]);
    run_git(&["config", "core.eol", "lf"]);
    run_git(&["config", "user.email", "eval-spec@example.com"]);
    run_git(&["config", "user.name", "Eval Spec"]);
    fs::write(dir.join("README.md"), "# eval test repo\n").expect("write README");
    run_git(&["add", "README.md"]);
    run_git(&["commit", "-q", "-m", "initial commit"]);
}

fn read_meta_cold(db_path: &Path, key: &str) -> Option<String> {
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("open run.db read-only");
    conn.query_row(
        "SELECT value FROM meta WHERE key = ?1",
        params![key],
        |row| row.get::<_, String>(0),
    )
    .ok()
}

fn sqlite_table_names(db_path: &Path) -> Vec<String> {
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("open db read-only");
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name ASC")
        .expect("prepare sqlite_master");
    stmt.query_map([], |row| row.get::<_, String>(0))
        .expect("query sqlite_master")
        .map(|r| r.expect("table name"))
        .collect()
}

fn sqlite_column_names(db_path: &Path, table: &str) -> Vec<String> {
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("open db read-only");
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .expect("prepare pragma");
    stmt.query_map([], |row| row.get::<_, String>(1))
        .expect("query pragma")
        .map(|r| r.expect("col name"))
        .collect()
}

/// Writes a synthetic pre-v0.2 legacy `run.db` lacking `council_*`, `jev_receipts`, `pdd_specs`,
/// `members.owned_paths_json`, and modern telemetry `meta` keys.
fn create_synthetic_legacy_run_db(repo_root: &Path, run_id: &str) -> PathBuf {
    let run_dir = repo_root.join(".swarm").join("runs").join(run_id);
    fs::create_dir_all(&run_dir).expect("create legacy run dir");
    let db_path = run_dir.join("run.db");
    let conn = Connection::open(&db_path).expect("create legacy run.db");
    conn.execute_batch(
        "CREATE TABLE meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        CREATE TABLE channels (
            name TEXT PRIMARY KEY,
            topic TEXT NOT NULL,
            creator TEXT NOT NULL,
            archived INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE messages (
            seq INTEGER PRIMARY KEY AUTOINCREMENT,
            timestamp_utc TEXT NOT NULL,
            channel TEXT NOT NULL,
            sender TEXT NOT NULL,
            text TEXT NOT NULL,
            signals_json TEXT NOT NULL
        );
        CREATE TABLE members (
            name TEXT PRIMARY KEY,
            role TEXT NOT NULL,
            parent TEXT,
            model TEXT NOT NULL,
            workspace_mode TEXT NOT NULL,
            workspace_path TEXT NOT NULL,
            channels_json TEXT NOT NULL,
            state TEXT NOT NULL,
            wake_mode TEXT NOT NULL,
            wait_since INTEGER NOT NULL DEFAULT 0,
            last_read_seq INTEGER NOT NULL DEFAULT 0,
            last_post_seq INTEGER NOT NULL DEFAULT 0,
            last_error TEXT,
            auth_token TEXT NOT NULL UNIQUE
        );",
    )
    .expect("init legacy schema");

    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)",
        params!["proof_tier", "\"standard\""],
    )
    .expect("insert proof_tier");
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)",
        params!["repo_root", repo_root.to_string_lossy().as_ref()],
    )
    .expect("insert repo_root");

    let empty_sig = json!({
        "addressed_all": false,
        "addressed_channels": [],
        "addressed_members": [],
        "channel_mentions": [],
        "informational": false,
        "member_mentions": [],
        "mentions_all": false,
        "screenshots": [],
        "seq_refs": [],
        "tags": []
    })
    .to_string();
    let done_sig = json!({
        "addressed_all": false,
        "addressed_channels": [],
        "addressed_members": [],
        "channel_mentions": [],
        "informational": false,
        "member_mentions": [],
        "mentions_all": false,
        "screenshots": [],
        "seq_refs": [],
        "tags": ["done"]
    })
    .to_string();

    conn.execute(
        "INSERT INTO messages (timestamp_utc, channel, sender, text, signals_json)
         VALUES (?1, 'main', 'coordinator', 'kickoff', ?2)",
        params!["2026-01-10T10:00:00+00:00", empty_sig],
    )
    .expect("insert msg 1");
    conn.execute(
        "INSERT INTO messages (timestamp_utc, channel, sender, text, signals_json)
         VALUES (?1, 'main', 'watchdog', '@builder-1 nudge', ?2)",
        params!["2026-01-10T10:02:00+00:00", empty_sig],
    )
    .expect("insert msg 2");
    conn.execute(
        "INSERT INTO messages (timestamp_utc, channel, sender, text, signals_json)
         VALUES (?1, 'main', 'coordinator', '[done] legacy work complete', ?2)",
        params!["2026-01-10T10:05:30+00:00", done_sig],
    )
    .expect("insert msg 3");

    for (name, role, token) in [
        ("coordinator", "\"coordinator\"", "tok-coord"),
        ("builder-1", "\"builder\"", "tok-b1"),
    ] {
        conn.execute(
            "INSERT INTO members (
                name, role, parent, model, workspace_mode, workspace_path,
                channels_json, state, wake_mode, auth_token
             ) VALUES (?1, ?2, NULL, 'claude', '\"inherit\"', '.', '[\"main\"]', '\"waiting\"', '\"mentions\"', ?3)",
            params![name, role, token],
        )
        .expect("insert legacy member");
    }

    drop(conn);
    db_path
}

fn sample_snapshot(
    run_id: &str,
    version: Option<&str>,
    workflow_mode: &str,
    started_at_utc: Option<&str>,
    wall_clock_secs: Option<u64>,
    council_panel_mean: Option<f64>,
    outcome: &str,
) -> RunEvalSnapshot {
    RunEvalSnapshot {
        run_id: run_id.to_owned(),
        swarm_runner_version: version.map(ToOwned::to_owned),
        started_at_utc: started_at_utc.map(ToOwned::to_owned),
        finished_at_utc: None,
        wall_clock_secs,
        outcome: outcome.to_owned(),
        workflow_mode: workflow_mode.to_owned(),
        proof_tier: "standard".to_owned(),
        ticket_count: 1,
        total_board_posts: 10,
        posts_per_ticket: 10.0,
        worker_count: 3,
        spec_count: 1,
        spec_revisions_total: None,
        spec_v2_repins: 0,
        spec_council_mean: None,
        builder_rejections: 0,
        gate_override_used: false,
        human_escalations: None,
        premature_parks: None,
        stall_nudges: 0,
        council_panel_mean,
        council_p0_p1_total: None,
        council_conceded_p0_p1: None,
        council_fix_round_triggered: None,
        jev_receipt_count: None,
        jev_fallback_count: None,
        jev_avg_latency_ms: None,
        pr_fix_rounds: None,
        pr_babysit_outcome: None,
    }
}

// =========================================================================
// Gate 1: Runtime Truth Stamps (Broker + Supervisor + Actor Premature Park)
// =========================================================================

#[test]
fn inv_ev1_broker_stamps_version_and_started_at_idempotently_across_cold_reopen() {
    let tmp = TempDir::new().expect("tempdir");
    init_git_repo(tmp.path());
    let run_dir = tmp.path().join(".swarm").join("runs").join("run-stamp-1");
    let db_path = run_dir.join("run.db");

    {
        let (_broker, _tok) = SwarmBroker::open_with_models_config(
            tmp.path().to_path_buf(),
            run_dir.clone(),
            ModelsConfig::default(),
        )
        .expect("open fresh broker");
    }

    let stamped_version = read_meta_cold(&db_path, SWARM_RUNNER_VERSION_META_KEY)
        .expect("swarm_runner_version must be stamped on initial broker open");
    assert_eq!(stamped_version, env!("CARGO_PKG_VERSION"));

    let stamped_started = read_meta_cold(&db_path, STARTED_AT_UTC_META_KEY)
        .expect("started_at_utc must be stamped on initial broker open");
    assert!(
        DateTime::parse_from_rfc3339(&stamped_started).is_ok(),
        "started_at_utc must be valid RFC3339, got: {stamped_started}"
    );
    assert_eq!(
        read_meta_cold(&db_path, PREMATURE_PARKS_META_KEY).as_deref(),
        Some("0"),
        "fresh broker open must stamp premature_parks = \"0\" so clean instrumented runs report real Some(0)"
    );
    assert_eq!(
        read_meta_cold(&db_path, SPEC_REVISIONS_META_KEY).as_deref(),
        Some("{}"),
        "fresh broker open must stamp spec_revisions = \"{{}}\" so clean instrumented runs report real Some(0)"
    );

    // Overwrite meta with older sentinel values and verify reopen is strictly idempotent.
    let sentinel_ver = "0.1.9-sentinel";
    let sentinel_ts = "2025-06-15T12:34:56+00:00";
    let sentinel_parks = "4";
    let sentinel_revs = "{\"pdd_x\":3}";
    {
        let conn = Connection::open(&db_path).expect("open run.db rw");
        for (k, v) in [
            (SWARM_RUNNER_VERSION_META_KEY, sentinel_ver),
            (STARTED_AT_UTC_META_KEY, sentinel_ts),
            (PREMATURE_PARKS_META_KEY, sentinel_parks),
            (SPEC_REVISIONS_META_KEY, sentinel_revs),
        ] {
            conn.execute("UPDATE meta SET value = ?1 WHERE key = ?2", params![v, k])
                .expect("set sentinel meta");
        }
    }

    {
        let (_reopened, _tok) = SwarmBroker::open_with_models_config(
            tmp.path().to_path_buf(),
            run_dir,
            ModelsConfig::default(),
        )
        .expect("reopen broker");
    }

    assert_eq!(
        read_meta_cold(&db_path, SWARM_RUNNER_VERSION_META_KEY).as_deref(),
        Some(sentinel_ver),
        "reopening broker must NOT overwrite existing swarm_runner_version"
    );
    assert_eq!(
        read_meta_cold(&db_path, STARTED_AT_UTC_META_KEY).as_deref(),
        Some(sentinel_ts),
        "reopening broker must NOT overwrite existing started_at_utc"
    );
    assert_eq!(
        read_meta_cold(&db_path, PREMATURE_PARKS_META_KEY).as_deref(),
        Some(sentinel_parks),
        "reopening broker must NOT overwrite existing premature_parks"
    );
    assert_eq!(
        read_meta_cold(&db_path, SPEC_REVISIONS_META_KEY).as_deref(),
        Some(sentinel_revs),
        "reopening broker must NOT overwrite existing spec_revisions"
    );
}

#[test]
fn inv_ev1_spec_revisions_premature_parks_and_record_run_finished_dual_assertions() {
    let tmp = TempDir::new().expect("tempdir");
    init_git_repo(tmp.path());
    let run_dir = tmp.path().join(".swarm").join("runs").join("run-stamp-2");
    let db_path = run_dir.join("run.db");

    let (broker, _tok) = SwarmBroker::open_with_models_config(
        tmp.path().to_path_buf(),
        run_dir,
        ModelsConfig::default(),
    )
    .expect("open broker");

    let coord = MemberName::coordinator();
    let spec_auth = member("spec-author-1");
    let reviewer_1 = member("reviewer-1");

    broker
        .add_worker(
            &coord,
            AddWorkerParams {
                name: spec_auth.as_str().to_owned(),
                role: RoleId::SpecAuthor,
                brief: "author specs".to_owned(),
                model: None,
                workspace: WorkspaceMode::Inherit,
                channels: vec![],
                fork: None,
                owned_paths: vec![],
            },
        )
        .expect("add spec-author-1");
    broker
        .add_worker(
            &coord,
            AddWorkerParams {
                name: reviewer_1.as_str().to_owned(),
                role: RoleId::Reviewer,
                brief: "review specs".to_owned(),
                model: None,
                workspace: WorkspaceMode::Inherit,
                channels: vec![],
                fork: None,
                owned_paths: vec![],
            },
        )
        .expect("add reviewer-1");

    // 1. Initial submission of `spec_a` is NOT an in-place revision.
    broker
        .submit_pdd_spec_with_supersedes(
            &spec_auth,
            "spec_a".to_owned(),
            vec!["INV-1".to_owned()],
            vec!["tests/spec_a.rs".to_owned()],
            Some(ProofTier::Standard),
            Some("cargo test --test spec_a".to_owned()),
            None,
            &[],
        )
        .expect("initial spec_a submit");
    if let Some(raw) = read_meta_cold(&db_path, SPEC_REVISIONS_META_KEY) {
        let map: BTreeMap<String, u64> =
            serde_json::from_str(&raw).expect("spec_revisions must be valid JSON map");
        assert_eq!(
            map.get("spec_a").copied().unwrap_or(0),
            0,
            "initial submission must not count as a revision"
        );
    }

    // 2. First & second in-place revisions of `spec_a` increment spec_revisions["spec_a"] to 1 then 2.
    for expected in [1u64, 2u64] {
        broker
            .submit_pdd_spec_with_supersedes(
                &spec_auth,
                "spec_a".to_owned(),
                vec![format!("INV-1 rev {expected}")],
                vec!["tests/spec_a.rs".to_owned()],
                Some(ProofTier::Standard),
                Some("cargo test --test spec_a".to_owned()),
                None,
                &[],
            )
            .expect("in-place revision of spec_a");
        let raw = read_meta_cold(&db_path, SPEC_REVISIONS_META_KEY)
            .expect("meta['spec_revisions'] must be written on in-place revision");
        let map: BTreeMap<String, u64> =
            serde_json::from_str(&raw).expect("spec_revisions JSON map");
        assert_eq!(map.get("spec_a").copied(), Some(expected));
    }

    // 3. Initial submission of `spec_b` does not increment; in-place revision of `spec_b` sets 1.
    broker
        .submit_pdd_spec_with_supersedes(
            &spec_auth,
            "spec_b".to_owned(),
            vec!["INV-2".to_owned()],
            vec!["tests/spec_b.rs".to_owned()],
            Some(ProofTier::Standard),
            Some("cargo test --test spec_b".to_owned()),
            None,
            &[],
        )
        .expect("initial spec_b submit");
    broker
        .submit_pdd_spec_with_supersedes(
            &spec_auth,
            "spec_b".to_owned(),
            vec!["INV-2 rev 1".to_owned()],
            vec!["tests/spec_b.rs".to_owned()],
            Some(ProofTier::Standard),
            Some("cargo test --test spec_b".to_owned()),
            None,
            &[],
        )
        .expect("in-place revision of spec_b");

    // 4. Dual-assertion fault check: unauthorized revision by reviewer-1 fails AND does NOT increment counter.
    let err = broker
        .submit_pdd_spec_with_supersedes(
            &reviewer_1,
            "spec_a".to_owned(),
            vec!["hijack".to_owned()],
            vec!["tests/spec_a.rs".to_owned()],
            Some(ProofTier::Standard),
            Some("cargo test --test spec_a".to_owned()),
            None,
            &[],
        )
        .expect_err("non-author reviewer must not revise spec_a");
    assert!(
        !err.to_string().is_empty(),
        "rejected revision must report a concrete error"
    );
    let final_revs: BTreeMap<String, u64> = serde_json::from_str(
        &read_meta_cold(&db_path, SPEC_REVISIONS_META_KEY).expect("spec_revisions persisted"),
    )
    .expect("valid JSON map");
    assert_eq!(final_revs.get("spec_a").copied(), Some(2));
    assert_eq!(final_revs.get("spec_b").copied(), Some(1));

    // 5. `increment_premature_parks` persists monotonically across cold reads.
    assert_eq!(
        broker
            .increment_premature_parks()
            .expect("first premature park increment"),
        1
    );
    assert_eq!(
        broker
            .increment_premature_parks()
            .expect("second premature park increment"),
        2
    );
    assert_eq!(
        read_meta_cold(&db_path, PREMATURE_PARKS_META_KEY).as_deref(),
        Some("2")
    );

    // 6. `record_run_finished` accepts all 4 canonical outcomes and rejects invalid ones without clobbering.
    for outcome in ["interrupted", "stopped", "failed", "completed"] {
        assert_eq!(
            validate_run_outcome(outcome).expect("valid outcome"),
            outcome
        );
        broker
            .record_run_finished(outcome)
            .expect("record_run_finished succeeds");
        assert_eq!(
            read_meta_cold(&db_path, RUN_OUTCOME_META_KEY).as_deref(),
            Some(outcome)
        );
        let finished_ts = read_meta_cold(&db_path, FINISHED_AT_UTC_META_KEY)
            .expect("finished_at_utc must be stamped");
        assert!(
            DateTime::parse_from_rfc3339(&finished_ts).is_ok(),
            "finished_at_utc must be valid RFC3339: {finished_ts}"
        );
    }

    let invalid_err = broker
        .record_run_finished("not_a_real_outcome")
        .expect_err("invalid run outcome must be rejected");
    assert_ne!(invalid_err.to_string(), "");
    assert_eq!(
        read_meta_cold(&db_path, RUN_OUTCOME_META_KEY).as_deref(),
        Some("completed"),
        "rejected record_run_finished must preserve prior valid run_outcome"
    );
}

struct PrematureParkScriptedExecutor {
    client: reqwest::Client,
    coord_turns: AtomicUsize,
    scout_turns: AtomicUsize,
}

impl PrematureParkScriptedExecutor {
    fn new() -> Self {
        Self {
            client: reqwest::Client::new(),
            coord_turns: AtomicUsize::new(0),
            scout_turns: AtomicUsize::new(0),
        }
    }

    async fn call_mcp(&self, url: &str, token: &str, tool: &str, args: Value) -> Value {
        let resp = self
            .client
            .post(url)
            .bearer_auth(token)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": tool, "arguments": args }
            }))
            .send()
            .await
            .expect("MCP HTTP request succeeds");
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        resp.json::<Value>().await.expect("valid JSON-RPC body")
    }
}

impl TurnExecutor for PrematureParkScriptedExecutor {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        Box::pin(async move {
            match req.member.as_str() {
                "coordinator" => {
                    let turn = self.coord_turns.fetch_add(1, Ordering::SeqCst);
                    if turn == 0 {
                        let res = self
                            .call_mcp(
                                &req.mcp_url,
                                &req.mcp_token,
                                "swarm",
                                json!({
                                    "action": "add",
                                    "name": "scout-1",
                                    "role": "scout",
                                    "workspace": "inherit",
                                    "brief": "Inspect repository layout and report back"
                                }),
                            )
                            .await;
                        assert_eq!(res["result"]["isError"], false, "add scout failed: {res}");
                    } else if req.user_message.contains("scan complete") {
                        let done = self
                            .call_mcp(
                                &req.mcp_url,
                                &req.mcp_token,
                                "post_message",
                                json!({
                                    "text": "[done] telemetry test completed",
                                    "override_gate_reason": "read-only scout telemetry test with no code edits"
                                }),
                            )
                            .await;
                        assert_eq!(
                            done["result"]["isError"], false,
                            "coordinator [done] failed: {done}"
                        );
                    }
                }
                "scout-1" => {
                    let turn = self.scout_turns.fetch_add(1, Ordering::SeqCst);
                    if turn == 0 {
                        // Post a progress-only [fyi] and end turn without [done] or @mention:
                        // triggers `maybe_auto_continue` -> increments `meta["premature_parks"]`.
                        let _ = self
                            .call_mcp(
                                &req.mcp_url,
                                &req.mcp_token,
                                "post_message",
                                json!({ "text": "[fyi] still inspecting files..." }),
                            )
                            .await;
                    } else {
                        let _ = self
                            .call_mcp(
                                &req.mcp_url,
                                &req.mcp_token,
                                "post_message",
                                json!({ "text": "@coordinator [done] scan complete" }),
                            )
                            .await;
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

struct BarrierStopExecutor {
    entered_turn: Arc<Barrier>,
}

impl TurnExecutor for BarrierStopExecutor {
    fn execute_turn(&self, _req: TurnRequest) -> BoxTurnFuture<'_> {
        let barrier = Arc::clone(&self.entered_turn);
        Box::pin(async move {
            let _ = tokio::time::timeout(Duration::from_secs(5), barrier.wait()).await;
            // Park cleanly until supervisor aborts the actor on shutdown_rx.
            std::future::pending::<()>().await;
            Ok(TurnOutcome {
                session_id: None,
                final_text: String::new(),
                quota_exhausted: false,
            })
        })
    }
}

#[tokio::test]
async fn inv_ev1_supervisor_wires_premature_parks_and_terminal_outcomes_live() {
    // Part A: Live completed run with real `maybe_auto_continue` premature park.
    let tmp = TempDir::new().expect("tempdir");
    init_git_repo(tmp.path());
    fs::write(
        tmp.path().join(".swarm.toml"),
        "[project]\nname = \"eval-test\"\nproof_tier = \"fast\"\njigs = []\n",
    )
    .expect("write fast .swarm.toml");

    let run_dir = tmp.path().join(".swarm").join("runs").join("live-complete");
    let db_path = run_dir.join("run.db");
    let (broker, coord_token) = SwarmBroker::open_with_models_config(
        tmp.path().to_path_buf(),
        run_dir,
        ModelsConfig::default(),
    )
    .expect("open broker");
    let broker = Arc::new(broker);

    let app = build_mcp_router(Arc::clone(&broker));
    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .expect("bind loopback");
    let bound = listener.local_addr().expect("local addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let supervisor = SwarmSupervisor::new(Arc::new(PrematureParkScriptedExecutor::new()));
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let summary = tokio::time::timeout(
        Duration::from_secs(15),
        supervisor.run_attached(
            Arc::clone(&broker),
            AttachedRunOptions {
                goal: "Test live premature park and completion stamp".to_owned(),
                mcp_url: format!("http://{bound}/mcp"),
                board_url: format!("http://{bound}/board"),
                coord_token,
                driver_override: None,
                model_override: None,
                watchdog_interval: Duration::from_secs(180),
                resume: false,
            },
            shutdown_rx,
        ),
    )
    .await
    .expect("live supervisor run must finish within bounded timeout");
    server.abort();
    assert!(summary.completed, "expected live run to complete");

    assert_eq!(
        read_meta_cold(&db_path, PREMATURE_PARKS_META_KEY).as_deref(),
        Some("1"),
        "supervisor_actor::maybe_auto_continue must increment meta['premature_parks']"
    );
    assert_eq!(
        read_meta_cold(&db_path, RUN_OUTCOME_META_KEY).as_deref(),
        Some("completed"),
        "supervisor must stamp meta['run_outcome'] = 'completed' on terminal [done]"
    );
    let finished_ts = read_meta_cold(&db_path, FINISHED_AT_UTC_META_KEY)
        .expect("supervisor must stamp meta['finished_at_utc']");
    assert!(DateTime::parse_from_rfc3339(&finished_ts).is_ok());

    // Part B: Externally stopped run synchronized with a Barrier (no sleep!).
    let stop_dir = tmp.path().join(".swarm").join("runs").join("live-stopped");
    let stop_db = stop_dir.join("run.db");
    let (stop_broker, stop_tok) = SwarmBroker::open_with_models_config(
        tmp.path().to_path_buf(),
        stop_dir,
        ModelsConfig::default(),
    )
    .expect("open stop broker");
    let stop_broker = Arc::new(stop_broker);

    let barrier = Arc::new(Barrier::new(2));
    let stop_supervisor = SwarmSupervisor::new(Arc::new(BarrierStopExecutor {
        entered_turn: Arc::clone(&barrier),
    }));
    let (stop_tx, stop_rx) = watch::channel(false);
    let stop_task = tokio::spawn({
        let stop_broker = Arc::clone(&stop_broker);
        async move {
            stop_supervisor
                .run_attached(
                    stop_broker,
                    AttachedRunOptions {
                        goal: "Test stopped run stamp".to_owned(),
                        mcp_url: "http://127.0.0.1:1/mcp".to_owned(),
                        board_url: "http://127.0.0.1:1/board".to_owned(),
                        coord_token: stop_tok,
                        driver_override: None,
                        model_override: None,
                        watchdog_interval: Duration::from_secs(180),
                        resume: false,
                    },
                    stop_rx,
                )
                .await
        }
    });

    tokio::time::timeout(Duration::from_secs(5), barrier.wait())
        .await
        .expect("coordinator actor must enter turn 0 within 5s");
    stop_tx.send(true).expect("send external shutdown");
    let stop_summary = tokio::time::timeout(Duration::from_secs(10), stop_task)
        .await
        .expect("stopped supervisor must exit within 10s")
        .expect("supervisor task join");
    assert!(!stop_summary.completed);

    assert_eq!(
        read_meta_cold(&stop_db, RUN_OUTCOME_META_KEY).as_deref(),
        Some("stopped"),
        "supervisor must stamp meta['run_outcome'] = 'stopped' when externally stopped"
    );
    let stop_finished = read_meta_cold(&stop_db, FINISHED_AT_UTC_META_KEY)
        .expect("stopped run must stamp meta['finished_at_utc']");
    assert!(DateTime::parse_from_rfc3339(&stop_finished).is_ok());
}

// =========================================================================
// Gate 2: Legacy DB Resilience, Strictly Read-Only Scan & Full Advisor Join
// =========================================================================

#[test]
fn inv_ev2_legacy_db_resilience_strictly_readonly_and_truthful_nones() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = create_synthetic_legacy_run_db(tmp.path(), "legacy-pre-v02");

    let tables_before = sqlite_table_names(&db_path);
    let member_cols_before = sqlite_column_names(&db_path, "members");
    assert!(
        !tables_before.iter().any(|t| t == "council_rounds"),
        "precondition: legacy DB has no council_rounds"
    );
    assert!(
        !tables_before.iter().any(|t| t == "jev_receipts"),
        "precondition: legacy DB has no jev_receipts"
    );
    assert!(
        !member_cols_before.iter().any(|c| c == "owned_paths_json"),
        "precondition: legacy DB has no owned_paths_json column"
    );

    let snaps = scan_repo_eval_snapshots(tmp.path())
        .expect("legacy pre-v0.2 run.db without advisor.db must scan cleanly");
    assert_eq!(snaps.len(), 1);
    let snap = &snaps[0];

    assert_eq!(snap.run_id, "legacy-pre-v02");
    assert_eq!(snap.swarm_runner_version, None);
    assert_eq!(snap.started_at_utc, None);
    assert_eq!(snap.finished_at_utc, None);
    assert_eq!(
        snap.wall_clock_secs,
        Some(330),
        "legacy wall_clock_secs must be derived from first..last messages.timestamp_utc (5m30s = 330s)"
    );
    assert_eq!(snap.outcome, "completed");
    assert_eq!(snap.workflow_mode, "standard");
    assert_eq!(snap.proof_tier, "standard");
    assert_eq!(snap.ticket_count, 1);
    assert_eq!(snap.total_board_posts, 3);
    assert!((snap.posts_per_ticket - 3.0).abs() < 1e-9);
    assert_eq!(snap.worker_count, 1);
    assert_eq!(snap.spec_count, 0);
    assert_eq!(snap.spec_v2_repins, 0);
    assert_eq!(snap.builder_rejections, 0);
    assert!(!snap.gate_override_used);
    assert_eq!(snap.stall_nudges, 1);

    // Strictly truthful None assertions (NEVER fake 0 / 0.0 for unrecorded gates!).
    assert_eq!(snap.spec_revisions_total, None);
    assert_eq!(snap.spec_council_mean, None);
    assert_eq!(snap.human_escalations, None);
    assert_eq!(snap.premature_parks, None);
    assert_eq!(snap.council_panel_mean, None);
    assert_eq!(snap.council_p0_p1_total, None);
    assert_eq!(snap.council_conceded_p0_p1, None);
    assert_eq!(snap.council_fix_round_triggered, None);
    assert_eq!(snap.jev_receipt_count, None);
    assert_eq!(snap.jev_fallback_count, None);
    assert_eq!(snap.jev_avg_latency_ms, None);
    assert_eq!(snap.pr_fix_rounds, None);
    assert_eq!(snap.pr_babysit_outcome, None);

    // Strictly read-only proof: schema untouched, no WAL/SHM sidecars, no 3rd SQLite DB created.
    assert_eq!(
        sqlite_table_names(&db_path),
        tables_before,
        "read-only scan must NEVER create tables in legacy run.db"
    );
    assert_eq!(
        sqlite_column_names(&db_path, "members"),
        member_cols_before,
        "read-only scan must NEVER run ALTER TABLE migrations on legacy run.db"
    );
    let mut wal = db_path.as_os_str().to_owned();
    wal.push("-wal");
    let mut shm = db_path.as_os_str().to_owned();
    shm.push("-shm");
    assert!(
        !Path::new(&wal).exists() && !Path::new(&shm).exists(),
        "immutable read-only open must not create -wal/-shm sidecars on clean legacy DB"
    );
    let swarm_entries: Vec<String> = fs::read_dir(tmp.path().join(".swarm"))
        .expect("read .swarm")
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        !swarm_entries.iter().any(|n| {
            Path::new(n).extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("sqlite") || ext.eq_ignore_ascii_case("db")
            })
        }),
        "scan must NEVER create a 3rd SQLite database under .swarm/: {swarm_entries:?}"
    );
}

#[test]
fn inv_ev2_modern_run_full_extraction_advisor_join_and_corrupt_db_isolation() {
    let tmp = TempDir::new().expect("tempdir");
    init_git_repo(tmp.path());
    let run_id = "modern-full-01";
    let clean_run_id = "modern-clean-02";
    let run_dir = tmp.path().join(".swarm").join("runs").join(run_id);
    fs::create_dir_all(&run_dir).expect("create run dir");
    let db_path = run_dir.join("run.db");

    {
        let store = BoardStore::open(&db_path).expect("open BoardStore");
        store
            .set_meta(SWARM_RUNNER_VERSION_META_KEY, "0.2.2")
            .expect("set version");
        store
            .set_meta(STARTED_AT_UTC_META_KEY, "2026-12-10T10:00:00+00:00")
            .expect("set started");
        store
            .set_meta(FINISHED_AT_UTC_META_KEY, "2026-12-10T10:10:00+00:00")
            .expect("set finished");
        store
            .set_meta(RUN_OUTCOME_META_KEY, "completed")
            .expect("set outcome");
        store
            .set_meta(
                "workflow_mode",
                &serde_json::to_string(&WorkflowMode::Standard).expect("ser mode"),
            )
            .expect("set workflow_mode");
        store.set_proof_tier(ProofTier::Formal).expect("set tier");

        let tickets = vec![
            Ticket {
                id: "t1".to_owned(),
                title: "Ticket 1".to_owned(),
                mode: WorkflowMode::Standard,
                depends_on: vec![],
                builders: vec![],
                reviewers: vec![],
                merged_sha: None,
            },
            Ticket {
                id: "t2".to_owned(),
                title: "Ticket 2".to_owned(),
                mode: WorkflowMode::Standard,
                depends_on: vec!["t1".to_owned()],
                builders: vec![],
                reviewers: vec![],
                merged_sha: None,
            },
        ];
        store
            .set_meta(
                "tickets",
                &serde_json::to_string(&tickets).expect("ser tickets"),
            )
            .expect("set tickets");

        let revisions: BTreeMap<String, u64> =
            BTreeMap::from([("pdd_t1".to_owned(), 2), ("pdd_t2".to_owned(), 1)]);
        store
            .set_meta(
                SPEC_REVISIONS_META_KEY,
                &serde_json::to_string(&revisions).expect("ser revisions"),
            )
            .expect("set spec_revisions");
        store
            .set_meta(PREMATURE_PARKS_META_KEY, "2")
            .expect("set premature_parks");

        // Members: coordinator + 3 workers => worker_count == 3.
        for (name, role) in [
            ("coordinator", RoleId::Coordinator),
            ("spec-author-1", RoleId::SpecAuthor),
            ("builder-1", RoleId::Builder),
            ("reviewer-1", RoleId::Reviewer),
        ] {
            store
                .insert_member(&swarm_runner::core::board::MemberRecord {
                    name: member(name),
                    role,
                    parent: None,
                    model: "claude".to_owned(),
                    workspace_mode: WorkspaceMode::Inherit,
                    workspace_path: ".".to_owned(),
                    channels: vec![swarm_runner::core::types::ChannelName::main()],
                    state: swarm_runner::core::types::MemberState::Waiting,
                    wake_mode: swarm_runner::core::types::WakeMode::Mentions,
                    wait_since: swarm_runner::core::types::Seq::ZERO,
                    last_read_seq: swarm_runner::core::types::Seq::ZERO,
                    last_post_seq: swarm_runner::core::types::Seq::ZERO,
                    last_error: None,
                    owned_paths: vec![],
                })
                .expect("insert member");
        }

        // 6 board posts (2 from watchdog => stall_nudges == 2, posts_per_ticket == 6/2 == 3.0).
        let main_ch = swarm_runner::core::types::ChannelName::main();
        for (sender, text) in [
            ("coordinator", "start"),
            ("spec-author-1", "spec ready"),
            ("watchdog", "@builder-1 stall nudge 1"),
            ("builder-1", "implemented"),
            ("watchdog", "@reviewer-1 stall nudge 2"),
            ("coordinator", "[done] shipped"),
        ] {
            store
                .append_post(&main_ch, &member(sender), text)
                .expect("append post");
        }

        // 3 PDD specs, 1 of which is a `-v2` repin => spec_count == 3, spec_v2_repins == 1.
        for spec_id in ["pdd_t1", "pdd_t1-v2", "pdd_t2"] {
            store
                .save_pdd_spec(&PddSpec::new(
                    spec_id.to_owned(),
                    ProofTier::Formal,
                    member("spec-author-1"),
                    vec!["INV".to_owned()],
                    vec![format!("tests/{spec_id}.rs")],
                ))
                .expect("save pdd spec");
        }

        // Spec council states: 2 Completed (mean 8.5 and 9.5 -> avg 9.0) + 1 SingleFamilySkipped (ignored).
        let mut sc_states: BTreeMap<String, SpecCouncilState> = BTreeMap::new();
        sc_states.insert(
            "pdd_t1".to_owned(),
            SpecCouncilState {
                spec_id: "pdd_t1".to_owned(),
                commit_sha: "abc123".to_owned(),
                status: SpecCouncilStatus::Completed,
                expected_delegates: vec!["spec-council-1".to_owned()],
                delegate_families: BTreeMap::new(),
                submissions: BTreeMap::new(),
                advisory: Some(SpecCouncilAdvisory {
                    spec_id: "pdd_t1".to_owned(),
                    mean_score: 8.5,
                    delegate_scores: BTreeMap::from([("spec-council-1".to_owned(), 8)]),
                    findings: vec![],
                }),
                snapshot_path: None,
                skip_note: None,
            },
        );
        sc_states.insert(
            "pdd_t2".to_owned(),
            SpecCouncilState {
                spec_id: "pdd_t2".to_owned(),
                commit_sha: "def456".to_owned(),
                status: SpecCouncilStatus::Completed,
                expected_delegates: vec!["spec-council-2".to_owned()],
                delegate_families: BTreeMap::new(),
                submissions: BTreeMap::new(),
                advisory: Some(SpecCouncilAdvisory {
                    spec_id: "pdd_t2".to_owned(),
                    mean_score: 9.5,
                    delegate_scores: BTreeMap::from([("spec-council-2".to_owned(), 10)]),
                    findings: vec![],
                }),
                snapshot_path: None,
                skip_note: None,
            },
        );
        sc_states.insert(
            "pdd_t3".to_owned(),
            SpecCouncilState::new_single_family_skipped(
                "pdd_t3".to_owned(),
                "ghi789".to_owned(),
                "single family".to_owned(),
            ),
        );
        store
            .set_meta(
                "spec_council_states",
                &serde_json::to_string(&sc_states).expect("ser spec_council_states"),
            )
            .expect("set spec_council_states");

        // Verification ledger: 2 builder rejections (passed: false), 1 approval, gate override used.
        let mut ledger = VerificationLedger::default();
        for (passed, summary) in [
            (false, "missing edge case"),
            (false, "clippy warning"),
            (true, "approved"),
        ] {
            ledger.proofs.push(ProofRecord {
                kind: ProofKind::ReviewSignOff,
                commit_sha: Some("abc123".to_owned()),
                runner: member("reviewer-1"),
                runner_role: RoleId::Reviewer,
                passed,
                summary: summary.to_owned(),
                recorded_at_utc: "2026-12-10T10:08:00+00:00".to_owned(),
                detail: ProofDetail::ReviewSignOff {
                    builder: Some(member("builder-1")),
                    ticket: Some("t1".to_owned()),
                    evidence: "checked".to_owned(),
                    checks_run: vec![],
                },
            });
        }
        ledger.gate_override_reason = Some("owner explicitly waived visual gate".to_owned());
        store
            .set_meta(
                "verification_ledger",
                &serde_json::to_string(&ledger).expect("ser ledger"),
            )
            .expect("set verification_ledger");

        // Council rounds (fix_round 0 -> fix_round 1) with P0/P1 findings (3 total, 2 conceded, 1 P2 ignored).
        let summary = CouncilRunSummary {
            head_sha: "abc123".to_owned(),
            rounds: vec![
                CouncilRoundSummary {
                    round_id: "r0".to_owned(),
                    head_sha: "abc123".to_owned(),
                    fix_round: 0,
                    panel_mean: 76.0,
                    hard_gates_passed: true,
                    status: "remediation".to_owned(),
                },
                CouncilRoundSummary {
                    round_id: "r1".to_owned(),
                    head_sha: "def456".to_owned(),
                    fix_round: 1,
                    panel_mean: 88.5,
                    hard_gates_passed: true,
                    status: "completed".to_owned(),
                },
            ],
            judges: vec![CouncilJudgeSummary {
                judge_id: "council-judge-1".to_owned(),
                family: ModelFamily::Anthropic,
                verdict: CouncilVerdict::Ship,
                initial_score: 76,
                final_score: 89,
                category_scores: BTreeMap::new(),
                strengths: vec![],
                weaknesses: vec![],
            }],
            panel_mean: 88.5,
            hard_gates_passed: true,
            triage_counts: CouncilTriageCounts {
                conceded: 2,
                baseline_proven: 1,
                appealed_upheld: 0,
                appealed_dismissed: 0,
            },
            remediation_delta: Some(CouncilRemediationDelta {
                fix_round: 1,
                resolved_count: 2,
                still_open_count: 0,
                initial_mean: 76.0,
                final_mean: 88.5,
            }),
            final_verdict: CouncilFinalVerdict::Ship,
            findings: vec![
                CouncilFindingView {
                    id: "F1".to_owned(),
                    judge_id: "council-judge-1".to_owned(),
                    severity: FindingSeverity::P0,
                    file: "src/a.rs".to_owned(),
                    line: Some(10),
                    mechanism: "panic".to_owned(),
                    rule5_tag: Rule5Tag::None,
                    disposition: Some(TriageDisposition::Concede),
                    appeal_ruling: None,
                    fix_status: None,
                },
                CouncilFindingView {
                    id: "F2".to_owned(),
                    judge_id: "council-judge-1".to_owned(),
                    severity: FindingSeverity::P1,
                    file: "src/b.rs".to_owned(),
                    line: Some(20),
                    mechanism: "leak".to_owned(),
                    rule5_tag: Rule5Tag::None,
                    disposition: Some(TriageDisposition::Concede),
                    appeal_ruling: None,
                    fix_status: None,
                },
                CouncilFindingView {
                    id: "F3".to_owned(),
                    judge_id: "council-judge-1".to_owned(),
                    severity: FindingSeverity::P1,
                    file: "src/c.rs".to_owned(),
                    line: Some(30),
                    mechanism: "baseline".to_owned(),
                    rule5_tag: Rule5Tag::InheritedBaselineGap,
                    disposition: Some(TriageDisposition::BaselineProven),
                    appeal_ruling: None,
                    fix_status: None,
                },
                CouncilFindingView {
                    id: "F4".to_owned(),
                    judge_id: "council-judge-1".to_owned(),
                    severity: FindingSeverity::P2,
                    file: "src/d.rs".to_owned(),
                    line: Some(40),
                    mechanism: "nit".to_owned(),
                    rule5_tag: Rule5Tag::None,
                    disposition: Some(TriageDisposition::Concede),
                    appeal_ruling: None,
                    fix_status: None,
                },
            ],
        };
        store
            .record_council_round(&CouncilRoundRecord {
                round_id: "r1".to_owned(),
                head_sha: "def456".to_owned(),
                fix_round: 1,
                hard_gates_passed: true,
                status: "completed".to_owned(),
                created_at_utc: "2026-12-10T10:09:00+00:00".to_owned(),
                summary,
            })
            .expect("record council round");

        // 3 Jev receipts: 1 fallback, latencies 100, 200, 300 => avg 200.0ms.
        for (id, latency_ms, fallback_used) in [
            ("jev-1", 100u64, false),
            ("jev-2", 200u64, true),
            ("jev-3", 300u64, false),
        ] {
            store
                .append_jev_receipt(&JevDecisionReceipt {
                    id: id.to_owned(),
                    model: "typesafe/jev-1.14".to_owned(),
                    phase: JevPhase::Launch,
                    answers: BTreeMap::new(),
                    latency_ms,
                    cost_usd: 0.0,
                    fallback_used,
                    fallback_reason: fallback_used.then(|| "timeout".to_owned()),
                })
                .expect("append jev receipt");
        }
    }

    // Populate per-repo `advisor.db` with escalations and PR babysit state.
    {
        let advisor = AdvisorStore::open(tmp.path()).expect("open AdvisorStore");
        advisor
            .create_escalation(
                run_id,
                "main",
                EscalationCategory::ProductAmbiguity,
                "Escalation 1",
                None,
            )
            .expect("esc 1");
        advisor
            .create_escalation(
                run_id,
                "main",
                EscalationCategory::ExternalActionRequired,
                "Escalation 2",
                None,
            )
            .expect("esc 2");
        advisor
            .create_escalation(
                "different-run-id",
                "main",
                EscalationCategory::ProductAmbiguity,
                "Must not count for modern-full-01",
                None,
            )
            .expect("esc other");

        let pr_key = PrWatcherKey::new("bristowbuilt", "swarm-runner", 42).expect("valid pr key");
        advisor
            .upsert_pr_babysit_state(&PrBabysitState {
                key: pr_key,
                run_id: run_id.to_owned(),
                branch: "feat/eval".to_owned(),
                mode: PrBabysitMode::UntilGreen,
                auto_merge_enabled: false,
                head_sha: "def456".to_owned(),
                base_oid: "abc123".to_owned(),
                last_snapshot: None,
                reported_keys: BTreeSet::new(),
                bot_summaries: BTreeMap::new(),
                merge_state: MergeStateStatus::Clean,
                fix_rounds_used: 2,
                max_fix_rounds: 3,
                status: PrBabysitStatus::Merged,
                last_poll_epoch_secs: Some(1_765_361_400),
                updated_at_utc: "2026-12-10T10:15:00+00:00".to_owned(),
            })
            .expect("upsert pr_babysit_state");
    }

    // Create a second healthy run via the real broker with zero events (no premature parks,
    // no spec revisions, and no escalations in advisor.db) to prove real observed zeros (`Some(0)`)
    // do not get dropped as `None`.
    {
        let clean_dir = tmp.path().join(".swarm").join("runs").join(clean_run_id);
        let (_clean_broker, _tok) = SwarmBroker::open_with_models_config(
            tmp.path().to_path_buf(),
            clean_dir,
            ModelsConfig::default(),
        )
        .expect("open clean modern broker");
    }

    // Add a corrupt run.db alongside the healthy runs + a stray non-dir file under .swarm/runs/.
    let corrupt_dir = tmp.path().join(".swarm").join("runs").join("corrupt-run");
    fs::create_dir_all(&corrupt_dir).expect("create corrupt dir");
    fs::write(corrupt_dir.join("run.db"), b"definitely not sqlite bytes")
        .expect("write corrupt run.db");
    fs::write(
        tmp.path().join(".swarm").join("runs").join("notes.txt"),
        "ignore me",
    )
    .expect("write stray file");

    let (snaps, warnings) = scan_repo_eval_snapshots_with_warnings(tmp.path())
        .expect("healthy runs must scan even when another run.db is corrupt");
    assert_eq!(
        snaps.len(),
        2,
        "both healthy runs (modern-full-01 and modern-clean-02) should be returned"
    );
    assert!(
        warnings.iter().any(|w| w.contains("corrupt-run")),
        "dual-assertion fault check: corrupt run.db must emit a visible warning naming 'corrupt-run', got: {warnings:?}"
    );

    let clean = snaps
        .iter()
        .find(|snap| snap.run_id == clean_run_id)
        .expect("modern-clean-02 snapshot present");
    assert_eq!(
        clean.swarm_runner_version.as_deref(),
        Some(env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(
        clean.premature_parks,
        Some(0),
        "clean broker-created run must report real premature_parks == Some(0) (not None)"
    );
    assert_eq!(
        clean.spec_revisions_total,
        Some(0),
        "clean broker-created run must report real spec_revisions_total == Some(0) (not None)"
    );
    assert_eq!(
        clean.human_escalations,
        Some(0),
        "run under advisor.db with swarm_escalations table and 0 rows must report Some(0)"
    );
    assert_eq!(clean.council_panel_mean, None);
    assert_eq!(clean.jev_receipt_count, None);
    assert_eq!(clean.pr_fix_rounds, None);
    assert_eq!(clean.pr_babysit_outcome, None);

    let s = snaps
        .iter()
        .find(|snap| snap.run_id == run_id)
        .expect("modern-full-01 snapshot present");
    assert_eq!(s.run_id, run_id);
    assert_eq!(s.swarm_runner_version.as_deref(), Some("0.2.2"));
    assert_eq!(
        s.started_at_utc.as_deref(),
        Some("2026-12-10T10:00:00+00:00")
    );
    assert_eq!(
        s.finished_at_utc.as_deref(),
        Some("2026-12-10T10:10:00+00:00")
    );
    assert_eq!(s.wall_clock_secs, Some(600));
    assert_eq!(s.outcome, "completed");
    assert_eq!(s.workflow_mode, "standard");
    assert_eq!(s.proof_tier, "formal");
    assert_eq!(s.ticket_count, 2);
    assert_eq!(s.total_board_posts, 6);
    assert!((s.posts_per_ticket - 3.0).abs() < 1e-9);
    assert_eq!(s.worker_count, 3);
    assert_eq!(s.spec_count, 3);
    assert_eq!(s.spec_revisions_total, Some(3));
    assert_eq!(s.spec_v2_repins, 1);
    assert!((s.spec_council_mean.expect("spec_council_mean") - 9.0).abs() < 1e-9);
    assert_eq!(s.builder_rejections, 2);
    assert!(s.gate_override_used);
    assert_eq!(s.human_escalations, Some(2));
    assert_eq!(s.premature_parks, Some(2));
    assert_eq!(s.stall_nudges, 2);
    assert!((s.council_panel_mean.expect("council_panel_mean") - 88.5).abs() < 1e-9);
    assert_eq!(s.council_p0_p1_total, Some(3));
    assert_eq!(s.council_conceded_p0_p1, Some(2));
    assert_eq!(s.council_fix_round_triggered, Some(true));
    assert_eq!(s.jev_receipt_count, Some(3));
    assert_eq!(s.jev_fallback_count, Some(1));
    assert!((s.jev_avg_latency_ms.expect("jev_avg_latency_ms") - 200.0).abs() < 1e-9);
    assert_eq!(s.pr_fix_rounds, Some(2));
    assert_eq!(s.pr_babysit_outcome.as_deref(), Some("merged"));

    // Part B: Legacy advisor.db lacking `swarm_escalations` and `pr_babysit_state` tables.
    let legacy_adv_repo = TempDir::new().expect("tempdir");
    create_synthetic_legacy_run_db(legacy_adv_repo.path(), "legacy-with-old-advisor");
    let adv_path = legacy_adv_repo.path().join(".swarm").join("advisor.db");
    {
        let conn = Connection::open(&adv_path).expect("create minimal legacy advisor.db");
        conn.execute_batch(
            "CREATE TABLE run_records (
                run_id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                goal TEXT NOT NULL,
                run_dir TEXT NOT NULL,
                proof_tier TEXT NOT NULL,
                status TEXT NOT NULL,
                started_at_utc TEXT NOT NULL,
                finished_at_utc TEXT,
                summary TEXT NOT NULL DEFAULT ''
            );",
        )
        .expect("init minimal run_records");
        let rec = RunRecord {
            run_id: "legacy-with-old-advisor".to_owned(),
            title: "Legacy".to_owned(),
            goal: "Goal".to_owned(),
            run_dir: ".swarm/runs/legacy-with-old-advisor".to_owned(),
            proof_tier: ProofTier::Standard,
            workflow_mode: WorkflowMode::Standard,
            status: "interrupted".to_owned(),
            started_at_utc: "2026-01-10T10:00:00+00:00".to_owned(),
            finished_at_utc: Some("2026-01-10T10:04:00+00:00".to_owned()),
            summary: String::new(),
        };
        conn.execute(
            "INSERT INTO run_records (run_id, title, goal, run_dir, proof_tier, status, started_at_utc, finished_at_utc, summary)
             VALUES (?1, ?2, ?3, ?4, '\"standard\"', ?5, ?6, ?7, '')",
            params![
                rec.run_id,
                rec.title,
                rec.goal,
                rec.run_dir,
                rec.status,
                rec.started_at_utc,
                rec.finished_at_utc
            ],
        )
        .expect("insert legacy run_record");
    }

    let legacy_snaps = scan_repo_eval_snapshots(legacy_adv_repo.path())
        .expect("legacy advisor.db missing newer tables must scan cleanly");
    assert_eq!(legacy_snaps.len(), 1);
    assert_eq!(legacy_snaps[0].outcome, "interrupted");
    assert_eq!(legacy_snaps[0].wall_clock_secs, Some(240));
    assert_eq!(legacy_snaps[0].human_escalations, None);
    assert_eq!(legacy_snaps[0].pr_fix_rounds, None);
    assert_eq!(legacy_snaps[0].pr_babysit_outcome, None);
}

// =========================================================================
// Gate 3: Pure Rollup, Median/P90 Proptests & Deterministic Formatting
// =========================================================================

#[test]
fn inv_ev3_quantile_none_omission_and_repin_id_proptest() {
    assert_eq!(quantile(&[], 0.5), None);
    assert_eq!(summarize_optional_f64(&[None, None, None]), None);
    assert_eq!(quantile(&[10.0, 20.0, 30.0], 0.5), Some(20.0));
    assert_eq!(quantile(&[10.0, 20.0, 30.0, 40.0], 0.5), Some(25.0));

    // Exact linear-interpolation p90 checks (defeats `if q > 0.5 { max }` lazy implementations).
    let p90_four = quantile(&[10.0, 20.0, 30.0, 40.0], 0.9).expect("p90 of 4 elements");
    assert!(
        (p90_four - 37.0).abs() < 1e-9,
        "expected linear-interpolated p90 == 37.0, got {p90_four}"
    );
    let zero_to_ten: Vec<f64> = (0..=10).map(f64::from).collect();
    let p90_eleven = quantile(&zero_to_ten, 0.9).expect("p90 of 0..=10");
    assert!(
        (p90_eleven - 9.0).abs() < 1e-9,
        "expected linear-interpolated p90 of 0..=10 == 9.0, got {p90_eleven}"
    );

    // Non-finite values are strictly ignored.
    assert_eq!(quantile(&[f64::NAN, 1.0], 0.5), Some(1.0));
    assert_eq!(
        quantile(&[f64::INFINITY, f64::NEG_INFINITY, f64::NAN], 0.5),
        None
    );
    let finite_only =
        summarize_optional_f64(&[Some(f64::NAN), Some(f64::INFINITY), Some(42.0), None])
            .expect("single finite observation");
    assert_eq!(finite_only.count, 1);
    assert!((finite_only.median - 42.0).abs() < 1e-9);
    assert!((finite_only.p90 - 42.0).abs() < 1e-9);

    assert!(is_spec_repin_id("pdd_auth-v2"));
    assert!(is_spec_repin_id("pdd_auth-v3"));
    assert!(is_spec_repin_id("pdd_auth-v12"));
    assert!(!is_spec_repin_id("pdd_auth"));
    assert!(!is_spec_repin_id("pdd_auth-v1"));
    assert!(!is_spec_repin_id("pdd_auth-v0"));
    assert!(!is_spec_repin_id("pdd_auth-v2-draft"));

    let mut runner = proptest::test_runner::TestRunner::new(fixed_proptest_config(0xE1A1_0001));
    let strat = (
        proptest::collection::vec(-10_000i32..=10_000i32, 1..=40),
        0usize..=20usize,
    );
    runner
        .run(&strat, |(ints, none_count)| {
            let vals: Vec<f64> = ints.iter().map(|&n| f64::from(n) / 10.0).collect();
            let min = vals.iter().copied().fold(f64::INFINITY, f64::min);
            let max = vals.iter().copied().fold(f64::NEG_INFINITY, f64::max);

            let med = quantile(&vals, 0.5).expect("non-empty finite slice yields median");
            let p90 = quantile(&vals, 0.9).expect("non-empty finite slice yields p90");
            prop_assert!(min <= med + 1e-9 && med <= p90 + 1e-9 && p90 <= max + 1e-9);

            // Permutation invariance.
            let mut reversed = vals.clone();
            reversed.reverse();
            let rev_med = quantile(&reversed, 0.5).expect("reversed median");
            let rev_p90 = quantile(&reversed, 0.9).expect("reversed p90");
            prop_assert!((med - rev_med).abs() < 1e-9);
            prop_assert!((p90 - rev_p90).abs() < 1e-9);

            // Interleaving arbitrary `None`s NEVER changes count, median, or p90 (never pulls toward 0.0!).
            let mut with_nones: Vec<Option<f64>> = Vec::with_capacity(vals.len() + none_count);
            for idx in 0..vals.len().max(none_count) {
                if idx < none_count {
                    with_nones.push(None);
                }
                if idx < vals.len() {
                    with_nones.push(Some(vals[idx]));
                }
            }
            let stats = summarize_optional_f64(&with_nones).expect("at least 1 Some value");
            prop_assert_eq!(stats.count, vals.len());
            prop_assert!((stats.median - med).abs() < 1e-9);
            prop_assert!((stats.p90 - p90).abs() < 1e-9);
            Ok(())
        })
        .expect("quantile & None-omission proptest passed");
}

#[test]
fn inv_ev3_rollup_cohorts_filters_and_deterministic_table_proptest() {
    assert_eq!(
        normalize_workflow_mode_filter("quick-fix").expect("quick-fix"),
        "quick_fix"
    );
    assert_eq!(
        normalize_workflow_mode_filter("design-iteration").expect("design-iteration"),
        "design_iteration"
    );
    assert_eq!(
        normalize_workflow_mode_filter("standard").expect("standard"),
        "standard"
    );
    assert!(normalize_workflow_mode_filter("unknown_mode").is_err());

    let mut runner = proptest::test_runner::TestRunner::new(fixed_proptest_config(0xE1A1_0002));
    let run_strat = proptest::collection::vec(
        (
            0u8..3u8,                             // version bucket: 0 => 0.2.1, 1 => 0.2.2, 2 => None
            0u8..2u8,                             // mode: 0 => standard, 1 => quick_fix
            1u32..=20u32,                         // day of month in Dec 2026
            proptest::option::of(80u16..=100u16), // council_panel_mean
            proptest::bool::ANY,                  // completed vs stopped
        ),
        0..=25,
    );

    runner
        .run(&run_strat, |specs| {
            let snapshots: Vec<RunEvalSnapshot> = specs
                .iter()
                .enumerate()
                .map(|(i, &(ver_idx, mode_idx, day, council_score, completed))| {
                    let version = match ver_idx {
                        0 => Some("0.2.1"),
                        1 => Some("0.2.2"),
                        _ => None,
                    };
                    let mode = if mode_idx == 0 {
                        "standard"
                    } else {
                        "quick_fix"
                    };
                    let ts = format!("2026-12-{day:02}T12:00:00+00:00");
                    sample_snapshot(
                        &format!("run-{i:03}"),
                        version,
                        mode,
                        Some(&ts),
                        Some(100 + u64::from(day) * 10),
                        council_score.map(f64::from),
                        if completed { "completed" } else { "stopped" },
                    )
                })
                .collect();

            // 1. Grouped by version: verify exact cohort ordering, counts, completion counts,
            // and exact per-bucket median/p90 oracle values.
            let by_ver = build_eval_report(
                &snapshots,
                EvalReportOptions {
                    by_version: true,
                    ..EvalReportOptions::default()
                },
            );
            prop_assert_eq!(by_ver.total_scanned, snapshots.len());
            prop_assert_eq!(by_ver.total_matched, snapshots.len());
            prop_assert_eq!(by_ver.runs.len(), snapshots.len());

            let expected_buckets: Vec<(&str, Vec<&RunEvalSnapshot>)> =
                ["0.2.1", "0.2.2", "unknown"]
                    .into_iter()
                    .filter_map(|label| {
                        let members: Vec<&RunEvalSnapshot> = snapshots
                            .iter()
                            .filter(|s| {
                                s.swarm_runner_version.as_deref().unwrap_or("unknown") == label
                            })
                            .collect();
                        (!members.is_empty()).then_some((label, members))
                    })
                    .collect();

            let actual_labels: Vec<&str> =
                by_ver.cohorts.iter().map(|c| c.cohort.as_str()).collect();
            let expected_labels: Vec<&str> = expected_buckets.iter().map(|(l, _)| *l).collect();
            prop_assert_eq!(actual_labels, expected_labels);

            for (cohort, (_, bucket)) in by_ver.cohorts.iter().zip(expected_buckets.iter()) {
                prop_assert_eq!(cohort.n, bucket.len());
                let exp_completed = bucket.iter().filter(|s| s.outcome == "completed").count();
                prop_assert_eq!(cohort.completed_count, exp_completed);

                let council_vals: Vec<Option<f64>> =
                    bucket.iter().map(|s| s.council_panel_mean).collect();
                let exp_council = summarize_optional_f64(&council_vals);
                match (cohort.council_panel_mean, exp_council) {
                    (Some(got), Some(exp)) => {
                        prop_assert_eq!(got.count, exp.count);
                        prop_assert!((got.median - exp.median).abs() < 1e-9);
                        prop_assert!((got.p90 - exp.p90).abs() < 1e-9);
                        prop_assert!(got.median >= 80.0 && got.p90 >= 80.0);
                    }
                    (None, None) => {}
                    (got, exp) => {
                        prop_assert!(
                            false,
                            "council_panel_mean mismatch for cohort {}: got={got:?} exp={exp:?}",
                            cohort.cohort
                        );
                    }
                }

                let wall_vals: Vec<Option<f64>> = bucket
                    .iter()
                    .map(|s| {
                        s.wall_clock_secs
                            .and_then(|v| u32::try_from(v).ok())
                            .map(f64::from)
                    })
                    .collect();
                let exp_wall = summarize_optional_f64(&wall_vals);
                match (cohort.wall_clock_secs, exp_wall) {
                    (Some(got), Some(exp)) => {
                        prop_assert_eq!(got.count, exp.count);
                        prop_assert!((got.median - exp.median).abs() < 1e-9);
                        prop_assert!((got.p90 - exp.p90).abs() < 1e-9);
                    }
                    (None, None) => {}
                    (got, exp) => {
                        prop_assert!(
                            false,
                            "wall_clock_secs mismatch for cohort {}: got={got:?} exp={exp:?}",
                            cohort.cohort
                        );
                    }
                }

                // All runs have human_escalations == None -> cohort summary MUST be None!
                prop_assert_eq!(cohort.human_escalations, None);
            }

            // 2. Ungrouped (`by_version: false`) + `--workflow-mode quick-fix` + `--since-days 10` + `--last 3`:
            // verify exact eligible count, eligibility of every matched run, and recency ordering of `--last`.
            let now_str = "2026-12-20T23:59:59+00:00";
            let cutoff = DateTime::parse_from_rfc3339(now_str).expect("valid now_utc")
                - chrono::Duration::days(10);
            let filtered = build_eval_report(
                &snapshots,
                EvalReportOptions {
                    by_version: false,
                    workflow_mode: Some("quick-fix".to_owned()),
                    since_days: Some(10),
                    last: Some(3),
                    now_utc: Some(now_str.to_owned()),
                },
            );
            let eligible: Vec<&RunEvalSnapshot> = snapshots
                .iter()
                .filter(|s| {
                    s.workflow_mode == "quick_fix"
                        && s.started_at_utc
                            .as_deref()
                            .and_then(|ts| DateTime::parse_from_rfc3339(ts).ok())
                            .is_some_and(|dt| dt >= cutoff)
                })
                .collect();
            let expected_matched = eligible.len().min(3);
            prop_assert_eq!(filtered.total_scanned, snapshots.len());
            prop_assert_eq!(filtered.total_matched, expected_matched);
            prop_assert_eq!(filtered.runs.len(), expected_matched);

            let eligible_ids: BTreeSet<&str> = eligible.iter().map(|s| s.run_id.as_str()).collect();
            let matched_ids: BTreeSet<&str> =
                filtered.runs.iter().map(|r| r.run_id.as_str()).collect();
            for run in &filtered.runs {
                prop_assert!(
                    eligible_ids.contains(run.run_id.as_str()),
                    "matched run {} is not eligible under workflow_mode=quick_fix & since_days=10",
                    run.run_id
                );
            }

            let oldest_matched_ts = filtered
                .runs
                .iter()
                .filter_map(|r| {
                    r.started_at_utc
                        .as_deref()
                        .and_then(|ts| DateTime::parse_from_rfc3339(ts).ok())
                })
                .min();
            let newest_excluded_ts = eligible
                .iter()
                .filter(|s| !matched_ids.contains(s.run_id.as_str()))
                .filter_map(|s| {
                    s.started_at_utc
                        .as_deref()
                        .and_then(|ts| DateTime::parse_from_rfc3339(ts).ok())
                })
                .max();
            if let (Some(oldest_kept), Some(newest_dropped)) =
                (oldest_matched_ts, newest_excluded_ts)
            {
                prop_assert!(
                    oldest_kept >= newest_dropped,
                    "--last must keep the newest eligible runs: oldest_kept={oldest_kept} < newest_dropped={newest_dropped}"
                );
            }

            if expected_matched > 0 {
                prop_assert_eq!(filtered.cohorts.len(), 1);
                prop_assert_eq!(filtered.cohorts[0].cohort.as_str(), "all");
                prop_assert_eq!(filtered.cohorts[0].n, expected_matched);
            } else {
                prop_assert!(filtered.cohorts.is_empty());
            }

            // 3. Lossless JSON roundtrip & deterministic table formatting.
            let encoded = serde_json::to_string(&by_ver).expect("serialize EvalReport");
            let decoded: EvalReport =
                serde_json::from_str(&encoded).expect("deserialize EvalReport");
            prop_assert_eq!(decoded, by_ver.clone());

            let table_a = format_eval_report_table(&by_ver);
            let table_b = format_eval_report_table(&by_ver);
            prop_assert_eq!(&table_a, &table_b);
            prop_assert!(!table_a.trim().is_empty());
            for c in &by_ver.cohorts {
                prop_assert!(
                    table_a.contains(&c.cohort),
                    "table must render cohort '{}':\n{table_a}",
                    c.cohort
                );
            }
            Ok(())
        })
        .expect("rollup cohorts/filters proptest passed");

    // Explicit table check for an all-None optional-metrics cohort: renders "-", never fabricates "0.0".
    let bare = sample_snapshot(
        "bare-1",
        Some("0.2.2"),
        "standard",
        Some("2026-12-10T00:00:00+00:00"),
        Some(120),
        None,
        "completed",
    );
    let report = build_eval_report(
        &[bare],
        EvalReportOptions {
            by_version: true,
            ..EvalReportOptions::default()
        },
    );
    let table = format_eval_report_table(&report);
    assert!(
        table.contains("0.2.2"),
        "table should contain version cohort:\n{table}"
    );
    assert!(
        table.contains('-'),
        "table should render unrecorded None metrics as '-':\n{table}"
    );
}

// =========================================================================
// Gate 4: CLI Binary (`swarm-runner eval`) & Desktop Headless Dispatch
// =========================================================================

#[test]
fn inv_ev4_cli_eval_binary_and_desktop_dispatch() {
    // 1. Desktop headless CLI classification.
    assert_eq!(
        classify_desktop_launch(&["eval".to_owned()]),
        DesktopLaunchMode::HeadlessCli,
        "swarm-runner-desktop must route `eval` to HeadlessCli"
    );
    assert_eq!(
        classify_desktop_launch(&[
            "eval".to_owned(),
            "--by-version".to_owned(),
            "--json".to_owned()
        ]),
        DesktopLaunchMode::HeadlessCli
    );

    // 2. Clap CLI parser accepts all required flags.
    let parsed = Cli::try_parse_from([
        "swarm-runner",
        "eval",
        "--target",
        "/tmp/example-repo",
        "--by-version",
        "--workflow-mode",
        "standard",
        "--since-days",
        "14",
        "--last",
        "5",
        "--json",
    ])
    .expect("Cli must parse all swarm-runner eval flags");
    let Commands::Eval(args) = parsed.command else {
        unreachable!("expected Commands::Eval, got {:?}", parsed.command);
    };
    assert_eq!(args.target, PathBuf::from("/tmp/example-repo"));
    assert!(args.by_version);
    assert_eq!(args.workflow_mode.as_deref(), Some("standard"));
    assert_eq!(args.since_days, Some(14));
    assert_eq!(args.last, Some(5));
    assert!(args.json);

    // 3. Live compiled binary end-to-end execution across multiple versions, legacy DB, and corrupt DB.
    let tmp = TempDir::new().expect("tempdir");

    // Legacy unversioned run (no council/Jev/advisor).
    create_synthetic_legacy_run_db(tmp.path(), "run-legacy");

    // Version 0.2.1 quick_fix run (older) and second quick_fix run (newer) to verify `--last 1` ordering.
    for (run_id, ver, start_ts, finish_ts) in [
        (
            "run-v021-older",
            "0.2.1",
            "2026-12-01T10:00:00+00:00",
            "2026-12-01T10:03:00+00:00",
        ),
        (
            "run-v021-newer",
            "0.2.1",
            "2026-12-13T10:00:00+00:00",
            "2026-12-13T10:04:00+00:00",
        ),
    ] {
        let dir = tmp.path().join(".swarm").join("runs").join(run_id);
        fs::create_dir_all(&dir).expect("mkdir quick_fix run");
        let store = BoardStore::open(&dir.join("run.db")).expect("open quick_fix run");
        store
            .set_meta(SWARM_RUNNER_VERSION_META_KEY, ver)
            .expect("ver");
        store
            .set_meta(STARTED_AT_UTC_META_KEY, start_ts)
            .expect("start");
        store
            .set_meta(FINISHED_AT_UTC_META_KEY, finish_ts)
            .expect("finish");
        store
            .set_meta(RUN_OUTCOME_META_KEY, "completed")
            .expect("outcome");
        store
            .set_meta(
                "workflow_mode",
                &serde_json::to_string(&WorkflowMode::QuickFix).expect("mode"),
            )
            .expect("workflow_mode");
    }

    // Version 0.2.2 standard run.
    {
        let dir = tmp.path().join(".swarm").join("runs").join("run-v022");
        fs::create_dir_all(&dir).expect("mkdir run-v022");
        let store = BoardStore::open(&dir.join("run.db")).expect("open run-v022");
        store
            .set_meta(SWARM_RUNNER_VERSION_META_KEY, "0.2.2")
            .expect("ver");
        store
            .set_meta(STARTED_AT_UTC_META_KEY, "2026-12-12T10:00:00+00:00")
            .expect("start");
        store
            .set_meta(FINISHED_AT_UTC_META_KEY, "2026-12-12T10:05:00+00:00")
            .expect("finish");
        store
            .set_meta(RUN_OUTCOME_META_KEY, "completed")
            .expect("outcome");
        store
            .set_meta(
                "workflow_mode",
                &serde_json::to_string(&WorkflowMode::Standard).expect("mode"),
            )
            .expect("workflow_mode");
        store
            .append_jev_receipt(&JevDecisionReceipt {
                id: "jev-a".to_owned(),
                model: "typesafe/jev-1.14".to_owned(),
                phase: JevPhase::Launch,
                answers: BTreeMap::new(),
                latency_ms: 150,
                cost_usd: 0.0,
                fallback_used: false,
                fallback_reason: None,
            })
            .expect("jev receipt");
    }

    // Corrupt run.db to verify stdout stays pure JSON while warning goes to stderr.
    let bad_dir = tmp.path().join(".swarm").join("runs").join("run-corrupt");
    fs::create_dir_all(&bad_dir).expect("mkdir run-corrupt");
    fs::write(bad_dir.join("run.db"), b"corrupt-db-payload").expect("write corrupt");

    let bin = env!("CARGO_BIN_EXE_swarm-runner");

    // 3a. `--by-version --json`.
    let out = Command::new(bin)
        .args([
            "eval",
            "--target",
            &tmp.path().to_string_lossy(),
            "--by-version",
            "--json",
        ])
        .output()
        .expect("run swarm-runner eval --by-version --json");
    assert!(
        out.status.success(),
        "eval --json failed (status {:?}): stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr_text = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr_text.contains("run-corrupt"),
        "corrupt run.db warning must be written to stderr (not stdout), got stderr: {stderr_text}"
    );

    // Parse raw JSON Value first to prove `null` (not `0`) on legacy fields.
    let raw_json: Value = serde_json::from_slice(&out.stdout)
        .expect("stdout must contain strictly valid JSON with zero diagnostics");
    let report: EvalReport =
        serde_json::from_value(raw_json.clone()).expect("JSON must deserialize into EvalReport");
    assert_eq!(report.total_matched, 4);
    let cohort_names: Vec<&str> = report.cohorts.iter().map(|c| c.cohort.as_str()).collect();
    assert_eq!(cohort_names, vec!["0.2.1", "0.2.2", "unknown"]);

    let legacy_json = raw_json["runs"]
        .as_array()
        .expect("runs array")
        .iter()
        .find(|r| r["run_id"] == "run-legacy")
        .expect("legacy run present in JSON");
    for field in [
        "swarm_runner_version",
        "council_panel_mean",
        "jev_receipt_count",
        "human_escalations",
        "premature_parks",
    ] {
        assert!(
            legacy_json[field].is_null(),
            "legacy run JSON field '{field}' must be null (never 0), got: {}",
            legacy_json[field]
        );
    }

    // 3b. Human-readable table output (no `--json`).
    let table_out = Command::new(bin)
        .args([
            "eval",
            "--target",
            &tmp.path().to_string_lossy(),
            "--by-version",
        ])
        .output()
        .expect("run swarm-runner eval --by-version");
    assert!(table_out.status.success());
    let table_stdout = String::from_utf8_lossy(&table_out.stdout);
    for expected in ["0.2.1", "0.2.2", "unknown"] {
        assert!(
            table_stdout.contains(expected),
            "table output missing cohort '{expected}':\n{table_stdout}"
        );
    }

    // 3c. Filtered `--workflow-mode quick-fix --last 1 --json`.
    let filt_out = Command::new(bin)
        .args([
            "eval",
            "--target",
            &tmp.path().to_string_lossy(),
            "--workflow-mode",
            "quick-fix",
            "--last",
            "1",
            "--json",
        ])
        .output()
        .expect("run filtered eval");
    assert!(filt_out.status.success());
    let filt_report: EvalReport =
        serde_json::from_slice(&filt_out.stdout).expect("valid filtered EvalReport JSON");
    assert_eq!(filt_report.total_matched, 1);
    assert_eq!(filt_report.runs[0].run_id, "run-v021-newer");

    // 3d. Exit code 2 on nonexistent target and invalid workflow mode (`cli-devtools` contract).
    let missing_target = tmp.path().join("does-not-exist");
    let bad_target_out = Command::new(bin)
        .args([
            "eval",
            "--target",
            &missing_target.to_string_lossy(),
            "--json",
        ])
        .output()
        .expect("run eval on missing target");
    assert_eq!(bad_target_out.status.code(), Some(2));
    assert_ne!(
        String::from_utf8_lossy(&bad_target_out.stderr).trim(),
        "",
        "nonexistent target must emit diagnostic on stderr"
    );

    let bad_mode_out = Command::new(bin)
        .args([
            "eval",
            "--target",
            &tmp.path().to_string_lossy(),
            "--workflow-mode",
            "not-a-valid-mode",
            "--json",
        ])
        .output()
        .expect("run eval with invalid workflow mode");
    assert_eq!(bad_mode_out.status.code(), Some(2));
    assert_ne!(
        String::from_utf8_lossy(&bad_mode_out.stderr).trim(),
        "",
        "invalid workflow-mode must emit diagnostic on stderr"
    );
}
