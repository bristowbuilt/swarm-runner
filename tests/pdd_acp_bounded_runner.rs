//! PDD Layer 1 executable specification for Ticket T2 (`opt-04-acp-bounded-runner`):
//! Bounded-Wait MCP Targeted Test Runner for Builders + Stop Heartbeating ACP Poll Loops.
//!
//! Proof Tier: `Standard`
//!
//! Invariants encoded:
//! - `INV-T2-1`: Bounded-wait builder targeted spec runner through `CheckJobRegistry`:
//!   - MCP `tools/list` advertises `spec_id`, `job_id`, `wait_secs` (max 120), and `mode` on
//!     `run_check`.
//!   - Builders can run `run_check{spec_id, wait_secs}` in their own workspace (both dirty
//!     uncommitted worktrees and clean commits), executing the locked spec's `build_command` and
//!     `test_command` without running unrelated full repo jigs.
//!   - In-flight runs register in `broker.check_jobs()`, return `status: "in_progress"` +
//!     `job_id` after `wait_secs`, and resume cleanly via `run_check{job_id, wait_secs}` with
//!     exactly 1 underlying spec execution.
//!   - Failing spec tests return `status: "code_failure"` surfacing failing diagnostic output;
//!     unknown/unlocked `spec_id`, cross-builder `job_id` / `member`, and `scout` calls are
//!     refused.
//!   - Concurrent builder requests synchronized on a `tokio::sync::Barrier` are bounded and
//!     preserve cross-builder isolation under `CheckJobRegistry`.
//! - `INV-T2-2`: Live bounded-wait behavior under `CheckJobRegistry`:
//!   - One-call completion: a gated `run_check{spec_id, wait_secs: 5}` released once `spec.started`
//!     appears completes directly on the FIRST call with `status: "pass"` and `spec_runs == 1`.
//!   - Honored wait window: gated `run_check{spec_id, wait_secs: 1}` (and `job_id` resume with
//!     `wait_secs: 2`, and `mode: "fast"` with `wait_secs: 1`) waits at least ~90% of `wait_secs`
//!     before returning `status: "in_progress"`, then completes on resume with 1 underlying run.
//! - `INV-T2-3`: Security, proof-gate honesty, and join-key / cache isolation:
//!   - Builder-invoked `run_check{spec_id}` (passing or failing, dirty or clean commit, even if
//!     `mode: "full"` is supplied) NEVER records `ProofKind::SpecTests`, `ProofKind::ReviewSignOff`,
//!     or `ProofKind::FullCheck { mode: Full }` in `VerificationLedger`, NEVER clears
//!     `spec_tests_required` / `check_required` / `independent_signoff_required`, and NEVER
//!     poisons or bypasses an independent verifier's `verify{action:"run_spec_tests"}`.
//!   - `verify{action:"run_spec_tests"}` continues to refuse `RoleId::Builder`.
//!   - Join-key & cache isolation: on clean HEAD, an in-flight `run_check{spec_id}` gets a
//!     distinct `job_id` from a concurrent `run_check{mode:"full"}` (which still executes
//!     `jig:gate`), and a cached `run_check{mode:"full"}` pass NEVER answers `run_check{spec_id}`
//!     without executing the spec's build & test commands.
//! - `INV-T2-4`: `src/adapters/drivers/acp.rs` caps consecutive pure `manage_task` / `swarm_wait`
//!   status polls (including alternating polls and interleaved `agent_thought_chunk`) so sustained
//!   poll loops emit 0 further `ActivityEvent`s past a small constant cap (`>= 1` so isolated
//!   single polls between real work still emit a heartbeat), without dropping legitimate work
//!   (`edit_file`, `read_file`, `run_check`, `agent_message_chunk`, non-poll `agent_thought_chunk`)
//!   and resetting the cap on forward progress.
//! - `INV-T2-5`: Rendered builder role prompt (`PacksLoader::load_role_persona` on-disk & Tier-3
//!   embedded + `compose_worker_prompt`) instructs builders to use bounded-wait MCP `run_check`
//!   (`spec_id` / `job_id`) and explicitly contains a line prohibiting `manage_task`/poll loops,
//!   while keeping `RoleId::Scout` free of `run_check` instructions.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::similar_names,
    reason = "PDD specification tests assert failure diagnostics and invariants directly"
)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::{Barrier, mpsc};
use tower::ServiceExt;

use swarm_runner::adapters::broker::{AddWorkerParams, SwarmBroker};
use swarm_runner::adapters::config::ModelsConfig;
use swarm_runner::adapters::drivers::acp::AcpDriver;
use swarm_runner::adapters::drivers::{ActivityEvent, TurnRequest};
use swarm_runner::adapters::mcp::build_mcp_router;
use swarm_runner::adapters::packs_loader::PacksLoader;
use swarm_runner::adapters::platform::shell_program;
use swarm_runner::core::check_mode::CheckMode;
use swarm_runner::core::completion::{ProofDetail, ProofKind};
use swarm_runner::core::packs::{PromptInputs, compose_worker_prompt};
use swarm_runner::core::types::{MemberName, ProofTier, RoleId, WorkflowMode, WorkspaceMode};

const BOUNDED_WAIT: Duration = Duration::from_secs(10);
const SPEC_ID: &str = "spec-bounded-t2";
const DRAFT_SPEC_ID: &str = "spec-unlocked-draft";
const FAILURE_MARKER: &str = "UNIQUE_SPEC_FAILURE_MARKER_T2_745";

// ============================================================================
// Cross-platform helpers
// ============================================================================

fn sh_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn git(dir: &Path, args: &[&str]) -> String {
    let run = |argv: &[&str]| {
        let out = Command::new("git")
            .args([
                "-c",
                "user.name=pdd-t2",
                "-c",
                "user.email=pdd-t2@swarm-runner.local",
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
    }
    stdout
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

fn member(raw: &str) -> MemberName {
    MemberName::parse_any(raw).expect("valid member name")
}

fn count_lines(path: &Path) -> usize {
    fs::read_to_string(path).map_or(0, |s| s.lines().filter(|l| !l.trim().is_empty()).count())
}

async fn wait_for_file_bounded(path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    path.exists()
}

/// Releases a file-gated shell fixture on drop even if a test panics mid-flight,
/// preventing leaked child shell processes or hanging background threads.
struct ReleaseOnDrop(Vec<PathBuf>);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = fs::write(path, "release\n");
        }
    }
}

// ============================================================================
// MCP JSON-RPC test client helpers
// ============================================================================

async fn mcp_rpc(router: &Router, token: &str, method: &str, params: Value) -> Value {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params
    });
    let req = Request::post("/mcp")
        .header(header::HOST, "127.0.0.1:7742")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("build MCP request");
    let resp = tokio::time::timeout(BOUNDED_WAIT, router.clone().oneshot(req))
        .await
        .expect("MCP request timed out")
        .expect("MCP router oneshot");
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "MCP /mcp must return 200 OK for authenticated JSON-RPC call"
    );
    let bytes = axum::body::to_bytes(resp.into_body(), 4 << 20)
        .await
        .expect("read response body");
    let envelope: Value = serde_json::from_slice(&bytes).expect("parse JSON-RPC envelope");
    assert!(
        envelope.get("error").is_none(),
        "unexpected JSON-RPC protocol error: {envelope}"
    );
    envelope.get("result").expect("JSON-RPC result").clone()
}

async fn mcp_call_tool(
    router: &Router,
    token: &str,
    tool: &str,
    args: Value,
) -> (bool, Value, String) {
    let result = mcp_rpc(
        router,
        token,
        "tools/call",
        json!({ "name": tool, "arguments": args }),
    )
    .await;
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
        .unwrap_or_else(|| serde_json::from_str(&text).unwrap_or(Value::Null));
    (is_error, structured, text)
}

// ============================================================================
// Bounded-wait MCP & PDD fixture
// ============================================================================

