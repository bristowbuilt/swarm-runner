#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "end-to-end integration test exercises full MCP + PDD flow in one scenario"
)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

use swarm_runner::adapters::broker::{AddWorkerParams, SwarmBroker};
use swarm_runner::adapters::jigs::{CheckStatus, CheckSuiteReport};
use swarm_runner::adapters::mcp::build_mcp_router;
use swarm_runner::core::check_mode::CheckMode;
use swarm_runner::core::completion::{ObligationStatus, ProofDetail, ProofKind};
use swarm_runner::core::providers::ModelsConfig;
use swarm_runner::core::types::{MemberName, RoleId, WorkspaceMode};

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
        .expect("HTTP request succeeds");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    resp.json::<Value>().await.expect("valid JSON response")
}

#[tokio::test]
async fn end_to_end_mcp_board_wakeup_and_pdd_lock_flow() {
    let tmp = TempDir::new().expect("tempdir");
    let repo_dir = tmp.path().join("repo");
    let run_dir = tmp.path().join("run");
    std::fs::create_dir_all(&repo_dir).expect("create repo");
    // The lock runs the spec's test command at a real commit.
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(&repo_dir)
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    git(&["init", "-q"]);
    git(&["commit", "-q", "--allow-empty", "-m", "spec and outlines"]);
    let head = git(&["rev-parse", "HEAD"]);

    let (broker, coord_token) =
        SwarmBroker::open_with_models_config(repo_dir, run_dir, ModelsConfig::default())
            .expect("open broker");
    // Builders/testers here work in the repo root, which a git repo allows only with owner consent.
    broker
        .set_inherit_workspace_consent(true)
        .expect("inherit consent");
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
    let board_url = format!("http://{addr}/board");
    let client = reqwest::Client::new();

    // 1. Unauthenticated request is rejected with 401.
    let unauth = client
        .post(&mcp_url)
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}))
        .send()
        .await
        .expect("unauth request");
    assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

    // 2. Coordinator names the swarm and spawns independent PDD roles.
    let title_res = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "swarm",
        json!({"action": "title", "title": "OAuth PDD Swarm"}),
    )
    .await;
    assert_eq!(title_res["result"]["isError"], false);

    let add_author = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "swarm",
        json!({
            "action": "add",
            "name": "spec-auth",
            "role": "spec-author",
            "brief": "Author OAuth expiry invariants"
        }),
    )
    .await;
    assert_eq!(add_author["result"]["isError"], false);
    let author_token = member_token(&broker, "spec-auth");

    let add_builder = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "swarm",
        json!({
            "action": "add",
            "name": "auth-builder",
            "role": "builder",
            "brief": "Wait for locked spec then implement"
        }),
    )
    .await;
    assert_eq!(add_builder["result"]["isError"], false);
    let builder_token = member_token(&broker, "auth-builder");

    // 3. Legacy worker MCP `swarm_wait` returns an immediate non-blocking park notice, while
    //    internal `broker.swarm_wait` wakes immediately when `@auth-builder` is mentioned.
    let legacy_wait = mcp_call(
        &client,
        &mcp_url,
        &builder_token,
        "swarm_wait",
        json!({"since": 2, "mentions_only": true, "timeout_ms": 5000}),
    )
    .await;
    assert_eq!(legacy_wait["result"]["isError"], false);
    assert_eq!(
        legacy_wait["result"]["structuredContent"]["posts"]
            .as_array()
            .expect("posts array")
            .len(),
        0
    );

    let wait_broker = Arc::clone(&broker);
    let waiter = tokio::spawn(async move {
        let builder_name =
            swarm_runner::core::types::MemberName::parse_any("auth-builder").expect("builder name");
        wait_broker
            .swarm_wait(
                &builder_name,
                swarm_runner::core::types::Seq(2),
                true,
                Some(Duration::from_secs(5)),
            )
            .await
            .expect("broker swarm_wait")
    });

    tokio::time::sleep(Duration::from_millis(40)).await;
    let _ = mcp_call(
        &client,
        &mcp_url,
        &author_token,
        "post_message",
        json!({"text": "@auth-builder spec is ready for review on #4"}),
    )
    .await;

    let woken_posts = waiter.await.expect("waiter completed");
    assert_eq!(woken_posts.len(), 1);
    assert_eq!(woken_posts[0].sender.as_str(), "spec-auth");

    // 4. PDD flow: submit spec -> retired probe call is ignored -> fail lock before sign-off -> sign-off -> lock!
    // A spec at a PDD tier must say how to run its tests.
    let no_command = mcp_call(
        &client,
        &mcp_url,
        &author_token,
        "pdd",
        json!({"action": "submit_spec", "spec_id": "oauth-expiry", "invariants": ["x"]}),
    )
    .await;
    assert_eq!(no_command["result"]["isError"], true);
    let submit = mcp_call(
        &client,
        &mcp_url,
        &author_token,
        "pdd",
        json!({
            "action": "submit_spec",
            "spec_id": "oauth-expiry",
            "invariants": ["Tokens expire monotonically", "Expired tokens always reject"],
            "locked_paths": ["tests/pdd_oauth.rs"],
            "tier": "none",
            "test_command": "false"
        }),
    )
    .await;
    assert_eq!(submit["result"]["isError"], false);
    // Asking for tier `none` cannot loosen the run's tier; the spec still needs approval to lock.
    assert_eq!(submit["result"]["structuredContent"]["tier"], "standard");

    // Retired `record_probe` from an older client is accepted and ignored.
    let legacy_probe = mcp_call(
        &client,
        &mcp_url,
        &author_token,
        "pdd",
        json!({
            "action": "record_probe",
            "spec_id": "oauth-expiry",
            "kind": "dummy",
            "outcome": "rejected_by_spec",
            "command": "cargo test",
            "evidence": "failed"
        }),
    )
    .await;
    assert_eq!(legacy_probe["result"]["isError"], false);
    assert_eq!(legacy_probe["result"]["structuredContent"]["ignored"], true);

    // Locking before sign-off MUST fail closed.
    let premature_lock = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "pdd",
        json!({"action": "lock_spec", "spec_id": "oauth-expiry", "commit_sha": head}),
    )
    .await;
    assert_eq!(premature_lock["result"]["isError"], true);

    // Spawn an independent reviewer to approve the invariants.
    let add_reviewer = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "swarm",
        json!({
            "action": "add",
            "name": "spec-rev",
            "role": "reviewer",
            "brief": "Review OAuth expiry invariants"
        }),
    )
    .await;
    assert_eq!(add_reviewer["result"]["isError"], false);
    // Spawning a worker must not hand its token to the caller, who could then act as it.
    assert!(
        add_reviewer["result"]["structuredContent"]
            .get("auth_token")
            .is_none()
    );
    let reviewer_token = member_token(&broker, "spec-rev");

    // The spec author, the coordinator and the builder cannot approve, whatever approver or
    // mode they claim.
    for (who, token) in [
        ("author", &author_token),
        ("coordinator", &coord_token),
        ("builder", &builder_token),
    ] {
        for extra in [
            json!({}),
            json!({"approver": "spec-rev"}),
            json!({"mode": "interactive", "approver": "owner"}),
        ] {
            let mut args = json!({"action": "approve_invariants", "spec_id": "oauth-expiry"});
            if let (Some(a), Some(e)) = (args.as_object_mut(), extra.as_object()) {
                a.extend(e.clone());
            }
            let res = mcp_call(&client, &mcp_url, token, "pdd", args).await;
            assert_eq!(
                res["result"]["isError"], true,
                "{who} approved with {extra}"
            );
        }
    }
    let still_unlocked = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "pdd",
        json!({"action": "lock_spec", "spec_id": "oauth-expiry", "commit_sha": head}),
    )
    .await;
    assert_eq!(still_unlocked["result"]["isError"], true);

    // Even a reviewer cannot claim the human owner's interactive sign-off.
    let reviewer_interactive = mcp_call(
        &client,
        &mcp_url,
        &reviewer_token,
        "pdd",
        json!({"action": "approve_invariants", "spec_id": "oauth-expiry", "mode": "interactive"}),
    )
    .await;
    assert_eq!(reviewer_interactive["result"]["isError"], true);

    // The reviewer approves; a caller-supplied approver naming someone else has no effect.
    let approve = mcp_call(
        &client,
        &mcp_url,
        &reviewer_token,
        "pdd",
        json!({
            "action": "approve_invariants",
            "spec_id": "oauth-expiry",
            "approver": "owner"
        }),
    )
    .await;
    assert_eq!(approve["result"]["isError"], false);
    let sign_off = &approve["result"]["structuredContent"]["sign_off"];
    assert_eq!(sign_off["approver"], "spec-rev");
    assert_eq!(sign_off["mode"], "autonomous");

    // A builder cannot choose the commit an approved spec is locked at.
    let builder_lock = mcp_call(
        &client,
        &mcp_url,
        &builder_token,
        "pdd",
        json!({"action": "lock_spec", "spec_id": "oauth-expiry", "commit_sha": head}),
    )
    .await;
    assert_eq!(builder_lock["result"]["isError"], true);

    let locked = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "pdd",
        json!({"action": "lock_spec", "spec_id": "oauth-expiry", "commit_sha": head}),
    )
    .await;
    assert_eq!(locked["result"]["isError"], false);
    assert_eq!(
        locked["result"]["structuredContent"]["locked_commit"],
        head.as_str()
    );

    // A lock is set once: nobody can move it to a later commit.
    let relock = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "pdd",
        json!({"action": "lock_spec", "spec_id": "oauth-expiry", "commit_sha": head}),
    )
    .await;
    assert_eq!(relock["result"]["isError"], true);
    let status = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "pdd",
        json!({"action": "status"}),
    )
    .await;
    assert_eq!(
        status["result"]["structuredContent"]["specs"][0]["locked_commit"],
        head.as_str()
    );

    // A spec may ask for a stricter tier than the run's.
    let strict = mcp_call(
        &client,
        &mcp_url,
        &author_token,
        "pdd",
        json!({"action": "submit_spec", "spec_id": "strict-spec", "invariants": ["x"], "tier": "formal", "test_command": "false"}),
    )
    .await;
    assert_eq!(strict["result"]["structuredContent"]["tier"], "formal");

    // A second QA member cannot replace the sign-off of a locked spec, cannot become a builder
    // (a tester may approve specs, so it may not build them), and loses access once killed.
    let add_tester = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "swarm",
        json!({"action": "add", "name": "spec-tester", "role": "tester", "brief": "standby"}),
    )
    .await;
    assert_eq!(add_tester["result"]["isError"], false);
    let tester_token = member_token(&broker, "spec-tester");
    let late_approve = mcp_call(
        &client,
        &mcp_url,
        &tester_token,
        "pdd",
        json!({"action": "approve_invariants", "spec_id": "oauth-expiry"}),
    )
    .await;
    assert_eq!(late_approve["result"]["isError"], true);
    for not_a_builder in ["spec-tester", "nobody-registered"] {
        let res = mcp_call(
            &client,
            &mcp_url,
            &coord_token,
            "pdd",
            json!({"action": "assign_builder", "spec_id": "oauth-expiry", "builder": not_a_builder}),
        )
        .await;
        assert_eq!(res["result"]["isError"], true, "{not_a_builder} assigned");
    }
    let kill = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "swarm",
        json!({"action": "kill", "name": "spec-tester"}),
    )
    .await;
    assert_eq!(kill["result"]["isError"], false);
    let killed_call = client
        .post(&mcp_url)
        .bearer_auth(&tester_token)
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}))
        .send()
        .await
        .expect("killed member request");
    assert_eq!(killed_call.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Assigning spec-auth as builder MUST be rejected; independent auth-builder succeeds.
    let bad_assign = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "pdd",
        json!({"action": "assign_builder", "spec_id": "oauth-expiry", "builder": "spec-auth"}),
    )
    .await;
    assert_eq!(bad_assign["result"]["isError"], true);

    // The reviewer who approved the spec cannot become its builder.
    let reviewer_assign = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "pdd",
        json!({"action": "assign_builder", "spec_id": "oauth-expiry", "builder": "spec-rev"}),
    )
    .await;
    assert_eq!(reviewer_assign["result"]["isError"], true);

    let ok_assign = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "pdd",
        json!({"action": "assign_builder", "spec_id": "oauth-expiry", "builder": "auth-builder"}),
    )
    .await;
    assert_eq!(ok_assign["result"]["isError"], false);

    // 5. Board snapshot HTTP endpoint exposes full live state.
    let snap: Value = client
        .get(&board_url)
        .send()
        .await
        .expect("board snapshot")
        .json()
        .await
        .expect("valid json");
    assert_eq!(snap["title"], "OAuth PDD Swarm");
    assert_eq!(snap["pdd_specs"].as_array().expect("specs").len(), 2);

    server.abort();
}

