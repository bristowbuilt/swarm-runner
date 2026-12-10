//! End-to-end integration tests for Milestones 3 & 4:
//! - M3: `ProofKind::Benchmark`, `run_benchmark` MCP tool, orthogonal gating, `PacksLoader`, & Hub UI
//! - M4: Advisor cross-run lever discovery, `benchmark_required` opt-in propagation, parallel `impact` parity, and `GET /board` / `evaluate_completion_gate` freshness.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "integration tests assert adversarial failure and pass paths explicitly"
)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

use swarm_runner::adapters::broker::{AddWorkerParams, SwarmBroker};
use swarm_runner::adapters::config::{ModelsConfig, ProjectConfig};
use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::SwarmHub;
use swarm_runner::adapters::hub_web::build_hub_router;
use swarm_runner::adapters::impact::run_impact_scan;
use swarm_runner::adapters::mcp::build_mcp_router;
use swarm_runner::adapters::packs_loader::PacksLoader;
use swarm_runner::core::checks::SourceFile;
use swarm_runner::core::completion::{ObligationStatus, ProofKind};
use swarm_runner::core::impact::scan_impact;
use swarm_runner::core::types::{MemberName, ProofTier, RoleId, WorkflowMode, WorkspaceMode};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=benchtest",
            "-c",
            "user.email=bench@test.local",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn write_f(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("mkdir parent");
    }
    fs::write(path, body).expect("write file");
}

fn make_exec(path: &Path, body: &str) {
    write_f(path, body);
    let mut perms = fs::metadata(path).expect("meta").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).expect("chmod +x");
}

fn init_repo(dir: &Path) -> String {
    write_f(&dir.join("README.md"), "# m3-m4 demo\n");
    write_f(
        &dir.join(".swarm.toml"),
        "[project]\nname = \"demo\"\nproof_tier = \"standard\"\njigs = []\n",
    );
    write_f(&dir.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n");
    git(dir, &["init", "-q"]);
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", "init"]);
    git(dir, &["rev-parse", "HEAD"])
}

fn add_worker(broker: &SwarmBroker, name: &str, role: RoleId, workspace: WorkspaceMode) {
    broker
        .add_worker(
            &MemberName::coordinator(),
            AddWorkerParams {
                name: name.to_owned(),
                role,
                brief: format!("Role {name}"),
                model: None,
                workspace,
                channels: vec!["main".to_owned()],
                fork: None,
                owned_paths: Vec::new(),
            },
        )
        .expect("add worker");
}

fn member_token(broker: &SwarmBroker, name: &str) -> String {
    broker
        .list_members_with_tokens()
        .expect("members")
        .into_iter()
        .find(|(m, _)| m.name.as_str() == name)
        .expect("member token")
        .1
}

async fn req_json(app: &Router, req: Request<Body>) -> Value {
    let resp = app.clone().oneshot(req).await.expect("oneshot");
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 4 << 20)
        .await
        .expect("body bytes");
    serde_json::from_slice(&bytes).expect("json body")
}

async fn mcp_call(app: &Router, token: &str, tool: &str, args: Value) -> Value {
    mcp_call_at(app, "/mcp", token, tool, args).await
}

async fn mcp_call_at(app: &Router, uri: &str, token: &str, tool: &str, args: Value) -> Value {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": tool, "arguments": args }
    });
    let req = Request::post(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("request");
    req_json(app, req).await
}

fn write_bench_script(repo: &Path, name: &str, json_body_without_trials: &str) {
    let script = format!(
        r#"#!/usr/bin/env sh
set -eu
TRIALS=5
STATE=""
EV=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    run) shift ;;
    --trials) TRIALS="$2"; shift 2 ;;
    --state-dir) STATE="$2"; shift 2 ;;
    --evidence-dir) EV="$2"; shift 2 ;;
    --baseline) shift 2 ;;
    *) shift ;;
  esac
done
mkdir -p "$STATE" "$EV"
printf '{{"trials":%s,%s\n' "$TRIALS" '{json_body_without_trials}' >"$EV/result.json"
echo "lingeringProcesses: 0"
"#
    );
    make_exec(&repo.join(format!(".swarm/bench/{name}/bench")), &script);
}

fn write_synthetic_bench_levers(repo: &Path) {
    write_bench_script(
        repo,
        "micro",
        r#""errors":0,"metrics":[{"name":"latency_ms","unit":"ms","lower_is_better":true,"samples":[9.0,9.1,8.9,9.2,9.0]}],"summary":"missing explain"}"#,
    );
    write_f(
        &repo.join(".swarm/bench/micro/baseline.json"),
        r#"{"max_regression_pct":15.0,"metrics":[{"name":"latency_ms","median":10.0,"unit":"ms"}]}"#,
    );
    write_f(
        &repo.join(".swarm/bench/micro/SKILL.md"),
        "---\nname: micro\ndescription: Micro latency benchmark lever.\n---\n",
    );
}

