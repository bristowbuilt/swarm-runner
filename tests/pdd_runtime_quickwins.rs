//! PDD Layer 1 executable specification for Ticket T2 (`opt-10-runtime-quickwins`):
//! Compact MCP Payloads + Async `target/` Teardown + Warm Coordinator TTL + Watchdog Edge Fixes.
//!
//! Proof Tier: `Standard`
//!
//! Invariants encoded:
//! - `INV-QW-1` (Compact MCP Payloads — `src/adapters/mcp_verify.rs`, `src/adapters/mcp.rs`):
//!   - `verify{action:"status"}` returns a single non-duplicated `obligations` view (`gate` keeps
//!     `passed`, `overridden`, `blockers` without duplicating `obligations` or `checks`) and a
//!     HEAD-relevant proof summary instead of dumping full historical `ledger.proofs`.
//!   - Full history remains accessible via `verify{action:"status", include_history: true}`, and
//!     MCP `tools/list` advertises the boolean `include_history` argument on `verify`.
//!   - Redundant `structuredContent` double-serialization is omitted on large MCP payloads (such
//!     as 50-proof `include_history: true` and verbose `run_check` reports) while preserving full
//!     JSON in `content[0].text` and keeping `structuredContent` on small responses for MCP client
//!     compatibility.
//!   - On a 50-proof ledger, combined `verify{action:"status"}` + `run_check` JSON-RPC envelope
//!     bytes are reduced by `>= 75%` vs the uncompacted baseline, and seeded property tests prove
//!     default `verify{action:"status"}` size stays bounded regardless of historical proof count.
//! - `INV-QW-2` (O(1)-Rename Async `target/` Teardown — `src/adapters/broker_cleanup.rs`,
//!   `src/adapters/hub/lifecycle/mod.rs`):
//!   - `stage_heavy_cache_dirs` O(1)-renames git-ignored non-symlink heavy cache/build directories
//!     (`target/`, `.build/`, `node_modules/`, etc.) into a same-filesystem temp trash directory
//!     before `git worktree remove`, then unlinks asynchronously via `detach_async_unlink`.
//!   - On a 20,000-file mock `target/` worktree, blocking teardown latency is `< 2s` and achieves
//!     `>= 90%` reduction vs synchronous `git worktree remove`, with `0` leaked temp dirs after
//!     `drain_async_trash_cleanups`.
//!   - End-to-end post-`[done]` Hub + Broker teardown (both worker worktree and `run-root`) marks
//!     the run `completed` in `< 2s`, uses async trash offloading, and leaks `0` temp dirs.
//!   - Safety negative controls: uncommitted work is still saved on `swarm/*`, tracked/non-ignored
//!     `target/` is never touched, warmer symlinks (e.g. `node_modules`) never touch the root repo,
//!     kept detached worktrees keep their `target/`, and `restore()` recovers cleanly on failure.
//! - `INV-QW-3` (Warm Coordinator TTL >= 30m — `src/adapters/drivers/acp_pool.rs`):
//!   - Seeded property tests over `select_warm_pool_evictions` prove `@coordinator` suffers `0`
//!     premature evictions over `0..=1800s` (30m) idle under default TTL while idle non-coordinator
//!     workers still evict past a configured TTL.
//!   - Live `AcpDriver::with_pool_config` with a file-based mock ACP script and fake monotonic
//!     clock proves `@coordinator` reuses its warm process across 30m idle (spawn count == 1,
//!     `0` premature evictions), while short-TTL workers still evict and `shutdown_run` cleans up.
//! - `INV-QW-4` (Watchdog Edge Fixes — `src/adapters/hub/lifecycle/mod.rs`,
//!   `src/adapters/broker_watchdog.rs`):
//!   - Hub's awaiting-user check treats `EscalationStatus::PendingAdvisor` (not just
//!     `AwaitingUser`) as awaiting human/advisor triage, suppressing false `[stall]` nudges and
//!     resuming normal stall detection once resolved/dismissed.
//!   - `spawn_stall_watchdog` checks `awaiting_human` BEFORE firing `report.stuck` alerts so an
//!     unanswered worker mention never triggers `@worker [stall]` or `@coordinator [stall]` while
//!     waiting on human/advisor, and resumes normal `report.stuck` alerts once cleared.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::similar_names,
    reason = "PDD specification tests assert failure diagnostics and invariants directly"
)]

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tower::ServiceExt;

use swarm_runner::adapters::broker::{
    AddWorkerParams, SwarmBroker, async_trash_offloads_total, drain_async_trash_cleanups,
    pending_async_trash_cleanups, stage_heavy_cache_dirs, worktree_trash_root,
};
use swarm_runner::adapters::config::save_global_models_config;
use swarm_runner::adapters::drivers::acp::{
    AcpDriver, AcpPoolConfig, WarmPoolEntry, default_warm_idle_ttl, select_warm_pool_evictions,
};
use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::git;
use swarm_runner::adapters::hub::{AdvisorStore, SwarmHub};
use swarm_runner::adapters::jigs::{CheckStatus, CheckSuiteReport};
use swarm_runner::adapters::mcp::build_mcp_router;
use swarm_runner::adapters::platform::shell_program;
use swarm_runner::adapters::store::BoardStore;
use swarm_runner::core::check_mode::CheckMode;
use swarm_runner::core::completion::{
    ProofDetail, ProofKind, ProofRecord, SafetyProof, VerificationLedger,
};
use swarm_runner::core::escalation::{EscalationCategory, EscalationStatus};
use swarm_runner::core::integrations::{GitHubRepoBinding, RepoIntegrationsConfig};
use swarm_runner::core::providers::ModelsConfig;
use swarm_runner::core::types::{
    MemberName, MemberState, ProofTier, RoleId, Seq, WorkflowMode, WorkspaceMode,
};

const BOUNDED_WAIT: Duration = Duration::from_secs(15);
const LEDGER_META_KEY: &str = "verification_ledger";

/// Serializes QW-2 tests that observe process-wide async trash counters and pending task drains.
static QW2_SERIAL: AsyncMutex<()> = AsyncMutex::const_new(());

// ============================================================================
// Shared Cross-Platform Helpers
// ============================================================================

fn member(raw: &str) -> MemberName {
    MemberName::parse_any(raw).expect("valid member name")
}

fn git_cmd(dir: &Path, args: &[&str]) -> String {
    let run = |argv: &[&str]| {
        let out = Command::new("git")
            .args([
                "-c",
                "user.name=pdd-qw",
                "-c",
                "user.email=pdd-qw@swarm-runner.local",
                "-c",
                "core.autocrlf=false",
            ])
            .args(argv)
            .current_dir(dir)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {argv:?} failed in {}: {}",
            dir.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    let stdout = run(args);
    if args.first() == Some(&"init") {
        // Persist LF settings into `.git/config` so linked worktrees spawned on Windows
        // (`core.autocrlf=true` globally) never produce spurious CRLF diffs.
        run(&["config", "core.autocrlf", "false"]);
        run(&["config", "core.eol", "lf"]);
        run(&["config", "user.name", "pdd-qw"]);
        run(&["config", "user.email", "pdd-qw@swarm-runner.local"]);
    }
    stdout
}

fn init_git_repo(dir: &Path, gitignore: Option<&str>) -> String {
    fs::create_dir_all(dir).expect("mkdir repo");
    git_cmd(dir, &["init", "-q", "-b", "main"]);
    fs::write(dir.join("README.md"), "# opt-10 runtime quickwins\n").expect("write README");
    if let Some(ignore_body) = gitignore {
        fs::write(dir.join(".gitignore"), ignore_body).expect("write .gitignore");
    }
    git_cmd(dir, &["add", "."]);
    git_cmd(dir, &["commit", "-q", "-m", "initial commit"]);
    git_cmd(dir, &["rev-parse", "HEAD"])
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(path, content).expect("write file");
}

#[cfg(unix)]
fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path).expect("metadata").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).expect("set_permissions");
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) {}

fn write_executable(path: &Path, content: &str) {
    write_file(path, content);
    make_executable(path);
}

fn add_worker(broker: &SwarmBroker, name: &str, role: RoleId, workspace: WorkspaceMode) -> PathBuf {
    let added = broker
        .add_worker(
            &MemberName::coordinator(),
            AddWorkerParams {
                name: name.to_owned(),
                role,
                brief: format!("{name} brief"),
                model: None,
                workspace,
                channels: vec!["main".to_owned()],
                fork: None,
                owned_paths: Vec::new(),
            },
        )
        .expect("add worker");
    PathBuf::from(added.workspace_path)
}