/// Worker tokens are never returned over MCP; tests read them from the broker.
fn member_token(broker: &SwarmBroker, name: &str) -> String {
    broker
        .list_members_with_tokens()
        .expect("members")
        .into_iter()
        .find(|(m, _)| m.name.as_str() == name)
        .map(|(_, token)| token)
        .expect("member token")
}

struct ReleaseOnDrop(PathBuf);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        let _ = fs::write(&self.0, "release\n");
    }
}

struct CheckTestHarness {
    _tmp: TempDir,
    repo_dir: PathBuf,
    broker: Arc<SwarmBroker>,
    coord_token: String,
    head_sha: String,
    mcp_url: String,
    client: reqwest::Client,
    server: tokio::task::JoinHandle<()>,
}

impl CheckTestHarness {
    async fn new(jig_name: &str, jig_script: &str) -> (Self, PathBuf) {
        let tmp = TempDir::new().expect("tempdir");
        let scratch_dir = tmp.path().to_path_buf();
        let repo_dir = tmp.path().join("repo");
        let run_dir = tmp.path().join("run");
        fs::create_dir_all(repo_dir.join(format!(".swarm/jigs/{jig_name}")))
            .expect("create jig dir");
        fs::create_dir_all(&run_dir).expect("create run dir");

        let jig_path = repo_dir.join(format!(".swarm/jigs/{jig_name}/check"));
        write_executable(&jig_path, jig_script);
        fs::write(
            repo_dir.join(".swarm.toml"),
            format!("[project]\nname = \"mcp-run-check-spec\"\njigs = [\"{jig_name}\"]\n"),
        )
        .expect("write .swarm.toml");
        fs::write(repo_dir.join("README.md"), "hello\n").expect("write readme");

        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .current_dir(&repo_dir)
                .output()
                .expect("git");
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "init"]);
        let head_sha = git(&["rev-parse", "HEAD"]);

        let (broker, coord_token) = SwarmBroker::open_with_models_config(
            repo_dir.clone(),
            run_dir,
            ModelsConfig::default(),
        )
        .expect("open broker");
        broker
            .set_inherit_workspace_consent(true)
            .expect("inherit consent");
        let broker = Arc::new(broker);
        let app = build_mcp_router(Arc::clone(&broker));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let harness = Self {
            _tmp: tmp,
            repo_dir,
            broker,
            coord_token,
            head_sha,
            mcp_url: format!("http://{addr}/mcp"),
            client: reqwest::Client::new(),
            server,
        };
        (harness, scratch_dir)
    }

    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(&self.repo_dir)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    async fn call(&self, token: &str, tool_name: &str, arguments: Value) -> Value {
        mcp_call(&self.client, &self.mcp_url, token, tool_name, arguments).await
    }

    async fn list_tools(&self, token: &str) -> Value {
        let resp = self
            .client
            .post(&self.mcp_url)
            .bearer_auth(token)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/list",
                "params": {}
            }))
            .send()
            .await
            .expect("tools/list HTTP request succeeds");
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        resp.json::<Value>().await.expect("valid JSON response")
    }

    fn add_worker(&self, name: &str, role: RoleId) -> String {
        self.add_worker_with_workspace(name, role, WorkspaceMode::Inherit)
    }

    fn add_worker_with_workspace(
        &self,
        name: &str,
        role: RoleId,
        workspace: WorkspaceMode,
    ) -> String {
        let coord = MemberName::coordinator();
        self.broker
            .add_worker(
                &coord,
                AddWorkerParams {
                    name: name.to_owned(),
                    role,
                    brief: format!("{name} brief"),
                    workspace,
                    model: None,
                    channels: Vec::new(),
                    fork: None,
                    owned_paths: Vec::new(),
                },
            )
            .expect("add worker");
        member_token(&self.broker, name)
    }

    fn shutdown(self) {
        self.server.abort();
    }
}