struct BoundedSpecFixture {
    _tmp: TempDir,
    broker: Arc<SwarmBroker>,
    router: Router,
    tokens: BTreeMap<String, String>,
    builder1_ws: PathBuf,
    // Spec command control & counter files (all live outside repo so worktree stays pristine)
    build_runs_file: PathBuf,
    spec_runs_file: PathBuf,
    spec_gate_flag: PathBuf,
    spec_started_file: PathBuf,
    spec_release_file: PathBuf,
    spec_pass_flag: PathBuf,
    // Full repo jig control & counter files
    jig_runs_file: PathBuf,
    jig_gate_flag: PathBuf,
    jig_started_file: PathBuf,
    jig_release_file: PathBuf,
    _release_guard: ReleaseOnDrop,
}

impl BoundedSpecFixture {
    fn new() -> Self {
        let tmp = TempDir::new().expect("create tempdir");
        let repo_dir = tmp.path().join("repo");
        let run_dir = tmp.path().join("run");
        fs::create_dir_all(&repo_dir).expect("mkdir repo");
        fs::create_dir_all(&run_dir).expect("mkdir run");

        let build_runs_file = tmp.path().join("spec_build.runs");
        let spec_runs_file = tmp.path().join("spec_test.runs");
        let spec_gate_flag = tmp.path().join("spec.gate");
        let spec_started_file = tmp.path().join("spec.started");
        let spec_release_file = tmp.path().join("spec.release");
        let spec_pass_flag = tmp.path().join("spec.pass");

        let jig_runs_file = tmp.path().join("jig.runs");
        let jig_gate_flag = tmp.path().join("jig.gate");
        let jig_started_file = tmp.path().join("jig.started");
        let jig_release_file = tmp.path().join("jig.release");

        // Repo-local jig: records every execution and optionally blocks on jig_release_file.
        let jig_script = format!(
            "#!/bin/sh\n\
             echo run >> \"{}\"\n\
             if [ -f \"{}\" ]; then\n\
               : > \"{}\"\n\
               i=0\n\
               while [ ! -f \"{}\" ] && [ \"$i\" -lt 400 ]; do\n\
                 sleep 0.02\n\
                 i=$((i + 1))\n\
               done\n\
             fi\n\
             exit 0\n",
            sh_path(&jig_runs_file),
            sh_path(&jig_gate_flag),
            sh_path(&jig_started_file),
            sh_path(&jig_release_file),
        );
        write_executable(&repo_dir.join(".swarm/jigs/gate/check"), &jig_script);
        write_file(
            &repo_dir.join(".swarm.toml"),
            "[project]\nname = \"t2-bounded-fixture\"\njigs = [\"gate\"]\n",
        );
        write_file(
            &repo_dir.join("src/lib.rs"),
            "pub fn value() -> u32 { 1 }\n",
        );
        write_file(
            &repo_dir.join("tests/spec_fixture.rs"),
            "// locked fixture spec file\n",
        );

        git(&repo_dir, &["init", "-q"]);
        git(&repo_dir, &["add", "-A"]);
        git(&repo_dir, &["commit", "-q", "-m", "initial"]);
        let locked_head = git(&repo_dir, &["rev-parse", "HEAD"]);

        let (broker, _) = SwarmBroker::open_with_models_config(
            repo_dir.clone(),
            run_dir,
            ModelsConfig::default(),
        )
        .expect("open broker");
        broker
            .set_workflow_mode(WorkflowMode::Standard)
            .expect("workflow mode");
        broker.set_proof_tier(ProofTier::Standard).expect("tier");
        broker
            .set_inherit_workspace_consent(true)
            .expect("inherit consent");

        let coord = MemberName::coordinator();
        for (name, role, ws) in [
            ("spec-auth", RoleId::SpecAuthor, WorkspaceMode::Inherit),
            ("rev-1", RoleId::Reviewer, WorkspaceMode::Inherit),
            ("qa-1", RoleId::Qa, WorkspaceMode::Inherit),
            ("scout-1", RoleId::Scout, WorkspaceMode::Inherit),
            ("builder-1", RoleId::Builder, WorkspaceMode::Share),
            ("builder-2", RoleId::Builder, WorkspaceMode::Share),
        ] {
            broker
                .add_worker(
                    &coord,
                    AddWorkerParams {
                        name: name.to_owned(),
                        role,
                        brief: format!("T2 fixture {name}"),
                        model: None,
                        workspace: ws,
                        channels: vec!["main".to_owned()],
                        fork: None,
                        owned_paths: Vec::new(),
                    },
                )
                .expect("add worker");
        }

        // Cross-platform build & test commands for the locked PDD spec.
        // All marker paths live outside repo_dir so `lock_pdd_spec`'s pristine check passes.
        let build_cmd = format!("echo build >> \"{}\"", sh_path(&build_runs_file));
        let test_cmd = format!(
            "echo run >> \"{runs}\"; \
             if [ -f \"{gate}\" ]; then \
               : > \"{started}\"; \
               i=0; \
               while [ ! -f \"{rel}\" ] && [ \"$i\" -lt 400 ]; do sleep 0.02; i=$((i + 1)); done; \
             fi; \
             if [ -f \"{pass}\" ]; then echo SPEC_PASS_OK; exit 0; fi; \
             echo \"{marker}\" >&2; exit 1",
            runs = sh_path(&spec_runs_file),
            gate = sh_path(&spec_gate_flag),
            started = sh_path(&spec_started_file),
            rel = sh_path(&spec_release_file),
            pass = sh_path(&spec_pass_flag),
            marker = FAILURE_MARKER,
        );

        let spec_auth = member("spec-auth");
        let rev_1 = member("rev-1");
        let builder_1 = member("builder-1");

        // Submit, approve, assign builder-1, and lock SPEC_ID (fails against outlines as required).
        broker
            .submit_pdd_spec(
                &spec_auth,
                SPEC_ID.to_owned(),
                vec!["INV-T2-FIXTURE: bounded spec execution".to_owned()],
                vec!["tests/spec_fixture.rs".to_owned()],
                Some(ProofTier::Standard),
                Some(test_cmd),
                Some(build_cmd),
            )
            .expect("submit locked spec");
        broker
            .approve_invariants_as_member(&rev_1, SPEC_ID)
            .expect("approve locked spec");
        broker
            .assign_pdd_builder(&coord, SPEC_ID, &builder_1)
            .expect("assign builder-1");
        broker
            .lock_pdd_spec(&coord, SPEC_ID, Some(locked_head))
            .expect("lock spec against failing outlines");

        // Also submit an unlocked draft spec to verify unlocked specs are refused.
        broker
            .submit_pdd_spec(
                &spec_auth,
                DRAFT_SPEC_ID.to_owned(),
                vec!["INV-DRAFT: unlocked".to_owned()],
                vec!["tests/spec_fixture.rs".to_owned()],
                Some(ProofTier::Standard),
                Some("exit 1".to_owned()),
                None,
            )
            .expect("submit draft spec");

        // Clear counts from `lock_pdd_spec`'s pre-lock verification run.
        let _ = fs::remove_file(&build_runs_file);
        let _ = fs::remove_file(&spec_runs_file);

        let tokens = broker
            .list_members_with_tokens()
            .expect("member tokens")
            .into_iter()
            .map(|(m, tok)| (m.name.as_str().to_owned(), tok))
            .collect::<BTreeMap<_, _>>();
        let builder1_ws = broker
            .member_workspace_path(&builder_1)
            .expect("builder-1 workspace");

        let broker = Arc::new(broker);
        let router = build_mcp_router(Arc::clone(&broker));

        Self {
            _tmp: tmp,
            broker,
            router,
            tokens,
            builder1_ws,
            build_runs_file,
            spec_runs_file,
            spec_gate_flag,
            spec_started_file,
            spec_release_file: spec_release_file.clone(),
            spec_pass_flag,
            jig_runs_file,
            jig_gate_flag,
            jig_started_file,
            jig_release_file: jig_release_file.clone(),
            _release_guard: ReleaseOnDrop(vec![spec_release_file, jig_release_file]),
        }
    }

