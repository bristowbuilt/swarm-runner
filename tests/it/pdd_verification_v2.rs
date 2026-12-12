//! End-to-end integration tests for Verification v2 unified ledger, orthogonal obligations,
//! universal HEAD-freshness, `verify` MCP tool + legacy `pdd` shims, backward-compatible JSON
//! deserialization, and Hub UI rendering.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "integration tests assert adversarial failure and pass paths explicitly"
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

use swarm_runner::adapters::broker::{AddWorkerParams, SwarmBroker};
use swarm_runner::adapters::mcp::build_mcp_router;
use swarm_runner::core::check_mode::CheckMode;
use swarm_runner::core::completion::{
    BuilderTip, CompletionGateContext, ObligationStatus, ProofDetail, ProofKind, ProofRecord,
    SafetyProof, TicketGateStatus, VerificationLedger, compute_obligations, evaluate_obligations,
};
use swarm_runner::core::formal::FormalCheckRun;
use swarm_runner::core::pdd::{InvariantSignOff, PddSpec, SignOffMode};
use swarm_runner::core::providers::ModelsConfig;
use swarm_runner::core::types::{MemberName, ProofTier, RoleId, WorkflowMode, WorkspaceMode};
use swarm_runner::core::verify_pack::VerificationPackRun;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=v2", "-c", "user.email=v2@test.local"])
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

fn init_repo(dir: &Path) -> String {
    write_f(&dir.join("README.md"), "# v2 demo\n");
    git(dir, &["init", "-q"]);
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", "init"]);
    git(dir, &["rev-parse", "HEAD"])
}

fn open_broker(repo: &Path, run_dir: &Path) -> SwarmBroker {
    let mut models = ModelsConfig::default();
    models.council.enabled = false;
    SwarmBroker::open_in_memory_with_models_config(
        repo.to_path_buf(),
        run_dir.to_path_buf(),
        models,
    )
    .expect("open broker")
    .0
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
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": tool, "arguments": args }
    });
    let req = Request::post("/mcp")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("request");
    req_json(app, req).await
}

async fn mcp_tools_list(app: &Router, token: &str) -> Vec<Value> {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} });
    let req = Request::post("/mcp")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("request");
    req_json(app, req).await["result"]["tools"]
        .as_array()
        .expect("tools array")
        .clone()
}

fn member(name: &str) -> MemberName {
    MemberName::parse_any(name).expect("member name")
}

fn locked_spec(id: &str, tier: ProofTier) -> PddSpec {
    let mut spec = PddSpec::new(
        id.to_owned(),
        tier,
        member("spec-author"),
        vec!["Invariant holds".to_owned()],
        vec!["tests/spec.rs".to_owned()],
    );
    spec.record_sign_off(InvariantSignOff {
        mode: SignOffMode::Autonomous,
        approver: "reviewer".to_owned(),
        approved_at_utc: "2026-12-09T00:00:00Z".to_owned(),
    })
    .expect("signoff");
    spec.lock("base0001".to_owned()).expect("lock");
    spec
}

fn step4_proof(exit_code: i32) -> SafetyProof {
    SafetyProof {
        surface: "completion-gate".to_owned(),
        safety_fact: "enforces Step-4 proof on HEAD".to_owned(),
        proof_step: 4,
        command: "cargo test --test it pdd_verification_v2".to_owned(),
        exit_code,
        observed: "all verification v2 checks passed".to_owned(),
    }
}

fn step4_json(exit_code: i32) -> Value {
    json!({
        "surface": "completion-gate",
        "safety_fact": "enforces Step-4 proof on HEAD",
        "proof_step": 4,
        "command": "cargo test --test it pdd_verification_v2",
        "exit_code": exit_code,
        "observed": "all verification v2 checks passed"
    })
}

fn full_check_rec(head: &str, passed: bool) -> ProofRecord {
    ProofRecord {
        kind: ProofKind::FullCheck,
        commit_sha: Some(head.to_owned()),
        runner: member("qa"),
        runner_role: RoleId::Qa,
        passed,
        summary: if passed { "full pass" } else { "full fail" }.to_owned(),
        recorded_at_utc: "2026-12-09T00:00:00Z".to_owned(),
        detail: ProofDetail::FullCheck {
            mode: CheckMode::Full,
            clean_commit: true,
            on_repo_root: true,
        },
    }
}

fn spec_test_rec(spec_id: &str, head: &str, passed: bool) -> ProofRecord {
    ProofRecord {
        kind: ProofKind::SpecTests,
        commit_sha: Some(head.to_owned()),
        runner: member("qa"),
        runner_role: RoleId::Qa,
        passed,
        summary: format!("{spec_id} spec tests"),
        recorded_at_utc: "2026-12-09T00:00:00Z".to_owned(),
        detail: ProofDetail::SpecTests {
            spec_id: spec_id.to_owned(),
            target_member: None,
            command: Some("cargo test".to_owned()),
        },
    }
}

fn blast_rec(head: &str, exit_code: i32) -> ProofRecord {
    ProofRecord {
        kind: ProofKind::BlastRadius,
        commit_sha: Some(head.to_owned()),
        runner: member("reviewer"),
        runner_role: RoleId::Reviewer,
        passed: exit_code == 0,
        summary: "blast radius".to_owned(),
        recorded_at_utc: "2026-12-09T00:00:00Z".to_owned(),
        detail: ProofDetail::BlastRadius {
            proofs: vec![step4_proof(exit_code)],
        },
    }
}

fn mutation_rec(spec_id: &str, head: &str, kill_rate_pct: u8) -> ProofRecord {
    ProofRecord {
        kind: ProofKind::MutationCheck,
        commit_sha: Some(head.to_owned()),
        runner: member("qa"),
        runner_role: RoleId::Qa,
        passed: kill_rate_pct >= 90,
        summary: format!("{kill_rate_pct}%"),
        recorded_at_utc: "2026-12-09T00:00:00Z".to_owned(),
        detail: ProofDetail::MutationCheck {
            spec_id: spec_id.to_owned(),
            kill_rate_pct,
        },
    }
}

fn visual_rec(head: &str, passed: bool) -> ProofRecord {
    ProofRecord {
        kind: ProofKind::VisualQa,
        commit_sha: Some(head.to_owned()),
        runner: member("critic"),
        runner_role: RoleId::VisualCritic,
        passed,
        summary: if passed { "visual ok" } else { "visual fail" }.to_owned(),
        recorded_at_utc: "2026-12-09T00:00:00Z".to_owned(),
        detail: ProofDetail::VisualQa {
            screenshots: vec!["qa/desktop-dark.png".to_owned()],
        },
    }
}

