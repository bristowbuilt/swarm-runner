#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "integration tests use expect/unwrap for explicit failure diagnostics"
)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

use swarm_runner::adapters::broker::{AddWorkerParams, SwarmBroker};
use swarm_runner::adapters::config::ProjectConfig;
use swarm_runner::adapters::jigs::{CheckStatus, run_check_suite_with_mode};
use swarm_runner::adapters::packs_loader::PacksLoader;
use swarm_runner::core::check_mode::CheckMode;
use swarm_runner::core::providers::ModelsConfig;
use swarm_runner::core::types::{MemberName, RoleId, WorkflowMode, WorkspaceMode};

fn init_git_repo(dir: &Path) {
    fs::create_dir_all(dir).expect("mkdir");
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "r3@test.local"][..],
        &["config", "user.name", "R3 Test"][..],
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
    fs::write(dir.join("README.md"), "# r3\n").expect("readme");
    assert!(
        Command::new("git")
            .args(["add", "."])
            .current_dir(dir)
            .status()
            .expect("add")
            .success()
    );
    assert!(
        Command::new("git")
            .args(["commit", "-q", "-m", "init"])
            .current_dir(dir)
            .status()
            .expect("commit")
            .success()
    );
}

#[test]
fn done_gate_rejects_fast_only_check_and_requires_full_check_on_head() {
    let tmp = TempDir::new().expect("tempdir");
    init_git_repo(tmp.path());

    let (broker, _tok) = SwarmBroker::open_in_memory_with_models_config(
        tmp.path().to_path_buf(),
        tmp.path().to_path_buf(),
        ModelsConfig::default(),
    )
    .expect("broker");
    let coord = MemberName::coordinator();
    broker
        .set_workflow_mode(WorkflowMode::QuickFix)
        .expect("quick_fix");
    broker
        .set_inherit_workspace_consent(true)
        .expect("inherit consent");

    broker
        .add_worker(
            &coord,
            AddWorkerParams {
                name: "builder-1".to_owned(),
                role: RoleId::Builder,
                brief: "Edit file".to_owned(),
                workspace: WorkspaceMode::Inherit,
                model: None,
                channels: Vec::new(),
                fork: None,
                owned_paths: Vec::new(),
            },
        )
        .expect("add builder");
    let qa = broker
        .add_worker(
            &coord,
            AddWorkerParams {
                name: "qa".to_owned(),
                role: RoleId::Qa,
                brief: "Verify".to_owned(),
                workspace: WorkspaceMode::Inherit,
                model: None,
                channels: Vec::new(),
                fork: None,
                owned_paths: Vec::new(),
            },
        )
        .expect("add qa");

    broker
        .record_qa_signoff(
            &qa.name,
            None,
            true,
            "Verified behavior",
            "Ran manual checks",
            vec!["smoke".to_owned()],
        )
        .expect("signoff");

    // 1. Run FAST check -> passes, but MUST NOT satisfy the [done] completion gate!
    let fast_report = broker
        .run_checks_with_mode(&qa.name, None, false, None, CheckMode::Fast)
        .expect("fast check");
    assert_eq!(fast_report.status, CheckStatus::Pass);
    assert_eq!(fast_report.mode, CheckMode::Fast);

    let gate_after_fast = broker.evaluate_completion_gate(None).expect("gate");
    assert!(
        !gate_after_fast.passed,
        "fast-only check must NOT satisfy [done] gate: {gate_after_fast:?}"
    );
    assert!(
        gate_after_fast
            .blockers
            .iter()
            .any(|b| b.code == "check_required" && b.detail.contains("fast")),
        "expected fast-check blocker detail, got: {:?}",
        gate_after_fast.blockers
    );

    // 2. Run FULL check -> satisfies [done] gate!
    let full_report = broker
        .run_checks_with_mode(&qa.name, None, true, None, CheckMode::Full)
        .expect("full check");
    assert_eq!(full_report.status, CheckStatus::Pass);
    assert_eq!(full_report.mode, CheckMode::Full);

    let gate_after_full = broker.evaluate_completion_gate(None).expect("gate");
    assert!(
        gate_after_full.passed,
        "full check must satisfy [done] gate: {gate_after_full:?}"
    );

    // 3. Running a subsequent passing FAST check on the same HEAD preserves the FULL pass!
    let fast_again = broker
        .run_checks_with_mode(&qa.name, None, false, None, CheckMode::Fast)
        .expect("fast again");
    assert_eq!(fast_again.status, CheckStatus::Pass);
    assert!(
        broker.evaluate_completion_gate(None).expect("gate").passed,
        "passing fast check on same HEAD must not erase full check pass"
    );
}