#[derive(Debug, Default)]
struct CaptureAdvisorExecutor {
    requests: Mutex<Vec<TurnRequest>>,
}

impl TurnExecutor for CaptureAdvisorExecutor {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        self.requests.lock().expect("lock requests").push(req);
        Box::pin(async move {
            Ok(TurnOutcome {
                session_id: Some("sess-m4".to_owned()),
                final_text: "Reviewed existing verification, formal, and benchmark levers."
                    .to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

#[tokio::test]
async fn m3_run_benchmark_mcp_orthogonal_gating_and_failure_modes() {
    let tmp = TempDir::new().expect("tempdir");
    let escape_dir = TempDir::new().expect("escape dir");

    // Part A: Ordinary run without `.swarm/bench/**` diff or opt-in NEVER requires Benchmark.
    let repo_ord = tmp.path().join("repo-ordinary");
    init_repo(&repo_ord);
    let broker_ord = SwarmBroker::open_in_memory_with_models_config(
        repo_ord.clone(),
        tmp.path().join("run-ord"),
        ModelsConfig::default(),
    )
    .expect("open ordinary broker")
    .0;
    let gate_ord = broker_ord.evaluate_completion_gate(None).expect("gate");
    assert!(
        !gate_ord
            .obligations
            .iter()
            .any(|o| o.kind == ProofKind::Benchmark),
        "ordinary run must NOT trigger Benchmark obligation: {:?}",
        gate_ord.obligations
    );

    // Part B: Repo where `.swarm/bench/micro/` is added/modified in `base..HEAD` triggers Benchmark.
    let repo = tmp.path().join("repo-bench");
    let _base_sha = init_repo(&repo);
    let (broker, coord_token) = SwarmBroker::open_in_memory_with_models_config(
        repo.clone(),
        tmp.path().join("run-bench"),
        ModelsConfig::default(),
    )
    .expect("open bench broker");
    write_synthetic_bench_levers(&repo);
    git(
        &repo,
        &[
            "add",
            ".swarm/bench/micro/bench",
            ".swarm/bench/micro/baseline.json",
            ".swarm/bench/micro/SKILL.md",
        ],
    );
    git(&repo, &["commit", "-q", "-m", "add micro benchmark lever"]);
    let _head1 = git(&repo, &["rev-parse", "HEAD"]);
    add_worker(&broker, "builder-1", RoleId::Builder, WorkspaceMode::Share);
    add_worker(
        &broker,
        "reviewer-1",
        RoleId::Reviewer,
        WorkspaceMode::Inherit,
    );
    add_worker(&broker, "qa-1", RoleId::Qa, WorkspaceMode::Inherit);
    add_worker(
        &broker,
        "spec-auth",
        RoleId::SpecAuthor,
        WorkspaceMode::Inherit,
    );

    let broker = Arc::new(broker);
    let app = build_mcp_router(Arc::clone(&broker));
    let coord = MemberName::coordinator();
    let qa_mem = MemberName::parse_any("qa-1").unwrap();
    let rev_mem = MemberName::parse_any("reviewer-1").unwrap();
    let bld_mem = MemberName::parse_any("builder-1").unwrap();
    let sa_mem = MemberName::parse_any("spec-auth").unwrap();

    broker
        .submit_pdd_spec(
            &sa_mem,
            "micro-spec".to_owned(),
            vec!["Bench gate invariant holds".to_owned()],
            vec!["tests/spec.rs".to_owned()],
            Some(ProofTier::Standard),
            Some("test -f src/built.rs".to_owned()),
            None,
        )
        .expect("submit spec");
    broker
        .approve_invariants_as_member(&rev_mem, "micro-spec")
        .expect("approve spec");
    broker
        .lock_pdd_spec(&coord, "micro-spec", None)
        .expect("lock spec");

    let bld_wt = broker.member_workspace_path(&bld_mem).unwrap();
    write_f(&bld_wt.join("src/built.rs"), "pub fn built() {}\n");
    git(&bld_wt, &["add", "src/built.rs"]);
    git(&bld_wt, &["commit", "-q", "-m", "builder feature commit"]);
    let qa_token = member_token(&broker, "qa-1");
    let rev_token = member_token(&broker, "reviewer-1");
    let b_token = member_token(&broker, "builder-1");

    let bld_chk = broker
        .run_checks(&qa_mem, None, true, Some(&bld_mem))
        .expect("check builder");
    assert_eq!(
        format!("{:?}", bld_chk.status),
        "Pass",
        "builder check failed: {bld_chk:#?}"
    );
    broker
        .record_qa_signoff(&rev_mem, Some(&bld_mem), true, "ok", "diff ok", vec![])
        .expect("signoff + merge builder");
    broker
        .run_checks(&qa_mem, None, true, None)
        .expect("full check");
    broker
        .run_spec_tests(&qa_mem, "micro-spec", None, None)
        .expect("spec tests");

    // Satisfy Step4 blast radius proof so ONLY Benchmark blocks `[done]`.
    let br = mcp_call(
        &app,
        &rev_token,
        "verify",
        json!({
            "action": "record_blast_radius",
            "whole_run": true,
            "summary": "step4 verified",
            "proofs": [{
                "surface": "bench-gate",
                "safety_fact": "Benchmark isolated temp state",
                "proof_step": 4,
                "command": "cargo test --lib benchmark",
                "exit_code": 0,
                "observed": "all green"
            }]
        }),
    )
    .await;
    assert_ne!(br["result"]["isError"], true, "{br}");

    // Without running benchmark yet: Benchmark is Pending and `[done]` blocks.
    let gate_pending = broker.evaluate_completion_gate(None).expect("gate pending");
    assert!(!gate_pending.passed);
    assert!(
        gate_pending
            .obligations
            .iter()
            .any(|o| { o.kind == ProofKind::Benchmark && o.status == ObligationStatus::Pending })
    );
    let done_err = broker
        .post_message_with_gate(&coord, Some("main"), "[done] shipping without bench", None)
        .expect_err("must block [done] when benchmark is Pending");
    assert!(
        done_err.to_string().contains("Benchmark")
            || done_err.to_string().contains("run_benchmark")
    );

    // Builder role MUST be refused from calling `run_benchmark`.
    let b_refused = mcp_call(
        &app,
        &b_token,
        "run_benchmark",
        json!({ "bench": "micro", "trials": 5 }),
    )
    .await;
    assert_eq!(b_refused["result"]["isError"], true, "{b_refused}");

    // Symlink escaping `.swarm/bench/` MUST be rejected cleanly.
    let escape_bench = escape_dir.path().join("escape-bench");
    make_exec(&escape_bench, "#!/usr/bin/env sh\necho escape\n");
    fs::create_dir_all(repo.join(".swarm/bench/bad-exec")).expect("mkdir bad-exec");
    std::os::unix::fs::symlink(&escape_bench, repo.join(".swarm/bench/bad-exec/bench"))
        .expect("symlink bad-exec");
    let bad_link = mcp_call(
        &app,
        &qa_token,
        "run_benchmark",
        json!({ "bench": "bad-exec", "trials": 5 }),
    )
    .await;
    assert_eq!(bad_link["result"]["isError"], true, "{bad_link}");
    fs::remove_dir_all(repo.join(".swarm/bench/bad-exec")).expect("clean bad-exec");

    // Fewer than 5 trials MUST NOT satisfy Benchmark gate (`Failed` status).
    let few = mcp_call(
        &app,
        &qa_token,
        "run_benchmark",
        json!({ "bench": "micro", "trials": 3 }),
    )
    .await;
    assert_eq!(few["result"]["isError"], false, "{few}");
    let few_body: Value =
        serde_json::from_str(few["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(few_body["trials"], 3);
    assert_eq!(few_body["passed"], false);
    let gate_few = broker.evaluate_completion_gate(None).expect("gate few");
    assert!(!gate_few.passed);
    assert!(
        gate_few
            .obligations
            .iter()
            .any(|o| { o.kind == ProofKind::Benchmark && o.status == ObligationStatus::Failed })
    );

    // Missing `explain` MUST fail gate (`passed == false`).
    let no_ex = mcp_call(
        &app,
        &qa_token,
        "run_benchmark",
        json!({ "bench": "micro", "trials": 5 }),
    )
    .await;
    assert_eq!(no_ex["result"]["isError"], false, "{no_ex}");
    let no_ex_body: Value =
        serde_json::from_str(no_ex["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(no_ex_body["passed"], false, "{no_ex_body}");

    // Update `micro` to emit complete `explain`, commit on HEAD, and keep git clean.
    write_bench_script(
        &repo,
        "micro",
        r#""errors":0,"metrics":[{"name":"latency_ms","unit":"ms","lower_is_better":true,"samples":[9.0,9.1,8.9,9.2,9.0]}],"explain":{"workload":"5 trials synthetic","dominant_limiter":"stdio JSON write","measurement_hygiene":"isolated state_dir outside repo, lingeringProcesses: 0"},"summary":"latency_ms=9.0ms"}"#,
    );
    git(&repo, &["add", ".swarm/bench/micro/bench"]);
    git(&repo, &["commit", "-q", "-m", "add explain to micro bench"]);
    broker
        .run_checks(&qa_mem, None, true, None)
        .expect("full check");
    broker
        .run_spec_tests(&qa_mem, "micro-spec", None, None)
        .expect("spec tests head2");
    let whole_signoff = mcp_call(
        &app,
        &rev_token,
        "verify",
        json!({
            "action": "record_signoff",
            "whole_run": true,
            "approved": true,
            "summary": "reviewed HEAD commit adding explain to micro bench"
        }),
    )
    .await;
    assert_ne!(whole_signoff["result"]["isError"], true, "{whole_signoff}");
    let br2 = mcp_call(
        &app,
        &rev_token,
        "verify",
        json!({
            "action": "record_blast_radius",
            "whole_run": true,
            "summary": "step4 verified",
            "proofs": [{
                "surface": "bench-gate",
                "safety_fact": "Benchmark isolated temp state",
                "proof_step": 4,
                "command": "cargo test --lib benchmark",
                "exit_code": 0,
                "observed": "all green"
            }]
        }),
    )
    .await;
    assert_ne!(br2["result"]["isError"], true, "{br2}");

    // Regressed metrics (9.0ms vs 5.0ms custom run_dir baseline => +80% > 15% limit) MUST fail gate.
    let reg_base_path = tmp.path().join("run-bench").join("regress-base.json");
    write_f(
        &reg_base_path,
        r#"{"max_regression_pct":15.0,"metrics":[{"name":"latency_ms","median":5.0,"unit":"ms"}]}"#,
    );
    let reg = mcp_call(
        &app,
        &qa_token,
        "run_benchmark",
        json!({
            "bench": "micro",
            "trials": 5,
            "baseline_path": reg_base_path.to_string_lossy()
        }),
    )
    .await;
    assert_eq!(reg["result"]["isError"], false, "{reg}");
    let reg_body: Value =
        serde_json::from_str(reg["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(reg_body["regressed"], true, "{reg_body}");
    assert_eq!(reg_body["passed"], false, "{reg_body}");

    // Clean 5-trial pass on HEAD satisfies Benchmark gate and unblocks `[done]`.
    let pass = mcp_call(
        &app,
        &qa_token,
        "run_benchmark",
        json!({ "bench": "micro", "trials": 5 }),
    )
    .await;
    assert_eq!(pass["result"]["isError"], false, "{pass}");
    let pass_body: Value =
        serde_json::from_str(pass["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(pass_body["passed"], true, "{pass_body}");
    assert_eq!(pass_body["trials"], 5);
    assert_eq!(pass_body["errors"], 0);
    assert_eq!(pass_body["regressed"], false);

    // `/board` projects `benchmarks` + `verification.benchmarks` + `proofs`.
    let board = req_json(
        &app,
        Request::get("/board")
            .header(header::AUTHORIZATION, format!("Bearer {coord_token}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(board["benchmarks"].as_array().unwrap().len(), 4);
    assert_eq!(
        board["verification"]["benchmarks"]
            .as_array()
            .unwrap()
            .len(),
        4
    );

    let done_ok = broker
        .post_message_with_gate(&coord, Some("main"), "[done] bench verified on HEAD", None)
        .expect("passing benchmark + signoff must unblock [done]");
    assert!(done_ok.signals.is_done());

    // Advancing HEAD marks Benchmark Stale until re-run on new HEAD.
    write_f(&repo.join("src/lib.rs"), "pub fn answer() -> u32 { 43 }\n");
    git(&repo, &["add", "src/lib.rs"]);
    git(&repo, &["commit", "-q", "-m", "advance head"]);
    let head2 = git(&repo, &["rev-parse", "HEAD"]);
    broker
        .run_checks(&qa_mem, None, true, None)
        .expect("check head2");
    let gate_stale = broker.evaluate_completion_gate(None).expect("gate stale");
    assert!(!gate_stale.passed);
    assert!(
        gate_stale
            .obligations
            .iter()
            .any(|o| { o.kind == ProofKind::Benchmark && o.status == ObligationStatus::Stale })
    );

    let rerun = mcp_call(
        &app,
        &qa_token,
        "run_benchmark",
        json!({ "bench": "micro", "trials": 5 }),
    )
    .await;
    let rerun_body: Value =
        serde_json::from_str(rerun["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(rerun_body["passed"], true);
    assert_eq!(rerun_body["head_sha"], head2);
}

#[test]
fn m3_packs_four_verifiers_and_hub_ui_benchmark_panel_vm() {
    assert!(
        RoleId::parse("benchmarker").is_none(),
        "must NOT add a 5th benchmarker role"
    );
    assert!(PacksLoader::verify_embedded_packs_available());
    let tmp_packs = TempDir::new().expect("tmp packs");
    let loader = PacksLoader::new(tmp_packs.path().join("nonexistent-packs"));
    let qa_principles = loader.load_principles_for_role(
        tmp_packs.path(),
        RoleId::Qa,
        WorkflowMode::Standard,
        ProofTier::Standard,
    );
    assert!(
        qa_principles
            .iter()
            .any(|p| p.contains("Explain the Number")),
        "Qa must embed explain-the-number principle"
    );
    let qa_md = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("packs/roles/qa.md"))
        .expect("read qa.md");
    let coord_md = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("packs/roles/coordinator.md"),
    )
    .expect("read coordinator.md");
    assert!(qa_md.contains("run_benchmark") && qa_md.contains("explain-the-number"));
    assert!(coord_md.contains("run_benchmark"));

    // Verify 06c_verification_panel.js + 04c_verification.css INV-A7 compliance and VM rendering.
    let ui_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui/hub");
    for rel in ["js/06c_verification_panel.js", "css/04c_verification.css"] {
        let raw = fs::read_to_string(ui_root.join(rel)).expect("read ui file");
        for forbidden in ["http://", "https://", "@import", "cdn."] {
            assert!(
                !raw.contains(forbidden),
                "INV-A7 violation in {rel}: found {forbidden}"
            );
        }
    }

    let tmp = TempDir::new().expect("tmp");
    let board_path = tmp.path().join("board.json");
    let board_json = json!({
        "head_sha": "deadbeef12345678",
        "proof_tier": "standard",
        "obligations": [{
            "kind": "benchmark",
            "status": "pass",
            "required_by": "changed(.swarm/bench/**)",
            "assigned_role": "qa",
            "detail": "1 benchmark passed"
        }],
        "benchmarks": [
            {
                "bench_name": "hotpaths",
                "head_sha": "deadbeef12345678",
                "passed": true,
                "teardown_clean": true,
                "git_clean": true,
                "leaked_processes": 0,
                "trials": 7,
                "errors": 0,
                "regressed": false,
                "evidence_dir": "/tmp/ev/hotpaths",
                "metrics": [{
                    "name": "impact_scan_release",
                    "unit": "ms",
                    "lower_is_better": true,
                    "trials": 7,
                    "median": 11.036,
                    "min": 9.952,
                    "max": 11.727,
                    "p95": 11.727,
                    "cv_pct": 6.589,
                    "errors": 0,
                    "baseline_median": 146.91,
                    "delta_pct": -92.488,
                    "regressed": false
                }],
                "explain": {
                    "workload": "7 trials with <script>alert(1)</script> safely escaped",
                    "dominant_limiter": "OS binary startup",
                    "measurement_hygiene": "isolated state_dir, lingeringProcesses: 0"
                },
                "runner": "qa-1"
            }
        ]
    });
    fs::write(&board_path, serde_json::to_string(&board_json).unwrap()).unwrap();

    let vm_js = "const fs=require('fs'),vm=require('vm'),el=()=>({classList:{toggle(){},add(){},remove(){},contains(){return false}},addEventListener(){},setAttribute(){},getAttribute(){return 'dark'},dataset:{}});global.window={};global.localStorage={getItem(){return null},setItem(){}};global.document={documentElement:el(),getElementById:el,querySelector:el,querySelectorAll:()=>[],addEventListener(){}};for(const p of process.argv.slice(1,4))vm.runInThisContext(fs.readFileSync(p,'utf8'),{filename:p});process.stdout.write(renderVerificationSection(JSON.parse(fs.readFileSync(process.argv[4],'utf8'))));";
    let js_dir = ui_root.join("js");
    let out = Command::new("node")
        .args(["-e", vm_js])
        .arg(js_dir.join("01_state_utils.js"))
        .arg(js_dir.join("01c_ux_glossary.js"))
        .arg(js_dir.join("06c_verification_panel.js"))
        .arg(&board_path)
        .output()
        .expect("run node");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "node VM failed: {stderr}");
    let html = String::from_utf8_lossy(&out.stdout);
    assert!(
        html.contains("vf-bench-card"),
        "missing .vf-bench-card: {html}"
    );
    assert!(html.contains("Performance Benchmarks"), "{html}");
    assert!(html.contains("impact_scan_release"), "{html}");
    assert!(
        html.contains("-92.49%") || html.contains("-92.5%"),
        "{html}"
    );
    assert!(
        html.contains("&lt;script&gt;alert(1)&lt;/script&gt;")
            && !html.contains("<script>alert(1)</script>"),
        "must HTML-escape Explain-the-Number fields: {html}"
    );
}

#[tokio::test]
async fn m4_advisor_cross_run_lever_discovery_and_benchmark_required_launch() {
    let tmp = TempDir::new().expect("tempdir");
    let hub_home = crate::with_saved_models(tmp.path().join("hub-home"));
    let repo_dir = tmp.path().join("repo-levers");
    init_repo(&repo_dir);

    write_f(
        &repo_dir.join(".swarm/verify/demo-pack/SKILL.md"),
        "---\nname: demo-pack\ndescription: End-to-end HTTP smoke suite for demo service.\n---\n",
    );
    make_exec(
        &repo_dir.join(".swarm/verify/demo-pack/ctl"),
        "#!/usr/bin/env sh\nexit 0\n",
    );
    write_f(
        &repo_dir.join(".swarm/verify/demo-pack/features/01-auth.md"),
        "# 01 Auth Feature\n",
    );
    write_f(
        &repo_dir.join(".swarm/formal/SKILL.md"),
        "---\nname: formal-demo\ndescription: TLA+ gate model.\n---\nSync commit: deadbeef1234\n\n## Invariants\n- **BenchmarkTriggerEnforced**: Benchmark triggers only on change or opt-in.\n",
    );
    write_f(
        &repo_dir.join(".swarm/formal/Model.tla"),
        "---- MODULE Model ----\n====\n",
    );
    write_f(
        &repo_dir.join(".swarm/formal/Model.cfg"),
        "SPECIFICATION Spec\n",
    );
    write_f(
        &repo_dir.join(".swarm/bench/micro/SKILL.md"),
        "---\nname: micro\ndescription: Release-mode microbenchmark lever.\n---\n",
    );
    make_exec(
        &repo_dir.join(".swarm/bench/micro/bench"),
        "#!/usr/bin/env sh\nexit 0\n",
    );

    let executor = Arc::new(CaptureAdvisorExecutor::default());
    let hub = Arc::new(SwarmHub::open(hub_home, Arc::clone(&executor)).expect("open SwarmHub"));
    let repo = hub.register_repo(&repo_dir).expect("register repo");

    // Trigger an Advisor turn and verify auto-discovered levers appear in system_prompt.
    hub.send_advisor_message(&repo.id, "Plan a performance tweak")
        .expect("send advisor msg");
    let mut prompt = None;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let guard = executor.requests.lock().expect("lock");
        if let Some(first) = guard.first() {
            prompt = Some(first.system_prompt.clone());
            break;
        }
    }
    let sys_prompt = prompt.expect("advisor turn request must be captured");
    assert!(sys_prompt.contains("demo-pack"), "{sys_prompt}");
    assert!(sys_prompt.contains("01-auth.md"), "{sys_prompt}");
    assert!(sys_prompt.contains("deadbeef1234"), "{sys_prompt}");
    assert!(
        sys_prompt.contains("BenchmarkTriggerEnforced"),
        "{sys_prompt}"
    );
    assert!(sys_prompt.contains("micro"), "{sys_prompt}");

    // Propose a brief via Advisor MCP `/advisor-mcp/{repo_id}` with `benchmark_required: true`.
    let app = build_hub_router(Arc::clone(&hub));
    let adv_token = hub.advisor_token(&repo.id).expect("advisor token");
    let prop = mcp_call_at(
        &app,
        &format!("/advisor-mcp/{}", repo.id),
        &adv_token,
        "propose_swarm_brief",
        json!({
            "title": "Perf Opt Brief",
            "goal": "Optimize scan and run micro benchmark lever.",
            "locked_decisions": ["Keep output bit-for-bit identical"],
            "proof_tier": "standard",
            "workflow_mode": "standard",
            "benchmark_required": true
        }),
    )
    .await;
    assert_eq!(prop["result"]["isError"], false, "{prop}");
    let prop_text: Value =
        serde_json::from_str(prop["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let brief_id = prop_text["brief_id"].as_str().unwrap().to_owned();
    assert_eq!(prop_text["benchmark_required"], true, "{prop_text}");

    // Wait briefly for the spawned advisor turn cleanup if advisor_busy is settling.
    let mut launched = None;
    for _ in 0..20 {
        if let Ok(run) = hub.launch_brief(&repo.id, &brief_id, None, None, None) {
            launched = Some(run);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let _run = launched.expect("launch_brief must succeed");
    let active = hub.active_swarm(&repo.id).expect("active swarm present");
    assert!(
        active
            .broker
            .get_benchmark_required()
            .expect("read benchmark_required"),
        "launched campaign broker must inherit brief benchmark_required=true"
    );
    let _ = hub.stop_active_swarm(&repo.id);

    // Mid-run `add_ticket_to_running_batch` also propagates `benchmark_required: true`.
    let repo_append_dir = tmp.path().join("repo-batch-append");
    init_repo(&repo_append_dir);
    let repo_append = hub
        .register_repo(&repo_append_dir)
        .expect("register repo_append");
    let base_brief = hub
        .create_brief_proposal(
            &repo_append.id,
            "Base Non-Bench Brief",
            "Implement helper without initial bench flag.",
            &[],
            ProofTier::Standard,
        )
        .expect("create base brief");
    let appended_brief = hub
        .create_brief_proposal(
            &repo_append.id,
            "Appended Bench Brief",
            "Add hotpath bench requirement mid-run.",
            &[],
            ProofTier::Standard,
        )
        .expect("create appended brief");
    hub.set_brief_benchmark_required(&repo_append.id, &appended_brief.id, true)
        .expect("enable benchmark_required on appended brief");
    let base_run = hub
        .launch_brief(&repo_append.id, &base_brief.id, None, None, None)
        .expect("launch base brief");
    assert!(
        !hub.active_swarm(&repo_append.id)
            .expect("active base swarm")
            .broker
            .get_benchmark_required()
            .expect("read initial benchmark_required"),
        "base brief starts with benchmark_required=false"
    );
    hub.add_ticket_to_running_batch(&repo_append.id, &base_run.run_id, &appended_brief.id, None)
        .expect("append brief to running batch");
    assert!(
        hub.active_swarm(&repo_append.id)
            .expect("active batch after append")
            .broker
            .get_benchmark_required()
            .expect("read updated benchmark_required"),
        "appending benchmark_required=true brief mid-run must enable benchmark_required on live broker"
    );
    let _ = hub.stop_active_swarm(&repo_append.id);
}

#[test]
fn m4_parallel_impact_scan_matches_sequential_bit_for_bit() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cfg = ProjectConfig::default();
    let targets = vec![
        "src/core/verification/mod.rs".to_owned(),
        "src/adapters/broker_gates.rs".to_owned(),
        "/board".to_owned(),
        "evaluate_completion_gate".to_owned(),
    ];

    let excludes: Vec<String> = cfg
        .ratchet
        .exclude_dirs
        .iter()
        .map(|s| s.trim().replace('\\', "/").trim_matches('/').to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    let exts = [
        ".rs", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".py", ".go", ".swift", ".html",
        ".htm", ".toml", ".json",
    ];
    let mut files = Vec::new();
    for entry in ignore::WalkBuilder::new(repo_root)
        .hidden(false)
        .git_ignore(true)
        .git_global(false)
        .filter_entry(move |e| {
            let Ok(rel) = e.path().strip_prefix(repo_root) else {
                return true;
            };
            if rel.as_os_str().is_empty() {
                return true;
            }
            let norm = rel.to_string_lossy().replace('\\', "/");
            if norm == ".git" || norm.starts_with(".git/") {
                return false;
            }
            !excludes
                .iter()
                .any(|ex| norm == *ex || norm.starts_with(&format!("{ex}/")))
        })
        .build()
        .flatten()
    {
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(repo_root) else {
            continue;
        };
        let norm = rel.to_string_lossy().replace('\\', "/");
        if !exts.iter().any(|ext| norm.ends_with(ext)) {
            continue;
        }
        if entry.metadata().is_ok_and(|m| m.len() <= 2 * 1024 * 1024)
            && let Ok(body) = fs::read_to_string(entry.path())
        {
            files.push(SourceFile {
                path: norm,
                content: body,
            });
        }
    }
    let expected = scan_impact(&files, &cfg.boundaries, &targets, None);
    let actual_1 = run_impact_scan(repo_root, &cfg, &targets, None);
    let actual_2 = run_impact_scan(repo_root, &cfg, &targets, None);

    let expected_json = serde_json::to_string(&expected).expect("serialize expected");
    let actual_1_json = serde_json::to_string(&actual_1).expect("serialize actual_1");
    let actual_2_json = serde_json::to_string(&actual_2).expect("serialize actual_2");
    assert_eq!(actual_1_json, expected_json);
    assert_eq!(actual_2_json, expected_json);
    assert_ne!(actual_1.hits.len(), 0);
}

#[tokio::test]
async fn m4_git_gate_cache_and_board_snapshot_freshness() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo-fresh");
    let head1 = init_repo(&repo);
    write_f(&repo.join("keep.txt"), "keep\n");
    git(&repo, &["add", "keep.txt"]);
    git(&repo, &["commit", "-q", "-m", "add keep"]);
    let head2 = git(&repo, &["rev-parse", "HEAD"]);

    let (broker, coord_token) = SwarmBroker::open_in_memory_with_models_config(
        repo.clone(),
        tmp.path().join("run-fresh"),
        ModelsConfig::default(),
    )
    .expect("open broker");
    add_worker(&broker, "builder-1", RoleId::Builder, WorkspaceMode::Share);
    let broker = Arc::new(broker);
    let app = build_mcp_router(Arc::clone(&broker));

    let members = broker.list_members().expect("members");
    let wt_path = PathBuf::from(
        &members
            .iter()
            .find(|m| m.name.as_str() == "builder-1")
            .expect("builder-1")
            .workspace_path,
    );

    let get_board = || async {
        req_json(
            &app,
            Request::get("/board")
                .header(header::AUTHORIZATION, format!("Bearer {coord_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
    };

    // Warm GitGateCache repeatedly on head2.
    let b0 = get_board().await;
    let b1 = get_board().await;
    assert_eq!(b0["head_sha"], head2);
    assert_eq!(b1["head_sha"], head2);
    assert_ne!(head1, head2);

    // 1. Advance HEAD with a new commit: GET /board and evaluate_completion_gate_with_head reflect immediately.
    write_f(&repo.join("src/new_file.rs"), "pub fn v2() {}\n");
    git(&repo, &["add", "src/new_file.rs"]);
    git(&repo, &["commit", "-q", "-m", "advance head3"]);
    let head3 = git(&repo, &["rev-parse", "HEAD"]);
    let b_after_commit = get_board().await;
    assert_eq!(b_after_commit["head_sha"], head3);
    assert_eq!(
        broker
            .evaluate_completion_gate_with_head(None)
            .unwrap()
            .0
            .as_deref(),
        Some(head3.as_str())
    );

    // 2. Commit on builder-1's worktree: completion_gate blocks on unmerged builder, then clears after merge.
    write_f(&wt_path.join("builder_work.rs"), "pub fn b() {}\n");
    git(&wt_path, &["add", "builder_work.rs"]);
    git(&wt_path, &["commit", "-q", "-m", "builder-1 work"]);
    let b_tip = git(&wt_path, &["rev-parse", "HEAD"]);
    let b_after_wt = get_board().await;
    let unmerged_blocker = b_after_wt["completion_gate"]["blockers"]
        .as_array()
        .unwrap()
        .iter()
        .any(|bl| bl["detail"].as_str().unwrap_or("").contains("builder-1"));
    assert!(
        unmerged_blocker,
        "builder-1 commit must appear in completion_gate blockers immediately: {b_after_wt}"
    );

    // Merge builder-1's branch into HEAD -> unmerged builder blocker clears immediately on next /board call.
    git(
        &repo,
        &["merge", "--no-ff", "--quiet", "-m", "merge b1", &b_tip],
    );
    let head4 = git(&repo, &["rev-parse", "HEAD"]);
    let b_after_merge = get_board().await;
    assert_eq!(b_after_merge["head_sha"], head4);
    let still_unmerged = b_after_merge["completion_gate"]["blockers"]
        .as_array()
        .unwrap()
        .iter()
        .any(|bl| {
            let d = bl["detail"].as_str().unwrap_or("");
            d.contains("builder-1") && d.contains("unmerged")
        });
    assert!(
        !still_unmerged,
        "builder-1 unmerged blocker must clear after merge: {b_after_merge}"
    );

    // 3. Verify `changed_files_count` / noop gate invalidation via fresh repo with base_sha == HEAD:
    // unstaged edit, staged `git mv` rename, and untracked file right after rename.
    write_f(&repo.join("src/lib.rs"), "pub fn answer() -> u32 { 99 }\n");
    git(&repo, &["mv", "keep.txt", "kept_renamed.txt"]);
    write_f(&repo.join("zz_untracked.rs"), "pub fn u() {}\n");
    let probe = swarm_runner::adapters::git::probe_repo_status(&repo).expect("probe after rename");
    assert_eq!(probe.head_sha.as_deref(), Some(head4.as_str()));
    assert!(
        probe.working_tree_files.iter().any(|p| p == "src/lib.rs")
            && probe
                .working_tree_files
                .iter()
                .any(|p| p == "kept_renamed.txt")
            && probe
                .working_tree_files
                .iter()
                .any(|p| p == "zz_untracked.rs"),
        "probe_repo_status must report edit + rename target + post-rename untracked file: {:?}",
        probe.working_tree_files
    );

    // Also test a clean noop broker becoming non-noop immediately when `.swarm/bench/m.txt` or source file is modified.
    let clean_repo = tmp.path().join("repo-noop-wt");
    init_repo(&clean_repo);
    let (noop_broker, noop_tok) = SwarmBroker::open_in_memory_with_models_config(
        clean_repo.clone(),
        tmp.path().join("run-noop"),
        ModelsConfig::default(),
    )
    .expect("open noop broker");
    let noop_app = build_mcp_router(Arc::new(noop_broker));
    let b_noop_1 = req_json(
        &noop_app,
        Request::get("/board")
            .header(header::AUTHORIZATION, format!("Bearer {noop_tok}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(b_noop_1["completion_gate"]["passed"], true);
    write_f(
        &clean_repo.join("src/lib.rs"),
        "pub fn answer() -> u32 { 77 }\n",
    );
    let b_noop_2 = req_json(
        &noop_app,
        Request::get("/board")
            .header(header::AUTHORIZATION, format!("Bearer {noop_tok}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(
        b_noop_2["completion_gate"]["passed"], false,
        "unstaged edit must invalidate noop pass immediately on /board: {b_noop_2}"
    );
}