fn pack_rec(head: &str, passed: bool) -> ProofRecord {
    ProofRecord {
        kind: ProofKind::VerificationPack,
        commit_sha: Some(head.to_owned()),
        runner: member("qa"),
        runner_role: RoleId::Qa,
        passed,
        summary: "demo-pack".to_owned(),
        recorded_at_utc: "2026-12-09T00:00:00Z".to_owned(),
        detail: ProofDetail::VerificationPack {
            run: VerificationPackRun {
                pack_name: "demo-pack".to_owned(),
                target: "all".to_owned(),
                head_sha: Some(head.to_owned()),
                passed,
                doctor_passed: passed,
                teardown_clean: true,
                git_clean: true,
                leaked_processes: 0,
                evidence_dir: "/tmp/ev".to_owned(),
                features: Vec::new(),
                summary: "pack".to_owned(),
                recorded_at_utc: "2026-12-09T00:00:00Z".to_owned(),
                runner: Some("qa".to_owned()),
            },
        },
    }
}

fn formal_run(head: &str, errors: u32, falsified: bool) -> FormalCheckRun {
    FormalCheckRun {
        spec_path: ".swarm/formal/Gate.tla".to_owned(),
        cfg_path: ".swarm/formal/Gate.cfg".to_owned(),
        view_path: None,
        sync_commit_sha: Some(head.to_owned()),
        head_sha: Some(head.to_owned()),
        distinct_states: 12,
        states_generated: 24,
        arrow_count: 4,
        errors,
        falsified,
        falsification_detail: falsified.then(|| "Invariant Safety is violated.".to_owned()),
        chart_mmd_path: Some("/tmp/formal/chart.mmd".to_owned()),
        report_path: Some("/tmp/formal/report.md".to_owned()),
        chart_mmd: Some("stateDiagram-v2\n    state \"ReadyState\" as s0\n    state \"DoneState\" as s1\n    s0 --> s1 : Advance\n".to_owned()),
        report_md: Some("# Formal Report\n\nAll 12 states verified.\n".to_owned()),
        recorded_at_utc: "2026-12-09T00:00:00Z".to_owned(),
        runner: Some("formal-verifier".to_owned()),
    }
}

fn formal_rec(head: &str, errors: u32, falsified: bool) -> ProofRecord {
    let run = formal_run(head, errors, falsified);
    ProofRecord {
        kind: ProofKind::FormalModel,
        commit_sha: Some(head.to_owned()),
        runner: member("formal-verifier"),
        runner_role: RoleId::FormalVerifier,
        passed: run.is_passing(),
        summary: "formal check".to_owned(),
        recorded_at_utc: "2026-12-09T00:00:00Z".to_owned(),
        detail: ProofDetail::FormalModel { run },
    }
}

fn signoff_rec(
    verifier: &str,
    role: RoleId,
    builder: Option<&str>,
    head: &str,
    approved: bool,
) -> ProofRecord {
    ProofRecord {
        kind: ProofKind::ReviewSignOff,
        commit_sha: Some(head.to_owned()),
        runner: member(verifier),
        runner_role: role,
        passed: approved,
        summary: if approved { "approved" } else { "rejected" }.to_owned(),
        recorded_at_utc: "2026-12-09T00:00:00Z".to_owned(),
        detail: ProofDetail::ReviewSignOff {
            builder: builder.map(member),
            ticket: None,
            evidence: "checked".to_owned(),
            checks_run: vec!["cargo test".to_owned()],
        },
    }
}

fn setup_single_ticket_run(
    repo: &Path,
    run_dir: &Path,
    tier: ProofTier,
) -> (Arc<SwarmBroker>, Router, String) {
    let broker = open_broker(repo, run_dir);
    broker
        .set_workflow_mode(WorkflowMode::Standard)
        .expect("mode");
    broker.set_proof_tier(tier).expect("tier");
    for (name, role, ws) in [
        ("spec-auth", RoleId::SpecAuthor, WorkspaceMode::Inherit),
        ("rev-1", RoleId::Reviewer, WorkspaceMode::Inherit),
        ("builder-1", RoleId::Builder, WorkspaceMode::Share),
        ("qa-1", RoleId::Qa, WorkspaceMode::Inherit),
    ] {
        add_worker(&broker, name, role, ws);
    }

    let sa = member("spec-auth");
    let rev = member("rev-1");
    let bld = member("builder-1");
    let qa = member("qa-1");

    broker
        .submit_pdd_spec(
            &sa,
            "v2-spec".to_owned(),
            vec!["Verification v2 law holds".to_owned()],
            vec!["tests/spec.rs".to_owned()],
            Some(tier),
            Some("test -f built.txt".to_owned()),
            None,
        )
        .expect("submit spec");
    broker
        .approve_invariants_as_member(&rev, "v2-spec")
        .expect("approve spec");
    broker
        .lock_pdd_spec(&MemberName::coordinator(), "v2-spec", None)
        .expect("lock spec");

    let wt = broker.member_workspace_path(&bld).expect("builder wt");
    write_f(&wt.join("built.txt"), "ok\n");
    git(&wt, &["add", "built.txt"]);
    git(&wt, &["commit", "-q", "-m", "implement built.txt"]);

    broker
        .record_qa_signoff(&rev, Some(&bld), true, "builder tip ok", "diff ok", vec![])
        .expect("signoff + merge");
    assert!(repo.join("built.txt").is_file(), "builder work merged");
    broker
        .run_checks(&qa, None, true, None)
        .expect("full check");
    broker
        .run_spec_tests(&qa, "v2-spec", None, None)
        .expect("run_spec_tests");

    let head = broker.current_head_sha().expect("head sha");
    let broker = Arc::new(broker);
    let app = build_mcp_router(Arc::clone(&broker));
    (broker, app, head)
}

// =========================================================================
// 1. Single-ticket Standard & Formal Step-4 Blast-Radius Enforcement
// =========================================================================