async fn mcp_raw_request(app: &Router, token: &str, body: Value) -> (StatusCode, Vec<u8>, Value) {
    let req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("build request");
    let resp = app.clone().oneshot(req).await.expect("oneshot /mcp");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024 * 1024)
        .await
        .expect("read response body")
        .to_vec();
    let json: Value = serde_json::from_slice(&bytes).expect("parse JSON-RPC response");
    (status, bytes, json)
}

async fn mcp_tool_call(
    app: &Router,
    token: &str,
    tool: &str,
    arguments: Value,
) -> (Vec<u8>, Value) {
    let (status, bytes, json) = mcp_raw_request(
        app,
        token,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": tool,
                "arguments": arguments,
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "MCP HTTP status must be 200");
    (bytes, json)
}

fn parse_mcp_text_payload(rpc_resp: &Value) -> (String, Value) {
    assert_eq!(
        rpc_resp["result"]["isError"], false,
        "MCP tool call must succeed: {rpc_resp}"
    );
    let text = rpc_resp["result"]["content"][0]["text"]
        .as_str()
        .expect("MCP content[0].text string")
        .to_owned();
    let parsed: Value = serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("MCP content[0].text must be valid JSON ({e}): {text}"));
    (text, parsed)
}

fn build_realistic_ledger(
    head_sha: &str,
    historical_count: usize,
    head_count: usize,
) -> VerificationLedger {
    let mut ledger = VerificationLedger::default();
    for i in 0..historical_count {
        let old_sha = format!("{i:040x}");
        let rec = match i % 4 {
            0 => ProofRecord {
                kind: ProofKind::FullCheck,
                commit_sha: Some(old_sha),
                runner: member("qa-1"),
                runner_role: RoleId::Qa,
                passed: true,
                summary: format!(
                    "Historical full check #{i}: cargo fmt + clippy + workspace unit tests passed across 42 targets with zero warnings"
                ),
                recorded_at_utc: format!("2026-12-12T00:{:02}:{:02}Z", i / 60, i % 60),
                detail: ProofDetail::FullCheck {
                    mode: CheckMode::Full,
                    clean_commit: true,
                    on_repo_root: true,
                },
            },
            1 => ProofRecord {
                kind: ProofKind::BlastRadius,
                commit_sha: Some(old_sha),
                runner: member("rev-1"),
                runner_role: RoleId::Reviewer,
                passed: true,
                summary: format!("Historical Step-4 blast-radius proof #{i} across adapter seams"),
                recorded_at_utc: format!("2026-12-12T01:{:02}:{:02}Z", i / 60, i % 60),
                detail: ProofDetail::BlastRadius {
                    proofs: vec![SafetyProof {
                        surface: format!("mcp-envelope-surface-{i}"),
                        safety_fact: "Verified all callers and downstream JSON consumers handle compact response envelope without truncation".to_owned(),
                        proof_step: 4,
                        command: format!("cargo test --test integration_board_mcp -- --nocapture # run {i}"),
                        exit_code: 0,
                        observed: format!("ok: 38 passed; 0 failed; verified clean envelope on historical commit #{i}"),
                    }],
                },
            },
            2 => ProofRecord {
                kind: ProofKind::ReviewSignOff,
                commit_sha: Some(old_sha),
                runner: member("rev-1"),
                runner_role: RoleId::Reviewer,
                passed: true,
                summary: format!("Historical independent sign-off #{i} on builder-1 tip"),
                recorded_at_utc: format!("2026-12-12T02:{:02}:{:02}Z", i / 60, i % 60),
                detail: ProofDetail::ReviewSignOff {
                    builder: Some(member("builder-1")),
                    ticket: Some("t1".to_owned()),
                    evidence: format!(
                        "Audited diff, checked layer boundaries, confirmed zero regressions on commit #{i}"
                    ),
                    checks_run: vec![
                        "cargo fmt --check".to_owned(),
                        "cargo clippy --all-targets -- -D warnings".to_owned(),
                        "cargo test --workspace".to_owned(),
                    ],
                },
            },
            _ => ProofRecord {
                kind: ProofKind::SpecTests,
                commit_sha: Some(old_sha),
                runner: member("qa-1"),
                runner_role: RoleId::Qa,
                passed: true,
                summary: format!("Historical spec test run #{i} for opt-10-spec"),
                recorded_at_utc: format!("2026-12-12T03:{:02}:{:02}Z", i / 60, i % 60),
                detail: ProofDetail::SpecTests {
                    spec_id: "opt-10-spec".to_owned(),
                    target_member: Some(member("builder-1")),
                    command: Some("cargo test --test pdd_runtime_quickwins".to_owned()),
                },
            },
        };
        ledger.record(rec);
    }

    // Current HEAD proofs.
    let head_templates = [
        ProofRecord {
            kind: ProofKind::FullCheck,
            commit_sha: Some(head_sha.to_owned()),
            runner: member("qa-1"),
            runner_role: RoleId::Qa,
            passed: true,
            summary: "HEAD full check passed".to_owned(),
            recorded_at_utc: "2026-12-12T09:00:00Z".to_owned(),
            detail: ProofDetail::FullCheck {
                mode: CheckMode::Full,
                clean_commit: true,
                on_repo_root: true,
            },
        },
        ProofRecord {
            kind: ProofKind::SpecTests,
            commit_sha: Some(head_sha.to_owned()),
            runner: member("qa-1"),
            runner_role: RoleId::Qa,
            passed: true,
            summary: "HEAD spec tests passed".to_owned(),
            recorded_at_utc: "2026-12-12T09:01:00Z".to_owned(),
            detail: ProofDetail::SpecTests {
                spec_id: "opt-10-spec".to_owned(),
                target_member: Some(member("builder-1")),
                command: Some("cargo test --test pdd_runtime_quickwins".to_owned()),
            },
        },
        ProofRecord {
            kind: ProofKind::BlastRadius,
            commit_sha: Some(head_sha.to_owned()),
            runner: member("rev-1"),
            runner_role: RoleId::Reviewer,
            passed: true,
            summary: "HEAD Step-4 safety proof passed".to_owned(),
            recorded_at_utc: "2026-12-12T09:02:00Z".to_owned(),
            detail: ProofDetail::BlastRadius {
                proofs: vec![SafetyProof {
                    surface: "head-surface".to_owned(),
                    safety_fact: "HEAD invariant holds".to_owned(),
                    proof_step: 4,
                    command: "cargo test".to_owned(),
                    exit_code: 0,
                    observed: "all passed".to_owned(),
                }],
            },
        },
        ProofRecord {
            kind: ProofKind::ReviewSignOff,
            commit_sha: Some(head_sha.to_owned()),
            runner: member("rev-1"),
            runner_role: RoleId::Reviewer,
            passed: true,
            summary: "HEAD whole-run sign-off approved".to_owned(),
            recorded_at_utc: "2026-12-12T09:03:00Z".to_owned(),
            detail: ProofDetail::ReviewSignOff {
                builder: None,
                ticket: None,
                evidence: "verified HEAD".to_owned(),
                checks_run: vec!["cargo test".to_owned()],
            },
        },
        ProofRecord {
            kind: ProofKind::VisualQa,
            commit_sha: Some(head_sha.to_owned()),
            runner: member("qa-1"),
            runner_role: RoleId::Qa,
            passed: true,
            summary: "HEAD visual QA passed".to_owned(),
            recorded_at_utc: "2026-12-12T09:04:00Z".to_owned(),
            detail: ProofDetail::VisualQa {
                screenshots: Vec::new(),
            },
        },
    ];
    for rec in head_templates.into_iter().take(head_count) {
        ledger.record(rec);
    }
    ledger
}

fn seed_ledger_in_run_db(run_dir: &Path, ledger: &VerificationLedger) {
    let store = BoardStore::open(&run_dir.join("run.db")).expect("open run.db");
    let raw = serde_json::to_string(ledger).expect("serialize ledger");
    store
        .set_meta(LEDGER_META_KEY, &raw)
        .expect("write verification_ledger");
}

fn legacy_jsonrpc_envelope_bytes(payload: &Value) -> usize {
    let text = serde_json::to_string(payload).expect("serialize legacy payload");
    let envelope = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "result": {
            "content": [{ "type": "text", "text": text }],
            "structuredContent": payload,
            "isError": false,
        }
    });
    serde_json::to_vec(&envelope)
        .expect("serialize legacy envelope")
        .len()
}

fn populate_mock_files(root: &Path, subdirs: usize, files_per_subdir: usize) {
    for d in 0..subdirs {
        let sub = root.join(format!("d{d:03}"));
        fs::create_dir_all(&sub).expect("create mock cache subdir");
        for f in 0..files_per_subdir {
            fs::write(sub.join(format!("obj_{f:04}.o")), b"0123456789abcdef")
                .expect("write mock cache file");
        }
    }
}