fn write_executable(path: &Path, body: &str) {
    fs::write(path, body).expect("write executable script");
    let mut perms = fs::metadata(path).expect("stat script").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).expect("chmod script");
}

fn gated_jig_script(runs_file: &Path, started_file: &Path, release_file: &Path) -> String {
    format!(
        "#!/bin/sh\necho run >> \"{}\"\ntouch \"{}\"\ni=0\nwhile [ ! -f \"{}\" ] && [ \"$i\" -lt 600 ]; do\n  sleep 0.1\n  i=$((i + 1))\ndone\nexit 0\n",
        runs_file.display(),
        started_file.display(),
        release_file.display(),
    )
}

fn count_lines(path: &Path) -> usize {
    fs::read_to_string(path).map_or(0, |s| s.lines().count())
}

#[tokio::test]
async fn run_check_tool_schema_exposes_job_id_and_wait_secs() {
    let (h, _scratch) = CheckTestHarness::new("noop", "#!/bin/sh\nexit 0\n").await;
    let listed = h.list_tools(&h.coord_token).await;
    let tools = listed["result"]["tools"]
        .as_array()
        .expect("tools array in tools/list");
    let run_check = tools
        .iter()
        .find(|t| t["name"] == "run_check")
        .expect("run_check tool descriptor");
    let props = &run_check["inputSchema"]["properties"];

    assert_eq!(
        props["job_id"]["type"], "string",
        "run_check schema must expose optional string 'job_id'"
    );
    assert_eq!(
        props["wait_secs"]["type"], "integer",
        "run_check schema must expose optional integer 'wait_secs'"
    );

    h.shutdown();
}