    fn token(&self, name: &str) -> String {
        self.tokens
            .get(name)
            .unwrap_or_else(|| panic!("missing token for '{name}'"))
            .clone()
    }

    fn enable_spec_pass(&self) {
        write_file(&self.spec_pass_flag, "pass\n");
    }

    fn enable_spec_fail(&self) {
        let _ = fs::remove_file(&self.spec_pass_flag);
    }

    fn arm_spec_gate(&self) {
        let _ = fs::remove_file(&self.spec_started_file);
        let _ = fs::remove_file(&self.spec_release_file);
        write_file(&self.spec_gate_flag, "gate\n");
    }

    fn disarm_spec_gate(&self) {
        let _ = fs::remove_file(&self.spec_gate_flag);
        let _ = fs::remove_file(&self.spec_started_file);
        let _ = fs::remove_file(&self.spec_release_file);
    }

    fn release_spec_gate(&self) {
        write_file(&self.spec_release_file, "go\n");
    }

    fn arm_jig_gate(&self) {
        let _ = fs::remove_file(&self.jig_started_file);
        let _ = fs::remove_file(&self.jig_release_file);
        write_file(&self.jig_gate_flag, "gate\n");
    }

    fn disarm_jig_gate(&self) {
        let _ = fs::remove_file(&self.jig_gate_flag);
        let _ = fs::remove_file(&self.jig_started_file);
        let _ = fs::remove_file(&self.jig_release_file);
    }

    fn release_jig_gate(&self) {
        write_file(&self.jig_release_file, "go\n");
    }

    fn spec_runs(&self) -> usize {
        count_lines(&self.spec_runs_file)
    }

    fn build_runs(&self) -> usize {
        count_lines(&self.build_runs_file)
    }

    fn jig_runs(&self) -> usize {
        count_lines(&self.jig_runs_file)
    }
}