fn find_trash_entries(root: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if let Some(name) = entry.file_name().to_str()
                && name.to_ascii_lowercase().contains("trash")
            {
                out.push(path.clone());
            }
            if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                walk(&path, out);
            }
        }
    }
    let mut found = Vec::new();
    walk(root, &mut found);
    found
}

fn stall_posts(broker: &SwarmBroker) -> Vec<String> {
    broker
        .read_board(&MemberName::coordinator(), Seq::ZERO, Some("*"), 500)
        .expect("read board")
        .into_iter()
        .filter(|p| p.signals.is_stall())
        .map(|p| format!("{}: {}", p.sender, p.text))
        .collect()
}

// ============================================================================
// INV-QW-1: Compact MCP Payloads
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inv_qw1_verify_status_and_run_check_envelope_size_reduced_75_pct_on_50_proof_ledger() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    let run_dir = tmp.path().join("run");
    fs::create_dir_all(&run_dir).expect("mkdir run");
    let head_sha = init_git_repo(&repo, Some("target/\n"));

    let (broker, coord_token) = SwarmBroker::open_with_models_config(
        repo.clone(),
        run_dir.clone(),
        ModelsConfig::default(),
    )
    .expect("open broker");
    broker.set_workflow_mode(WorkflowMode::Standard).unwrap();
    broker.set_inherit_workspace_consent(true).unwrap();
    add_worker(
        &broker,
        "builder-1",
        RoleId::Builder,
        WorkspaceMode::Inherit,
    );
    add_worker(&broker, "qa-1", RoleId::Qa, WorkspaceMode::Inherit);
    add_worker(&broker, "rev-1", RoleId::Reviewer, WorkspaceMode::Inherit);

    // Seed a 50-proof ledger: 45 historical proofs from earlier commits + 5 HEAD proofs.
    let ledger = build_realistic_ledger(&head_sha, 45, 5);
    assert_eq!(ledger.proofs.len(), 50);
    seed_ledger_in_run_db(&run_dir, &ledger);

    let broker = Arc::new(broker);
    let app = build_mcp_router(Arc::clone(&broker));

    // 1. Verify schema exposes `include_history` boolean parameter on `verify`.
    let (list_status, _, list_resp) = mcp_raw_request(
        &app,
        &coord_token,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }),
    )
    .await;
    assert_eq!(list_status, StatusCode::OK);
    let verify_tool = list_resp["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .find(|t| t["name"] == "verify")
        .expect("verify tool descriptor");
    assert_eq!(
        verify_tool["inputSchema"]["properties"]["include_history"]["type"],
        json!("boolean"),
        "verify tool schema must expose boolean 'include_history': {verify_tool}"
    );

    // 2. Capture ground-truth legacy uncompacted envelope bytes for verify{action:"status"} + run_check.
    let (eval_head, gate) = broker
        .evaluate_completion_gate_with_head(None)
        .expect("evaluate gate");
    let stored_ledger = broker.get_verification_ledger().expect("ledger");
    let legacy_verify_payload = json!({
        "head_sha": eval_head,
        "obligations": gate.obligations,
        "proofs": stored_ledger.proofs,
        "gate": gate,
    });
    let legacy_verify_bytes = legacy_jsonrpc_envelope_bytes(&legacy_verify_payload);

    // 3. Call actual compact `verify{action:"status"}` (default: include_history omitted/false).
    let (actual_verify_bytes, verify_rpc) =
        mcp_tool_call(&app, &coord_token, "verify", json!({ "action": "status" })).await;
    let (verify_text, verify_payload) = parse_mcp_text_payload(&verify_rpc);

    assert_eq!(
        verify_payload["head_sha"].as_str(),
        Some(head_sha.as_str()),
        "compact verify status must include head_sha"
    );
    assert_eq!(
        verify_payload["gate"]["passed"].as_bool(),
        Some(gate.passed),
        "compact verify status must preserve gate.passed"
    );
    assert!(
        verify_payload["gate"]["blockers"].is_array(),
        "compact verify status must preserve gate.blockers"
    );
    assert!(
        verify_payload["gate"].get("obligations").is_none(),
        "compact verify status must NOT duplicate obligations inside gate: {verify_payload}"
    );
    assert!(
        verify_payload["gate"].get("checks").is_none(),
        "compact verify status must NOT duplicate checks inside gate: {verify_payload}"
    );
    let obligations = verify_payload["obligations"]
        .as_array()
        .expect("top-level obligations array");
    assert_eq!(
        obligations.len(),
        gate.obligations.len(),
        "top-level obligations must match live evaluated obligations"
    );
    // Historical non-HEAD SHAs must NOT be dumped in the default status response, while ALL 5
    // HEAD-relevant proofs MUST be present at `head_sha` (so dropping all proofs cannot pass).
    let stale_sha = format!("{:040x}", 0usize);
    assert!(
        !verify_text.contains(&stale_sha),
        "default verify status must omit historical non-HEAD proofs (found stale SHA {stale_sha})"
    );
    let head_proofs = verify_payload["proofs"]
        .as_array()
        .expect("default verify status must include a HEAD-relevant 'proofs' array");
    assert_eq!(
        head_proofs.len(),
        5,
        "default verify status must return all 5 HEAD-relevant proofs, got {}: {head_proofs:?}",
        head_proofs.len()
    );
    let mut seen_kinds = BTreeSet::new();
    for entry in head_proofs {
        assert_eq!(
            entry["commit_sha"].as_str(),
            Some(head_sha.as_str()),
            "every default verify proof entry must be anchored to HEAD ({head_sha}): {entry}"
        );
        assert_eq!(
            entry["passed"].as_bool(),
            Some(true),
            "every HEAD proof entry must preserve passed=true: {entry}"
        );
        let kind = entry["kind"]
            .as_str()
            .expect("HEAD proof summary entry must include string 'kind'");
        seen_kinds.insert(kind.to_owned());
    }
    let expected_kinds: BTreeSet<String> = [
        "full_check",
        "spec_tests",
        "blast_radius",
        "review_sign_off",
        "visual_qa",
    ]
    .into_iter()
    .map(ToOwned::to_owned)
    .collect();
    assert_eq!(
        seen_kinds, expected_kinds,
        "default verify status must include all 5 HEAD proof kinds"
    );

    // 4. Call `verify{action:"status", include_history: true}` -> full 50-proof history accessible,
    //    AND redundant `structuredContent` omitted because the payload is large.
    let (history_bytes, history_rpc) = mcp_tool_call(
        &app,
        &coord_token,
        "verify",
        json!({ "action": "status", "include_history": true }),
    )
    .await;
    let (history_text, history_payload) = parse_mcp_text_payload(&history_rpc);
    let full_proofs = history_payload["proofs"]
        .as_array()
        .expect("include_history: true must return full proofs array");
    assert_eq!(
        full_proofs.len(),
        50,
        "include_history: true must expose all 50 historical proofs"
    );
    assert!(
        history_rpc["result"].get("structuredContent").is_none(),
        "large include_history response must omit redundant structuredContent to prevent double serialization"
    );
    assert!(
        history_bytes.len() * 100 < history_text.len() * 135,
        "large include_history JSON-RPC envelope ({} B) must not double-serialize payload text ({} B)",
        history_bytes.len(),
        history_text.len()
    );

    // 5. Call `run_check{mode:"full", run_jigs: false}` via `/mcp` and measure combined bytes.
    let (actual_check_bytes, check_rpc) = mcp_tool_call(
        &app,
        &coord_token,
        "run_check",
        json!({ "mode": "full", "run_jigs": false }),
    )
    .await;
    let (_check_text, check_payload) = parse_mcp_text_payload(&check_rpc);
    let parsed_report: CheckSuiteReport =
        serde_json::from_value(check_payload.clone()).expect("run_check returns CheckSuiteReport");
    assert_eq!(parsed_report.status, CheckStatus::Pass);
    let legacy_check_bytes = legacy_jsonrpc_envelope_bytes(&check_payload);

    // 6. Assert >= 75% byte reduction on verify{action:"status"} AND combined verify + run_check.
    let verify_reduction_pct =
        100usize.saturating_sub(actual_verify_bytes.len() * 100 / legacy_verify_bytes.max(1));
    assert!(
        actual_verify_bytes.len() * 100 <= legacy_verify_bytes * 25,
        "verify{{action:\"status\"}} on 50-proof ledger must achieve >= 75% byte reduction \
         (got ~{verify_reduction_pct}%: {} B vs legacy {} B)",
        actual_verify_bytes.len(),
        legacy_verify_bytes
    );

    let combined_legacy = legacy_verify_bytes + legacy_check_bytes;
    let combined_actual = actual_verify_bytes.len() + actual_check_bytes.len();
    let combined_reduction_pct =
        100usize.saturating_sub(combined_actual * 100 / combined_legacy.max(1));
    assert!(
        combined_actual * 100 <= combined_legacy * 25,
        "combined verify{{action:\"status\"}} + run_check envelope on 50-proof ledger must \
         achieve >= 75% byte reduction (got ~{combined_reduction_pct}%: {combined_actual} B vs legacy {combined_legacy} B)"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inv_qw1_mcp_omits_structured_content_on_large_run_check_and_preserves_small_payload_compat()
 {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    let run_dir = tmp.path().join("run");
    fs::create_dir_all(&run_dir).expect("mkdir run");
    init_git_repo(&repo, None);

    // Write 4 cross-platform jig scripts that each emit ~5 KB of stdout so the combined
    // CheckSuiteReport exceeds 16 KB even with per-step output capping.
    let script = "#!/bin/sh\n\
        i=0\n\
        while [ \"$i\" -lt 80 ]; do\n\
          printf 'verbose diagnostic line %04d: abcdefghijklmnopqrstuvwxyz0123456789abcdefghijklmnopqrstuvwxyz\\n' \"$i\"\n\
          i=$((i + 1))\n\
        done\n\
        exit 0\n";
    for jig_name in ["verbose_1", "verbose_2", "verbose_3", "verbose_4"] {
        let jig_path = repo.join(".swarm/jigs").join(jig_name).join("check");
        write_executable(&jig_path, script);
    }
    write_file(
        &repo.join(".swarm.toml"),
        "[project]\nname = \"mcp-compact-test\"\njigs = [\"verbose_1\", \"verbose_2\", \"verbose_3\", \"verbose_4\"]\n",
    );
    git_cmd(&repo, &["add", "."]);
    git_cmd(&repo, &["commit", "-q", "-m", "add verbose jig"]);

    let (broker, coord_token) =
        SwarmBroker::open_with_models_config(repo, run_dir, ModelsConfig::default())
            .expect("open broker");
    let app = build_mcp_router(Arc::new(broker));

    // Large run_check response (~24 KB) must omit redundant `structuredContent`.
    let (raw_bytes, rpc) =
        mcp_tool_call(&app, &coord_token, "run_check", json!({ "mode": "full" })).await;
    let (text, payload) = parse_mcp_text_payload(&rpc);
    let report: CheckSuiteReport =
        serde_json::from_value(payload).expect("large run_check text parses as CheckSuiteReport");
    assert_eq!(report.status, CheckStatus::Pass);
    assert!(
        text.len() >= 16_000,
        "test fixture must produce a large run_check payload (>= 16 KB), got {} B",
        text.len()
    );
    assert!(
        rpc["result"].get("structuredContent").is_none(),
        "large run_check MCP response ({} B) must omit redundant structuredContent",
        text.len()
    );
    assert!(
        raw_bytes.len() * 100 < text.len() * 135,
        "large run_check envelope ({} B) must not double-serialize text ({} B)",
        raw_bytes.len(),
        text.len()
    );

    // Negative control: small MCP responses (< 1 KB) keep `structuredContent` for client compat.
    let (_small_bytes, small_rpc) = mcp_tool_call(
        &app,
        &coord_token,
        "post_message",
        json!({ "text": "[fyi] compact payload compatibility check" }),
    )
    .await;
    let (_small_text, small_payload) = parse_mcp_text_payload(&small_rpc);
    assert_eq!(
        small_rpc["result"].get("structuredContent"),
        Some(&small_payload),
        "small MCP responses must retain structuredContent for backward client compatibility"
    );
}

#[test]
fn inv_qw1_proptest_verify_status_size_bounded_independent_of_historical_proof_count() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    let mut runner = proptest::test_runner::TestRunner::new(proptest::test_runner::Config {
        cases: 12,
        rng_seed: RngSeed::Fixed(0x1001_2026),
        ..proptest::test_runner::Config::default()
    });

    runner
        .run(&(15usize..=75, 1usize..=5), |(hist_count, head_count)| {
            let tmp = TempDir::new().expect("tempdir");
            let repo = tmp.path().join("repo");
            let run_dir = tmp.path().join("run");
            fs::create_dir_all(&run_dir).expect("mkdir run");
            let head_sha = init_git_repo(&repo, None);

            let (broker, coord_token) =
                SwarmBroker::open_with_models_config(repo, run_dir.clone(), ModelsConfig::default())
                    .expect("open broker");
            let ledger = build_realistic_ledger(&head_sha, hist_count, head_count);
            seed_ledger_in_run_db(&run_dir, &ledger);

            let (eval_head, gate) = broker
                .evaluate_completion_gate_with_head(None)
                .expect("evaluate gate");
            let legacy_bytes = legacy_jsonrpc_envelope_bytes(&json!({
                "head_sha": eval_head,
                "obligations": gate.obligations,
                "proofs": ledger.proofs,
                "gate": gate,
            }));

            let app = build_mcp_router(Arc::new(broker));
            let (actual_bytes, rpc) =
                rt.block_on(mcp_tool_call(&app, &coord_token, "verify", json!({ "action": "status" })));
            let (text, payload) = parse_mcp_text_payload(&rpc);

            prop_assert!(payload["gate"].get("obligations").is_none());
            prop_assert!(payload["gate"].get("checks").is_none());
            let head_proofs = payload["proofs"]
                .as_array()
                .ok_or_else(|| TestCaseError::fail("default verify status missing 'proofs' array"))?;
            prop_assert_eq!(
                head_proofs.len(),
                head_count,
                "default verify status must return exactly {} HEAD proofs, got {}",
                head_count,
                head_proofs.len()
            );
            for entry in head_proofs {
                prop_assert_eq!(
                    entry["commit_sha"].as_str(),
                    Some(head_sha.as_str()),
                    "every default proof entry must match head_sha"
                );
            }
            prop_assert!(
                actual_bytes.len() < 8192,
                "default verify status must stay O(1) bounded (< 8192 B) even with {hist_count} historical proofs, got {} B",
                actual_bytes.len()
            );
            // No stale historical SHA may leak into the compact default view.
            for idx in 0..hist_count {
                let stale_sha = format!("{idx:040x}");
                prop_assert!(
                    !text.contains(&stale_sha),
                    "stale commit {stale_sha} leaked into default verify status"
                );
            }
            if hist_count >= 40 {
                let reduction_pct =
                    100usize.saturating_sub(actual_bytes.len() * 100 / legacy_bytes.max(1));
                prop_assert!(
                    actual_bytes.len() * 100 <= legacy_bytes * 25,
                    "expected >= 75% reduction for {hist_count} historical proofs, got ~{reduction_pct}%"
                );
            }
            Ok(())
        })
        .expect("INV-QW-1 proptest failed");
}

// ============================================================================
// INV-QW-2: O(1)-Rename Async `target/` Teardown
// ============================================================================

#[test]
fn inv_qw2_staged_20k_target_teardown_reduces_blocking_latency_90_pct_with_zero_leaks() {
    let _qw2_guard = QW2_SERIAL.blocking_lock();
    assert!(drain_async_trash_cleanups(Duration::from_secs(30)));

    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    init_git_repo(&repo, Some("target/\n.build/\nnode_modules/\n"));
    let trash_root = worktree_trash_root(&repo);

    let wt_sync = tmp.path().join("wt-sync");
    let wt_async = tmp.path().join("wt-async");
    git_cmd(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "swarm/sync-baseline",
            &wt_sync.to_string_lossy(),
        ],
    );
    git_cmd(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "swarm/async-o1",
            &wt_async.to_string_lossy(),
        ],
    );

    // Populate identical 20,000-file mock `target/` + `.build/` + `node_modules/` in both worktrees.
    populate_mock_files(&wt_sync.join("target"), 100, 200);
    populate_mock_files(&wt_sync.join(".build"), 5, 20);
    populate_mock_files(&wt_sync.join("node_modules"), 5, 20);

    populate_mock_files(&wt_async.join("target"), 100, 200);
    populate_mock_files(&wt_async.join(".build"), 5, 20);
    populate_mock_files(&wt_async.join("node_modules"), 5, 20);

    // Baseline: synchronous `git worktree remove` deletes all 20,200 files inline.
    let sync_start = Instant::now();
    git::remove_clean_worktree(&repo, &wt_sync).expect("sync worktree remove");
    let sync_elapsed = sync_start.elapsed();
    assert!(!wt_sync.exists());

    // Optimized: O(1)-rename heavy cache dirs -> instant `git worktree remove` -> async unlink.
    let offloads_before = async_trash_offloads_total();
    let async_start = Instant::now();
    let staged = stage_heavy_cache_dirs(&repo, &wt_async);
    let trash_paths = staged.staged_trash_paths();
    assert!(
        trash_paths.len() >= 3,
        "stage_heavy_cache_dirs must stage target/, .build/, and node_modules/ (staged: {trash_paths:?})"
    );
    for p in &trash_paths {
        assert!(
            p.starts_with(&trash_root),
            "staged trash path {} must live inside fixed per-repo trash root {}",
            p.display(),
            trash_root.display()
        );
    }
    assert!(
        !wt_async.join("target").exists(),
        "target/ must be O(1)-renamed out of worktree before git worktree remove"
    );
    git::remove_clean_worktree(&repo, &wt_async).expect("async staged worktree remove");
    staged.detach_async_unlink();
    let async_blocking_elapsed = async_start.elapsed();

    assert!(!wt_async.exists(), "wt_async must be removed");
    assert_eq!(
        git::list_worktrees(&repo).expect("list worktrees").len(),
        1,
        "only main repo worktree must remain registered"
    );
    assert!(
        async_trash_offloads_total() >= offloads_before + 3,
        "async_trash_offloads_total must record staged cache offloads"
    );
    assert!(
        async_blocking_elapsed < Duration::from_secs(2),
        "O(1)-rename worktree teardown must finish blocking work in < 2s (took {async_blocking_elapsed:?})"
    );
    let reduction =
        1.0 - (async_blocking_elapsed.as_secs_f64() / sync_elapsed.as_secs_f64().max(1e-6));
    assert!(
        reduction >= 0.90,
        "O(1)-rename async teardown on 20,000-file target/ must achieve >= 90% blocking latency \
         reduction (got {:.1}%: async {:?} vs sync {:?})",
        reduction * 100.0,
        async_blocking_elapsed,
        sync_elapsed
    );

    // Drain background unlink and verify 0 leaked temp dirs or pending tasks.
    assert!(
        drain_async_trash_cleanups(Duration::from_secs(30)),
        "async trash cleanup must drain cleanly within 30s"
    );
    assert_eq!(
        pending_async_trash_cleanups(),
        0,
        "pending_async_trash_cleanups must be 0 after drain"
    );
    for p in &trash_paths {
        assert!(
            !p.exists(),
            "staged trash path must be completely deleted after drain: {}",
            p.display()
        );
    }
    assert!(
        !trash_root.exists(),
        "per-repo trash root {} must be removed once empty after drain",
        trash_root.display()
    );
    let leftover_trash = find_trash_entries(tmp.path());
    assert!(
        leftover_trash.is_empty(),
        "0 temp trash dirs may leak after async drain, found: {leftover_trash:?}"
    );
}

