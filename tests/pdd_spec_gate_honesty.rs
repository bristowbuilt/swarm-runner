//! PDD Layer 1 proof suite for T5 (#16 + #17, `Stateful`):
//! - `INV-G1`: `classify_command_outcome` (`Some(0)` -> `Passed`, `None`/`126`/`127`/`9009`/
//!   shell-not-found -> `CommandNotRunnable`, ordinary non-zero -> `TestFailed`).
//! - `INV-G2`: `spec_command_program_and_args` + `augment_windows_spec_path`.
//! - `INV-G3`/`INV-G4`: `SwarmBroker::lock_pdd_spec` & `record_pdd_verification` command honesty.
//! - `INV-G5`: `summarize_completion` & `SwarmBroker::run_progress` gate-override visibility.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "PDD proof suite assertions use expect/unwrap/panic for counterexample diagnostics"
)]

use std::{fs, path::Path, process::Command};

use chrono::Utc;
use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use tempfile::TempDir;

use swarm_runner::adapters::broker::{AddWorkerParams, RunState, SwarmBroker};
use swarm_runner::adapters::config::ModelsConfig;
use swarm_runner::core::completion::{
    PddVerificationUpdate, SpecCommandOutcome, VerificationLedger, augment_windows_spec_path,
    classify_command_outcome, spec_command_program_and_args, summarize_completion,
};
use swarm_runner::core::pdd::LayerStatus;
use swarm_runner::core::types::{MemberName, ProofTier, RoleId, WorkflowMode, WorkspaceMode};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=pdd", "-c", "user.email=pdd@test.local"])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git");
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn member(raw: &str) -> MemberName {
    MemberName::parse_any(raw).expect("valid member name")
}

struct BrokerFixture {
    _tmp: TempDir,
    #[cfg(windows)]
    repo: std::path::PathBuf,
    broker: SwarmBroker,
    head: String,
}

fn setup_broker() -> BrokerFixture {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    let run_dir = tmp.path().join("run");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&run_dir).expect("mkdir run");
    git(&repo, &["init", "-q"]);
    fs::write(repo.join("README.md"), "# t5\n").expect("write README");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "initial"]);
    let head = git(&repo, &["rev-parse", "HEAD"]);

    let (broker, _) = SwarmBroker::open_in_memory_with_models_config(
        repo.clone(),
        run_dir,
        ModelsConfig::default(),
    )
    .expect("broker");
    broker.set_workflow_mode(WorkflowMode::Standard).expect("m");
    broker.set_proof_tier(ProofTier::Stateful).expect("tier");

    let coord = MemberName::coordinator();
    for (name, role) in [
        ("spec-auth", RoleId::SpecAuthor),
        ("rev-1", RoleId::Reviewer),
        ("qa-1", RoleId::Qa),
        ("builder-1", RoleId::Builder),
    ] {
        broker
            .add_worker(
                &coord,
                AddWorkerParams {
                    name: name.to_owned(),
                    role,
                    brief: format!("T5 {name}"),
                    model: None,
                    workspace: WorkspaceMode::Inherit,
                    channels: vec!["main".to_owned()],
                    fork: None,
                    owned_paths: Vec::new(),
                },
            )
            .expect("add worker");
    }
    BrokerFixture {
        _tmp: tmp,
        #[cfg(windows)]
        repo,
        broker,
        head,
    }
}

fn submit_and_approve(fix: &BrokerFixture, id: &str, test_cmd: &str, build_cmd: Option<&str>) {
    let (auth, rev) = (member("spec-auth"), member("rev-1"));
    fix.broker
        .submit_pdd_spec(
            &auth,
            id.to_owned(),
            vec!["INV-G: spec honesty".to_owned()],
            vec!["tests/pdd_spec_gate_honesty.rs".to_owned()],
            Some(ProofTier::Stateful),
            Some(test_cmd.to_owned()),
            build_cmd.map(ToOwned::to_owned),
        )
        .expect("submit spec");
    fix.broker
        .approve_invariants_as_member(&rev, id)
        .expect("approve");
}

fn l1_pass_update() -> PddVerificationUpdate {
    PddVerificationUpdate {
        l1_invariants: Some(LayerStatus::Pass),
        ..PddVerificationUpdate::default()
    }
}