// ============================================================================
// INV-T2-1: Bounded-wait MCP targeted spec runner through CheckJobRegistry
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inv_t2_1_run_check_schema_exposes_spec_id_and_bounded_wait_params() {
    let fx = BoundedSpecFixture::new();
    let tok_b1 = fx.token("builder-1");
    let listed = mcp_rpc(&fx.router, &tok_b1, "tools/list", json!({})).await;
    let tools = listed["tools"].as_array().expect("tools array");
    let run_check = tools
        .iter()
        .find(|t| t["name"] == "run_check")
        .expect("run_check tool descriptor");
    let props = &run_check["inputSchema"]["properties"];

    assert_eq!(
        props["spec_id"]["type"], "string",
        "run_check inputSchema must expose string `spec_id` for targeted builder spec runs: {props}"
    );
    assert_eq!(
        props["job_id"]["type"], "string",
        "run_check inputSchema must expose string `job_id` for bounded-wait resume: {props}"
    );
    assert_eq!(
        props["wait_secs"]["type"], "integer",
        "run_check inputSchema must expose integer `wait_secs`: {props}"
    );
    assert_eq!(
        props["wait_secs"]["maximum"], 120,
        "run_check `wait_secs` must support up to 120s bounded waits: {props}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inv_t2_1_builder_bounded_wait_spec_run_in_progress_resume_and_isolation() {
    let fx = BoundedSpecFixture::new();
    let tok_b1 = fx.token("builder-1");
    let tok_b2 = fx.token("builder-2");
    let tok_scout = fx.token("scout-1");

    // Dirty builder-1's Share worktree to prove builders can iterate on uncommitted code.
    write_file(
        &fx.builder1_ws.join("src/wip.rs"),
        "pub fn wip() -> u32 { 42 }\n",
    );

    fx.enable_spec_pass();
    fx.arm_spec_gate();

    // Call 1: builder-1 starts a targeted spec check with wait_secs=1; hits barrier -> in_progress.
    let (err1, body1, text1) = mcp_call_tool(
        &fx.router,
        &tok_b1,
        "run_check",
        json!({ "spec_id": SPEC_ID, "wait_secs": 1 }),
    )
    .await;
    assert!(
        !err1,
        "builder run_check{{spec_id}} must not error: {text1}"
    );
    assert_eq!(
        body1["status"], "in_progress",
        "slow targeted spec run exceeding wait_secs must return in_progress checkpoint: {body1}"
    );
    let job_id = body1["job_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .expect("in_progress checkpoint must carry non-empty job_id")
        .to_owned();

    assert!(
        wait_for_file_bounded(&fx.spec_started_file, Duration::from_secs(3)).await,
        "spec test command should have started executing in background CheckJobRegistry task"
    );
    assert!(
        fx.broker
            .check_jobs()
            .lookup_job(&job_id, &member("builder-1"))
            .is_ok(),
        "in-flight targeted spec check must be registered in CheckJobRegistry"
    );
    assert_eq!(
        fx.jig_runs(),
        0,
        "targeted spec_id run must NOT execute unrelated full repo jigs"
    );

    // Cross-builder isolation: builder-2 cannot poll builder-1's job_id or target builder-1.
    let (cross_job_err, _, cross_job_text) = mcp_call_tool(
        &fx.router,
        &tok_b2,
        "run_check",
        json!({ "job_id": job_id, "wait_secs": 1 }),
    )
    .await;
    assert!(
        cross_job_err,
        "unrelated builder-2 must be refused builder-1's job_id: {cross_job_text}"
    );

    let (cross_member_err, _, cross_member_text) = mcp_call_tool(
        &fx.router,
        &tok_b1,
        "run_check",
        json!({ "spec_id": SPEC_ID, "member": "builder-2", "wait_secs": 1 }),
    )
    .await;
    assert!(
        cross_member_err,
        "builder-1 must be refused targeting builder-2 with spec_id: {cross_member_text}"
    );

    // Scout refusal: read-only scout cannot invoke run_check{spec_id}.
    let (scout_err, _, scout_text) = mcp_call_tool(
        &fx.router,
        &tok_scout,
        "run_check",
        json!({ "spec_id": SPEC_ID, "wait_secs": 1 }),
    )
    .await;
    assert!(
        scout_err,
        "read-only scout must be refused run_check{{spec_id}}: {scout_text}"
    );

    // Release barrier and resume with Call 2 (total bounded-wait MCP calls = 2 <= 2).
    fx.release_spec_gate();
    let (err2, body2, text2) = mcp_call_tool(
        &fx.router,
        &tok_b1,
        "run_check",
        json!({ "job_id": job_id, "wait_secs": 10 }),
    )
    .await;
    assert!(!err2, "resuming job_id must succeed: {text2}");
    assert_eq!(
        body2["status"], "pass",
        "resumed targeted spec check must report status == pass: {body2}"
    );
    assert_eq!(
        fx.build_runs(),
        1,
        "spec build_command must execute once across start + job_id resume"
    );
    assert_eq!(
        fx.spec_runs(),
        1,
        "spec test_command must execute once across start + job_id resume"
    );
    assert_eq!(
        fx.jig_runs(),
        0,
        "targeted spec_id run must still have 0 unrelated repo jig executions"
    );
    assert_eq!(
        fx.broker.check_jobs().in_flight_count(),
        0,
        "completed targeted spec check must clear CheckJobRegistry in_flight map"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inv_t2_1_failing_unknown_and_unlocked_spec_id_diagnostics() {
    let fx = BoundedSpecFixture::new();
    let tok_b1 = fx.token("builder-1");

    // 1. Failing spec test returns code_failure with diagnostic output marker.
    fx.disarm_spec_gate();
    fx.enable_spec_fail();
    let (fail_err, fail_body, fail_text) = mcp_call_tool(
        &fx.router,
        &tok_b1,
        "run_check",
        json!({ "spec_id": SPEC_ID, "wait_secs": 10 }),
    )
    .await;
    assert!(
        !fail_err,
        "failing targeted spec test should serialize structured CheckSuiteReport: {fail_text}"
    );
    assert_eq!(
        fail_body["status"], "code_failure",
        "failing spec test must report code_failure: {fail_body}"
    );
    let serialized = serde_json::to_string(&fail_body).expect("serialize report");
    assert!(
        serialized.contains(FAILURE_MARKER),
        "failing targeted spec report must surface diagnostic output `{FAILURE_MARKER}`: {serialized}"
    );
    assert_eq!(
        fx.jig_runs(),
        0,
        "failing targeted spec run must not invoke unrelated repo jigs"
    );

    // 2. Unknown spec_id is refused.
    let (unk_err, _, unk_text) = mcp_call_tool(
        &fx.router,
        &tok_b1,
        "run_check",
        json!({ "spec_id": "nonexistent-spec-999", "wait_secs": 5 }),
    )
    .await;
    assert!(
        unk_err,
        "unknown spec_id must return MCP tool error: {unk_text}"
    );

    // 3. Unlocked draft spec_id is refused.
    let (draft_err, _, draft_text) = mcp_call_tool(
        &fx.router,
        &tok_b1,
        "run_check",
        json!({ "spec_id": DRAFT_SPEC_ID, "wait_secs": 5 }),
    )
    .await;
    assert!(
        draft_err,
        "unlocked draft spec_id must be refused before lock: {draft_text}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inv_t2_1_concurrent_builder_targeted_spec_runs_use_barrier_safely() {
    let fx = BoundedSpecFixture::new();
    let tok_b1 = fx.token("builder-1");
    fx.enable_spec_pass();
    fx.arm_spec_gate();

    // Real concurrency: synchronize two simultaneous builder-1 targeted spec calls on a Barrier.
    let barrier = Arc::new(Barrier::new(2));
    let r1 = fx.router.clone();
    let t1 = tok_b1.clone();
    let b1 = Arc::clone(&barrier);
    let call_a = tokio::spawn(async move {
        tokio::time::timeout(BOUNDED_WAIT, b1.wait())
            .await
            .expect("barrier A timed out");
        mcp_call_tool(
            &r1,
            &t1,
            "run_check",
            json!({ "spec_id": SPEC_ID, "wait_secs": 1 }),
        )
        .await
    });

    let r2 = fx.router.clone();
    let t2 = tok_b1.clone();
    let b2 = Arc::clone(&barrier);
    let call_b = tokio::spawn(async move {
        tokio::time::timeout(BOUNDED_WAIT, b2.wait())
            .await
            .expect("barrier B timed out");
        mcp_call_tool(
            &r2,
            &t2,
            "run_check",
            json!({ "spec_id": SPEC_ID, "wait_secs": 1 }),
        )
        .await
    });

    let ((err_a, body_a, text_a), (err_b, body_b, text_b)) =
        tokio::time::timeout(BOUNDED_WAIT, async {
            (call_a.await.expect("join A"), call_b.await.expect("join B"))
        })
        .await
        .expect("concurrent run_check{spec_id} timed out");

    assert!(!err_a, "call A failed: {text_a}");
    assert!(!err_b, "call B failed: {text_b}");
    assert_eq!(body_a["status"], "in_progress", "{body_a}");
    assert_eq!(body_b["status"], "in_progress", "{body_b}");
    let job_a = body_a["job_id"].as_str().expect("job_a").to_owned();
    let job_b = body_b["job_id"].as_str().expect("job_b").to_owned();
    assert_eq!(
        job_a, job_b,
        "concurrent clean-commit targeted spec checks for the same builder must dedup onto one CheckJobRegistry job_id"
    );
    assert!(
        fx.broker.check_jobs().in_flight_count() >= 1,
        "clean-commit targeted spec check must hold a CheckJobRegistry in_flight dedup entry"
    );

    fx.release_spec_gate();
    let (done_err, done_body, done_text) = mcp_call_tool(
        &fx.router,
        &tok_b1,
        "run_check",
        json!({ "job_id": job_a, "wait_secs": 10 }),
    )
    .await;
    assert!(!done_err, "resume failed: {done_text}");
    assert_eq!(done_body["status"], "pass", "{done_body}");
    assert_eq!(
        fx.spec_runs(),
        1,
        "deduped concurrent targeted spec checks must execute spec test_command exactly once"
    );
    assert_eq!(
        fx.broker.check_jobs().in_flight_count(),
        0,
        "completed deduped targeted spec check must clear CheckJobRegistry in_flight entry"
    );
}

// ============================================================================
// INV-T2-2: Live bounded-wait behavior (one-call completion & honored wait_secs)
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inv_t2_2_bounded_wait_completes_in_one_call_when_finish_fits_within_wait_secs() {
    let fx = BoundedSpecFixture::new();
    let tok_b1 = fx.token("builder-1");

    fx.enable_spec_pass();
    fx.arm_spec_gate();

    let started_path = fx.spec_started_file.clone();
    let release_path = fx.spec_release_file.clone();
    let releaser = tokio::spawn(async move {
        let saw_started = wait_for_file_bounded(&started_path, Duration::from_secs(5)).await;
        write_file(&release_path, "go\n");
        saw_started
    });

    // The FIRST bounded-wait call (`wait_secs: 5`) must stay on the line until the background
    // spec finishes and return `status: "pass"` directly without forcing a follow-up poll.
    let (err1, body1, text1) = mcp_call_tool(
        &fx.router,
        &tok_b1,
        "run_check",
        json!({ "spec_id": SPEC_ID, "wait_secs": 5 }),
    )
    .await;
    let saw_started = tokio::time::timeout(BOUNDED_WAIT, releaser)
        .await
        .expect("releaser join timeout")
        .expect("releaser task panicked");

    assert!(
        saw_started,
        "spec test command must have started and hit the gate before release"
    );
    assert!(
        !err1,
        "first bounded-wait run_check{{spec_id}} call failed: {text1}"
    );
    assert_eq!(
        body1["status"], "pass",
        "when the spec finishes inside wait_secs=5, the FIRST call must return pass (not in_progress): {body1}"
    );
    assert_eq!(
        fx.build_runs(),
        1,
        "spec build_command must execute exactly once"
    );
    assert_eq!(
        fx.spec_runs(),
        1,
        "spec test_command must execute exactly once"
    );
    assert_eq!(
        fx.jig_runs(),
        0,
        "targeted spec_id run must not execute unrelated full repo jigs"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inv_t2_2_bounded_wait_honors_wait_secs_before_returning_in_progress() {
    let fx = BoundedSpecFixture::new();
    let tok_b1 = fx.token("builder-1");

    // 1. Targeted `spec_id` with `wait_secs: 1`: must wait >= 900ms before returning `in_progress`.
    fx.enable_spec_pass();
    fx.arm_spec_gate();

    let t0 = Instant::now();
    let (e1, b1, t1) = mcp_call_tool(
        &fx.router,
        &tok_b1,
        "run_check",
        json!({ "spec_id": SPEC_ID, "wait_secs": 1 }),
    )
    .await;
    let elapsed1 = t0.elapsed();
    assert!(!e1, "spec call 1 failed: {t1}");
    assert_eq!(
        b1["status"], "in_progress",
        "gated spec run must return in_progress after wait_secs=1: {b1}"
    );
    assert!(
        elapsed1 >= Duration::from_millis(900),
        "run_check{{spec_id, wait_secs:1}} returned in_progress too fast ({elapsed1:?}); wait_secs must be honored instead of pushing builders into rapid polling"
    );
    let spec_job_id = b1["job_id"].as_str().expect("spec job_id").to_owned();

    // 2. Resuming the still-gated job with `wait_secs: 2` must wait >= 1800ms before `in_progress`.
    let t_resume = Instant::now();
    let (e_mid, b_mid, t_mid) = mcp_call_tool(
        &fx.router,
        &tok_b1,
        "run_check",
        json!({ "job_id": spec_job_id, "wait_secs": 2 }),
    )
    .await;
    let elapsed_mid = t_resume.elapsed();
    assert!(!e_mid, "spec mid-wait resume failed: {t_mid}");
    assert_eq!(
        b_mid["status"], "in_progress",
        "still-gated spec job must remain in_progress: {b_mid}"
    );
    assert!(
        elapsed_mid >= Duration::from_millis(1800),
        "run_check{{job_id, wait_secs:2}} returned in_progress too fast ({elapsed_mid:?}); resume wait_secs must be honored"
    );

    fx.release_spec_gate();
    let (e2, b2, t2) = mcp_call_tool(
        &fx.router,
        &tok_b1,
        "run_check",
        json!({ "job_id": spec_job_id, "wait_secs": 10 }),
    )
    .await;
    assert!(!e2, "spec final resume failed: {t2}");
    assert_eq!(b2["status"], "pass", "{b2}");
    assert_eq!(
        fx.spec_runs(),
        1,
        "gated spec job must execute once across start + resumes"
    );

    // 3. `mode: "fast"` with `wait_secs: 1` also honors >= 900ms wait before returning `in_progress`.
    fx.arm_jig_gate();
    let tf0 = Instant::now();
    let (fe1, fb1, ft1) = mcp_call_tool(
        &fx.router,
        &tok_b1,
        "run_check",
        json!({ "mode": "fast", "wait_secs": 1 }),
    )
    .await;
    let fast_elapsed = tf0.elapsed();
    assert!(!fe1, "fast call 1 failed: {ft1}");
    assert_eq!(fb1["status"], "in_progress", "{fb1}");
    assert!(
        fast_elapsed >= Duration::from_millis(900),
        "run_check{{mode:'fast', wait_secs:1}} returned in_progress too fast ({fast_elapsed:?})"
    );
    let fast_job_id = fb1["job_id"].as_str().expect("fast job_id").to_owned();

    fx.release_jig_gate();
    let (fe2, fb2, ft2) = mcp_call_tool(
        &fx.router,
        &tok_b1,
        "run_check",
        json!({ "job_id": fast_job_id, "wait_secs": 10 }),
    )
    .await;
    assert!(!fe2, "fast call 2 failed: {ft2}");
    assert_eq!(fb2["status"], "pass", "{fb2}");
    assert_eq!(
        fx.jig_runs(),
        1,
        "fast bounded-wait job must execute jig once"
    );
}

// ============================================================================
// INV-T2-3: Security / proof-gate honesty invariant
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inv_t2_3_builder_targeted_spec_runs_never_record_independent_proofs_or_satisfy_gates() {
    let fx = BoundedSpecFixture::new();
    let tok_b1 = fx.token("builder-1");
    let tok_qa = fx.token("qa-1");

    fx.disarm_spec_gate();
    fx.enable_spec_pass();

    // 1. Builder runs targeted `run_check{spec_id}` on clean HEAD — even attempting `mode: "full"`!
    let (err1, body1, text1) = mcp_call_tool(
        &fx.router,
        &tok_b1,
        "run_check",
        json!({ "spec_id": SPEC_ID, "mode": "full", "wait_secs": 10 }),
    )
    .await;
    assert!(!err1, "builder targeted spec run should succeed: {text1}");
    assert_eq!(body1["status"], "pass", "{body1}");
    assert_eq!(fx.spec_runs(), 1, "builder spec command must have executed");

    // 2. Also test gated start + job_id resume path for proof-ledger honesty.
    fx.arm_spec_gate();
    let (err_start, body_start, text_start) = mcp_call_tool(
        &fx.router,
        &tok_b1,
        "run_check",
        json!({ "spec_id": SPEC_ID, "wait_secs": 1 }),
    )
    .await;
    assert!(!err_start, "gated start failed: {text_start}");
    assert_eq!(body_start["status"], "in_progress", "{body_start}");
    let job_id = body_start["job_id"].as_str().expect("job_id").to_owned();
    fx.release_spec_gate();
    let (err_res, body_res, text_res) = mcp_call_tool(
        &fx.router,
        &tok_b1,
        "run_check",
        json!({ "job_id": job_id, "wait_secs": 10 }),
    )
    .await;
    assert!(!err_res, "gated resume failed: {text_res}");
    assert_eq!(body_res["status"], "pass", "{body_res}");
    assert_eq!(fx.spec_runs(), 2);

    // 3. Verification ledger MUST contain ZERO SpecTests, ZERO ReviewSignOff, and ZERO FullCheck(Full).
    let ledger = fx
        .broker
        .get_verification_ledger()
        .expect("read verification ledger");
    assert!(
        !ledger.proofs.iter().any(|p| p.kind == ProofKind::SpecTests),
        "builder run_check{{spec_id}} MUST NEVER record ProofKind::SpecTests: {:?}",
        ledger.proofs
    );
    assert!(
        !ledger
            .proofs
            .iter()
            .any(|p| p.kind == ProofKind::ReviewSignOff),
        "builder run_check{{spec_id}} MUST NEVER record ProofKind::ReviewSignOff: {:?}",
        ledger.proofs
    );
    assert!(
        !ledger.proofs.iter().any(|p| {
            p.kind == ProofKind::FullCheck
                && matches!(
                    p.detail,
                    ProofDetail::FullCheck {
                        mode: CheckMode::Full,
                        ..
                    }
                )
        }),
        "builder run_check{{spec_id}} MUST NEVER record FullCheck(mode=Full), even if mode='full' was passed: {:?}",
        ledger.proofs
    );

    // 4. Completion gate MUST STILL fail with spec_tests_required, check_required, and signoff blockers.
    let gate_before = fx
        .broker
        .evaluate_completion_gate(None)
        .expect("evaluate gate");
    assert!(
        !gate_before.passed,
        "completion gate must not pass after only builder targeted spec runs"
    );
    assert!(
        gate_before
            .blockers
            .iter()
            .any(|b| b.code == "spec_tests_required"),
        "spec_tests_required blocker must remain after builder targeted spec runs: {:?}",
        gate_before.blockers
    );
    assert!(
        gate_before
            .blockers
            .iter()
            .any(|b| b.code == "check_required"),
        "check_required blocker must remain after builder targeted spec runs: {:?}",
        gate_before.blockers
    );
    assert!(
        gate_before
            .blockers
            .iter()
            .any(|b| b.code == "independent_signoff_required"),
        "independent_signoff_required blocker must remain after builder targeted spec runs: {:?}",
        gate_before.blockers
    );

    // 5. `verify{action:"run_spec_tests"}` MUST still refuse RoleId::Builder.
    let (builder_verify_err, _, builder_verify_text) = mcp_call_tool(
        &fx.router,
        &tok_b1,
        "verify",
        json!({ "action": "run_spec_tests", "spec_id": SPEC_ID }),
    )
    .await;
    assert!(
        builder_verify_err,
        "verify{{action:'run_spec_tests'}} must continue refusing builders: {builder_verify_text}"
    );

    // 6. Independent @qa calling `verify{action:"run_spec_tests"}` MUST execute independently
    //    (not short-circuited by builder's prior run), record ProofKind::SpecTests attributed to qa-1,
    //    and clear `spec_tests_required`.
    fx.disarm_spec_gate();
    let runs_before_qa = fx.spec_runs();
    let (qa_err, qa_body, qa_text) = mcp_call_tool(
        &fx.router,
        &tok_qa,
        "verify",
        json!({ "action": "run_spec_tests", "spec_id": SPEC_ID, "member": "builder-1" }),
    )
    .await;
    assert!(
        !qa_err,
        "independent @qa verify{{action:'run_spec_tests'}} must succeed: {qa_text}"
    );
    assert_eq!(qa_body["ok"], true, "{qa_body}");
    assert_eq!(
        fx.spec_runs(),
        runs_before_qa + 1,
        "builder targeted run_check{{spec_id}} must NOT poison or pre-populate independent @qa spec_tests cache"
    );

    let ledger_after = fx
        .broker
        .get_verification_ledger()
        .expect("read ledger after qa");
    assert!(
        ledger_after.proofs.iter().any(|p| {
            p.kind == ProofKind::SpecTests
                && p.passed
                && p.runner == member("qa-1")
                && p.runner_role == RoleId::Qa
        }),
        "expected passing ProofKind::SpecTests attributed to qa-1: {:?}",
        ledger_after.proofs
    );
    let gate_after = fx
        .broker
        .evaluate_completion_gate(None)
        .expect("evaluate gate after qa");
    assert!(
        !gate_after
            .blockers
            .iter()
            .any(|b| b.code == "spec_tests_required"),
        "independent @qa run_spec_tests should clear spec_tests_required: {:?}",
        gate_after.blockers
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inv_t2_3_spec_id_and_full_check_isolate_join_keys_and_caches() {
    let fx = BoundedSpecFixture::new();
    let tok_b1 = fx.token("builder-1");

    // (a) In-flight join-key isolation on clean HEAD:
    // While builder-1's gated `run_check{spec_id}` is in flight, a concurrent
    // `run_check{mode:"full"}` from builder-1 must get a DIFFERENT `job_id`,
    // actually execute `jig:gate`, and return the `jig:gate` step.
    fx.enable_spec_pass();
    fx.arm_spec_gate();
    fx.arm_jig_gate();

    let (spec_err, spec_body, spec_text) = mcp_call_tool(
        &fx.router,
        &tok_b1,
        "run_check",
        json!({ "spec_id": SPEC_ID, "wait_secs": 1 }),
    )
    .await;
    assert!(!spec_err, "spec_id start failed: {spec_text}");
    assert_eq!(spec_body["status"], "in_progress", "{spec_body}");
    let spec_job_id = spec_body["job_id"]
        .as_str()
        .expect("spec job_id")
        .to_owned();
    assert!(
        wait_for_file_bounded(&fx.spec_started_file, Duration::from_secs(3)).await,
        "spec job must be in flight"
    );

    let (full_err, full_body, full_text) = mcp_call_tool(
        &fx.router,
        &tok_b1,
        "run_check",
        json!({ "mode": "full", "wait_secs": 1 }),
    )
    .await;
    assert!(!full_err, "full check start failed: {full_text}");
    assert_eq!(full_body["status"], "in_progress", "{full_body}");
    let full_job_id = full_body["job_id"]
        .as_str()
        .expect("full job_id")
        .to_owned();

    assert_ne!(
        full_job_id, spec_job_id,
        "run_check{{mode:'full'}} on clean HEAD must NOT join an in-flight run_check{{spec_id}} job"
    );
    assert!(
        wait_for_file_bounded(&fx.jig_started_file, Duration::from_secs(3)).await,
        "full check must launch its own repo jig independently of the in-flight spec_id job"
    );

    fx.release_spec_gate();
    fx.release_jig_gate();

    let (full_done_err, full_done_body, full_done_text) = mcp_call_tool(
        &fx.router,
        &tok_b1,
        "run_check",
        json!({ "job_id": full_job_id, "wait_secs": 10 }),
    )
    .await;
    assert!(!full_done_err, "full check resume failed: {full_done_text}");
    assert_eq!(full_done_body["status"], "pass", "{full_done_body}");
    assert_eq!(
        fx.jig_runs(),
        1,
        "full check must have executed repo jig exactly once"
    );
    let has_gate_jig = full_done_body["jig_steps"]
        .as_array()
        .is_some_and(|steps| steps.iter().any(|s| s["name"] == "jig:gate"));
    assert!(
        has_gate_jig,
        "full check report must contain the `jig:gate` step: {full_done_body}"
    );

    let (spec_done_err, spec_done_body, spec_done_text) = mcp_call_tool(
        &fx.router,
        &tok_b1,
        "run_check",
        json!({ "job_id": spec_job_id, "wait_secs": 10 }),
    )
    .await;
    assert!(!spec_done_err, "spec check resume failed: {spec_done_text}");
    assert_eq!(spec_done_body["status"], "pass", "{spec_done_body}");
    assert_eq!(fx.build_runs(), 1);
    assert_eq!(fx.spec_runs(), 1);

    // (b) Clean-commit full-check cache isolation:
    // Now that `run_check{mode:"full"}` has passed and warmed the clean-tree jig cache on HEAD,
    // verify the full cache IS warm (jig_runs stays 1), then call `run_check{spec_id}` on the
    // same clean HEAD and verify both `build_runs` and `spec_runs` increment by 1!
    fx.disarm_spec_gate();
    fx.disarm_jig_gate();

    let (cached_full_err, cached_full_body, cached_full_text) = mcp_call_tool(
        &fx.router,
        &tok_b1,
        "run_check",
        json!({ "mode": "full", "wait_secs": 10 }),
    )
    .await;
    assert!(
        !cached_full_err,
        "cached full check failed: {cached_full_text}"
    );
    assert_eq!(cached_full_body["status"], "pass", "{cached_full_body}");
    assert_eq!(
        fx.jig_runs(),
        1,
        "second full check on clean HEAD should hit the full-check jig cache"
    );

    let builds_before = fx.build_runs();
    let specs_before = fx.spec_runs();
    let (after_cache_err, after_cache_body, after_cache_text) = mcp_call_tool(
        &fx.router,
        &tok_b1,
        "run_check",
        json!({ "spec_id": SPEC_ID, "wait_secs": 10 }),
    )
    .await;
    assert!(
        !after_cache_err,
        "spec_id run after cached full pass failed: {after_cache_text}"
    );
    assert_eq!(after_cache_body["status"], "pass", "{after_cache_body}");
    assert_eq!(
        fx.build_runs(),
        builds_before + 1,
        "cached full-check pass must NEVER short-circuit run_check{{spec_id}} build_command"
    );
    assert_eq!(
        fx.spec_runs(),
        specs_before + 1,
        "cached full-check pass must NEVER short-circuit run_check{{spec_id}} test_command"
    );
    assert_eq!(
        fx.jig_runs(),
        1,
        "run_check{{spec_id}} must not execute unrelated full repo jigs"
    );
}

// ============================================================================
// INV-T2-4: ACP driver stops heartbeating pure manage_task / swarm_wait polls
// ============================================================================

/// Builds a cross-platform mock ACP stdio server script that replays `prompt_updates` JSON lines
/// on `session/prompt` and exits cleanly with `stopReason: "end_turn"`.
fn build_mock_acp_script(prompt_updates: &[String]) -> String {
    let mut emit_lines = String::new();
    for line in prompt_updates {
        // Single-quoted JSON payload; none of our synthetic JSON lines contain single quotes.
        emit_lines.push_str("      printf '%s\\n' '");
        emit_lines.push_str(line);
        emit_lines.push_str("'\n");
    }
    format!(
        "while IFS= read -r line; do\n\
           case \"$line\" in\n\
             *'\"method\":\"initialize\"'*)\n\
               printf '{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"protocolVersion\":1,\"authMethods\":[]}}}}\\n'\n\
               ;;\n\
             *'\"method\":\"session/new\"'*)\n\
               printf '{{\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{{\"sessionId\":\"acp-t2-sess\"}}}}\\n'\n\
               ;;\n\
             *'\"method\":\"session/prompt\"'*)\n\
{emit_lines}\
               printf '{{\"jsonrpc\":\"2.0\",\"id\":5,\"result\":{{\"stopReason\":\"end_turn\"}}}}\\n'\n\
               exit 0\n\
               ;;\n\
           esac\n\
         done\n"
    )
}

fn acp_tool_call(id: &str, title: &str, status: &str) -> String {
    json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": id,
                "title": title,
                "status": status
            }
        }
    })
    .to_string()
}

fn acp_tool_update(id: &str, title: &str, status: &str) -> String {
    json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": id,
                "title": title,
                "status": status
            }
        }
    })
    .to_string()
}

fn acp_thought(text: &str) -> String {
    json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "update": {
                "sessionUpdate": "agent_thought_chunk",
                "content": { "type": "text", "text": text }
            }
        }
    })
    .to_string()
}