#[tokio::test]
async fn single_ticket_standard_and_formal_block_without_step4_and_pass_via_verify_tool() {
    // Subcase A: Single-ticket Standard run blocks with `safety_proof_required`, then passes
    // once `verify{action:"record_blast_radius"}` records a Step-4 proof on HEAD.
    let tmp = TempDir::new().expect("tempdir");
    let repo_std = tmp.path().join("repo-std");
    init_repo(&repo_std);
    let (broker_std, app_std, _head_std) =
        setup_single_ticket_run(&repo_std, &tmp.path().join("run-std"), ProofTier::Standard);

    let coord = MemberName::coordinator();
    let rev_tok = member_token(&broker_std, "rev-1");
    let bld_tok = member_token(&broker_std, "builder-1");

    let blocked = broker_std
        .post_message_with_gate(&coord, Some("main"), "[done] missing step4", None)
        .expect_err("single-ticket Standard run must block without Step-4 proof");
    assert!(
        blocked.to_string().contains("safety_proof_required"),
        "expected safety_proof_required, got: {blocked}"
    );

    // Builder cannot record blast-radius proof.
    let bld_deny = mcp_call(
        &app_std,
        &bld_tok,
        "verify",
        json!({
            "action": "record_blast_radius",
            "proofs": [step4_json(0)]
        }),
    )
    .await;
    assert_eq!(bld_deny["result"]["isError"], true, "{bld_deny}");

    // Reviewer records Step-4 proof via `verify{action:"record_blast_radius"}`.
    let rec = mcp_call(
        &app_std,
        &rev_tok,
        "verify",
        json!({
            "action": "record_blast_radius",
            "whole_run": true,
            "summary": "step-4 verified",
            "proofs": [step4_json(0)]
        }),
    )
    .await;
    assert_eq!(rec["result"]["isError"], false, "{rec}");

    let done_std = broker_std
        .post_message_with_gate(&coord, Some("main"), "[done] standard verified", None)
        .expect("single-ticket Standard run must pass once Step-4 proof is recorded");
    assert!(done_std.signals.is_done());

    // Subcase B: Single-ticket Formal run with FormalModel already passing STILL blocks on
    // `safety_proof_required`, then passes via `verify{action:"record_signoff", safety_proofs:[...]}`.
    let repo_formal = tmp.path().join("repo-formal");
    init_repo(&repo_formal);
    let (broker_f, app_f, head_f) = setup_single_ticket_run(
        &repo_formal,
        &tmp.path().join("run-formal"),
        ProofTier::Formal,
    );
    broker_f
        .record_formal_check_run(formal_run(&head_f, 0, true))
        .expect("record formal run");

    let blocked_f = broker_f
        .post_message_with_gate(&coord, Some("main"), "[done] formal missing step4", None)
        .expect_err("single-ticket Formal run must block without Step-4 proof");
    assert!(
        blocked_f.to_string().contains("safety_proof_required"),
        "expected safety_proof_required on Formal run, got: {blocked_f}"
    );

    let rev_f_tok = member_token(&broker_f, "rev-1");
    let sign = mcp_call(
        &app_f,
        &rev_f_tok,
        "verify",
        json!({
            "action": "record_signoff",
            "whole_run": true,
            "approved": true,
            "summary": "formal + blast radius verified",
            "safety_proofs": [step4_json(0)]
        }),
    )
    .await;
    assert_eq!(sign["result"]["isError"], false, "{sign}");

    let done_f = broker_f
        .post_message_with_gate(&coord, Some("main"), "[done] formal verified", None)
        .expect("single-ticket Formal run must pass once Step-4 proof is recorded via signoff");
    assert!(done_f.signals.is_done());
}

// =========================================================================
// 2. Universal HEAD-Freshness: Stale on Commit Advance & Failed on Same-HEAD Failure/Rejection
// =========================================================================

#[test]
fn universal_head_freshness_marks_stale_on_advance_and_failed_on_same_head_invalidation() {
    let specs = [locked_spec("s1", ProofTier::Formal)];
    let packs = vec!["demo-pack".to_owned()];
    let builders = [BuilderTip {
        name: member("builder-1"),
        live: true,
        tip: Some("h1".to_owned()),
        merged: true,
    }];
    let tickets = [TicketGateStatus {
        id: "t1".to_owned(),
        has_builder: true,
        merged: true,
    }];

    let mut ledger = VerificationLedger::default();
    ledger.record(full_check_rec("h1", true));
    ledger.record(spec_test_rec("s1", "h1", true));
    ledger.record(mutation_rec("s1", "h1", 94));
    ledger.record(blast_rec("h1", 0));
    ledger.record(pack_rec("h1", true));
    ledger.record(visual_rec("h1", true));
    ledger.record(formal_rec("h1", 0, true));
    ledger.record(signoff_rec("reviewer", RoleId::Reviewer, None, "h1", true));

    let eval_at = |head: &str, led: &VerificationLedger| {
        evaluate_obligations(&CompletionGateContext {
            workflow_mode: WorkflowMode::Standard,
            proof_tier: ProofTier::Formal,
            current_head_sha: Some(head),
            changed_files_count: 1,
            has_builders: true,
            builders: &builders,
            tickets: &tickets,
            specs: &specs,
            ledger: led,
            frontend_ui_active: true,
            ui_files_changed: true,
            visual_waiver: None,
            formal_files_changed: false,
            override_reason: None,
            min_mutation_kill_rate: Some(90),
            unreviewed_commits: &[],
            discovered_verification_packs: &packs,
            bench_files_changed: false,
            benchmark_opt_in: false,
            discovered_benchmarks: &[],
            council_gate: None,
        })
    };

    // Baseline on h1: every obligation passes.
    let pass_h1 = eval_at("h1", &ledger);
    assert!(pass_h1.passed, "{pass_h1:?}");
    for kind in [
        ProofKind::FullCheck,
        ProofKind::SpecTests,
        ProofKind::MutationCheck,
        ProofKind::BlastRadius,
        ProofKind::VerificationPack,
        ProofKind::VisualQa,
        ProofKind::FormalModel,
        ProofKind::ReviewSignOff,
    ] {
        let ob = pass_h1
            .obligations
            .iter()
            .find(|o| o.kind == kind)
            .expect("obligation present");
        assert_eq!(
            ob.status,
            ObligationStatus::Pass,
            "expected Pass for {kind:?}"
        );
    }

    // Advancing HEAD from h1 -> h2 marks all commit-anchored proofs Stale!
    let stale_h2 = eval_at("h2", &ledger);
    assert!(!stale_h2.passed);
    for kind in [
        ProofKind::FullCheck,
        ProofKind::SpecTests,
        ProofKind::MutationCheck,
        ProofKind::BlastRadius,
        ProofKind::VerificationPack,
        ProofKind::VisualQa,
        ProofKind::FormalModel,
    ] {
        let ob = stale_h2
            .obligations
            .iter()
            .find(|o| o.kind == kind)
            .expect("obligation present");
        assert_eq!(
            ob.status,
            ObligationStatus::Stale,
            "advancing HEAD must mark {kind:?} Stale"
        );
    }

    // Recording failing proofs on the SAME HEAD h1 invalidates earlier passing proofs -> Failed.
    let mut invalidated = ledger.clone();
    invalidated.record(full_check_rec("h1", false));
    invalidated.record(spec_test_rec("s1", "h1", false));
    invalidated.record(mutation_rec("s1", "h1", 80));
    invalidated.record(blast_rec("h1", 1));
    invalidated.record(visual_rec("h1", false));
    invalidated.record(signoff_rec("qa", RoleId::Qa, None, "h1", false));

    let fail_h1 = eval_at("h1", &invalidated);
    assert!(!fail_h1.passed);
    for kind in [
        ProofKind::FullCheck,
        ProofKind::SpecTests,
        ProofKind::MutationCheck,
        ProofKind::BlastRadius,
        ProofKind::VisualQa,
        ProofKind::ReviewSignOff,
    ] {
        let ob = fail_h1
            .obligations
            .iter()
            .find(|o| o.kind == kind)
            .expect("obligation present");
        assert_eq!(
            ob.status,
            ObligationStatus::Failed,
            "same-HEAD failure must mark {kind:?} Failed"
        );
    }

    // A whole-run rejection ALONE on the SAME HEAD invalidates an earlier passing BlastRadius proof.
    let mut rejected_only = ledger.clone();
    rejected_only.record(signoff_rec("qa", RoleId::Qa, None, "h1", false));
    let rej_h1 = eval_at("h1", &rejected_only);
    assert!(!rej_h1.passed);
    let blast_ob = rej_h1
        .obligations
        .iter()
        .find(|o| o.kind == ProofKind::BlastRadius)
        .expect("blast obligation");
    assert_eq!(blast_ob.status, ObligationStatus::Failed);
    assert!(
        rej_h1
            .blockers
            .iter()
            .any(|b| b.code == "safety_proof_required"),
        "whole-run rejection on HEAD must require fresh Step-4 proof"
    );

    // Re-verifying on h1 restores Pass.
    rejected_only.record(blast_rec("h1", 0));
    rejected_only.record(signoff_rec("reviewer", RoleId::Reviewer, None, "h1", true));
    let restored = eval_at("h1", &rejected_only);
    assert!(
        restored.passed,
        "re-verification on h1 must pass: {restored:?}"
    );
}

