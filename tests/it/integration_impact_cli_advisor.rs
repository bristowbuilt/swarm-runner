//! End-to-end integration tests for `swarm-runner impact` CLI and Advisor MCP `impact_scan`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration test assertions use expect/unwrap for explicit diagnostics"
)]

use std::fs;
use std::net::SocketAddr;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use serde_json::{Value, json};
use tempfile::TempDir;

use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::SwarmHub;
use swarm_runner::adapters::hub_web::build_hub_router;
use swarm_runner::core::impact::{ImpactHitKind, ImpactReport};

struct NoopExecutor;

impl TurnExecutor for NoopExecutor {
    fn execute_turn(&self, _req: TurnRequest) -> BoxTurnFuture<'_> {
        Box::pin(async move {
            Ok(TurnOutcome {
                session_id: Some("noop-session".to_owned()),
                final_text: "OK".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

fn seed_sample_repo(root: &Path) {
    fs::create_dir_all(root.join("src/core")).expect("mkdir core");
    fs::create_dir_all(root.join("src/adapters")).expect("mkdir adapters");
    fs::create_dir_all(root.join("ui")).expect("mkdir ui");
    fs::create_dir_all(root.join("target/generated")).expect("mkdir target");

    fs::write(
        root.join(".swarm.toml"),
        r#"[project]
name = "sample-impact-repo"
posture = "greenfield"

[boundaries]
layers = [
  { name = "core", paths = ["src/core/**"], pure = true },
  { name = "adapters", paths = ["src/adapters/**"], pure = false },
]

[ratchet]
exclude_dirs = ["target", ".git"]
"#,
    )
    .expect("write .swarm.toml");

    fs::write(
        root.join("src/core/ledger.rs"),
        "pub enum LedgerKind { Credit, Debit }\n",
    )
    .expect("write core/ledger.rs");

    fs::write(
        root.join("src/adapters/http.rs"),
        concat!(
            "use crate::core::ledger::LedgerKind;\n",
            "pub fn label(k: LedgerKind) -> &'static str {\n",
            "    match k {\n",
            "        LedgerKind::Credit => \"credit\",\n",
            "        LedgerKind::Debit => \"debit\",\n",
            "    }\n",
            "}\n",
            "pub fn register() { router.route(\"/api/ledger/summary\", get(handler)); }\n",
        ),
    )
    .expect("write adapters/http.rs");

    fs::write(
        root.join("ui/index.html"),
        "<script>fetch('/api/ledger/summary');</script>\n",
    )
    .expect("write ui/index.html");

    // Excluded directory noise — must never appear in impact output.
    fs::write(
        root.join("target/generated/noise.rs"),
        "use crate::core::ledger::LedgerKind;\n",
    )
    .expect("write target noise");
}

#[test]
fn cli_impact_json_and_human_output_and_exit_codes() {
    let tmp = TempDir::new().expect("tempdir");
    seed_sample_repo(tmp.path());

    let bin = env!("CARGO_BIN_EXE_swarm-runner");

    // 1. JSON mode: strictly valid JSON on stdout, exit 0, excludes target/.
    let out = Command::new(bin)
        .args([
            "impact",
            "--target",
            tmp.path().to_str().expect("utf8 path"),
            "--json",
            "src/core/ledger.rs",
            "LedgerKind",
            "/api/ledger/summary",
        ])
        .output()
        .expect("run swarm-runner impact --json");
    assert_eq!(
        out.status.code(),
        Some(0),
        "expected exit 0, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
    let report: ImpactReport =
        serde_json::from_str(&stdout).expect("stdout must be pure valid ImpactReport JSON");

    assert!(!report.truncated);
    assert!(
        report
            .hits
            .iter()
            .any(|h| h.path == "src/adapters/http.rs" && h.kind == ImpactHitKind::ReverseImporter),
        "expected Rust reverse importer hit, got {:?}",
        report.hits
    );
    assert!(
        report
            .hits
            .iter()
            .any(|h| h.path == "src/adapters/http.rs" && h.kind == ImpactHitKind::DispatchSite),
        "expected Rust match DispatchSite hit, got {:?}",
        report.hits
    );
    assert!(
        report
            .hits
            .iter()
            .any(|h| h.path == "ui/index.html" && h.kind == ImpactHitKind::HttpCaller),
        "expected ui/index.html HttpCaller hit, got {:?}",
        report.hits
    );
    assert!(
        !report.hits.iter().any(|h| h.path.starts_with("target/")),
        "excluded target/ dir must not appear in hits"
    );
    assert!(report.checklist.iter().any(|g| g.surface == "adapters"));
    assert!(report.checklist.iter().any(|g| g.surface == "ui"));

    // 2. --max-results truncation via CLI.
    let capped_out = Command::new(bin)
        .args([
            "impact",
            "--target",
            tmp.path().to_str().expect("utf8 path"),
            "--json",
            "--max-results",
            "2",
            "LedgerKind",
            "/api/ledger/summary",
        ])
        .output()
        .expect("run swarm-runner impact --max-results");
    assert_eq!(capped_out.status.code(), Some(0));
    let capped: ImpactReport =
        serde_json::from_slice(&capped_out.stdout).expect("capped JSON report");
    assert!(capped.truncated);
    assert_eq!(capped.hits.len(), 2);

    // 3. Human-readable mode (no --json).
    let human_out = Command::new(bin)
        .args([
            "impact",
            "--target",
            tmp.path().to_str().expect("utf8 path"),
            "LedgerKind",
        ])
        .output()
        .expect("run swarm-runner impact human");
    assert_eq!(human_out.status.code(), Some(0));
    let human_stdout = String::from_utf8(human_out.stdout).expect("utf8 human stdout");
    assert!(human_stdout.contains("Surface Checklist:"));
    assert!(human_stdout.contains("[adapters]"));
    assert!(human_stdout.contains("src/adapters/http.rs"));
}

#[test]
fn cli_impact_returns_exit_code_2_on_missing_dir_or_invalid_config() {
    let tmp = TempDir::new().expect("tempdir");
    let bin = env!("CARGO_BIN_EXE_swarm-runner");

    // Missing target directory -> exit code 2, error on stderr, empty stdout.
    let missing_dir = tmp.path().join("does-not-exist");
    let bad_dir_out = Command::new(bin)
        .args([
            "impact",
            "--target",
            missing_dir.to_str().expect("utf8 path"),
            "--json",
            "LedgerKind",
        ])
        .output()
        .expect("run swarm-runner impact missing dir");
    assert_eq!(bad_dir_out.status.code(), Some(2));
    assert_eq!(bad_dir_out.stdout, Vec::<u8>::new());
    assert!(
        String::from_utf8_lossy(&bad_dir_out.stderr).contains("error:"),
        "missing target error must go to stderr"
    );

    // Invalid `.swarm.toml` -> exit code 2.
    let broken = TempDir::new().expect("tempdir broken");
    fs::write(broken.path().join(".swarm.toml"), "[[[invalid toml").expect("write broken toml");
    let bad_cfg_out = Command::new(bin)
        .args([
            "impact",
            "--target",
            broken.path().to_str().expect("utf8 path"),
            "LedgerKind",
        ])
        .output()
        .expect("run swarm-runner impact invalid config");
    assert_eq!(bad_cfg_out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad_cfg_out.stderr).contains("error:"));
}

async fn post_advisor_mcp(
    client: &reqwest::Client,
    url: &str,
    token: &str,
    id: u64,
    method: &str,
    params: Value,
) -> Value {
    client
        .post(url)
        .bearer_auth(token)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }))
        .send()
        .await
        .expect("advisor mcp request")
        .json()
        .await
        .expect("advisor mcp json")
}

#[tokio::test]
async fn advisor_mcp_lists_and_executes_impact_scan() {
    let hub_tmp = TempDir::new().expect("hub tempdir");
    let repo_tmp = TempDir::new().expect("repo tempdir");
    seed_sample_repo(repo_tmp.path());

    let hub = Arc::new(
        SwarmHub::open(hub_tmp.path().to_path_buf(), Arc::new(NoopExecutor)).expect("open hub"),
    );
    let registered = hub.register_repo(repo_tmp.path()).expect("register repo");
    let token = hub
        .advisor_token(&registered.id)
        .expect("advisor token for registered repo");

    let app = build_hub_router(Arc::clone(&hub));
    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = reqwest::Client::new();
    let mcp_url = format!("http://{addr}/advisor-mcp/{}", registered.id);

    // 1. tools/list advertises impact_scan
    let list_resp = post_advisor_mcp(&client, &mcp_url, &token, 1, "tools/list", json!({})).await;
    let tools = list_resp
        .pointer("/result/tools")
        .and_then(Value::as_array)
        .expect("tools array");
    assert!(
        tools
            .iter()
            .any(|t| t.get("name").and_then(Value::as_str) == Some("impact_scan")),
        "Advisor MCP tools/list must advertise impact_scan"
    );

    // 2. tools/call dispatches impact_scan against the registered workspace
    let call_resp = post_advisor_mcp(
        &client,
        &mcp_url,
        &token,
        2,
        "tools/call",
        json!({
            "name": "impact_scan",
            "arguments": {
                "targets": ["src/core/ledger.rs", "/api/ledger/summary"],
                "max_results": 10
            }
        }),
    )
    .await;
    assert_eq!(
        call_resp.pointer("/result/isError"),
        Some(&Value::Bool(false))
    );
    let payload_text = call_resp
        .pointer("/result/content/0/text")
        .and_then(Value::as_str)
        .expect("tool content text");
    let report: ImpactReport =
        serde_json::from_str(payload_text).expect("parse ImpactReport from MCP response");

    assert!(
        report
            .hits
            .iter()
            .any(|h| h.path == "src/adapters/http.rs" && h.kind == ImpactHitKind::ReverseImporter),
        "Advisor MCP impact_scan must find Rust reverse importer, got {:?}",
        report.hits
    );
    assert!(
        report
            .hits
            .iter()
            .any(|h| h.path == "ui/index.html" && h.kind == ImpactHitKind::HttpCaller),
        "Advisor MCP impact_scan must find UI HTTP caller, got {:?}",
        report.hits
    );
    assert!(!report.hits.iter().any(|h| h.path.starts_with("target/")));

    // 3. Missing `targets` returns structured MCP tool error (`isError: true`)
    let err_resp = post_advisor_mcp(
        &client,
        &mcp_url,
        &token,
        3,
        "tools/call",
        json!({ "name": "impact_scan", "arguments": {} }),
    )
    .await;
    assert_eq!(
        err_resp.pointer("/result/isError"),
        Some(&Value::Bool(true))
    );

    // 4. Unauthorized request is rejected with 401
    let unauth_status = client
        .post(&mcp_url)
        .bearer_auth("invalid-token")
        .json(&json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"impact_scan","arguments":{"targets":["LedgerKind"]}}}))
        .send()
        .await
        .expect("unauth request")
        .status();
    assert_eq!(unauth_status.as_u16(), 401);

    server.abort();
}