fn acp_text_chunk(text: &str) -> String {
    json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": text }
            }
        }
    })
    .to_string()
}

async fn run_mock_acp_and_collect_activity(updates: &[String]) -> Vec<ActivityEvent> {
    let tmp = TempDir::new().expect("tempdir");
    let hub_dir = tmp.path().join("hub");
    fs::create_dir_all(&hub_dir).expect("mkdir hub");
    let driver = AcpDriver::with_hub_home(hub_dir);

    let sh = shell_program().to_string_lossy().into_owned();
    let script = build_mock_acp_script(updates);
    let script_path = tmp.path().join("mock_acp.sh");
    write_file(&script_path, &script);
    let script_arg = script_path.to_string_lossy().replace('\\', "/");
    let (tx, mut rx) = mpsc::unbounded_channel::<ActivityEvent>();

    let req = TurnRequest {
        member: member("builder-1"),
        role: RoleId::Builder,
        driver: "acp".to_owned(),
        model: String::new(),
        acp_command: vec![sh, script_arg],
        billing: None,
        cwd: tmp.path().to_path_buf(),
        run_dir: tmp.path().to_path_buf(),
        system_prompt: String::new(),
        user_message: "run test".to_owned(),
        attachments: Vec::new(),
        mcp_url: String::new(),
        mcp_token: String::new(),
        resume_session_id: None,
        fork_session: false,
        read_only: false,
        keep_warm: false,
        reasoning_effort: None,
        activity_tx: Some(tx),
    };

    let outcome = tokio::time::timeout(BOUNDED_WAIT, driver.run_turn(req))
        .await
        .expect("AcpDriver::run_turn timed out")
        .expect("AcpDriver::run_turn succeeded");
    assert_eq!(outcome.session_id.as_deref(), Some("acp-t2-sess"));

    let mut events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        events.push(ev);
    }
    events
}