// =========================================================================
// 3. Orthogonal FormalModel Trigger (Pure + Broker Git Diff Integration)
// =========================================================================

#[test]
fn formal_model_triggers_only_on_formal_preset_or_formal_diff_not_untouched_files_on_disk() {
    let ledger = VerificationLedger::default();
    let eval = |mode: WorkflowMode, tier: ProofTier, formal_changed: bool| {
        let obs = compute_obligations(&CompletionGateContext {
            workflow_mode: mode,
            proof_tier: tier,
            current_head_sha: Some("h1"),
            changed_files_count: 1,
            has_builders: true,
            builders: &[],
            tickets: &[],
            specs: &[],
            ledger: &ledger,
            frontend_ui_active: false,
            ui_files_changed: false,
            visual_waiver: None,
            formal_files_changed: formal_changed,
            override_reason: None,
            min_mutation_kill_rate: None,
            unreviewed_commits: &[],
            discovered_verification_packs: &[],
            bench_files_changed: false,
            benchmark_opt_in: false,
            discovered_benchmarks: &[],
            council_gate: None,
        });
        obs.into_iter().find(|o| o.kind == ProofKind::FormalModel)
    };

    // Pure checks:
    assert!(
        eval(WorkflowMode::Standard, ProofTier::Standard, false).is_none(),
        "ordinary Standard run without formal diff must NOT trigger FormalModel"
    );
    assert!(
        eval(WorkflowMode::Standard, ProofTier::Fast, false).is_none(),
        "Fast run without formal diff must NOT trigger FormalModel"
    );
    assert!(
        eval(WorkflowMode::QuickFix, ProofTier::Formal, false).is_none(),
        "QuickFix mode does not activate preset FormalModel without formal diff"
    );

    let preset_ob = eval(WorkflowMode::Standard, ProofTier::Formal, false)
        .expect("Formal preset in Standard mode must trigger FormalModel");
    assert!(preset_ob.required);
    assert_eq!(preset_ob.status, ObligationStatus::Pending);

    let diff_ob = eval(WorkflowMode::Standard, ProofTier::Standard, true)
        .expect("Standard run with .swarm/formal/** diff must trigger FormalModel");
    assert!(diff_ob.required);
    assert_eq!(diff_ob.status, ObligationStatus::Pending);

    let qf_diff_ob = eval(WorkflowMode::QuickFix, ProofTier::Fast, true)
        .expect("any run touching .swarm/formal/** must trigger FormalModel");
    assert!(qf_diff_ob.required);

    // Real broker + git diff integration:
    // Base commit ALREADY has `.swarm/formal/M.tla` and `.swarm/formal/M.cfg` on disk!
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    write_f(
        &repo.join(".swarm/formal/M.tla"),
        "---- MODULE M ----\nVARIABLE x\nInit == x = 0\nNext == x' = 0\nSafety == x = 0\n====\n",
    );
    write_f(
        &repo.join(".swarm/formal/M.cfg"),
        "INIT Init\nNEXT Next\nINVARIANT Safety\n",
    );
    init_repo(&repo);

    // Open broker on that base commit (records `base_sha` = commit where M.tla already exists).
    let broker = open_broker(&repo, &tmp.path().join("run"));
    broker
        .set_workflow_mode(WorkflowMode::Standard)
        .expect("mode");
    broker.set_proof_tier(ProofTier::Standard).expect("tier");
    add_worker(&broker, "builder-1", RoleId::Builder, WorkspaceMode::Share);

    // Commit 1 in run: touches ONLY `src/app.txt`, leaving `.swarm/formal/M.tla` untouched!
    write_f(&repo.join("src/app.txt"), "hello\n");
    git(&repo, &["add", "src/app.txt"]);
    git(&repo, &["commit", "-q", "-m", "ordinary change"]);

    let gate_untouched = broker.evaluate_completion_gate(None).expect("gate");
    assert!(
        !gate_untouched
            .obligations
            .iter()
            .any(|o| o.kind == ProofKind::FormalModel),
        "untouched .swarm/formal/M.tla on disk must NOT trigger FormalModel: {gate_untouched:?}"
    );
    assert!(
        !gate_untouched
            .blockers
            .iter()
            .any(|b| b.code == "formal_verification_required"),
        "untouched .swarm/formal/M.tla must NOT emit formal_verification_required"
    );

    // Commit 2 in run: modifies `.swarm/formal/M.tla` -> `base..HEAD` diff now includes it!
    write_f(
        &repo.join(".swarm/formal/M.tla"),
        "---- MODULE M ----\nVARIABLE x\nInit == x = 0\nNext == x' = 0\nSafety == x = 0 \\* updated\n====\n",
    );
    git(&repo, &["add", ".swarm/formal/M.tla"]);
    git(&repo, &["commit", "-q", "-m", "touch formal model"]);

    let gate_touched = broker.evaluate_completion_gate(None).expect("gate");
    let formal_ob = gate_touched
        .obligations
        .iter()
        .find(|o| o.kind == ProofKind::FormalModel)
        .expect("modifying .swarm/formal/M.tla in base..HEAD MUST trigger FormalModel");
    assert!(formal_ob.required);
    assert_eq!(formal_ob.status, ObligationStatus::Pending);
    assert!(
        gate_touched
            .blockers
            .iter()
            .any(|b| b.code == "formal_verification_required"),
        "modifying .swarm/formal/M.tla must emit formal_verification_required"
    );
}