#[derive(Debug)]
struct GatedDoneExec {
    ready: Arc<Notify>,
    release: Arc<Notify>,
}

impl TurnExecutor for GatedDoneExec {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        let ready = Arc::clone(&self.ready);
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            if req.member.is_coordinator() {
                ready.notify_one();
                let _ = tokio::time::timeout(BOUNDED_WAIT, release.notified()).await;
            }
            Ok(TurnOutcome {
                session_id: None,
                final_text: "ok".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inv_qw2_post_done_hub_and_broker_teardown_completes_under_2s_with_zero_leaked_trash() {
    let _qw2_guard = QW2_SERIAL.lock().await;
    assert!(drain_async_trash_cleanups(Duration::from_secs(30)));

    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("hub");
    save_global_models_config(&home, &ModelsConfig::default()).expect("save models config");
    let repo_dir = tmp.path().join("repo-hub-teardown");
    init_git_repo(&repo_dir, Some("target/\n.build/\nnode_modules/\n"));

    let ready = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let exec = Arc::new(GatedDoneExec {
        ready: Arc::clone(&ready),
        release: Arc::clone(&release),
    });
    let hub = Arc::new(SwarmHub::open(home, exec).expect("open hub"));
    let reg = hub.register_repo(&repo_dir).expect("register repo");

    // Enable pr_per_swarm so Hub creates an isolated `<run_dir>/worktrees/run-root` worktree.
    let store = AdvisorStore::open(&repo_dir).expect("open advisor store");
    store
        .save_repo_integrations(&RepoIntegrationsConfig {
            github: Some(GitHubRepoBinding {
                owner: "acme".to_owned(),
                repo: "quickwins".to_owned(),
                pr_per_swarm: true,
                draft_pr_default: true,
                base_branch: Some("main".to_owned()),
                auto_detected: false,
                ..Default::default()
            }),
            linear: None,
        })
        .expect("save integrations");

    let brief = hub
        .create_brief_proposal(
            &reg.id,
            "Async Teardown Run",
            "Verify post-[done] marks completed in < 2s with 20k-file target/.",
            &[],
            ProofTier::Fast,
        )
        .expect("create brief");
    let rec = hub
        .launch_brief(&reg.id, &brief.id, None, None, None)
        .expect("launch brief");
    tokio::time::timeout(BOUNDED_WAIT, ready.notified())
        .await
        .expect("coordinator turn started");

    let broker = hub.active_swarm(&reg.id).expect("active swarm").broker;
    let run_root = PathBuf::from(&rec.run_dir)
        .join("worktrees")
        .join("run-root");
    assert!(
        run_root.is_dir(),
        "pr_per_swarm must create run-root worktree at {}",
        run_root.display()
    );
    let worker_wt = add_worker(&broker, "builder-1", RoleId::Builder, WorkspaceMode::Share);
    assert!(worker_wt.is_dir(), "worker worktree created");

    // Populate heavy git-ignored build caches in BOTH run-root (20,000 files) and builder-1 worktree.
    populate_mock_files(&run_root.join("target"), 100, 200);
    populate_mock_files(&worker_wt.join("target"), 25, 200);
    populate_mock_files(&worker_wt.join(".build"), 5, 20);
    populate_mock_files(&worker_wt.join("node_modules"), 5, 20);

    let offloads_before = async_trash_offloads_total();

    // Release coordinator turn and post terminal `[done]` (Fast tier with no changes passes gate).
    release.notify_one();
    let done_start = Instant::now();
    broker
        .post_message(
            &MemberName::coordinator(),
            Some("main"),
            "[done] All checks green and ready to close.",
        )
        .expect("post terminal [done]");

    // Wait for RunRecord.status == "completed" in AdvisorStore.
    let completed = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(r) = store
                .list_run_records()
                .expect("list runs")
                .into_iter()
                .find(|r| r.run_id == rec.run_id && r.status == "completed")
            {
                break r;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("run must transition to completed");
    let to_completed = done_start.elapsed();

    assert_eq!(completed.status, "completed");
    assert!(
        to_completed < Duration::from_secs(2),
        "post-[done] teardown to status=completed with 20k-file target/ must finish in < 2s (took {to_completed:?})"
    );
    assert!(
        async_trash_offloads_total() >= offloads_before + 4,
        "both worker worktree (target/.build/node_modules) and run-root (target) must offload via async trash \
         (before={offloads_before}, after={})",
        async_trash_offloads_total()
    );
    assert!(!run_root.exists(), "run-root worktree must be removed");
    assert!(!worker_wt.exists(), "worker worktree must be removed");
    assert_eq!(
        git::list_worktrees(&repo_dir).expect("worktrees").len(),
        1,
        "only main checkout must remain registered after completion"
    );

    assert!(
        drain_async_trash_cleanups(Duration::from_secs(30)),
        "async trash cleanup must drain cleanly"
    );
    assert_eq!(pending_async_trash_cleanups(), 0);
    let trash_root = worktree_trash_root(&repo_dir);
    assert!(
        !trash_root.exists(),
        "per-repo trash root {} must be removed once empty after drain",
        trash_root.display()
    );
    let leaked = find_trash_entries(tmp.path());
    assert!(
        leaked.is_empty(),
        "0 temp trash dirs may leak after async drain, found: {leaked:?}"
    );
}

#[test]
fn inv_qw2_cleanup_safety_preserves_uncommitted_work_tracked_dirs_symlinks_and_restore() {
    let _qw2_guard = QW2_SERIAL.blocking_lock();
    assert!(drain_async_trash_cleanups(Duration::from_secs(30)));

    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo-safety");
    let run_dir = tmp.path().join("run");
    fs::create_dir_all(&run_dir).expect("mkdir run");
    // Deliberately omit `.build/` from `.gitignore` so an untracked `.build/keep.txt` is NOT
    // git-ignored and MUST be preserved on the saved branch (never staged into trash!).
    init_git_repo(&repo, Some("target/\nnode_modules/\n"));

    let (broker, _tok) =
        SwarmBroker::open_with_models_config(repo.clone(), run_dir, ModelsConfig::default())
            .expect("open broker");

    // 1. Dirty worker worktree: uncommitted file + untracked NON-ignored `.build/keep.txt` +
    //    git-ignored `target/` -> work & `.build/keep.txt` saved, ONLY `target/` offloaded.
    let wt_dirty = add_worker(&broker, "b-dirty", RoleId::Builder, WorkspaceMode::Share);
    write_file(&wt_dirty.join("unsaved_feature.rs"), "pub fn saved() {}\n");
    write_file(
        &wt_dirty.join(".build/keep.txt"),
        "precious untracked non-ignored build asset\n",
    );
    populate_mock_files(&wt_dirty.join("target"), 4, 25);

    // 2. Kept worktree (detached HEAD): worktree & its target/ MUST remain untouched.
    let wt_detached = add_worker(&broker, "b-detached", RoleId::Builder, WorkspaceMode::Share);
    git_cmd(&wt_detached, &["checkout", "-q", "--detach", "HEAD"]);
    write_file(&wt_detached.join("target/keep_me.bin"), "untouched\n");

    let offloads_before = async_trash_offloads_total();
    let cleanup = broker.prune_run_worktrees();

    assert!(
        !wt_dirty.exists(),
        "dirty worktree must be removed after saving work"
    );
    assert_eq!(
        cleanup.saved_work_branches.len(),
        1,
        "dirty worktree must save uncommitted work on its branch: {cleanup:?}"
    );
    let saved_branch = &cleanup.saved_work_branches[0];
    assert_eq!(
        git::read_file_at_rev(
            &repo,
            &format!("refs/heads/{saved_branch}"),
            "unsaved_feature.rs"
        )
        .as_deref(),
        Some("pub fn saved() {}\n"),
        "saved branch must contain uncommitted work"
    );
    assert_eq!(
        git::read_file_at_rev(
            &repo,
            &format!("refs/heads/{saved_branch}"),
            ".build/keep.txt"
        )
        .as_deref(),
        Some("precious untracked non-ignored build asset\n"),
        "untracked non-git-ignored .build/ must NEVER be trashed and MUST land on the saved branch"
    );
    assert!(
        git::read_file_at_rev(
            &repo,
            &format!("refs/heads/{saved_branch}"),
            "target/d000/obj_0000.o"
        )
        .is_none(),
        "git-ignored target/ must NOT be committed onto saved branch"
    );
    assert_eq!(
        async_trash_offloads_total(),
        offloads_before + 1,
        "dirty worktree must offload ONLY git-ignored target/ (not non-ignored .build/)"
    );
    assert!(
        wt_detached.is_dir() && wt_detached.join("target/keep_me.bin").is_file(),
        "kept detached worktree and its target/ must remain untouched"
    );

    // 3. Tracked AND untracked non-ignored heavy dirs must NEVER be staged or moved.
    let tracked_repo = tmp.path().join("repo-tracked-target");
    init_git_repo(&tracked_repo, None);
    write_file(&tracked_repo.join("target/tracked.txt"), "do not delete\n");
    git_cmd(&tracked_repo, &["add", "."]);
    git_cmd(&tracked_repo, &["commit", "-q", "-m", "track target"]);
    let wt_tracked = tmp.path().join("wt-tracked");
    git_cmd(
        &tracked_repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "swarm/tracked-target",
            &wt_tracked.to_string_lossy(),
        ],
    );
    // Untracked, non-ignored `.build/untracked.txt` in the same worktree.
    write_file(&wt_tracked.join(".build/untracked.txt"), "keep untracked\n");
    let staged_tracked = stage_heavy_cache_dirs(&tracked_repo, &wt_tracked);
    assert!(
        staged_tracked.staged_trash_paths().is_empty(),
        "tracked and untracked non-ignored heavy dirs must NEVER be staged for trash: {:?}",
        staged_tracked.staged_trash_paths()
    );
    assert!(wt_tracked.join("target/tracked.txt").is_file());
    assert!(wt_tracked.join(".build/untracked.txt").is_file());

    // 4. Symlinked `node_modules` pointing at root repo must NEVER move or delete root's cache,
    //    and `StagedCacheDirs::restore()` restores moved dirs cleanly on failure.
    //    Create root-repo `node_modules/sentinel.js` here (after `add_worker` in Part 1/2) so
    //    macOS APFS worktree warming does not clone `node_modules/` into `wt_dirty`.
    write_file(
        &repo.join("node_modules/sentinel.js"),
        "module.exports = 42;\n",
    );
    let wt_restore = tmp.path().join("wt-restore");
    git_cmd(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "swarm/restore-check",
            &wt_restore.to_string_lossy(),
        ],
    );
    write_file(&wt_restore.join("target/artifact.rlib"), "compiled\n");
    #[cfg(unix)]
    std::os::unix::fs::symlink(repo.join("node_modules"), wt_restore.join("node_modules"))
        .expect("symlink node_modules");

    let staged_restore = stage_heavy_cache_dirs(&repo, &wt_restore);
    assert_eq!(
        staged_restore.staged_trash_paths().len(),
        1,
        "only real ignored target/ dir (not symlinked node_modules) may be staged: {:?}",
        staged_restore.staged_trash_paths()
    );
    assert!(!wt_restore.join("target").exists());
    staged_restore.restore();
    assert_eq!(
        fs::read_to_string(wt_restore.join("target/artifact.rlib")).expect("restored file"),
        "compiled\n",
        "restore() must put staged target/ back in place"
    );
    assert_eq!(
        fs::read_to_string(repo.join("node_modules/sentinel.js")).expect("root sentinel"),
        "module.exports = 42;\n",
        "root repo node_modules must stay intact"
    );

    // 5. Crash-recovery orphan sweep: a stale trash dir left in `worktree_trash_root(&repo)`
    //    from a prior crashed Hub process MUST be swept on the next `stage_heavy_cache_dirs`
    //    and fully removed once drained.
    assert!(drain_async_trash_cleanups(Duration::from_secs(30)));
    let trash_root = worktree_trash_root(&repo);
    let orphan_dir = trash_root.join("orphan-from-crashed-hub");
    write_file(&orphan_dir.join("target/stale_orphan.o"), "stale\n");
    assert!(orphan_dir.is_dir(), "orphan fixture created");

    let staged_sweep = stage_heavy_cache_dirs(&repo, &wt_restore);
    staged_sweep.detach_async_unlink();

    assert!(drain_async_trash_cleanups(Duration::from_secs(30)));
    assert_eq!(pending_async_trash_cleanups(), 0);
    assert!(
        !orphan_dir.exists(),
        "stale orphan trash dir from a prior crash must be swept on next stage_heavy_cache_dirs: {}",
        orphan_dir.display()
    );
    assert!(
        !trash_root.exists(),
        "per-repo trash root {} must be removed once empty after sweep + drain",
        trash_root.display()
    );
    assert!(
        find_trash_entries(tmp.path()).is_empty(),
        "0 temp trash dirs may remain after restore + sweep + drain: {:?}",
        find_trash_entries(tmp.path())
    );
}

// ============================================================================
// INV-QW-3: Warm Coordinator TTL >= 30m
// ============================================================================

#[test]
fn inv_qw3_proptest_warm_coordinator_never_evicted_prematurely_over_30m_idle() {
    let default_ttl = default_warm_idle_ttl();
    assert!(
        (1800..=3600).contains(&default_ttl.as_secs()),
        "default warm ACP idle TTL must be 30–60m (1800..=3600s) so TTL=0 or u64::MAX cannot \
         disable worker eviction, got {default_ttl:?}"
    );

    let mut runner = proptest::test_runner::TestRunner::new(proptest::test_runner::Config {
        cases: 64,
        rng_seed: RngSeed::Fixed(0x1003_2026),
        ..proptest::test_runner::Config::default()
    });

    let base = Instant::now();

    runner
        .run(
            &(0u64..=1800, 0usize..=2, 61u64..=600),
            |(coord_idle_secs, extra_workers, stale_worker_secs)| {
                let run_dir = PathBuf::from("/tmp/swarm-run-qw3");
                let coord = MemberName::coordinator();
                let now = base + Duration::from_secs(coord_idle_secs);

                // 1. Over any 0..=1800s (30m) idle interval under default TTL, @coordinator
                //    MUST NEVER be evicted when another worker parks in the pool.
                let mut entries = vec![WarmPoolEntry {
                    run_dir: run_dir.clone(),
                    member: coord.clone(),
                    last_used: base,
                }];
                for i in 0..extra_workers {
                    entries.push(WarmPoolEntry {
                        run_dir: run_dir.clone(),
                        member: member(&format!("worker-{i}")),
                        last_used: now,
                    });
                }
                let incoming = (run_dir.clone(), member("builder-new"));
                let evicted = select_warm_pool_evictions(&entries, &incoming, now, 4, default_ttl);
                prop_assert!(
                    !evicted.iter().any(|(_, m)| m.is_coordinator()),
                    "coordinator was prematurely evicted after {coord_idle_secs}s idle \
                     (default_ttl={default_ttl:?}, evicted={evicted:?})"
                );

                // 2. Negative control: an idle non-coordinator worker exceeding a configured
                //    short TTL (60s) OR exceeding `default_ttl` MUST still be evicted.
                let short_ttl = Duration::from_secs(60);
                let worker_now = base + Duration::from_secs(stale_worker_secs);
                let stale_entries = vec![WarmPoolEntry {
                    run_dir: run_dir.clone(),
                    member: member("stale-builder"),
                    last_used: base,
                }];
                let evicted_stale =
                    select_warm_pool_evictions(&stale_entries, &incoming, worker_now, 4, short_ttl);
                prop_assert!(
                    evicted_stale
                        .iter()
                        .any(|(_, m)| m.as_str() == "stale-builder"),
                    "idle non-coordinator worker ({stale_worker_secs}s > 60s) must be evicted"
                );
                let past_default_now = base + default_ttl + Duration::from_secs(1);
                let evicted_past_default = select_warm_pool_evictions(
                    &stale_entries,
                    &incoming,
                    past_default_now,
                    4,
                    default_ttl,
                );
                prop_assert!(
                    evicted_past_default
                        .iter()
                        .any(|(_, m)| m.as_str() == "stale-builder"),
                    "idle non-coordinator worker past default TTL ({default_ttl:?}) must be evicted"
                );
                Ok(())
            },
        )
        .expect("INV-QW-3 proptest failed");
}

fn write_persistent_mock_acp_script(script_path: &Path, spawn_log: &Path) {
    let log_posix = spawn_log.to_string_lossy().replace('\\', "/");
    let script = format!(
        "#!/bin/sh\n\
         printf 'spawn\\n' >> \"{log_posix}\"\n\
         while IFS= read -r line; do\n\
           id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\\([0-9][0-9]*\\).*/\\1/p')\n\
           [ -z \"$id\" ] && id=1\n\
           case \"$line\" in\n\
             *'\"method\":\"initialize\"'*)\n\
               printf '{{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{{\"protocolVersion\":1,\"authMethods\":[]}}}}\\n' \"$id\"\n\
               ;;\n\
             *'\"method\":\"session/new\"'*)\n\
               printf '{{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{{\"sessionId\":\"warm-sess-qw3\"}}}}\\n' \"$id\"\n\
               ;;\n\
             *'\"method\":\"session/prompt\"'*)\n\
               printf '{{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{{\"stopReason\":\"end_turn\"}}}}\\n' \"$id\"\n\
               ;;\n\
           esac\n\
         done\n"
    );
    write_executable(script_path, &script);
}

fn mock_acp_turn_request(
    member_name: &str,
    role: RoleId,
    sh: &str,
    script_arg: &str,
    run_dir: &Path,
    cwd: &Path,
) -> TurnRequest {
    TurnRequest {
        member: member(member_name),
        role,
        driver: "acp".to_owned(),
        model: String::new(),
        acp_command: vec![sh.to_owned(), script_arg.to_owned()],
        billing: None,
        cwd: cwd.to_path_buf(),
        run_dir: run_dir.to_path_buf(),
        system_prompt: String::new(),
        user_message: "ping".to_owned(),
        attachments: Vec::new(),
        mcp_url: "http://127.0.0.1:0/mcp".to_owned(),
        mcp_token: "tok".to_owned(),
        resume_session_id: None,
        fork_session: false,
        read_only: false,
        keep_warm: true,
        reasoning_effort: None,
        activity_tx: None,
    }
}

fn line_count(path: &Path) -> usize {
    fs::read_to_string(path).map_or(0, |s| s.lines().filter(|l| !l.trim().is_empty()).count())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inv_qw3_live_acp_driver_retains_warm_coordinator_across_30m_idle_clock_and_cleans_on_shutdown()
 {
    let tmp = TempDir::new().expect("tempdir");
    let hub_dir = tmp.path().join("hub");
    let run_dir = tmp.path().join("run");
    fs::create_dir_all(&hub_dir).expect("mkdir hub");
    fs::create_dir_all(&run_dir).expect("mkdir run");

    let sh = shell_program().to_string_lossy().into_owned();
    let coord_script = tmp.path().join("mock_acp_coord.sh");
    let coord_log = tmp.path().join("coord.spawns");
    write_persistent_mock_acp_script(&coord_script, &coord_log);
    let coord_script_arg = coord_script.to_string_lossy().replace('\\', "/");

    let worker_script = tmp.path().join("mock_acp_worker.sh");
    let worker_log = tmp.path().join("worker.spawns");
    write_persistent_mock_acp_script(&worker_script, &worker_log);
    let worker_script_arg = worker_script.to_string_lossy().replace('\\', "/");

    let base = Instant::now();
    let clock_offset_secs = Arc::new(AtomicU64::new(0));
    let clk_ref = Arc::clone(&clock_offset_secs);
    let clock = Arc::new(move || base + Duration::from_secs(clk_ref.load(Ordering::SeqCst)));

    let driver = AcpDriver::with_pool_config(
        hub_dir.clone(),
        AcpPoolConfig {
            max_workers: Some(4),
            // Explicitly use default TTL (must retain @coordinator across >= 30m idle).
            idle_ttl: None,
            clock: Some(clock),
        },
    );
    let coord = MemberName::coordinator();

    // 1. Coordinator cold turn #1 at t=0 -> spawns once and parks warm.
    let t1 = tokio::time::timeout(
        BOUNDED_WAIT,
        driver.run_turn(mock_acp_turn_request(
            "coordinator",
            RoleId::Coordinator,
            &sh,
            &coord_script_arg,
            &run_dir,
            tmp.path(),
        )),
    )
    .await
    .expect("coord turn 1 timeout")
    .expect("coord turn 1 ok");
    assert_eq!(t1.session_id.as_deref(), Some("warm-sess-qw3"));
    assert_eq!(line_count(&coord_log), 1, "coordinator spawned once");
    assert!(driver.has_warm_worker(&run_dir, &coord).await);

    // 2. Advance clock to 11m (660s — past legacy 600s TTL) and park builder-1.
    clock_offset_secs.store(660, Ordering::SeqCst);
    tokio::time::timeout(
        BOUNDED_WAIT,
        driver.run_turn(mock_acp_turn_request(
            "builder-1",
            RoleId::Builder,
            &sh,
            &worker_script_arg,
            &run_dir,
            tmp.path(),
        )),
    )
    .await
    .expect("builder-1 turn timeout")
    .expect("builder-1 turn ok");
    assert!(
        driver.has_warm_worker(&run_dir, &coord).await,
        "coordinator must NOT be evicted at 11m (660s) idle"
    );

    // 3. Advance clock to 30m (1800s total idle since coordinator turn 1) and park qa-1.
    clock_offset_secs.store(1800, Ordering::SeqCst);
    tokio::time::timeout(
        BOUNDED_WAIT,
        driver.run_turn(mock_acp_turn_request(
            "qa-1",
            RoleId::Qa,
            &sh,
            &worker_script_arg,
            &run_dir,
            tmp.path(),
        )),
    )
    .await
    .expect("qa-1 turn timeout")
    .expect("qa-1 turn ok");
    assert!(
        driver.has_warm_worker(&run_dir, &coord).await,
        "coordinator must NOT be evicted after 30m (1800s) idle"
    );

    // 4. Coordinator turn #2 at t=1800s MUST reuse the exact same warm process (0 cold respawns!).
    let t2 = tokio::time::timeout(
        BOUNDED_WAIT,
        driver.run_turn(mock_acp_turn_request(
            "coordinator",
            RoleId::Coordinator,
            &sh,
            &coord_script_arg,
            &run_dir,
            tmp.path(),
        )),
    )
    .await
    .expect("coord turn 2 timeout")
    .expect("coord turn 2 ok");
    assert_eq!(t2.session_id.as_deref(), Some("warm-sess-qw3"));
    assert_eq!(
        line_count(&coord_log),
        1,
        "warm coordinator must incur 0 premature evictions / cold respawns over 30m idle"
    );

    // 5. shutdown_run cleanly terminates coordinator and all run workers.
    driver.shutdown_run(&run_dir).await;
    assert!(!driver.has_warm_worker(&run_dir, &coord).await);
    assert_eq!(driver.warm_worker_count().await, 0);

    // 6. Negative control: configurable short TTL still evicts idle non-coordinator workers.
    let short_offset = Arc::new(AtomicU64::new(0));
    let short_ref = Arc::clone(&short_offset);
    let short_clock =
        Arc::new(move || base + Duration::from_secs(short_ref.load(Ordering::SeqCst)));
    let short_driver = AcpDriver::with_pool_config(
        hub_dir,
        AcpPoolConfig {
            max_workers: Some(4),
            idle_ttl: Some(Duration::from_secs(60)),
            clock: Some(short_clock),
        },
    );
    tokio::time::timeout(
        BOUNDED_WAIT,
        short_driver.run_turn(mock_acp_turn_request(
            "builder-stale",
            RoleId::Builder,
            &sh,
            &worker_script_arg,
            &run_dir,
            tmp.path(),
        )),
    )
    .await
    .expect("builder-stale turn timeout")
    .expect("builder-stale turn ok");
    assert!(
        short_driver
            .has_warm_worker(&run_dir, &member("builder-stale"))
            .await
    );

    short_offset.store(120, Ordering::SeqCst);
    tokio::time::timeout(
        BOUNDED_WAIT,
        short_driver.run_turn(mock_acp_turn_request(
            "qa-fresh",
            RoleId::Qa,
            &sh,
            &worker_script_arg,
            &run_dir,
            tmp.path(),
        )),
    )
    .await
    .expect("qa-fresh turn timeout")
    .expect("qa-fresh turn ok");
    assert!(
        !short_driver
            .has_warm_worker(&run_dir, &member("builder-stale"))
            .await,
        "non-coordinator worker idle 120s > 60s configured TTL must be evicted"
    );
    short_driver.shutdown_run(&run_dir).await;
}

// ============================================================================
// INV-QW-4: Watchdog Edge Fixes (`PendingAdvisor` & `awaiting_human` before `stuck`)
// ============================================================================

#[derive(Debug, Default)]
struct NoopExec;

impl TurnExecutor for NoopExec {
    fn execute_turn(&self, _: TurnRequest) -> BoxTurnFuture<'_> {
        Box::pin(async move {
            Ok(TurnOutcome {
                session_id: None,
                final_text: "ok".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inv_qw4_hub_pending_advisor_escalation_suppresses_stall_nudges_and_resumes_on_resolve() {
    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("hub");
    save_global_models_config(&home, &ModelsConfig::default()).expect("save models config");
    let repo_dir = tmp.path().join("repo-pending-advisor");
    init_git_repo(&repo_dir, None);

    let hub = Arc::new(SwarmHub::open(home, Arc::new(NoopExec)).expect("open hub"));
    let reg = hub.register_repo(&repo_dir).expect("register repo");
    let brief = hub
        .create_brief_proposal(
            &reg.id,
            "PendingAdvisor Watchdog Test",
            "Verify PendingAdvisor suppresses false stall nudges.",
            &[],
            ProofTier::Fast,
        )
        .expect("create brief");
    let rec = hub
        .launch_brief(&reg.id, &brief.id, None, None, None)
        .expect("launch brief");
    let broker = hub.active_swarm(&reg.id).expect("active swarm").broker;

    // Wait for initial NoopExec coordinator turn to park.
    tokio::time::timeout(BOUNDED_WAIT, async {
        loop {
            if broker
                .list_members()
                .expect("members")
                .iter()
                .any(|m| m.name.is_coordinator() && m.state == MemberState::Waiting)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("coordinator parked");

    // Create an escalation in `PendingAdvisor` (NOT promoted to `AwaitingUser`).
    let store = AdvisorStore::open(&repo_dir).expect("open advisor store");
    let esc = store
        .create_escalation(
            &rec.run_id,
            "main",
            EscalationCategory::ProductAmbiguity,
            "Waiting for Advisor triage",
            None,
        )
        .expect("create escalation");
    assert_eq!(esc.status, EscalationStatus::PendingAdvisor);

    // Follow with a `[fyi]` post so the last board post is NOT `[escalation:...]`.
    broker
        .post_message(
            &MemberName::coordinator(),
            Some("main"),
            "[fyi] Escalated to Advisor; pausing until guidance arrives.",
        )
        .expect("post fyi");

    let watchdog = broker.spawn_stall_watchdog(Duration::from_millis(20));
    tokio::time::sleep(Duration::from_millis(240)).await;
    watchdog.abort();
    let _ = watchdog.await;

    let stalls_during_pending = stall_posts(&broker);
    assert!(
        stalls_during_pending.is_empty(),
        "open PendingAdvisor escalation must suppress all [stall] nudges (got: {stalls_during_pending:?})"
    );

    // Negative control: once the PendingAdvisor escalation is dismissed, stall detection resumes.
    store
        .dismiss_escalation(&esc.id, Some("Advisor resolved"))
        .expect("dismiss escalation");
    let watchdog2 = broker.spawn_stall_watchdog(Duration::from_millis(20));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if !stall_posts(&broker).is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("stall detection must resume once PendingAdvisor escalation is cleared");
    watchdog2.abort();
    let _ = watchdog2.await;

    hub.shutdown_all_swarms();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inv_qw4_broker_watchdog_checks_awaiting_human_before_firing_report_stuck() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo-watchdog-order");
    let run_dir = tmp.path().join("run");
    fs::create_dir_all(&run_dir).expect("mkdir run");
    init_git_repo(&repo, None);

    let (broker, _tok) =
        SwarmBroker::open_with_models_config(repo, run_dir, ModelsConfig::default())
            .expect("open broker");
    broker.set_inherit_workspace_consent(true).unwrap();
    add_worker(
        &broker,
        "builder-1",
        RoleId::Builder,
        WorkspaceMode::Inherit,
    );
    let broker = Arc::new(broker);

    // Leave coordinator + builder-1 parked with an unanswered `@builder-1` mention so
    // `report.stuck` is explicitly non-empty!
    broker
        .post_message(
            &MemberName::coordinator(),
            Some("main"),
            "@builder-1 Please implement the ticket.",
        )
        .expect("mention builder-1");
    broker
        .set_member_state(&MemberName::coordinator(), MemberState::Waiting, None)
        .expect("park coordinator");
    broker
        .set_member_state(&member("builder-1"), MemberState::Waiting, None)
        .expect("park builder-1");
    let report = broker
        .stall_report_with_window(Duration::ZERO)
        .expect("stall report");
    assert!(
        report
            .stuck
            .iter()
            .any(|s| s.target.as_str() == "builder-1"),
        "precondition: builder-1 must be present in report.stuck before watchdog runs: {report:?}"
    );

    // Case A: awaiting_user_hook == true + trailing `[fyi]` post -> 0 stuck or swarm nudges!
    let awaiting_flag = Arc::new(AtomicBool::new(true));
    let flag_clone = Arc::clone(&awaiting_flag);
    broker.set_awaiting_user_check(move || flag_clone.load(Ordering::SeqCst));
    broker
        .post_message(
            &MemberName::coordinator(),
            Some("main"),
            "[fyi] Waiting on human decision.",
        )
        .expect("post fyi");

    let wd_a = broker.spawn_stall_watchdog(Duration::from_millis(20));
    tokio::time::sleep(Duration::from_millis(240)).await;
    wd_a.abort();
    let _ = wd_a.await;

    assert!(
        stall_posts(&broker).is_empty(),
        "watchdog must check awaiting_human BEFORE firing report.stuck alerts (Case A hook=true): {:?}",
        stall_posts(&broker)
    );

    // Case B: hook == false, but board ends on coordinator `[escalation:...]` -> still 0 stuck nudges!
    awaiting_flag.store(false, Ordering::SeqCst);
    broker
        .request_escalation(
            &MemberName::coordinator(),
            EscalationCategory::ProductAmbiguity,
            "Need owner guidance before builder proceeds",
            None,
            None,
        )
        .expect("request escalation");

    let wd_b = broker.spawn_stall_watchdog(Duration::from_millis(20));
    tokio::time::sleep(Duration::from_millis(240)).await;
    wd_b.abort();
    let _ = wd_b.await;

    assert!(
        stall_posts(&broker).is_empty(),
        "watchdog must suppress report.stuck alerts while trailing [escalation:...] awaits human (Case B): {:?}",
        stall_posts(&broker)
    );

    // Negative control: once awaiting_human clears, `report.stuck` fires `@builder-1 [stall]`
    // and then escalates to `@coordinator [stall]` cleanly.
    broker
        .post_message(
            &MemberName::coordinator(),
            Some("main"),
            "[fyi] Human replied; resuming normal monitoring.",
        )
        .expect("clear escalation tail");
    let wd_c = broker.spawn_stall_watchdog(Duration::from_millis(20));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let posts = stall_posts(&broker);
            if posts.iter().any(|p| p.contains("@builder-1 [stall]"))
                && posts.iter().any(|p| p.contains("@coordinator [stall]"))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("clearing awaiting_human must restore normal report.stuck nudges and coordinator escalation");
    wd_c.abort();
    let _ = wd_c.await;
}
