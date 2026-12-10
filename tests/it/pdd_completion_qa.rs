#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "PDD completion gate and interactive QA tests assert failures explicitly"
)]

use std::fs;
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

use swarm_runner::adapters::broker::{AddWorkerParams, SwarmBroker};
use swarm_runner::core::completion::SafetyProof;
use swarm_runner::core::pdd::SignOffMode;
use swarm_runner::core::providers::ModelsConfig;
use swarm_runner::core::qa::{
    ApiSmokeCheck, ApiSmokeResult, InteractiveViewportCheck, VisualQaStep,
    grade_interactive_qa_report, validate_api_smoke_checks, validate_visual_qa_steps,
};
use swarm_runner::core::types::{MemberName, ProofTier, RoleId, WorkflowMode, WorkspaceMode};
use swarm_runner::core::visual_qa::{ColorScheme, VisualQaStatus};

fn init_git_repo(dir: &Path) {
    fs::create_dir_all(dir).expect("mkdir repo");
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "pdd@test.local"][..],
        &["config", "user.name", "PDD Test"][..],
    ] {
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(dir)
                .status()
                .expect("git")
                .success()
        );
    }
    fs::write(dir.join("README.md"), "# demo\n").expect("write README");
    assert!(
        Command::new("git")
            .args(["add", "."])
            .current_dir(dir)
            .status()
            .expect("git add")
            .success()
    );
    assert!(
        Command::new("git")
            .args(["commit", "-q", "-m", "initial"])
            .current_dir(dir)
            .status()
            .expect("git commit")
            .success()
    );
}

fn passing_step4_proof() -> SafetyProof {
    SafetyProof {
        surface: "completion gate".to_owned(),
        safety_fact: "enforces independent verification before closure".to_owned(),
        proof_step: 4,
        command: "cargo test completion".to_owned(),
        exit_code: 0,
        observed: "all completion gate assertions passed".to_owned(),
    }
}

#[test]
fn hard_completion_gate_blocks_unverified_done_and_passes_when_verified() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    let run_dir = tmp.path().join("run");
    init_git_repo(&repo);

    let (broker, _) = SwarmBroker::open_in_memory_with_models_config(
        repo.clone(),
        run_dir,
        ModelsConfig::default(),
    )
    .expect("broker");
    broker.set_proof_tier(ProofTier::Standard).expect("tier");
    broker
        .set_workflow_mode(WorkflowMode::Standard)
        .expect("mode");
    broker
        .set_inherit_workspace_consent(true)
        .expect("inherit consent");

    let coord = MemberName::coordinator();
    for (name, role) in [
        ("spec-auth", RoleId::SpecAuthor),
        ("rev-1", RoleId::Reviewer),
        ("builder-1", RoleId::Builder),
        ("qa-1", RoleId::Qa),
    ] {
        broker
            .add_worker(
                &coord,
                AddWorkerParams {
                    name: name.to_owned(),
                    role,
                    brief: format!("Role {name}"),
                    model: None,
                    workspace: WorkspaceMode::Inherit,
                    channels: vec!["main".to_owned()],
                    fork: None,
                    owned_paths: Vec::new(),
                },
            )
            .expect("add worker");
    }

    // 1. Terminal [done] blocked before checks, locked PDD, and independent sign-off.
    assert!(
        broker
            .post_message_with_gate(&coord, Some("main"), "[done] Premature close", None)
            .is_err()
    );
    assert!(
        broker
            .post_message_with_gate(&coord, Some("main"), "[done] Rush", Some("too short"))
            .is_err()
    );

    // 2. Submit, approve, and lock spec (no vacuity probes needed).
    let spec_auth = MemberName::parse_any("spec-auth").expect("name");
    let builder = MemberName::parse_any("builder-1").expect("name");
    let qa = MemberName::parse_any("qa-1").expect("name");
    let rev = MemberName::parse_any("rev-1").expect("name");

    broker
        .submit_pdd_spec(
            &spec_auth,
            "full-scope-spec".to_owned(),
            vec!["Logic + API + UI + Boot laws hold".to_owned()],
            vec!["tests/pdd_spec.rs".to_owned()],
            Some(ProofTier::Standard),
            Some("test -f built.txt".to_owned()),
            None,
        )
        .expect("submit");
    broker
        .approve_invariants(
            "full-scope-spec",
            SignOffMode::Autonomous,
            "qa-1".to_owned(),
        )
        .expect("approve");
    broker
        .lock_pdd_spec(&MemberName::coordinator(), "full-scope-spec", None)
        .expect("lock");

    // 3. Builder cannot self-certify spec tests, blast-radius proofs, or sign-off.
    assert!(
        broker
            .run_spec_tests(&builder, "full-scope-spec", None, Some(95))
            .is_err()
    );
    assert!(
        broker
            .record_blast_radius(&builder, true, vec![passing_step4_proof()], None)
            .is_err()
    );
    assert!(
        broker
            .record_qa_signoff(&builder, None, true, "LGTM myself", "", vec![])
            .is_err()
    );

    // 4. QA runs check, runs spec tests, and signs off; Step-4 blast-radius proof still pending -> blocked.
    broker.run_checks(&qa, None, true, None).expect("run_check");
    std::fs::write(repo.join("built.txt"), "").expect("build");
    broker
        .run_spec_tests(&qa, "full-scope-spec", None, None)
        .expect("run_spec_tests");
    broker
        .record_qa_signoff(
            &qa,
            None,
            true,
            "Verified",
            "logs",
            vec!["run_check".to_owned()],
        )
        .expect("signoff");
    let missing_step4 = broker
        .post_message_with_gate(&coord, Some("main"), "[done] Step-4 pending", None)
        .expect_err(
            "single-ticket Standard run must block until Step-4 blast-radius proof is recorded",
        );
    assert!(
        missing_step4.to_string().contains("safety_proof_required")
            || missing_step4.to_string().contains("Step-4"),
        "{missing_step4}"
    );

    // 5. Reviewer records passing Step-4 blast-radius proof on HEAD -> gate passes.
    broker
        .record_blast_radius(
            &rev,
            true,
            vec![passing_step4_proof()],
            Some("blast radius verified"),
        )
        .expect("record_blast_radius");

    let passed = broker
        .post_message_with_gate(&coord, Some("main"), "[done] Verified end-to-end", None)
        .expect("gate should pass");
    assert!(passed.signals.is_done());
}