// =========================================================================
// 4. Opt-in MutationCheck (90% threshold)
// =========================================================================

#[tokio::test]
async fn mutation_check_triggers_only_when_enabled_and_enforces_90_percent_threshold() {
    // Pure check: disabled vs enabled (< 90% fails, >= 90% passes).
    let specs = [locked_spec("s1", ProofTier::Standard)];
    let mut ledger = VerificationLedger::default();
    ledger.record(full_check_rec("h1", true));
    ledger.record(spec_test_rec("s1", "h1", true));
    ledger.record(blast_rec("h1", 0));
    ledger.record(signoff_rec("qa", RoleId::Qa, None, "h1", true));

    let eval_mut = |min: Option<u8>, led: &VerificationLedger| {
        evaluate_obligations(&CompletionGateContext {
            workflow_mode: WorkflowMode::Standard,
            proof_tier: ProofTier::Standard,
            current_head_sha: Some("h1"),
            changed_files_count: 1,
            has_builders: true,
            builders: &[],
            tickets: &[],
            specs: &specs,
            ledger: led,
            frontend_ui_active: false,
            ui_files_changed: false,
            visual_waiver: None,
            formal_files_changed: false,
            override_reason: None,
            min_mutation_kill_rate: min,
            unreviewed_commits: &[],
            discovered_verification_packs: &[],
            bench_files_changed: false,
            benchmark_opt_in: false,
            discovered_benchmarks: &[],
            council_gate: None,
        })
    };

    let off = eval_mut(None, &ledger);
    assert!(off.passed);
    assert!(
        !off.obligations
            .iter()
            .any(|o| o.kind == ProofKind::MutationCheck)
    );

    let on_missing = eval_mut(Some(90), &ledger);
    assert!(!on_missing.passed);
    assert!(
        on_missing
            .blockers
            .iter()
            .any(|b| b.code == "mutation_check_required")
    );

    ledger.record(mutation_rec("s1", "h1", 89));
    let on_low = eval_mut(Some(90), &ledger);
    assert!(!on_low.passed);
    assert_eq!(
        on_low
            .obligations
            .iter()
            .find(|o| o.kind == ProofKind::MutationCheck)
            .expect("mut ob")
            .status,
        ObligationStatus::Failed
    );

    ledger.record(mutation_rec("s1", "h1", 90));
    let on_pass = eval_mut(Some(90), &ledger);
    assert!(on_pass.passed, "{on_pass:?}");

    // Broker + MCP end-to-end with `.swarm.toml` `mutation_testing = true`.
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo-mut");
    write_f(
        &repo.join(".swarm.toml"),
        "[project]\nproof_tier = \"standard\"\nmutation_testing = true\n",
    );
    init_repo(&repo);
    let (broker, app, _head) =
        setup_single_ticket_run(&repo, &tmp.path().join("run-mut"), ProofTier::Standard);
    let qa_tok = member_token(&broker, "qa-1");
    let rev_tok = member_token(&broker, "rev-1");

    assert_eq!(
        mcp_call(
            &app,
            &rev_tok,
            "verify",
            json!({"action": "record_blast_radius", "proofs": [step4_json(0)]}),
        )
        .await["result"]["isError"],
        false
    );

    // 89% via `verify{action:"run_spec_tests"}` -> still blocked.
    let low_res = mcp_call(
        &app,
        &qa_tok,
        "verify",
        json!({
            "action": "run_spec_tests",
            "spec_id": "v2-spec",
            "mutation_kill_rate_pct": 89
        }),
    )
    .await;
    assert_eq!(low_res["result"]["isError"], false, "{low_res}");
    assert!(
        broker
            .evaluate_completion_gate(None)
            .expect("gate")
            .blockers
            .iter()
            .any(|b| b.code == "mutation_check_required")
    );

    // 90% via `verify{action:"run_spec_tests"}` -> gate passes!
    let ok_res = mcp_call(
        &app,
        &qa_tok,
        "verify",
        json!({
            "action": "run_spec_tests",
            "spec_id": "v2-spec",
            "mutation_kill_rate_pct": 90
        }),
    )
    .await;
    assert_eq!(ok_res["result"]["isError"], false, "{ok_res}");
    assert!(broker.evaluate_completion_gate(None).expect("gate").passed);
}

// =========================================================================
// 5. `verify` MCP Tool + Legacy `pdd` Compatibility Shims End-to-End
// =========================================================================