#[test]
fn typescript_jig_runs_typecheck_and_lint_in_parallel_and_skips_test_build_in_fast_mode() {
    // Runs in a child whose PATH starts with a folder under an empty temp home. The stand-in
    // `npm` goes there, so the check suite finds it and the test needs no Node toolchain.
    if !crate::isolated::rerun(
        "speed_r3_check_mode_jigs::typescript_jig_runs_typecheck_and_lint_in_parallel_and_skips_test_build_in_fast_mode",
    ) {
        return;
    }
    let tmp = TempDir::new().expect("tempdir");
    let proj = tmp.path().join("ts-app");
    fs::create_dir_all(&proj).expect("mkdir");

    // `npm run <script>` leaves `<script>.start`, then `<script>.ok`. Typecheck and lint each
    // wait up to 5s for the other to start, and one that sees the other started and not yet
    // finished leaves `overlap.ok`: the proof they ran at the same time. Run one after the
    // other, the first gives up waiting and the second finds the first already finished.
    let npm = Path::new(&std::env::var_os("HOME").expect("HOME")).join(".local/bin/npm");
    fs::write(
        &npm,
        r#"#!/bin/sh
[ "$1" = run ] || exit 1
: > "$2.start"
case "$2" in typecheck) other=lint;; lint) other=typecheck;; *) other=;; esac
if [ -n "$other" ]; then
  n=0
  while [ ! -e "$other.start" ] && [ "$n" -lt 50 ]; do sleep 0.1; n=$((n+1)); done
  [ -e "$other.start" ] && [ ! -e "$other.ok" ] && : > overlap.ok
fi
: > "$2.ok"
"#,
    )
    .expect("write npm stand-in");
    fs::set_permissions(&npm, fs::Permissions::from_mode(0o755)).expect("chmod");
    let pkg_json = r#"{
  "name": "r3-ts-test",
  "scripts": { "typecheck": "tsc", "lint": "eslint", "test": "vitest", "build": "vite build" }
}"#;
    fs::write(proj.join("package.json"), pkg_json).expect("write package.json");

    let mut cfg = ProjectConfig::default();
    cfg.project.jigs = vec!["typescript".to_owned()];
    let packs = PacksLoader::default_from_env_or_cwd();

    // Fast mode: typecheck + lint run in parallel; test & build are skipped.
    let fast = run_check_suite_with_mode(&proj, &cfg, &packs, None, &[], true, CheckMode::Fast);
    assert_eq!(
        fast.status,
        CheckStatus::Pass,
        "fast ts jig failed: {fast:?}"
    );
    assert!(
        proj.join("typecheck.ok").is_file(),
        "typecheck must run in fast mode"
    );
    assert!(proj.join("lint.ok").is_file(), "lint must run in fast mode");
    assert!(
        !proj.join("test.ok").exists(),
        "test must be skipped in fast mode"
    );
    assert!(
        !proj.join("build.ok").exists(),
        "build must be skipped in fast mode"
    );
    assert!(
        proj.join("overlap.ok").is_file(),
        "typecheck and lint must run at the same time"
    );

    // Full mode: runs typecheck, lint, test, AND build.
    let full = run_check_suite_with_mode(&proj, &cfg, &packs, None, &[], true, CheckMode::Full);
    assert_eq!(
        full.status,
        CheckStatus::Pass,
        "full ts jig failed: {full:?}"
    );
    assert!(proj.join("test.ok").is_file(), "test must run in full mode");
    assert!(
        proj.join("build.ok").is_file(),
        "build must run in full mode"
    );
}

#[test]
fn rust_jig_supports_fast_mode_and_auto_detects_cargo_nextest() {
    let tmp = TempDir::new().expect("tempdir");
    let fake_bin = tmp.path().join("bin");
    fs::create_dir_all(&fake_bin).expect("mkdir bin");
    let log_file = tmp.path().join("cargo.log");

    // Fake cargo + rustfmt + cargo-clippy + cargo-nextest on PATH to verify exact invocations fast.
    let fake_cargo = format!(
        "#!/bin/sh\necho \"$*\" >> \"{}\"\nexit 0\n",
        log_file.display()
    );
    for name in ["cargo", "rustfmt", "cargo-clippy", "cargo-nextest"] {
        let p = fake_bin.join(name);
        fs::write(&p, &fake_cargo).expect("write shim");
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).expect("chmod");
    }

    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("packs/jigs/rust/check");
    let orig_path = std::env::var("PATH").unwrap_or_default();
    let test_path = format!("{}:{orig_path}", fake_bin.display());

    // 1. Fast mode runs cargo fmt --check + cargo check (no clippy / no test).
    let st_fast = Command::new("sh")
        .arg(&script)
        .args(["--mode", "fast"])
        .arg(tmp.path())
        .env("PATH", &test_path)
        .status()
        .expect("run rust jig fast");
    assert!(st_fast.success());
    let fast_log = fs::read_to_string(&log_file).expect("read fast log");
    assert!(fast_log.contains("fmt --check"), "fast log: {fast_log}");
    assert!(
        fast_log.contains("check --all-targets"),
        "fast log: {fast_log}"
    );
    assert!(
        !fast_log.contains("clippy"),
        "fast must skip clippy: {fast_log}"
    );
    assert!(
        !fast_log.contains("nextest"),
        "fast must skip tests: {fast_log}"
    );

    // 2. Full mode runs fmt + clippy + auto-detected cargo nextest run!
    fs::write(&log_file, "").expect("clear log");
    let st_full = Command::new("sh")
        .arg(&script)
        .args(["--mode", "full"])
        .arg(tmp.path())
        .env("PATH", &test_path)
        .status()
        .expect("run rust jig full");
    assert!(st_full.success());
    let full_log = fs::read_to_string(&log_file).expect("read full log");
    assert!(full_log.contains("fmt --check"), "full log: {full_log}");
    assert!(
        full_log.contains("clippy --all-targets"),
        "full log: {full_log}"
    );
    assert!(
        full_log.contains("nextest run --workspace"),
        "full mode should auto-use cargo nextest when installed: {full_log}"
    );
}