/// `[project] mutation_testing = true` in the repo's `.swarm.toml` makes the `MutationCheck`
/// obligation require a recorded kill rate at or above 90% on HEAD.
#[test]
fn mutation_opt_in_from_swarm_toml_requires_kill_rate_at_tier_threshold() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::write(
        repo.join(".swarm.toml"),
        "[project]\nproof_tier = \"contract\"\nmutation_testing = true\n",
    )
    .expect("write .swarm.toml");
    init_git_repo(&repo);

    let (broker, _) = SwarmBroker::open_in_memory_with_models_config(
        repo.clone(),
        tmp.path().join("run"),
        ModelsConfig::default(),
    )
    .expect("broker");
    broker
        .set_workflow_mode(WorkflowMode::Standard)
        .expect("mode");
    broker
        .set_inherit_workspace_consent(true)
        .expect("inherit consent");
    let coord = MemberName::coordinator();
    for (name, role) in [
        ("spec-auth", RoleId::SpecAuthor),
        ("rev", RoleId::Reviewer),
        ("builder-1", RoleId::Builder),
        ("qa-1", RoleId::Qa),
    ] {
        broker
            .add_worker(
                &coord,
                AddWorkerParams {
                    name: name.to_owned(),
                    role,
                    brief: format!("Role {name}"),
                    model: None,
                    workspace: WorkspaceMode::Inherit,
                    channels: vec!["main".to_owned()],
                    fork: None,
                    owned_paths: Vec::new(),
                },
            )
            .expect("add worker");
    }
    let spec_auth = MemberName::parse_any("spec-auth").expect("name");
    let rev = MemberName::parse_any("rev").expect("name");
    let qa = MemberName::parse_any("qa-1").expect("name");

    let spec = broker
        .submit_pdd_spec(
            &spec_auth,
            "s".to_owned(),
            vec!["law".to_owned()],
            vec![],
            None,
            Some("test -f built.txt".to_owned()),
            None,
        )
        .expect("submit");
    assert_eq!(
        spec.tier,
        ProofTier::Standard,
        ".swarm.toml legacy contract tier maps to Standard"
    );
    assert!(
        broker
            .approve_invariants_as_member(&spec_auth, "s")
            .is_err()
    );
    broker
        .approve_invariants_as_member(&rev, "s")
        .expect("reviewer approves");
    broker
        .lock_pdd_spec(&MemberName::coordinator(), "s", None)
        .expect("lock");
    broker.run_checks(&qa, None, true, None).expect("run_check");
    broker
        .record_blast_radius(&rev, true, vec![passing_step4_proof()], None)
        .expect("record_blast_radius");
    broker
        .record_qa_signoff(&qa, None, true, "Verified", "logs", vec![])
        .expect("signoff");

    std::fs::write(repo.join("built.txt"), "").expect("build");
    let record = |kill_rate: Option<u8>| {
        broker
            .run_spec_tests(&qa, "s", None, kill_rate)
            .expect("run_spec_tests");
        broker.post_message_with_gate(&coord, Some("main"), "[done] attempt", None)
    };
    let missing = record(None).expect_err("no kill rate must block");
    assert!(
        missing
            .to_string()
            .contains("no kill rate >= 90% was recorded"),
        "{missing}"
    );
    assert!(record(Some(89)).is_err(), "89% < 90% must block");
    assert!(
        record(Some(90))
            .expect("90% meets Standard threshold")
            .signals
            .is_done(),
        "gate should pass at threshold"
    );
}