#[tokio::test]
async fn verify_mcp_tool_and_legacy_pdd_shims_work_end_to_end() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    let broker = open_broker(&repo, &tmp.path().join("run"));
    broker
        .set_workflow_mode(WorkflowMode::Standard)
        .expect("mode");
    broker.set_proof_tier(ProofTier::Standard).expect("tier");
    for (name, role, ws) in [
        ("spec-auth", RoleId::SpecAuthor, WorkspaceMode::Inherit),
        ("rev-1", RoleId::Reviewer, WorkspaceMode::Inherit),
        ("builder-1", RoleId::Builder, WorkspaceMode::Share),
        ("qa-1", RoleId::Qa, WorkspaceMode::Inherit),
    ] {
        add_worker(&broker, name, role, ws);
    }
    let broker = Arc::new(broker);
    let app = build_mcp_router(Arc::clone(&broker));
    let sa_tok = member_token(&broker, "spec-auth");
    let rev_tok = member_token(&broker, "rev-1");
    let qa_tok = member_token(&broker, "qa-1");
    let coord_tok = member_token(&broker, "coordinator");

    // 1. `tools/list` advertises `verify` with all 4 actions.
    let tools = mcp_tools_list(&app, &qa_tok).await;
    let verify_tool = tools
        .iter()
        .find(|t| t["name"] == "verify")
        .expect("verify tool must be listed");
    let actions: Vec<&str> = verify_tool
        .pointer("/inputSchema/properties/action/enum")
        .and_then(Value::as_array)
        .expect("action enum")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(
        actions,
        vec![
            "status",
            "run_spec_tests",
            "record_blast_radius",
            "record_signoff",
            "record_visual_waiver",
        ]
    );

    // 1b. Coordinator-only `verify{action:"record_visual_waiver"}` dispatch works and enforces
    //     both coordinator permission and non-empty reason validation.
    assert_eq!(
        mcp_call(
            &app,
            &rev_tok,
            "verify",
            json!({
                "action": "record_visual_waiver",
                "reason": "reviewer cannot waive"
            }),
        )
        .await["result"]["isError"],
        true
    );
    assert_eq!(
        mcp_call(
            &app,
            &coord_tok,
            "verify",
            json!({
                "action": "record_visual_waiver",
                "reason": "   "
            }),
        )
        .await["result"]["isError"],
        true
    );
    let waiver_resp = mcp_call(
        &app,
        &coord_tok,
        "verify",
        json!({
            "action": "record_visual_waiver",
            "reason": "type/prop rename only, no visual/layout change"
        }),
    )
    .await;
    assert_eq!(waiver_resp["result"]["isError"], false);
    assert_eq!(
        broker
            .get_visual_waiver()
            .expect("get visual waiver")
            .map(|w| w.reason),
        Some("type/prop rename only, no visual/layout change".to_owned())
    );

    // 2. Submit, approve, lock spec, implement in builder worktree, merge via `verify{action:"record_signoff"}`.
    assert_eq!(
        mcp_call(
            &app,
            &sa_tok,
            "pdd",
            json!({
                "action": "submit_spec",
                "spec_id": "mcp-spec",
                "invariants": ["MCP dispatch invariant"],
                "test_command": "test -f ok.txt"
            }),
        )
        .await["result"]["isError"],
        false
    );
    assert_eq!(
        mcp_call(
            &app,
            &rev_tok,
            "pdd",
            json!({"action": "approve_invariants", "spec_id": "mcp-spec"}),
        )
        .await["result"]["isError"],
        false
    );
    assert_eq!(
        mcp_call(
            &app,
            &coord_tok,
            "pdd",
            json!({"action": "lock_spec", "spec_id": "mcp-spec"}),
        )
        .await["result"]["isError"],
        false
    );

    let wt = broker
        .member_workspace_path(&member("builder-1"))
        .expect("wt");
    write_f(&wt.join("ok.txt"), "ready\n");
    git(&wt, &["add", "ok.txt"]);
    git(&wt, &["commit", "-q", "-m", "add ok.txt"]);

    let bld_signoff = mcp_call(
        &app,
        &rev_tok,
        "verify",
        json!({
            "action": "record_signoff",
            "member": "builder-1",
            "approved": true,
            "summary": "builder verified"
        }),
    )
    .await;
    assert_eq!(bld_signoff["result"]["isError"], false, "{bld_signoff}");
    assert!(repo.join("ok.txt").is_file(), "builder commit merged");

    broker
        .run_checks(&member("qa-1"), None, true, None)
        .expect("full check");

    // 3. `verify{action:"status"}` shows pending `spec_tests` & `safety_proofs`.
    let st_before = mcp_call(&app, &qa_tok, "verify", json!({"action": "status"})).await;
    assert_eq!(st_before["result"]["isError"], false, "{st_before}");
    let status_body = &st_before["result"]["structuredContent"];
    assert!(status_body["head_sha"].as_str().is_some());
    assert_eq!(status_body["gate"]["passed"], false);

    // 4. `verify{action:"run_spec_tests"}` & `verify{action:"record_blast_radius"}`.
    let run_tests = mcp_call(
        &app,
        &qa_tok,
        "verify",
        json!({"action": "run_spec_tests", "spec_id": "mcp-spec"}),
    )
    .await;
    assert_eq!(run_tests["result"]["isError"], false, "{run_tests}");

    let blast = mcp_call(
        &app,
        &rev_tok,
        "verify",
        json!({
            "action": "record_blast_radius",
            "whole_run": true,
            "proofs": [step4_json(0)]
        }),
    )
    .await;
    assert_eq!(blast["result"]["isError"], false, "{blast}");

    let st_after = mcp_call(&app, &qa_tok, "verify", json!({"action": "status"})).await;
    assert_eq!(
        st_after["result"]["structuredContent"]["gate"]["passed"], true,
        "{st_after}"
    );

    // 5. Legacy `pdd{action:"record_verification"}` shim (both fail -> Failed and pass -> Pass).
    let shim_fail = mcp_call(
        &app,
        &qa_tok,
        "pdd",
        json!({"action": "record_verification", "spec_id": "mcp-spec", "l1": "fail"}),
    )
    .await;
    assert_eq!(shim_fail["result"]["isError"], false, "{shim_fail}");
    let gate_after_fail = broker.evaluate_completion_gate(None).expect("gate");
    assert_eq!(
        gate_after_fail
            .obligations
            .iter()
            .find(|o| o.kind == ProofKind::SpecTests)
            .expect("spec_tests ob")
            .status,
        ObligationStatus::Failed
    );

    let shim_pass = mcp_call(
        &app,
        &qa_tok,
        "pdd",
        json!({
            "action": "record_verification",
            "spec_id": "mcp-spec",
            "l1": "pass",
            "mutation_kill_rate_pct": 96
        }),
    )
    .await;
    assert_eq!(shim_pass["result"]["isError"], false, "{shim_pass}");

    // 6. Legacy `pdd{action:"record_signoff"}` shim with `safety_proofs`.
    let shim_signoff = mcp_call(
        &app,
        &rev_tok,
        "pdd",
        json!({
            "action": "record_signoff",
            "whole_run": true,
            "approved": true,
            "summary": "legacy shim signoff ok",
            "safety_proofs": [step4_json(0)]
        }),
    )
    .await;
    assert_eq!(shim_signoff["result"]["isError"], false, "{shim_signoff}");

    let ledger = broker.get_verification_ledger().expect("ledger");
    assert!(
        ledger
            .proofs
            .iter()
            .any(|p| p.kind == ProofKind::MutationCheck && p.passed)
    );
    assert!(broker.evaluate_completion_gate(None).expect("gate").passed);
}

// =========================================================================
// 6. Legacy Ledger, Legacy PddSpec, Preset Alias & Role Alias Compatibility
// =========================================================================