#[tokio::test]
async fn run_check_fast_path_returns_check_suite_report_synchronously() {
    let tmp_count = TempDir::new().expect("count dir");
    let runs_file = tmp_count.path().join("fast_runs.count");
    let script = format!(
        "#!/bin/sh\necho run >> \"{}\"\nexit 0\n",
        runs_file.display()
    );
    let (h, _scratch) = CheckTestHarness::new("fast_ok", &script).await;

    // 1. Fast check WITHOUT wait_secs returns the plain CheckSuiteReport JSON unchanged.
    let default_wait = h
        .call(&h.coord_token, "run_check", json!({ "mode": "full" }))
        .await;
    assert_eq!(
        default_wait["result"]["isError"], false,
        "unexpected error: {default_wait}"
    );
    let report: CheckSuiteReport =
        serde_json::from_value(default_wait["result"]["structuredContent"].clone())
            .expect("fast run_check without wait_secs must return plain CheckSuiteReport JSON");
    assert_eq!(report.status, CheckStatus::Pass);
    assert_eq!(report.mode, CheckMode::Full);
    assert!(
        report
            .jig_steps
            .iter()
            .any(|s| s.name == "jig:fast_ok" && s.exit_code == 0),
        "expected jig:fast_ok step in report: {:?}",
        report.jig_steps
    );
    assert_eq!(count_lines(&runs_file), 1);

    // 2. Explicit wait_secs and out-of-range clamping (0 -> 1, 999 -> 120) succeed synchronously.
    for wait_secs in [0_u64, 30_u64, 999_u64] {
        let clamped = h
            .call(
                &h.coord_token,
                "run_check",
                json!({ "mode": "full", "wait_secs": wait_secs }),
            )
            .await;
        assert_eq!(
            clamped["result"]["isError"], false,
            "wait_secs={wait_secs} should be accepted and clamped to 1..=120: {clamped}"
        );
        let parsed: CheckSuiteReport =
            serde_json::from_value(clamped["result"]["structuredContent"].clone())
                .expect("fast call returns CheckSuiteReport");
        assert_eq!(parsed.status, CheckStatus::Pass);
    }

    // 3. Unknown job_id returns a clear tool error.
    let unknown = h
        .call(
            &h.coord_token,
            "run_check",
            json!({ "job_id": "nonexistent-job-id", "wait_secs": 1 }),
        )
        .await;
    assert_eq!(
        unknown["result"]["isError"], true,
        "unknown job_id must return an error: {unknown}"
    );
    let err_text = unknown["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(
        !err_text.trim().is_empty(),
        "unknown job_id error message must not be empty"
    );

    h.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_check_bounded_wait_returns_in_progress_and_resumes_via_job_id() {
    let gate_dir = TempDir::new().expect("gate dir");
    let runs_file = gate_dir.path().join("slow.runs");
    let started_file = gate_dir.path().join("slow.started");
    let release_file = gate_dir.path().join("slow.release");
    let _release_guard = ReleaseOnDrop(release_file.clone());

    let script = gated_jig_script(&runs_file, &started_file, &release_file);
    let (h, _scratch) = CheckTestHarness::new("slow_gate", &script).await;

    // 1. Initial call with wait_secs=1 returns an in_progress checkpoint before the slow jig finishes.
    let t0 = Instant::now();
    let first = h
        .call(
            &h.coord_token,
            "run_check",
            json!({ "mode": "full", "wait_secs": 1 }),
        )
        .await;
    let elapsed = t0.elapsed();
    assert_eq!(
        first["result"]["isError"], false,
        "unexpected error: {first}"
    );
    let sc1 = &first["result"]["structuredContent"];
    assert_eq!(
        sc1["status"], "in_progress",
        "slow run_check must return in_progress after wait_secs: {sc1}"
    );
    let job_id = sc1["job_id"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .expect("in_progress payload must include non-empty job_id")
        .to_owned();
    assert!(
        sc1["elapsed_secs"].is_u64(),
        "in_progress payload must include integer elapsed_secs: {sc1}"
    );
    assert!(
        sc1["message"]
            .as_str()
            .is_some_and(|m| !m.trim().is_empty()),
        "in_progress payload must include non-empty message: {sc1}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "bounded wait_secs=1 returned too slowly: {elapsed:?}"
    );
    assert!(
        started_file.exists(),
        "background check must actually be running"
    );

    // 2. Resuming with job_id while still running returns another in_progress checkpoint.
    let second = h
        .call(
            &h.coord_token,
            "run_check",
            json!({ "job_id": job_id, "wait_secs": 1 }),
        )
        .await;
    assert_eq!(
        second["result"]["isError"], false,
        "unexpected error: {second}"
    );
    let sc2 = &second["result"]["structuredContent"];
    assert_eq!(sc2["status"], "in_progress", "still running: {sc2}");
    assert_eq!(sc2["job_id"], job_id);
    assert!(
        sc2["elapsed_secs"].as_u64().is_some_and(|s| s >= 1),
        "elapsed_secs should advance while job runs: {sc2}"
    );

    // 3. Unblock the background jig and resume via job_id -> returns final CheckSuiteReport.
    fs::write(&release_file, "go\n").expect("release jig");
    let completed = h
        .call(
            &h.coord_token,
            "run_check",
            json!({ "job_id": job_id, "wait_secs": 10 }),
        )
        .await;
    assert_eq!(
        completed["result"]["isError"], false,
        "unexpected error on job completion: {completed}"
    );
    let final_report: CheckSuiteReport =
        serde_json::from_value(completed["result"]["structuredContent"].clone())
            .expect("completed job_id call must return CheckSuiteReport JSON");
    assert_eq!(final_report.status, CheckStatus::Pass);
    assert!(
        final_report
            .jig_steps
            .iter()
            .any(|s| s.name == "jig:slow_gate" && s.exit_code == 0),
        "final report must contain jig:slow_gate step: {:?}",
        final_report.jig_steps
    );
    assert_eq!(
        count_lines(&runs_file),
        1,
        "resuming via job_id must never restart the check"
    );

    // 4. Polling the same job_id after completion returns the retained final report cleanly.
    let retained = h
        .call(
            &h.coord_token,
            "run_check",
            json!({ "job_id": job_id, "wait_secs": 5 }),
        )
        .await;
    assert_eq!(
        retained["result"]["isError"], false,
        "polling completed job_id must return retained report: {retained}"
    );
    let retained_report: CheckSuiteReport =
        serde_json::from_value(retained["result"]["structuredContent"].clone())
            .expect("post-completion job_id call must return retained CheckSuiteReport");
    assert_eq!(retained_report.status, CheckStatus::Pass);
    assert_eq!(
        count_lines(&runs_file),
        1,
        "post-completion poll must return retained result without re-running jig"
    );

    h.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_check_deduplicates_concurrent_and_retried_jobs_and_enforces_permissions() {
    let gate_dir = TempDir::new().expect("gate dir");
    let runs_file = gate_dir.path().join("dedup.runs");
    let started_file = gate_dir.path().join("dedup.started");
    let release_file = gate_dir.path().join("dedup.release");
    let _release_guard = ReleaseOnDrop(release_file.clone());

    let script = gated_jig_script(&runs_file, &started_file, &release_file);
    let (h, _scratch) = CheckTestHarness::new("slow_dedup", &script).await;

    let scout_token = h.add_worker("scout-1", RoleId::Scout);
    let builder_a_token = h.add_worker("builder-a", RoleId::Builder);
    let _builder_b_token = h.add_worker("builder-b", RoleId::Builder);

    // Permission checks remain enforced: scouts are refused and builders cannot target other members.
    let scout_refused = h
        .call(&scout_token, "run_check", json!({ "wait_secs": 1 }))
        .await;
    assert_eq!(
        scout_refused["result"]["isError"], true,
        "scout must be refused run_check: {scout_refused}"
    );
    let cross_builder_refused = h
        .call(
            &builder_a_token,
            "run_check",
            json!({ "member": "builder-b", "wait_secs": 1 }),
        )
        .await;
    assert_eq!(
        cross_builder_refused["result"]["isError"], true,
        "builder must not run_check targeting another member: {cross_builder_refused}"
    );

    // Launch two concurrent run_check calls targeting the exact same (target_dir, commit, mode, run_jigs).
    let (res_a, res_b) = tokio::join!(
        h.call(
            &h.coord_token,
            "run_check",
            json!({ "mode": "full", "run_jigs": true, "wait_secs": 1 })
        ),
        h.call(
            &h.coord_token,
            "run_check",
            json!({ "mode": "full", "run_jigs": true, "wait_secs": 1 })
        ),
    );
    assert_eq!(res_a["result"]["isError"], false, "res_a error: {res_a}");
    assert_eq!(res_b["result"]["isError"], false, "res_b error: {res_b}");
    let sc_a = &res_a["result"]["structuredContent"];
    let sc_b = &res_b["result"]["structuredContent"];
    assert_eq!(sc_a["status"], "in_progress", "res_a: {sc_a}");
    assert_eq!(sc_b["status"], "in_progress", "res_b: {sc_b}");
    let job_id_a = sc_a["job_id"].as_str().expect("job_id_a");
    let job_id_b = sc_b["job_id"].as_str().expect("job_id_b");
    assert_eq!(
        job_id_a, job_id_b,
        "concurrent calls on identical (target_dir, commit, mode, run_jigs) must join the same job"
    );

    // Retrying run_check without job_id while still in flight also joins the same job.
    let retry = h
        .call(
            &h.coord_token,
            "run_check",
            json!({ "mode": "full", "run_jigs": true, "wait_secs": 1 }),
        )
        .await;
    assert_eq!(retry["result"]["isError"], false, "retry error: {retry}");
    assert_eq!(
        retry["result"]["structuredContent"]["status"],
        "in_progress"
    );
    assert_eq!(
        retry["result"]["structuredContent"]["job_id"], job_id_a,
        "retried call must join the existing in-flight job"
    );

    // Scout calling run_check with an active job_id is still refused.
    let scout_job_refused = h
        .call(
            &scout_token,
            "run_check",
            json!({ "job_id": job_id_a, "wait_secs": 1 }),
        )
        .await;
    assert_eq!(
        scout_job_refused["result"]["isError"], true,
        "scout must be refused even when passing a valid job_id: {scout_job_refused}"
    );

    // A distinct check key (run_jigs=false) must NOT join the in-flight run_jigs=true job.
    let no_jigs = h
        .call(
            &h.coord_token,
            "run_check",
            json!({ "mode": "full", "run_jigs": false, "wait_secs": 5 }),
        )
        .await;
    assert_eq!(
        no_jigs["result"]["isError"], false,
        "no_jigs error: {no_jigs}"
    );
    let no_jigs_report: CheckSuiteReport =
        serde_json::from_value(no_jigs["result"]["structuredContent"].clone())
            .expect("distinct run_jigs=false call must finish immediately instead of joining");
    assert_eq!(no_jigs_report.status, CheckStatus::Pass);
    assert!(no_jigs_report.jig_steps.is_empty());

    // Unblock and have both concurrent callers fetch the final report from the single job.
    fs::write(&release_file, "go\n").expect("release jig");
    let (finished_a, finished_b) = tokio::join!(
        h.call(
            &h.coord_token,
            "run_check",
            json!({ "job_id": job_id_a, "wait_secs": 10 }),
        ),
        h.call(
            &h.coord_token,
            "run_check",
            json!({ "job_id": job_id_b, "wait_secs": 10 }),
        ),
    );
    assert_eq!(
        finished_a["result"]["isError"], false,
        "finished_a error: {finished_a}"
    );
    assert_eq!(
        finished_b["result"]["isError"], false,
        "finished_b error: {finished_b}"
    );
    assert_eq!(
        finished_a["result"]["structuredContent"], finished_b["result"]["structuredContent"],
        "both joined callers must receive the identical final CheckSuiteReport"
    );
    let report: CheckSuiteReport =
        serde_json::from_value(finished_a["result"]["structuredContent"].clone())
            .expect("final CheckSuiteReport");
    assert_eq!(report.status, CheckStatus::Pass);
    assert_eq!(
        count_lines(&runs_file),
        1,
        "concurrent + retried calls must spawn exactly one underlying check execution"
    );

    h.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_check_join_key_excludes_dirty_tree_force_and_distinct_base_sha() {
    // 1. Two calls differing only in base_sha MUST NOT share an in-flight job.
    {
        let gate_dir = TempDir::new().expect("base_sha gate dir");
        let runs_file = gate_dir.path().join("base.runs");
        let started_file = gate_dir.path().join("base.started");
        let release_file = gate_dir.path().join("base.release");
        let _release_guard = ReleaseOnDrop(release_file.clone());

        let script = gated_jig_script(&runs_file, &started_file, &release_file);
        let (h, _scratch) = CheckTestHarness::new("slow_base", &script).await;
        let commit_1 = h.head_sha.clone();
        fs::write(h.repo_dir.join("change.txt"), "hello v2\n").expect("update non-doc fixture");
        h.git(&["add", "-A"]);
        h.git(&["commit", "-q", "-m", "second commit"]);
        let commit_2 = h.git(&["rev-parse", "HEAD"]);
        assert_ne!(commit_1, commit_2);

        let r1 = h
            .call(
                &h.coord_token,
                "run_check",
                json!({ "mode": "full", "run_jigs": true, "base_sha": commit_1, "wait_secs": 1 }),
            )
            .await;
        assert_eq!(r1["result"]["isError"], false, "r1 error: {r1}");
        assert_eq!(r1["result"]["structuredContent"]["status"], "in_progress");
        let job_1 = r1["result"]["structuredContent"]["job_id"]
            .as_str()
            .expect("job_1")
            .to_owned();

        let r2 = h
            .call(
                &h.coord_token,
                "run_check",
                json!({ "mode": "full", "run_jigs": true, "base_sha": commit_2, "wait_secs": 1 }),
            )
            .await;
        assert_eq!(r2["result"]["isError"], false, "r2 error: {r2}");
        assert_eq!(r2["result"]["structuredContent"]["status"], "in_progress");
        let job_2 = r2["result"]["structuredContent"]["job_id"]
            .as_str()
            .expect("job_2")
            .to_owned();
        assert_ne!(
            job_1, job_2,
            "calls differing only in base_sha must NOT join the same in-flight job"
        );

        fs::write(&release_file, "go\n").expect("release base_sha gate");
        let (f1, f2) = tokio::join!(
            h.call(
                &h.coord_token,
                "run_check",
                json!({ "job_id": job_1, "wait_secs": 10 })
            ),
            h.call(
                &h.coord_token,
                "run_check",
                json!({ "job_id": job_2, "wait_secs": 10 })
            ),
        );
        assert_eq!(f1["result"]["isError"], false);
        assert_eq!(f2["result"]["isError"], false);
        assert_eq!(
            count_lines(&runs_file),
            2,
            "distinct base_sha calls must execute independently"
        );
        h.shutdown();
    }

    // 2. force=true MUST NOT join an existing in-flight job.
    {
        let gate_dir = TempDir::new().expect("force gate dir");
        let runs_file = gate_dir.path().join("force.runs");
        let started_file = gate_dir.path().join("force.started");
        let release_file = gate_dir.path().join("force.release");
        let _release_guard = ReleaseOnDrop(release_file.clone());

        let script = gated_jig_script(&runs_file, &started_file, &release_file);
        let (h, _scratch) = CheckTestHarness::new("slow_force", &script).await;

        let normal = h
            .call(
                &h.coord_token,
                "run_check",
                json!({ "mode": "full", "run_jigs": true, "force": false, "wait_secs": 1 }),
            )
            .await;
        assert_eq!(normal["result"]["isError"], false, "normal error: {normal}");
        assert_eq!(
            normal["result"]["structuredContent"]["status"],
            "in_progress"
        );
        let job_normal = normal["result"]["structuredContent"]["job_id"]
            .as_str()
            .expect("job_normal")
            .to_owned();

        let forced = h
            .call(
                &h.coord_token,
                "run_check",
                json!({ "mode": "full", "run_jigs": true, "force": true, "wait_secs": 1 }),
            )
            .await;
        assert_eq!(forced["result"]["isError"], false, "forced error: {forced}");
        assert_eq!(
            forced["result"]["structuredContent"]["status"],
            "in_progress"
        );
        let job_force = forced["result"]["structuredContent"]["job_id"]
            .as_str()
            .expect("job_force")
            .to_owned();
        assert_ne!(
            job_normal, job_force,
            "force=true must NOT join an existing in-flight job"
        );

        fs::write(&release_file, "go\n").expect("release force gate");
        let (fnorm, fforce) = tokio::join!(
            h.call(
                &h.coord_token,
                "run_check",
                json!({ "job_id": job_normal, "wait_secs": 10 })
            ),
            h.call(
                &h.coord_token,
                "run_check",
                json!({ "job_id": job_force, "wait_secs": 10 })
            ),
        );
        assert_eq!(fnorm["result"]["isError"], false);
        assert_eq!(fforce["result"]["isError"], false);
        assert_eq!(
            count_lines(&runs_file),
            2,
            "force=true must run a fresh execution instead of joining"
        );
        h.shutdown();
    }

    // 3. Dirty working tree (clean_commit == None) MUST NOT join an in-flight job.
    {
        let gate_dir = TempDir::new().expect("dirty gate dir");
        let runs_file = gate_dir.path().join("dirty.runs");
        let started_file = gate_dir.path().join("dirty.started");
        let release_file = gate_dir.path().join("dirty.release");
        let _release_guard = ReleaseOnDrop(release_file.clone());

        let script = gated_jig_script(&runs_file, &started_file, &release_file);
        let (h, _scratch) = CheckTestHarness::new("slow_dirty", &script).await;
        fs::write(h.repo_dir.join("dirty.txt"), "uncommitted change\n").expect("dirty tree");

        let d1 = h
            .call(
                &h.coord_token,
                "run_check",
                json!({ "mode": "full", "run_jigs": true, "wait_secs": 1 }),
            )
            .await;
        assert_eq!(d1["result"]["isError"], false, "d1 error: {d1}");
        assert_eq!(d1["result"]["structuredContent"]["status"], "in_progress");
        let job_d1 = d1["result"]["structuredContent"]["job_id"]
            .as_str()
            .expect("job_d1")
            .to_owned();

        let d2 = h
            .call(
                &h.coord_token,
                "run_check",
                json!({ "mode": "full", "run_jigs": true, "wait_secs": 1 }),
            )
            .await;
        assert_eq!(d2["result"]["isError"], false, "d2 error: {d2}");
        assert_eq!(d2["result"]["structuredContent"]["status"], "in_progress");
        let job_d2 = d2["result"]["structuredContent"]["job_id"]
            .as_str()
            .expect("job_d2")
            .to_owned();
        assert_ne!(
            job_d1, job_d2,
            "dirty working tree (commit == None) must NOT join an in-flight job"
        );

        fs::write(&release_file, "go\n").expect("release dirty gate");
        let (fd1, fd2) = tokio::join!(
            h.call(
                &h.coord_token,
                "run_check",
                json!({ "job_id": job_d1, "wait_secs": 10 })
            ),
            h.call(
                &h.coord_token,
                "run_check",
                json!({ "job_id": job_d2, "wait_secs": 10 })
            ),
        );
        assert_eq!(fd1["result"]["isError"], false);
        assert_eq!(fd2["result"]["isError"], false);
        assert_eq!(
            count_lines(&runs_file),
            2,
            "dirty-tree calls must execute independently"
        );
        h.shutdown();
    }
}

#[tokio::test]
async fn cached_full_check_hits_deduplicate_ledger_proof_entries() {
    let tmp_count = TempDir::new().expect("count dir");
    let runs_file = tmp_count.path().join("cache_proof.runs");
    let script = format!(
        "#!/bin/sh\necho run >> \"{}\"\nexit 0\n",
        runs_file.display()
    );
    let (h, _scratch) = CheckTestHarness::new("counter", &script).await;

    let builder_token = h.add_worker("builder-1", RoleId::Builder);
    let _qa_token = h.add_worker("qa-1", RoleId::Qa);
    let builder = MemberName::parse_any("builder-1").expect("builder");
    let qa = MemberName::parse_any("qa-1").expect("qa");

    let count_full_check_proofs = |actor: &MemberName| -> usize {
        let ledger = h
            .broker
            .get_verification_ledger()
            .expect("verification ledger");
        ledger
            .proofs
            .iter()
            .filter(|r| {
                r.kind == ProofKind::FullCheck
                    && r.runner == *actor
                    && r.commit_sha.as_deref() == Some(h.head_sha.as_str())
                    && r.passed
                    && matches!(
                        r.detail,
                        ProofDetail::FullCheck {
                            mode: CheckMode::Full,
                            ..
                        }
                    )
            })
            .count()
    };

    // 1. Builder runs full check 3 times directly + 1 time via MCP on the same clean commit.
    for _ in 0..3 {
        let r = h
            .broker
            .run_checks_with_options(&builder, None, true, None, CheckMode::Full, false)
            .expect("builder full check");
        assert_eq!(r.status, CheckStatus::Pass);
    }
    let mcp_cached = h
        .call(
            &builder_token,
            "run_check",
            json!({ "mode": "full", "wait_secs": 10 }),
        )
        .await;
    assert_eq!(mcp_cached["result"]["isError"], false);
    assert_eq!(
        count_lines(&runs_file),
        1,
        "cache should serve repeat calls"
    );
    assert_eq!(
        count_full_check_proofs(&builder),
        1,
        "repeated cached full_check hits for the same (actor, commit_sha, mode, passed) must not append duplicate proofs"
    );

    // 2. QA runs full check 3 times on the same clean commit (all hit cache).
    // First hit records QA's distinct actor proof; subsequent hits are deduplicated.
    for _ in 0..3 {
        let r = h
            .broker
            .run_checks_with_options(&qa, None, true, Some(&builder), CheckMode::Full, false)
            .expect("qa full check");
        assert_eq!(r.status, CheckStatus::Pass);
    }
    assert_eq!(count_lines(&runs_file), 1, "QA calls should also hit cache");
    assert_eq!(
        count_full_check_proofs(&qa),
        1,
        "QA should have exactly one FullCheck proof despite repeated cached hits"
    );
    assert_eq!(count_full_check_proofs(&builder), 1);

    let total_full_checks = h
        .broker
        .get_verification_ledger()
        .expect("ledger")
        .proofs
        .iter()
        .filter(|r| r.kind == ProofKind::FullCheck)
        .count();
    assert_eq!(
        total_full_checks, 2,
        "expected exactly 2 FullCheck proofs total (1 for builder-1, 1 for qa-1)"
    );

    h.shutdown();
}

#[tokio::test]
async fn cached_full_check_dedup_respects_latest_wins_and_detail_fields() {
    let gate_dir = TempDir::new().expect("gate dir");
    let runs_file = gate_dir.path().join("latest_wins.runs");
    let fail_flag = gate_dir.path().join("should_fail.flag");
    let script = format!(
        "#!/bin/sh\necho run >> \"{}\"\nif [ -f \"{}\" ]; then\n  echo forced failure\n  exit 1\nfi\nexit 0\n",
        runs_file.display(),
        fail_flag.display(),
    );
    let (h, _scratch) = CheckTestHarness::new("toggle_jig", &script).await;
    let coord = MemberName::coordinator();
    let _wt_token =
        h.add_worker_with_workspace("builder-wt", RoleId::Builder, WorkspaceMode::Share);
    let builder_wt = MemberName::parse_any("builder-wt").expect("builder-wt");

    let total_full_checks = || -> usize {
        h.broker
            .get_verification_ledger()
            .expect("ledger")
            .proofs
            .iter()
            .filter(|r| r.kind == ProofKind::FullCheck)
            .count()
    };
    let run_check_obligation_status = || -> ObligationStatus {
        let gate = h
            .broker
            .evaluate_completion_gate(None)
            .expect("evaluate gate");
        gate.obligations
            .into_iter()
            .find(|o| o.id == "run_check")
            .expect("run_check obligation")
            .status
    };

    // 1. Clean full pass on HEAD -> populates cache and records proof #1 (Pass).
    let r1 = h
        .broker
        .run_checks_with_options(&coord, None, true, None, CheckMode::Full, false)
        .expect("initial pass");
    assert_eq!(r1.status, CheckStatus::Pass);
    assert_eq!(count_lines(&runs_file), 1);
    assert_eq!(total_full_checks(), 1);
    assert_eq!(run_check_obligation_status(), ObligationStatus::Pass);

    // 2. Forced re-run on the same clean commit fails -> records proof #2 (Fail), gate turns Failed.
    fs::write(&fail_flag, "fail\n").expect("enable fail flag");
    let r2 = h
        .broker
        .run_checks_with_options(&coord, None, true, None, CheckMode::Full, true)
        .expect("forced fail");
    assert_eq!(r2.status, CheckStatus::CodeFailure);
    assert_eq!(count_lines(&runs_file), 2);
    assert_eq!(total_full_checks(), 2);
    assert_eq!(run_check_obligation_status(), ObligationStatus::Failed);
    assert!(
        !h.broker
            .get_verification_ledger()
            .expect("ledger")
            .passed_full_check_commits()
            .contains(&h.head_sha),
        "latest failing check must clear commit from passed_full_check_commits"
    );

    // 3. Cached hit on HEAD after an intervening failure MUST append a new Pass proof (latest-wins)
    //    so the completion gate turns green again!
    let _ = fs::remove_file(&fail_flag);
    let r3 = h
        .broker
        .run_checks_with_options(&coord, None, true, None, CheckMode::Full, false)
        .expect("cached pass after failure");
    assert_eq!(r3.status, CheckStatus::Pass);
    assert_eq!(
        count_lines(&runs_file),
        2,
        "cached pass must not re-run jig"
    );
    assert_eq!(
        total_full_checks(),
        3,
        "cached pass after a newer failure must append a fresh Pass record (latest-wins)"
    );
    assert_eq!(
        run_check_obligation_status(),
        ObligationStatus::Pass,
        "FullCheck obligation must return to Pass after cached hit supersedes earlier failure"
    );
    assert!(
        h.broker
            .get_verification_ledger()
            .expect("ledger")
            .passed_full_check_commits()
            .contains(&h.head_sha),
        "HEAD must be back in passed_full_check_commits"
    );

    // Repeating cached hits now that the latest record is an identical Pass deduplicates cleanly.
    for _ in 0..2 {
        let r = h
            .broker
            .run_checks_with_options(&coord, None, true, None, CheckMode::Full, false)
            .expect("repeat cached pass");
        assert_eq!(r.status, CheckStatus::Pass);
    }
    assert_eq!(count_lines(&runs_file), 2);
    assert_eq!(
        total_full_checks(),
        3,
        "consecutive identical cached passes must not append duplicates"
    );

    // 4. ProofDetail::FullCheck.clean_commit is part of dedup identity:
    //    a dirty-tree pass (clean_commit=false) followed by a clean cached hit (clean_commit=true)
    //    must record the clean_commit=true proof, and then deduplicate repeats.
    let untracked = h.repo_dir.join("untracked.tmp");
    fs::write(&untracked, "dirty\n").expect("write untracked");
    let r_dirty = h
        .broker
        .run_checks_with_options(&coord, None, true, None, CheckMode::Full, false)
        .expect("dirty pass");
    assert_eq!(r_dirty.status, CheckStatus::Pass);
    assert_eq!(count_lines(&runs_file), 3, "dirty tree bypasses cache");
    assert_eq!(total_full_checks(), 4);
    fs::remove_file(&untracked).expect("clean untracked");

    let r_clean_again = h
        .broker
        .run_checks_with_options(&coord, None, true, None, CheckMode::Full, false)
        .expect("clean cached pass after dirty pass");
    assert_eq!(r_clean_again.status, CheckStatus::Pass);
    assert_eq!(count_lines(&runs_file), 3, "clean tree hits cache");
    assert_eq!(
        total_full_checks(),
        5,
        "clean_commit=true cached hit must not be deduplicated against a latest clean_commit=false proof"
    );
    let latest_after_clean = h
        .broker
        .get_verification_ledger()
        .expect("ledger")
        .proofs
        .into_iter()
        .rev()
        .find(|r| r.kind == ProofKind::FullCheck)
        .expect("latest FullCheck");
    assert_eq!(
        latest_after_clean.detail,
        ProofDetail::FullCheck {
            mode: CheckMode::Full,
            clean_commit: true,
            on_repo_root: true,
        }
    );

    // 5. ProofDetail::FullCheck.on_repo_root is part of dedup identity:
    //    coordinator checking builder-wt's Share worktree (on_repo_root=false) at the same commit
    //    must record a proof with on_repo_root=false rather than deduplicating against on_repo_root=true.
    let r_wt_1 = h
        .broker
        .run_checks_with_options(
            &coord,
            None,
            true,
            Some(&builder_wt),
            CheckMode::Full,
            false,
        )
        .expect("worktree cached pass 1");
    assert_eq!(r_wt_1.status, CheckStatus::Pass);
    assert_eq!(
        count_lines(&runs_file),
        3,
        "worktree at same commit hits cache"
    );
    assert_eq!(
        total_full_checks(),
        6,
        "on_repo_root=false cached hit must not be deduplicated against on_repo_root=true"
    );
    let latest_wt = h
        .broker
        .get_verification_ledger()
        .expect("ledger")
        .proofs
        .into_iter()
        .rev()
        .find(|r| r.kind == ProofKind::FullCheck)
        .expect("latest wt FullCheck");
    assert_eq!(
        latest_wt.detail,
        ProofDetail::FullCheck {
            mode: CheckMode::Full,
            clean_commit: true,
            on_repo_root: false,
        }
    );

    // Repeating worktree check with identical on_repo_root=false deduplicates cleanly.
    let r_wt_2 = h
        .broker
        .run_checks_with_options(
            &coord,
            None,
            true,
            Some(&builder_wt),
            CheckMode::Full,
            false,
        )
        .expect("worktree cached pass 2");
    assert_eq!(r_wt_2.status, CheckStatus::Pass);
    assert_eq!(
        total_full_checks(),
        6,
        "repeated identical worktree cached hits must be deduplicated"
    );

    h.shutdown();
}