fn poll_sandwich_events(
    events: &[ActivityEvent],
    start_token: &str,
    end_token: &str,
) -> Vec<ActivityEvent> {
    let start_idx = events
        .iter()
        .position(|e| e.summary.contains(start_token))
        .unwrap_or_else(|| panic!("missing start marker `{start_token}` in {events:?}"));
    let end_idx = events
        .iter()
        .rposition(|e| e.summary.contains(end_token))
        .unwrap_or_else(|| panic!("missing end marker `{end_token}` in {events:?}"));
    assert!(
        end_idx > start_idx,
        "end marker `{end_token}` must appear after `{start_token}` in {events:?}"
    );
    events[start_idx + 1..end_idx].to_vec()
}

fn build_poll_loop_updates(poll_cycles: usize, titles: &[&str]) -> Vec<String> {
    let mut updates = Vec::new();
    updates.push(acp_tool_call("start-1", "edit_file", "completed"));
    for i in 0..poll_cycles {
        let title = titles[i % titles.len()];
        let id = format!("poll-{i}");
        updates.push(acp_thought("Checking if background command finished..."));
        updates.push(acp_tool_call(&id, title, "in_progress"));
        updates.push(acp_tool_update(&id, title, "completed"));
    }
    updates.push(acp_tool_call(
        "end-1",
        "Run mcp_swarm_post_message",
        "completed",
    ));
    updates
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inv_t2_4_acp_caps_consecutive_manage_task_and_swarm_wait_poll_heartbeats() {
    // Upper bound allowing a small consecutive poll cap (0..=4 poll cycles * up to 3 updates)
    // while strictly forbidding unbounded heartbeating (25 cycles = 75 frames, 50 cycles = 150 frames).
    const MAX_POLL_STREAK_EVENTS: usize = 12;

    // 1. Pure `manage_task` spin-poll loop (25 vs 50 cycles must produce identical capped count <= 9).
    let manage_25 = run_mock_acp_and_collect_activity(&build_poll_loop_updates(
        25,
        &["manage_task", "Run manage_task"],
    ))
    .await;
    let between_manage_25 = poll_sandwich_events(&manage_25, "edit_file", "post_message");

    let manage_50 = run_mock_acp_and_collect_activity(&build_poll_loop_updates(
        50,
        &["manage_task", "Run manage_task"],
    ))
    .await;
    let between_manage_50 = poll_sandwich_events(&manage_50, "edit_file", "post_message");

    assert!(
        between_manage_25.len() <= MAX_POLL_STREAK_EVENTS,
        "25 consecutive manage_task poll cycles must cap emitted heartbeats to <= {MAX_POLL_STREAK_EVENTS}, got {} ({between_manage_25:?})",
        between_manage_25.len()
    );
    assert_eq!(
        between_manage_50.len(),
        between_manage_25.len(),
        "doubling consecutive manage_task polls from 25 to 50 must emit 0 additional heartbeats after cap (25 -> {}, 50 -> {})",
        between_manage_25.len(),
        between_manage_50.len()
    );

    // 2. Pure `swarm_wait` spin-poll loop.
    let wait_25 = run_mock_acp_and_collect_activity(&build_poll_loop_updates(
        25,
        &[
            "swarm_wait",
            "Run mcp_swarm_swarm_wait",
            "mcp_swarm_swarm_wait",
        ],
    ))
    .await;
    let between_wait_25 = poll_sandwich_events(&wait_25, "edit_file", "post_message");

    let wait_50 = run_mock_acp_and_collect_activity(&build_poll_loop_updates(
        50,
        &[
            "swarm_wait",
            "Run mcp_swarm_swarm_wait",
            "mcp_swarm_swarm_wait",
        ],
    ))
    .await;
    let between_wait_50 = poll_sandwich_events(&wait_50, "edit_file", "post_message");

    assert!(
        between_wait_25.len() <= MAX_POLL_STREAK_EVENTS,
        "25 consecutive swarm_wait poll cycles must cap emitted heartbeats to <= {MAX_POLL_STREAK_EVENTS}, got {} ({between_wait_25:?})",
        between_wait_25.len()
    );
    assert_eq!(
        between_wait_50.len(),
        between_wait_25.len(),
        "doubling consecutive swarm_wait polls from 25 to 50 must emit 0 additional heartbeats after cap (25 -> {}, 50 -> {})",
        between_wait_25.len(),
        between_wait_50.len()
    );

    // 3. Alternating `manage_task` + `swarm_wait` polls MUST share the same consecutive cap.
    let mixed_25 = run_mock_acp_and_collect_activity(&build_poll_loop_updates(
        25,
        &["manage_task", "Run mcp_swarm_swarm_wait"],
    ))
    .await;
    let between_mixed_25 = poll_sandwich_events(&mixed_25, "edit_file", "post_message");

    let mixed_50 = run_mock_acp_and_collect_activity(&build_poll_loop_updates(
        50,
        &["manage_task", "Run mcp_swarm_swarm_wait"],
    ))
    .await;
    let between_mixed_50 = poll_sandwich_events(&mixed_50, "edit_file", "post_message");

    assert!(
        between_mixed_25.len() <= MAX_POLL_STREAK_EVENTS,
        "alternating manage_task/swarm_wait poll loop must cap emitted heartbeats to <= {MAX_POLL_STREAK_EVENTS}, got {}",
        between_mixed_25.len()
    );
    assert_eq!(
        between_mixed_50.len(),
        between_mixed_25.len(),
        "alternating manage_task/swarm_wait polls must emit 0 extra heartbeats past cap"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inv_t2_4_acp_preserves_legitimate_long_work_and_resets_poll_streak_on_progress() {
    let mut updates = Vec::new();

    // Phase 1: Pure reasoning before any poll — legitimate thinking MUST emit heartbeats.
    for i in 0..5 {
        updates.push(acp_thought(&format!("designing step {i}")));
    }

    // Phase 2: Legitimate tool calls interspersed with an occasional single manage_task check.
    for i in 0..8 {
        updates.push(acp_tool_call(
            &format!("edit-{i}"),
            "edit_file",
            "completed",
        ));
        updates.push(acp_tool_call(
            &format!("chk-{i}"),
            "Run mcp_swarm_run_check",
            "completed",
        ));
        if i % 3 == 0 {
            updates.push(acp_tool_call(
                &format!("ok-poll-{i}"),
                "manage_task",
                "completed",
            ));
        }
    }

    // Phase 3: Sustained spin-poll burst (20 consecutive polls) -> hits cap and suppresses.
    for i in 0..20 {
        updates.push(acp_thought("still waiting..."));
        updates.push(acp_tool_call(
            &format!("spin-{i}"),
            "manage_task",
            "in_progress",
        ));
        updates.push(acp_tool_update(
            &format!("spin-{i}"),
            "manage_task",
            "completed",
        ));
    }

    // Phase 4: Real forward progress resets the consecutive poll streak cleanly!
    updates.push(acp_tool_call("resume-work", "write_file", "completed"));
    for i in 0..4 {
        updates.push(acp_thought(&format!("post-reset thinking {i}")));
        updates.push(acp_tool_call(
            &format!("read-{i}"),
            "read_file",
            "completed",
        ));
    }
    updates.push(acp_text_chunk("All checks passed."));

    let events = run_mock_acp_and_collect_activity(&updates).await;

    let edit_count = events
        .iter()
        .filter(|e| e.kind == "tool" && e.summary.contains("edit_file"))
        .count();
    let run_check_count = events
        .iter()
        .filter(|e| e.kind == "tool" && e.summary.contains("run_check"))
        .count();
    let write_count = events
        .iter()
        .filter(|e| e.kind == "tool" && e.summary.contains("write_file"))
        .count();
    let read_count = events
        .iter()
        .filter(|e| e.kind == "tool" && e.summary.contains("read_file"))
        .count();
    let text_count = events
        .iter()
        .filter(|e| e.kind == "text_delta" && e.summary.contains("All checks passed."))
        .count();

    assert_eq!(
        edit_count, 8,
        "all 8 edit_file calls must emit heartbeats: {events:?}"
    );
    assert_eq!(
        run_check_count, 8,
        "all 8 mcp_swarm_run_check calls must emit heartbeats: {events:?}"
    );
    assert_eq!(
        write_count, 1,
        "write_file after poll burst must emit heartbeat: {events:?}"
    );
    assert_eq!(
        read_count, 4,
        "all 4 read_file calls after poll-streak reset must emit heartbeats: {events:?}"
    );
    assert_eq!(
        text_count, 1,
        "agent_message_chunk text delta must emit heartbeat: {events:?}"
    );

    // Verify Phase 1 pure thinking, Phase 2 isolated polls (cap >= 1, not a blanket drop),
    // Phase 3 consecutive poll burst capping, and Phase 4 post-reset thinking.
    let first_edit = events
        .iter()
        .position(|e| e.summary.contains("edit_file"))
        .expect("first edit_file");
    let pre_poll_thinking = events[..first_edit]
        .iter()
        .filter(|e| e.kind == "thinking")
        .count();
    assert_eq!(
        pre_poll_thinking, 5,
        "all 5 pre-poll legitimate thinking chunks must emit heartbeats"
    );

    let last_run_check = events
        .iter()
        .rposition(|e| e.kind == "tool" && e.summary.contains("run_check"))
        .expect("last run_check");
    let isolated_phase2_polls = events[first_edit..last_run_check]
        .iter()
        .filter(|e| e.kind == "tool" && e.summary.to_ascii_lowercase().contains("manage_task"))
        .count();
    assert_eq!(
        isolated_phase2_polls,
        3,
        "each of the 3 isolated single manage_task polls in Phase 2 (between legitimate work) must still emit an event — cap must be >= 1, not a blanket drop: {:?}",
        &events[first_edit..last_run_check]
    );

    let write_idx = events
        .iter()
        .position(|e| e.summary.contains("write_file"))
        .expect("write_file");
    let phase3_burst = &events[last_run_check + 1..write_idx];
    assert!(
        phase3_burst.len() <= 12,
        "Phase 3 burst of 20 consecutive manage_task poll cycles must be capped to <= 12 events before write_file reset, got {} ({phase3_burst:?})",
        phase3_burst.len()
    );

    let post_reset_thinking = events[write_idx + 1..]
        .iter()
        .filter(|e| e.kind == "thinking")
        .count();
    assert_eq!(
        post_reset_thinking, 4,
        "all 4 thinking chunks after forward-progress streak reset must emit heartbeats"
    );
}

// ============================================================================
// INV-T2-5: Rendered builder prompt instructs bounded-wait MCP checks over polls
// ============================================================================

#[test]
fn inv_t2_5_builder_prompt_guides_bounded_wait_mcp_checks_instead_of_poll_loops() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let disk_builder = fs::read_to_string(manifest_dir.join("packs/roles/builder.md"))
        .expect("read packs/roles/builder.md");

    let tmp = TempDir::new().expect("tempdir");
    let empty_target = tmp.path().join("target");
    fs::create_dir_all(&empty_target).expect("mkdir target");
    let tier3_loader = PacksLoader::new(tmp.path().join("nonexistent-packs"));
    let embedded_builder = tier3_loader.load_role_persona(&empty_target, RoleId::Builder);

    assert_eq!(
        embedded_builder, disk_builder,
        "Tier-3 embedded builder persona must stay synchronized with packs/roles/builder.md"
    );

    let builder_name = member("builder-1");
    let rendered_builder = compose_worker_prompt(&PromptInputs {
        member_name: &builder_name,
        role: RoleId::Builder,
        proof_tier: ProofTier::Standard,
        workflow_mode: WorkflowMode::Standard,
        role_persona: &embedded_builder,
        profile_hints: &[],
        principles: &[],
        jig_hints: &[],
        brief: "",
    });
    let lower = rendered_builder.to_ascii_lowercase();

    assert!(
        lower.contains("run_check") && lower.contains("spec_id"),
        "rendered builder prompt must instruct builders to use `run_check` with `spec_id` for targeted bounded-wait tests:\n{rendered_builder}"
    );
    assert!(
        lower.contains("job_id") || lower.contains("wait_secs"),
        "rendered builder prompt must explain bounded-wait `job_id` / `wait_secs` resumption:\n{rendered_builder}"
    );
    let has_poll_prohibition_line = rendered_builder.lines().any(|line| {
        let l = line.to_ascii_lowercase();
        let mentions_poll = l.contains("manage_task") || l.contains("poll");
        let has_prohibition = l.contains("never")
            || l.contains("do not")
            || l.contains("don't")
            || l.contains("instead of")
            || l.contains("avoid");
        mentions_poll && has_prohibition
    });
    assert!(
        has_poll_prohibition_line,
        "rendered builder prompt must contain a line explicitly steering away from `manage_task`/poll loops (prohibition word + manage_task/poll on the same line):\n{rendered_builder}"
    );

    // Regression guard: read-only Scout must still never see `run_check` or `spec_id` instructions.
    let scout_name = member("scout-1");
    let embedded_scout = tier3_loader.load_role_persona(&empty_target, RoleId::Scout);
    let rendered_scout = compose_worker_prompt(&PromptInputs {
        member_name: &scout_name,
        role: RoleId::Scout,
        proof_tier: ProofTier::Standard,
        workflow_mode: WorkflowMode::Standard,
        role_persona: &embedded_scout,
        profile_hints: &[],
        principles: &[],
        jig_hints: &[],
        brief: "",
    });
    assert!(
        !rendered_scout.contains("run_check"),
        "read-only Scout prompt must never contain run_check instructions:\n{rendered_scout}"
    );
}