#[test]
fn legacy_ledger_pdd_spec_presets_and_role_aliases_deserialize_without_data_loss() {
    // Legacy VerificationLedger JSON carrying every pre-v2 field.
    let legacy_ledger_json = json!({
        "last_check_passed": true,
        "last_check_head_sha": "abc1234",
        "last_check_mode": "full",
        "last_full_check_head_sha": "abc1234",
        "full_check_passes": ["abc1234"],
        "last_visual_qa_passed": true,
        "last_visual_qa_screenshots": ["qa/desktop-dark.png", "qa/mobile-light.png"],
        "qa_sign_offs": [{
            "verifier": "seam-1",
            "role": "seam-reviewer",
            "approved": true,
            "summary": "seam ok",
            "evidence": "ran tests",
            "checks_run": ["cargo test"],
            "recorded_at_utc": "2026-12-08T00:00:00Z",
            "commit_sha": "abc1234",
            "safety_proofs": [step4_json(0)]
        }],
        "verification_packs": [{
            "pack_name": "api-pack",
            "target": "all",
            "head_sha": "abc1234",
            "passed": true,
            "doctor_passed": true,
            "teardown_clean": true,
            "git_clean": true,
            "leaked_processes": 0,
            "evidence_dir": "/tmp/ev",
            "features": [{"id": "login", "passed": true, "checks": 3}],
            "summary": "api ok",
            "recorded_at_utc": "2026-12-08T00:00:00Z",
            "runner": "tester-1"
        }],
        "formal_checks": [{
            "spec_path": ".swarm/formal/Gate.tla",
            "cfg_path": ".swarm/formal/Gate.cfg",
            "head_sha": "abc1234",
            "sync_commit_sha": "abc1234",
            "distinct_states": 5,
            "states_generated": 8,
            "arrow_count": 3,
            "errors": 0,
            "falsified": true,
            "chart_mmd": "stateDiagram-v2\n s0 --> s1",
            "recorded_at_utc": "2026-12-08T00:00:00Z",
            "runner": "fv-1"
        }],
        "gate_override_reason": "historical note",
        "queue_merges": ["m1"]
    });
    let ledger: VerificationLedger =
        serde_json::from_value(legacy_ledger_json).expect("deserialize legacy ledger");
    assert_eq!(
        ledger.passed_full_check_commits(),
        vec!["abc1234".to_owned()]
    );
    assert!(ledger.latest_visual_qa_passed());
    assert_eq!(
        ledger.latest_visual_qa_screenshots(),
        vec![
            "qa/desktop-dark.png".to_owned(),
            "qa/mobile-light.png".to_owned()
        ]
    );
    let signoffs: Vec<_> = ledger.sign_offs().collect();
    assert_eq!(signoffs.len(), 1);
    assert_eq!(signoffs[0].runner_role, RoleId::Reviewer);
    assert_eq!(ledger.all_safety_proofs().len(), 1);
    assert_eq!(ledger.verification_pack_runs().len(), 1);
    assert_eq!(ledger.verification_pack_runs()[0].pack_name, "api-pack");
    assert_eq!(ledger.formal_check_runs().len(), 1);
    assert_eq!(ledger.formal_check_runs()[0].distinct_states, 5);
    assert_eq!(
        ledger.gate_override_reason.as_deref(),
        Some("historical note")
    );
    assert_eq!(ledger.queue_merges, vec!["m1".to_owned()]);

    // Legacy PddSpec JSON carrying removed `verification` stack + `"stateful"` tier.
    let legacy_spec_json = json!({
        "spec_id": "legacy-spec",
        "tier": "stateful",
        "author": "spec-author",
        "invariants_summary": ["L1"],
        "locked_paths": ["tests/legacy.rs"],
        "locked_commit": "abc1234",
        "sign_off": {
            "mode": "autonomous",
            "approver": "reviewer",
            "approved_at_utc": "2026-12-08T00:00:00Z"
        },
        "assigned_builders": ["builder-1"],
        "test_command": "cargo test",
        "build_command": "cargo check",
        "verification": {
            "l1_invariants": "pass",
            "l2_empirical_backtest": "not_applicable",
            "l3_mutation_and_e2e": "pass",
            "mutation_kill_rate_pct": 92
        }
    });
    let spec: PddSpec = serde_json::from_value(legacy_spec_json).expect("deserialize legacy spec");
    assert_eq!(spec.spec_id, "legacy-spec");
    assert_eq!(spec.tier, ProofTier::Standard);
    assert!(spec.is_locked());
    assert_eq!(spec.test_command.as_deref(), Some("cargo test"));

    // Preset aliases: parse & serde.
    for (raw, expected) in [
        ("none", ProofTier::Fast),
        ("fast", ProofTier::Fast),
        ("contract", ProofTier::Standard),
        ("stateful", ProofTier::Standard),
        ("standard", ProofTier::Standard),
        ("formal", ProofTier::Formal),
    ] {
        assert_eq!(ProofTier::parse(raw), Some(expected), "parse {raw}");
        let de: ProofTier = serde_json::from_str(&format!("\"{raw}\"")).expect("serde tier");
        assert_eq!(de, expected, "serde {raw}");
    }

    // Role aliases: parse & serde.
    for (raw, expected) in [
        ("seam-reviewer", RoleId::Reviewer),
        ("spec-challenger", RoleId::Reviewer),
        ("reviewer", RoleId::Reviewer),
        ("tester", RoleId::Qa),
        ("challenger", RoleId::Qa),
        ("qa", RoleId::Qa),
        ("visual-critic", RoleId::VisualCritic),
        ("formal-verifier", RoleId::FormalVerifier),
    ] {
        assert_eq!(RoleId::parse(raw), Some(expected), "parse {raw}");
        let de: RoleId = serde_json::from_str(&format!("\"{raw}\"")).expect("serde role");
        assert_eq!(de, expected, "serde {raw}");
    }
}

// =========================================================================
// 7. Node.js VM Hub UI Rendering Test
// =========================================================================