#[test]
fn design_iteration_requires_visual_qa_and_supports_audited_override() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    let run_dir = tmp.path().join("run");
    init_git_repo(&repo);

    let (broker, _) = SwarmBroker::open_in_memory_with_models_config(
        repo.clone(),
        run_dir,
        ModelsConfig::default(),
    )
    .expect("broker");
    broker
        .set_workflow_mode(WorkflowMode::DesignIteration)
        .expect("mode");
    broker.set_proof_tier(ProofTier::Fast).expect("tier");
    broker
        .set_inherit_workspace_consent(true)
        .expect("inherit consent");

    let coord = MemberName::coordinator();
    for (name, role) in [
        ("ui-builder", RoleId::Builder),
        ("critic", RoleId::VisualCritic),
    ] {
        broker
            .add_worker(
                &coord,
                AddWorkerParams {
                    name: name.to_owned(),
                    role,
                    brief: format!("Role {name}"),
                    model: None,
                    workspace: WorkspaceMode::Inherit,
                    channels: vec!["main".to_owned()],
                    fork: None,
                    owned_paths: Vec::new(),
                },
            )
            .expect("add worker");
    }

    let critic = MemberName::parse_any("critic").expect("name");
    broker.run_checks(&critic, None, true, None).expect("check");
    broker
        .record_qa_signoff(&critic, None, true, "Visual layout clean", "", vec![])
        .expect("signoff");

    assert!(
        broker
            .post_message_with_gate(&coord, Some("main"), "[done] UI done", None)
            .is_err()
    );

    let overridden = broker
        .post_message_with_gate(
            &coord,
            Some("main"),
            "[done] UI done with owner waiver",
            Some("Owner verified UI manually on desktop"),
        )
        .expect("audited override should succeed");
    assert!(
        overridden
            .text
            .contains("[gate-override: Owner verified UI manually on desktop]")
    );
}

#[test]
fn interactive_qa_grades_cls_network_steps_and_api_smoke_strictly() {
    let base_check = || InteractiveViewportCheck {
        name: "desktop-dark".to_owned(),
        width: 1440,
        height: 900,
        color_scheme: ColorScheme::Dark,
        screenshot_path: "/tmp/qa/desktop-dark.png".to_owned(),
        console_errors: Vec::new(),
        page_errors: Vec::new(),
        broken_images: Vec::new(),
        failed_requests: Vec::new(),
        step_errors: Vec::new(),
        extra_screenshots: Vec::new(),
        horizontal_overflow_px: 0,
        cls: Some(0.02),
    };

    let ok = grade_interactive_qa_report(
        "http://127.0.0.1:7742",
        vec![base_check()],
        vec![ApiSmokeResult {
            method: "GET".to_owned(),
            url: "http://127.0.0.1:7742/health".to_owned(),
            expected_status: 200,
            actual_status: Some(200),
            passed: true,
            error: None,
        }],
    );
    assert_eq!(ok.status, VisualQaStatus::Pass);
    assert_eq!(ok.failures, Vec::<String>::new());

    let mut bad_cls = base_check();
    bad_cls.cls = Some(0.12);
    let r_cls = grade_interactive_qa_report("http://127.0.0.1:7742", vec![bad_cls], vec![]);
    assert_eq!(r_cls.status, VisualQaStatus::Fail);
    assert!(r_cls.failures.iter().any(|f| f.contains("CLS")));

    let mut bad_net = base_check();
    bad_net
        .failed_requests
        .push("GET http://127.0.0.1:7742/api/items -> HTTP 500".to_owned());
    let r_net = grade_interactive_qa_report("http://127.0.0.1:7742", vec![bad_net], vec![]);
    assert_eq!(r_net.status, VisualQaStatus::Fail);

    let mut bad_step = base_check();
    bad_step
        .step_errors
        .push("step #1 (click): button not found".to_owned());
    let r_step = grade_interactive_qa_report("http://127.0.0.1:7742", vec![bad_step], vec![]);
    assert_eq!(r_step.status, VisualQaStatus::Fail);

    assert!(
        validate_visual_qa_steps(&[VisualQaStep::Click {
            selector: "  ".to_owned()
        }])
        .is_err()
    );
    assert!(
        validate_api_smoke_checks(&[ApiSmokeCheck {
            method: "BREW".to_owned(),
            path: "/health".to_owned(),
            expected_status: 200,
            body_contains: None,
        }])
        .is_err()
    );
}