#[test]
fn inv_g1_classify_command_outcome_examples() {
    for tail in [
        "",
        "test command not found ok\nis not recognized as an internal or external command",
    ] {
        assert_eq!(
            classify_command_outcome(Some(0), tail),
            SpecCommandOutcome::Passed
        );
    }
    for (code, tail) in [
        (1, "assertion `left == right` failed"),
        (101, "panicked at 'not yet implemented'"),
    ] {
        assert_eq!(
            classify_command_outcome(Some(code), tail),
            SpecCommandOutcome::TestFailed
        );
    }
    for (code, output) in [
        (None, "spawn failed: No such file or directory"),
        (Some(126), "sh: ./script: Permission denied"),
        (Some(127), "sh: 1: npm: command not found"),
        (
            Some(9009),
            "'npm' is not recognized as an internal or external command",
        ),
        (Some(1), "sh: npm: COMMAND NOT FOUND"),
        (
            Some(1),
            "'foo' is not recognized as an internal or external command,\r\noperable program or batch file.",
        ),
    ] {
        match classify_command_outcome(code, output) {
            SpecCommandOutcome::CommandNotRunnable { code: got, reason } => {
                assert_eq!(got, code);
                assert_ne!(reason.trim(), "");
            }
            other => {
                panic!("expected CommandNotRunnable for ({code:?}, {output:?}), got {other:?}")
            }
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        rng_seed: RngSeed::Fixed(0x5A17_0017_0001),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn inv_g1_proptest_classification_laws(
        bad_code in prop_oneof![Just(None), Just(Some(126)), Just(Some(127)), Just(Some(9009))],
        ok_fail_code in (1i32..255).prop_filter("exclude 126/127", |c| *c != 126 && *c != 127),
        tail in "[A-Za-z0-9 _.:/()=-]{0,60}",
        marker in prop_oneof![
            Just("command not found"),
            Just("Command Not Found"),
            Just("is not recognized as an internal or external command"),
            Just("IS NOT RECOGNIZED AS AN INTERNAL OR EXTERNAL COMMAND"),
        ],
    ) {
        let nf = format!("{tail} {marker}");
        prop_assert_eq!(classify_command_outcome(Some(0), &tail), SpecCommandOutcome::Passed);
        prop_assert_eq!(classify_command_outcome(Some(0), &nf), SpecCommandOutcome::Passed);

        match classify_command_outcome(bad_code, &tail) {
            SpecCommandOutcome::CommandNotRunnable { code, reason } => {
                prop_assert_eq!(code, bad_code);
                prop_assert!(!reason.trim().is_empty());
            }
            other => prop_assert!(false, "expected CommandNotRunnable, got {other:?}"),
        }
        match classify_command_outcome(Some(ok_fail_code), &nf) {
            SpecCommandOutcome::CommandNotRunnable { code, reason } => {
                prop_assert_eq!(code, Some(ok_fail_code));
                prop_assert!(!reason.trim().is_empty());
            }
            other => prop_assert!(false, "expected CommandNotRunnable, got {other:?}"),
        }
        let lower = tail.to_ascii_lowercase();
        if !lower.contains("command not found")
            && !lower.contains("is not recognized as an internal or external command")
        {
            prop_assert_eq!(classify_command_outcome(Some(ok_fail_code), &tail), SpecCommandOutcome::TestFailed);
        }
    }

    #[test]
    fn inv_g2_proptest_command_and_windows_path(
        cmd in "[A-Za-z0-9 _./:\\\\\"'-]{1,80}",
        is_windows in any::<bool>(),
        segs in prop::collection::vec("[A-Za-z]:\\\\[A-Za-z0-9 _-]{1,20}", 0..5),
        user in "[a-z][a-z0-9_]{1,10}",
    ) {
        let (prog, args) = spec_command_program_and_args(&cmd, is_windows);
        if is_windows {
            prop_assert!(prog.eq_ignore_ascii_case("cmd.exe"));
            prop_assert_eq!(args.len(), 4);
            prop_assert_eq!(args[0].to_ascii_lowercase(), "/d");
            prop_assert_eq!(args[1].to_ascii_lowercase(), "/s");
            prop_assert_eq!(args[2].to_ascii_lowercase(), "/c");
            prop_assert_eq!(&args[3], &cmd);
        } else {
            prop_assert_eq!(prog, "sh");
            prop_assert_eq!(args, vec!["-c".to_owned(), cmd]);
        }

        let current = segs.join(";");
        let home = format!(r"C:\Users\{user}");
        let appdata = format!(r"C:\Users\{user}\AppData\Roaming");
        let npm_dir = format!(r"{appdata}\npm");
        let first = augment_windows_spec_path(&current, Some(&home), Some(&appdata), None);
        let second = augment_windows_spec_path(&first, Some(&home), Some(&appdata), None);
        prop_assert_eq!(&first, &second);
        let parts: Vec<&str> = first.split(';').collect();
        for (i, a) in parts.iter().enumerate() {
            prop_assert!(!a.trim().is_empty());
            for b in &parts[i + 1..] {
                prop_assert!(!a.eq_ignore_ascii_case(b));
            }
        }
        prop_assert!(parts.iter().any(|p| p.eq_ignore_ascii_case(r"C:\Program Files\nodejs")));
        prop_assert!(parts.iter().any(|p| p.eq_ignore_ascii_case(&npm_dir)));
    }

    #[test]
    fn inv_g5_proptest_summarize_completion(reason in "[A-Za-z0-9][A-Za-z0-9 .,:/_-]{9,60}") {
        let overridden = VerificationLedger {
            gate_override_reason: Some(format!("  {reason}  ")),
            ..VerificationLedger::default()
        };
        let summary = summarize_completion(&overridden);
        prop_assert!(summary.gate_overridden);
        prop_assert_eq!(summary.gate_override_reason.as_deref(), Some(reason.trim()));
        prop_assert!(summary.summary_line.to_ascii_lowercase().contains("override"));
        prop_assert!(summary.summary_line.contains(reason.trim()));

        let clean = summarize_completion(&VerificationLedger::default());
        prop_assert!(!clean.gate_overridden);
        prop_assert_eq!(clean.gate_override_reason, None);
        prop_assert!(!clean.summary_line.to_ascii_lowercase().contains("override"));
    }
}

#[test]
fn inv_g2_spec_command_program_and_args_and_windows_path() {
    let cmd = r#""C:\Program Files\nodejs\npm.cmd" --prefix "my server" run typecheck"#;
    assert_eq!(
        spec_command_program_and_args(cmd, false),
        ("sh".to_owned(), vec!["-c".to_owned(), cmd.to_owned()])
    );
    let (win_prog, win_args) = spec_command_program_and_args(cmd, true);
    assert!(win_prog.eq_ignore_ascii_case("cmd.exe"));
    assert_eq!(win_args, vec!["/d", "/s", "/c", cmd]);

    let (home, appdata, pf) = (
        Some(r"C:\Users\alice\"),
        Some(r"C:\Users\alice\AppData\Roaming\"),
        Some(r"C:\Program Files"),
    );
    let out = augment_windows_spec_path(
        r"C:\Windows\System32;c:\program files\nodejs; ;C:\Custom Tools\bin",
        home,
        appdata,
        pf,
    );
    let entries: Vec<&str> = out.split(';').collect();
    assert!(entries.iter().all(|e| !e.trim().is_empty()));
    assert_eq!(entries[0], r"C:\Windows\System32");
    assert!(entries.contains(&r"C:\Custom Tools\bin"));
    assert_eq!(
        entries
            .iter()
            .filter(|e| e.eq_ignore_ascii_case(r"C:\Program Files\nodejs"))
            .count(),
        1
    );
    for expected in [
        r"C:\Program Files\Git\cmd",
        r"C:\Users\alice\AppData\Roaming\npm",
        r"C:\Users\alice\.cargo\bin",
        r"C:\Users\alice\.bun\bin",
        r"C:\Users\alice\.local\bin",
    ] {
        assert!(entries.iter().any(|e| e.eq_ignore_ascii_case(expected)));
    }
    assert_eq!(augment_windows_spec_path(&out, home, appdata, pf), out);
}

#[test]
fn inv_g3_lock_spec_refuses_non_runnable_but_locks_real_failure() {
    let fix = setup_broker();
    let coord = MemberName::coordinator();
    let lock = |id: &str| fix.broker.lock_pdd_spec(&coord, id, Some(fix.head.clone()));

    for (id, test_cmd, build_cmd) in [
        ("missing-cmd", "definitely-not-a-real-command-xyz", None),
        ("exit-127", "exit 127", None),
        ("exit-126", "exit 126", None),
        (
            "missing-build",
            "exit 1",
            Some("definitely-not-a-real-command-xyz"),
        ),
    ] {
        submit_and_approve(&fix, id, test_cmd, build_cmd);
        let err = lock(id)
            .expect_err("non-runnable must be refused")
            .to_string();
        assert!(
            err.to_ascii_lowercase().contains("could not run"),
            "{id}: {err}"
        );
        let specs = fix.broker.list_pdd_specs().expect("list specs");
        assert!(
            specs
                .iter()
                .find(|s| s.spec_id == id)
                .expect("spec")
                .locked_commit
                .is_none()
        );
    }

    submit_and_approve(&fix, "hollow-cmd", "echo ok", None);
    let err = lock("hollow-cmd")
        .expect_err("hollow must be refused")
        .to_string();
    assert!(err.to_ascii_lowercase().contains("hollow"), "{err}");

    submit_and_approve(&fix, "real-fail", "echo assertion failed && exit 1", None);
    let locked = lock("real-fail").expect("genuine failure must lock");
    assert_eq!(locked.locked_commit.as_deref(), Some(fix.head.as_str()));
}

#[test]
fn inv_g4_record_verification_reports_non_runnable_explicitly() {
    let fix = setup_broker();
    let qa = member("qa-1");
    let verify = |id: &str| {
        fix.broker
            .record_pdd_verification(&qa, id, &l1_pass_update())
    };

    submit_and_approve(
        &fix,
        "unrunnable-l1",
        "definitely-not-a-real-command-xyz",
        None,
    );
    let err = verify("unrunnable-l1")
        .expect_err("must fail L1")
        .to_string();
    assert!(err.to_ascii_lowercase().contains("could not run"), "{err}");

    submit_and_approve(&fix, "failing-l1", "exit 1", None);
    let err = verify("failing-l1").expect_err("must fail L1").to_string();
    assert!(!err.to_ascii_lowercase().contains("could not run"), "{err}");

    submit_and_approve(&fix, "passing-l1", "echo ok", None);
    let verified = verify("passing-l1").expect("passing command must record L1 Pass");
    assert_eq!(verified.verification.l1_invariants, LayerStatus::Pass);
}

#[test]
fn inv_g5_run_progress_surfaces_gate_override_reason() {
    let fix = setup_broker();
    let coord = MemberName::coordinator();
    let now = Utc::now();

    let before = fix
        .broker
        .run_progress(&[], &RunState::live(), now)
        .expect("before");
    assert!(!before.gate_overridden && !before.completion_summary.gate_overridden);
    assert_eq!(before.gate_override_reason, None);

    let reason = "work lives in external upstream repo";
    fix.broker
        .post_message_with_gate(
            &coord,
            Some("main"),
            "[done] Closing with override",
            Some(reason),
        )
        .expect("override close succeeds");

    let after = fix
        .broker
        .run_progress(&[], &RunState::ended("completed", Some(now)), now)
        .expect("after");
    assert!(after.gate_overridden && after.completion_summary.gate_overridden);
    assert_eq!(after.gate_override_reason.as_deref(), Some(reason));
    assert_eq!(
        after.completion_summary.gate_override_reason.as_deref(),
        Some(reason)
    );
    assert!(after.completion_summary.summary_line.contains(reason));

    let json = serde_json::to_value(&after).expect("serialize RunProgress");
    assert_eq!(json["gate_overridden"], serde_json::json!(true));
    assert_eq!(json["gate_override_reason"], serde_json::json!(reason));
    assert_eq!(
        json["completion_summary"]["gate_override_reason"],
        serde_json::json!(reason)
    );
}

#[cfg(windows)]
#[test]
fn windows_spec_runner_executes_cmd_shim_and_npm_without_127() {
    const PASS_SHIM: &str = "@echo off\r\necho shim-ok\r\nexit /b 0\r\n";
    let fix = setup_broker();
    let (coord, qa) = (MemberName::coordinator(), member("qa-1"));
    let spaced_dir = fix.repo.join("tool dir");
    fs::create_dir_all(&spaced_dir).expect("mkdir tool dir");
    fs::write(fix.repo.join("pass-shim.cmd"), PASS_SHIM).expect("pass-shim.cmd");
    fs::write(spaced_dir.join("pass-shim.cmd"), PASS_SHIM).expect("spaced pass-shim.cmd");
    fs::write(
        fix.repo.join("fail-shim.cmd"),
        "@echo off\r\necho assertion failed\r\nexit /b 1\r\n",
    )
    .expect("fail-shim.cmd");
    git(&fix.repo, &["add", "."]);
    git(&fix.repo, &["commit", "-q", "-m", "add windows cmd shims"]);
    let head = git(&fix.repo, &["rev-parse", "HEAD"]);

    submit_and_approve(&fix, "win-fail-shim", "fail-shim.cmd", None);
    let locked = fix
        .broker
        .lock_pdd_spec(&coord, "win-fail-shim", Some(head.clone()))
        .expect("failing .cmd shim must lock");
    assert_eq!(locked.locked_commit.as_deref(), Some(head.as_str()));

    for (id, cmd) in [
        ("win-pass-shim", "pass-shim.cmd"),
        ("win-quoted-space-shim", r#""tool dir\pass-shim.cmd""#),
        ("win-npm-version", "npm --version"),
    ] {
        submit_and_approve(&fix, id, cmd, None);
        let verified = fix
            .broker
            .record_pdd_verification(&qa, id, &l1_pass_update())
            .expect("Windows spec command must pass L1 without exit 127");
        assert_eq!(verified.verification.l1_invariants, LayerStatus::Pass);
    }

    submit_and_approve(
        &fix,
        "win-missing",
        "definitely-not-a-real-command-xyz",
        None,
    );
    let err = fix
        .broker
        .lock_pdd_spec(&coord, "win-missing", Some(head))
        .expect_err("missing command on Windows must be refused")
        .to_string();
    assert!(err.to_ascii_lowercase().contains("could not run"), "{err}");
}