#[test]
fn hub_ui_vm_renders_three_presets_four_verifiers_and_unified_obligations_proof_ledger() {
    let ui_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui/hub/js");
    let tmp = TempDir::new().expect("tempdir");
    let board_path = tmp.path().join("board.json");

    let board = json!({
        "head_sha": "deadbeef12345678",
        "proof_tier": "stateful",
        "completion_gate": {
            "passed": false,
            "overridden": false,
            "blockers": [],
            "checks": []
        },
        "obligations": [
            {
                "kind": "full_check",
                "id": "run_check",
                "label": "Build & Automated Checks",
                "required": true,
                "status": "pass",
                "trigger_reason": "always required on HEAD",
                "detail": "Full build passed on HEAD.",
                "commit_sha": "deadbeef12345678",
                "runner": "qa-1",
                "runner_role": "qa"
            },
            {
                "kind": "spec_tests",
                "id": "spec_tests",
                "label": "Specs & Contract Tests",
                "required": true,
                "status": "pending",
                "trigger_reason": "preset standard requires SpecTests",
                "detail": "Waiting for spec tests."
            },
            {
                "kind": "blast_radius",
                "id": "safety_proofs",
                "label": "Step-4 Blast-Radius Safety Proofs",
                "required": true,
                "status": "stale",
                "trigger_reason": "preset standard requires Step-4 proof",
                "detail": "HEAD moved since last proof.",
                "commit_sha": "0000111122223333",
                "runner": "rev-1",
                "runner_role": "reviewer"
            },
            {
                "kind": "mutation_check",
                "id": "mutation_check",
                "label": "Mutation Testing",
                "required": true,
                "status": "failed",
                "trigger_reason": "project.mutation_testing = true",
                "detail": "84% < 90% required."
            }
        ],
        "proofs": [
            {
                "kind": "full_check",
                "commit_sha": "deadbeef12345678",
                "runner": "qa-1",
                "runner_role": "qa",
                "passed": true,
                "summary": "Full check passed",
                "recorded_at_utc": "2026-12-09T00:00:00Z",
                "detail": { "type": "full_check", "mode": "full", "clean_commit": true, "on_repo_root": true }
            },
            {
                "kind": "blast_radius",
                "commit_sha": "deadbeef12345678",
                "runner": "rev-1",
                "runner_role": "reviewer",
                "passed": true,
                "summary": "Step-4 safety proof",
                "recorded_at_utc": "2026-12-09T00:00:00Z",
                "detail": { "type": "blast_radius", "proofs": [step4_json(0)] }
            },
            {
                "kind": "verification_pack",
                "commit_sha": "deadbeef12345678",
                "runner": "qa-1",
                "runner_role": "qa",
                "passed": true,
                "summary": "demo-pack passed",
                "recorded_at_utc": "2026-12-09T00:00:00Z",
                "detail": {
                    "type": "verification_pack",
                    "run": {
                        "pack_name": "demo-pack",
                        "target": "all",
                        "head_sha": "deadbeef12345678",
                        "passed": true,
                        "doctor_passed": true,
                        "teardown_clean": true,
                        "git_clean": true,
                        "leaked_processes": 0,
                        "evidence_dir": "/tmp/ev/demo-pack",
                        "features": [{"id": "checkout-flow", "passed": true, "checks": 5, "detail": "all green"}],
                        "summary": "ok",
                        "recorded_at_utc": "2026-12-09T00:00:00Z",
                        "runner": "qa-1"
                    }
                }
            },
            {
                "kind": "formal_model",
                "commit_sha": "deadbeef12345678",
                "runner": "fv-1",
                "runner_role": "formal-verifier",
                "passed": true,
                "summary": "formal ok",
                "recorded_at_utc": "2026-12-09T00:00:00Z",
                "detail": { "type": "formal_model", "run": formal_run("deadbeef12345678", 0, true) }
            },
            {
                "kind": "visual_qa",
                "commit_sha": "deadbeef12345678",
                "runner": "critic-1",
                "runner_role": "visual-critic",
                "passed": true,
                "summary": "visual ok",
                "recorded_at_utc": "2026-12-09T00:00:00Z",
                "detail": { "type": "visual_qa", "screenshots": ["qa/desktop-dark.png"] }
            }
        ],
        "posts": [
            {
                "seq": 7,
                "sender": "critic-1",
                "signals": {
                    "screenshots": [
                        { "path": "qa/desktop-dark.png", "caption": "Desktop Dark Check" }
                    ]
                }
            }
        ]
    });
    fs::write(&board_path, serde_json::to_string(&board).expect("json")).expect("write board");

    let script = r"
const fs = require('fs');
const vm = require('vm');
const el = () => ({
  classList: { toggle() {}, add() {}, remove() {}, contains() { return false; } },
  addEventListener() {},
  setAttribute() {},
  getAttribute() { return 'dark'; },
  dataset: {},
  style: {}
});
global.window = {};
global.localStorage = { getItem() { return null; }, setItem() {} };
global.document = {
  documentElement: el(),
  getElementById: el,
  querySelector: el,
  querySelectorAll: () => [],
  addEventListener() {}
};
for (const p of process.argv.slice(1, 5)) {
  vm.runInThisContext(fs.readFileSync(p, 'utf8'), { filename: p });
}
const assert = (cond, msg) => { if (!cond) throw new Error(msg); };
const eq = (a, b, msg) => assert(JSON.stringify(a) === JSON.stringify(b), `${msg}: got ${JSON.stringify(a)}, expected ${JSON.stringify(b)}`);

// 1. Only 3 presets & normalization of legacy presets
eq(PROOF_TIER_PRESETS, ['fast', 'standard', 'formal'], 'PROOF_TIER_PRESETS');
eq(Object.keys(PDD_TIER_GUIDE), ['fast', 'standard', 'formal'], 'PDD_TIER_GUIDE keys');
assert(normalizeProofTier('stateful') === 'standard', 'stateful -> standard');
assert(normalizeProofTier('contract') === 'standard', 'contract -> standard');
assert(normalizeProofTier('none') === 'fast', 'none -> fast');
assert(normalizeProofTier('fast') === 'fast', 'fast -> fast');
assert(normalizeProofTier('formal') === 'formal', 'formal -> formal');

// 2. Only the 4 active verifier roles in ROUTING_ROLE_KEYS and ROLE_PLAIN_INFO (zero legacy role keys)
const legacyRoles = ['seam-reviewer', 'spec-challenger', 'tester', 'challenger'];
for (const r of legacyRoles) {
  assert(!ROUTING_ROLE_KEYS.includes(r), `ROUTING_ROLE_KEYS must omit ${r}`);
  assert(!(r in ROLE_PLAIN_INFO), `ROLE_PLAIN_INFO must omit ${r}`);
}
for (const r of ['reviewer', 'qa', 'visual-critic', 'formal-verifier']) {
  assert(ROUTING_ROLE_KEYS.includes(r), `ROUTING_ROLE_KEYS must include ${r}`);
  assert(r in ROLE_PLAIN_INFO, `ROLE_PLAIN_INFO must include ${r}`);
}

// 3. Unified Obligations & Proof Ledger rendering
const board = JSON.parse(fs.readFileSync(process.argv[5], 'utf8'));
const html = renderVerificationSection(board, { repoId: 'r1', runId: 'run1' });
process.stdout.write(html);
";

    let mut cmd = Command::new("node");
    cmd.args(["-e", script]);
    for file in [
        "01_state_utils.js",
        "01c_ux_glossary.js",
        "06c_verification_panel.js",
        "10_settings_state.js",
    ] {
        cmd.arg(ui_dir.join(file));
    }
    let out = cmd.arg(&board_path).output().expect("run node");
    assert!(
        out.status.success(),
        "node VM verification UI test failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let html = String::from_utf8(out.stdout).expect("utf8 html");
    for needle in [
        "Obligations &amp; Proof Ledger",
        "HEAD deadbeef",
        ">Standard<",
        "st-pass",
        ">Pass<",
        "st-pending",
        ">Pending<",
        "st-stale",
        ">Stale<",
        "st-failed",
        ">Failed<",
        "Step 4",
        "completion-gate",
        "exit 0",
        "demo-pack",
        "checkout-flow",
        "5 checks",
        "<svg",
        "ReadyState",
        "DoneState",
        "report.md",
        "All 12 states verified.",
        "Visual QA Screenshots",
        "Desktop Dark Check",
        "Full Check",
    ] {
        assert!(html.contains(needle), "missing {needle:?} in HTML:\n{html}");
    }
    let lower = html.to_ascii_lowercase();
    for forbidden in ["http://", "https://", "cdn."] {
        assert!(
            !lower.contains(forbidden),
            "forbidden external URL token {forbidden:?} in HTML"
        );
    }
}
