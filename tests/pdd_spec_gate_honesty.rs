//! PDD Layer 1 proof suite for T3 (#16 + #17 review fixes, `Stateful`):
//! - `INV-G1`: tightened `classify_command_outcome` (`Some(0)` -> `Passed`, `Some(126|127|9009)`
//!   or Windows `cmd` `"is not recognized as an internal or external command"` ->
//!   `CommandNotRunnable`; ordinary non-zero — even mentioning `"command not found"` — and
//!   signal-killed `None` -> `TestFailed`).
//! - `INV-G2`: Windows `PATH` augmentation in `adapters::platform::augment_path_with_windows_appdata`.
//! - `INV-G3`/`INV-G4`: `lock_pdd_spec` & `record_pdd_verification` command honesty + `sh` runner.
//! - `INV-G5`: gate-override visibility via ledger & post without redundant `RunProgress` fields.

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

use swarm_runner::adapters::broker::{
    AddWorkerParams, LegacyPddVerificationArgs, RunState, SwarmBroker,
};
use swarm_runner::adapters::config::ModelsConfig;
use swarm_runner::adapters::platform::augment_path_with_windows_appdata;
use swarm_runner::core::completion::{ProofKind, SpecCommandOutcome, classify_command_outcome};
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
    MemberName::parse_any(raw).expect("valid member")
}

struct BrokerFixture {
    _tmp: TempDir,
    repo: std::path::PathBuf,
    broker: SwarmBroker,
    head: String,
}

fn setup_broker() -> BrokerFixture {
    let tmp = TempDir::new().expect("tempdir");
    let (repo, run_dir) = (tmp.path().join("repo"), tmp.path().join("run"));
    fs::create_dir_all(&repo).expect("mkdir");
    fs::create_dir_all(&run_dir).expect("mkdir");
    git(&repo, &["init", "-q"]);
    fs::write(repo.join("README.md"), "# t3\n").expect("README");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "initial"]);
    let head = git(&repo, &["rev-parse", "HEAD"]);

    let (broker, _) = SwarmBroker::open_in_memory_with_models_config(
        repo.clone(),
        run_dir,
        ModelsConfig::default(),
    )
    .expect("broker");
    broker
        .set_workflow_mode(WorkflowMode::Standard)
        .expect("mode");
    broker.set_proof_tier(ProofTier::Standard).expect("tier");
    broker
        .set_inherit_workspace_consent(true)
        .expect("inherit consent");

    let coord = MemberName::coordinator();
    for (name, role) in [
        ("spec-auth", RoleId::SpecAuthor),
        ("rev-1", RoleId::Reviewer),
        ("qa-1", RoleId::Qa),
        ("builder-1", RoleId::Builder),
    ] {
        let params = AddWorkerParams {
            name: name.to_owned(),
            role,
            brief: format!("T3 {name}"),
            model: None,
            workspace: WorkspaceMode::Inherit,
            channels: vec!["main".to_owned()],
            fork: None,
            owned_paths: Vec::new(),
        };
        broker.add_worker(&coord, params).expect("add worker");
    }
    BrokerFixture {
        _tmp: tmp,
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
            Some(ProofTier::Standard),
            Some(test_cmd.to_owned()),
            build_cmd.map(ToOwned::to_owned),
        )
        .expect("submit");
    fix.broker
        .approve_invariants_as_member(&rev, id)
        .expect("approve");
}

fn l1_pass() -> LegacyPddVerificationArgs {
    LegacyPddVerificationArgs {
        l1_pass: Some(true),
        ..LegacyPddVerificationArgs::default()
    }
}

#[test]
fn inv_g1_classify_command_outcome_tightened_examples() {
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
        (Some(1), "assertion `left == right` failed"),
        (Some(101), "panicked at 'not yet implemented'"),
        (Some(1), "sh: npm: command not found"),
        (Some(101), "assertion failed: expected COMMAND NOT FOUND"),
        (None, "killed by signal 9"),
        (None, ""),
    ] {
        assert_eq!(
            classify_command_outcome(code, tail),
            SpecCommandOutcome::TestFailed,
            "({code:?}, {tail:?})"
        );
    }
    for (code, output) in [
        (Some(126), "sh: ./script: Permission denied"),
        (Some(127), "sh: 1: npm: command not found"),
        (
            Some(9009),
            "'npm' is not recognized as an internal or external command",
        ),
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
    #![proptest_config(ProptestConfig { cases: 64, rng_seed: RngSeed::Fixed(0x5A17_0017_0002), failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn inv_g1_proptest_tightened_classification_laws(
        bad_code in prop_oneof![Just(Some(126)), Just(Some(127)), Just(Some(9009))],
        ok_code in (1i32..255).prop_filter("exclude 126/127", |c| *c != 126 && *c != 127),
        tail in "[A-Za-z0-9 _.:/()=-]{0,60}",
        cmd_marker in prop_oneof![
            Just("is not recognized as an internal or external command"),
            Just("IS NOT RECOGNIZED AS AN INTERNAL OR EXTERNAL COMMAND"),
        ],
        posix_text in prop_oneof![Just("command not found"), Just("Command Not Found")],
    ) {
        let with_cmd = format!("{tail} {cmd_marker}");
        let with_posix = format!("{tail} {posix_text}");
        prop_assert_eq!(classify_command_outcome(Some(0), &tail), SpecCommandOutcome::Passed);
        prop_assert_eq!(classify_command_outcome(Some(0), &with_cmd), SpecCommandOutcome::Passed);

        for (c, out) in [(bad_code, tail.as_str()), (Some(ok_code), with_cmd.as_str())] {
            match classify_command_outcome(c, out) {
                SpecCommandOutcome::CommandNotRunnable { code, reason } => {
                    prop_assert_eq!(code, c);
                    prop_assert!(!reason.trim().is_empty());
                }
                other => prop_assert!(false, "expected CommandNotRunnable, got {other:?}"),
            }
        }
        prop_assert_eq!(classify_command_outcome(None, &tail), SpecCommandOutcome::TestFailed);
        prop_assert_eq!(classify_command_outcome(None, &with_posix), SpecCommandOutcome::TestFailed);
        if !tail.to_ascii_lowercase().contains("is not recognized as an internal or external command") {
            prop_assert_eq!(classify_command_outcome(Some(ok_code), &tail), SpecCommandOutcome::TestFailed);
            prop_assert_eq!(classify_command_outcome(Some(ok_code), &with_posix), SpecCommandOutcome::TestFailed);
        }
    }

    #[test]
    fn inv_g2_proptest_platform_windows_path_augmentation(
        segs in prop::collection::vec("[A-Za-z]:\\\\[A-Za-z0-9 _-]{1,20}", 0..5),
        user in "[a-z][a-z0-9_]{1,10}",
    ) {
        let current = segs.join(";");
        let home = format!(r"C:\Users\{user}");
        let appdata = format!(r"C:\Users\{user}\AppData\Roaming");
        let npm_dir = format!(r"{appdata}\npm");
        let first = augment_path_with_windows_appdata(&current, Some(&home), Some(&appdata), true);
        let second = augment_path_with_windows_appdata(&first, Some(&home), Some(&appdata), true);
        prop_assert_eq!(&first, &second);
        let parts: Vec<&str> = first.split(';').collect();
        for (i, a) in parts.iter().enumerate() {
            prop_assert!(!a.trim().is_empty());
            for b in &parts[i + 1..] { prop_assert!(!a.eq_ignore_ascii_case(b)); }
        }
        for req in [r"C:\Program Files\nodejs", r"C:\Program Files\Git\cmd", npm_dir.as_str()] {
            prop_assert!(parts.iter().any(|p| p.eq_ignore_ascii_case(req)), "missing {req} in {first}");
        }
    }
}

#[test]
fn inv_g2_platform_windows_path_augmentation_includes_node_git_npm_cargo_bun() {
    let (home, appdata) = (
        Some(r"C:\Users\alice\"),
        Some(r"C:\Users\alice\AppData\Roaming\"),
    );
    let out = augment_path_with_windows_appdata(
        r"C:\Windows\System32;c:\program files\nodejs; ;C:\Custom Tools\bin;C:\Windows\Temp\junk",
        home,
        appdata,
        true,
    );
    let entries: Vec<&str> = out.split(';').collect();
    assert!(entries.iter().all(|e| !e.trim().is_empty()) && entries[0] == r"C:\Windows\System32");
    assert!(entries.contains(&r"C:\Custom Tools\bin"));
    let node_count = entries
        .iter()
        .filter(|e| e.eq_ignore_ascii_case(r"C:\Program Files\nodejs"))
        .count();
    assert_eq!(node_count, 1);
    for want in [
        r"C:\Program Files\nodejs",
        r"C:\Program Files\Git\cmd",
        r"C:\Users\alice\AppData\Roaming\npm",
        r"C:\Users\alice\.cargo\bin",
        r"C:\Users\alice\.bun\bin",
        r"C:\Users\alice\.local\bin",
    ] {
        assert!(
            entries.iter().any(|e| e.eq_ignore_ascii_case(want)),
            "missing {want} in {out}"
        );
    }
    assert_eq!(
        augment_path_with_windows_appdata(&out, home, appdata, true),
        out
    );
}

#[test]
fn inv_g3_lock_spec_refuses_non_runnable_but_locks_real_and_signal_failures() {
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
        let err = lock(id).expect_err("non-runnable").to_string();
        assert!(
            err.to_ascii_lowercase().contains("could not run"),
            "{id}: {err}"
        );
        let specs = fix.broker.list_pdd_specs().expect("list");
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
    let hollow_err = lock("hollow-cmd").expect_err("hollow").to_string();
    assert!(
        hollow_err.to_ascii_lowercase().contains("hollow"),
        "{hollow_err}"
    );

    for (id, cmd) in [
        ("real-fail", "echo assertion failed && exit 1"),
        (
            "text-fail",
            "echo 'test asserts command not found' && exit 1",
        ),
    ] {
        submit_and_approve(&fix, id, cmd, None);
        let locked = lock(id).expect("genuine failure must lock");
        assert_eq!(locked.locked_commit.as_deref(), Some(fix.head.as_str()));
    }

    #[cfg(unix)]
    {
        submit_and_approve(&fix, "signal-fail", "kill -9 $$", None);
        let locked = lock("signal-fail").expect("signal-killed test must lock");
        assert_eq!(locked.locked_commit.as_deref(), Some(fix.head.as_str()));
    }
}

#[test]
fn inv_g4_record_verification_uses_sh_and_distinguishes_non_runnable() {
    let fix = setup_broker();
    let coord = MemberName::coordinator();
    let qa = member("qa-1");
    let verify = |id: &str| fix.broker.record_pdd_verification(&qa, id, &l1_pass());

    submit_and_approve(
        &fix,
        "unrunnable-l1",
        "if [ -f trigger-unrunnable ]; then definitely-not-a-real-command-xyz; else exit 1; fi",
        None,
    );
    submit_and_approve(
        &fix,
        "failing-l1",
        "echo 'expected command not found' && exit 1",
        None,
    );
    submit_and_approve(
        &fix,
        "sh-pass-l1",
        r#"test -f trigger-pass && if [ -n "$PATH" ]; then echo ok; fi"#,
        None,
    );
    for id in ["unrunnable-l1", "failing-l1", "sh-pass-l1"] {
        fix.broker
            .lock_pdd_spec(&coord, id, Some(fix.head.clone()))
            .expect("lock spec");
    }

    fs::write(fix.repo.join("trigger-unrunnable"), "1").expect("marker");
    let e1 = verify("unrunnable-l1").expect_err("fail L1").to_string();
    assert!(e1.to_ascii_lowercase().contains("could not run"), "{e1}");

    let e2 = verify("failing-l1").expect_err("fail L1").to_string();
    assert!(!e2.to_ascii_lowercase().contains("could not run"), "{e2}");

    fs::write(fix.repo.join("trigger-pass"), "1").expect("marker");
    let ok = verify("sh-pass-l1").expect("POSIX sh command must pass L1");
    assert_eq!(ok.spec_id, "sh-pass-l1");
    let ledger = fix.broker.get_verification_ledger().expect("ledger");
    assert!(ledger.proofs.iter().any(|p| {
        p.kind == ProofKind::SpecTests && p.spec_id() == Some("sh-pass-l1") && p.passed
    }));
}

#[test]
fn inv_g5_gate_override_uses_ledger_and_post_without_redundant_run_progress_fields() {
    let fix = setup_broker();
    let coord = MemberName::coordinator();
    let now = Utc::now();
    let assert_lean = |val: &serde_json::Value| {
        for k in [
            "gate_overridden",
            "gate_override_reason",
            "completion_summary",
        ] {
            assert!(
                val.get(k).is_none(),
                "RunProgress must not carry '{k}': {val}"
            );
        }
    };

    let before = fix
        .broker
        .run_progress(&[], &RunState::live(), now)
        .expect("before");
    assert_lean(&serde_json::to_value(&before).expect("json"));

    let reason = "work lives in external upstream repo";
    let post = fix
        .broker
        .post_message_with_gate(&coord, Some("main"), "[done] Override", Some(reason))
        .expect("post");
    assert!(post.text.contains(&format!("[gate-override: {reason}]")));
    let ledger = fix.broker.get_verification_ledger().expect("ledger");
    assert_eq!(ledger.gate_override_reason.as_deref(), Some(reason));

    let after = fix
        .broker
        .run_progress(&[], &RunState::ended("completed", Some(now)), now)
        .expect("after");
    assert_lean(&serde_json::to_value(&after).expect("json"));
}

#[cfg(windows)]
#[test]
fn windows_spec_runner_uses_sh_with_augmented_path() {
    const PASS_SHIM: &str = "@echo off\r\necho shim-ok\r\nexit /b 0\r\n";
    let fix = setup_broker();
    let (coord, qa) = (MemberName::coordinator(), member("qa-1"));
    let spaced = fix.repo.join("tool dir");
    fs::create_dir_all(&spaced).expect("mkdir");
    fs::write(fix.repo.join("pass-shim.cmd"), PASS_SHIM).expect("pass");
    fs::write(spaced.join("pass-shim.cmd"), PASS_SHIM).expect("spaced");
    fs::write(
        fix.repo.join("fail-shim.cmd"),
        "@echo off\r\necho fail\r\nexit /b 1\r\n",
    )
    .expect("fail");
    git(&fix.repo, &["add", "."]);
    git(&fix.repo, &["commit", "-q", "-m", "add windows cmd shims"]);
    let head = git(&fix.repo, &["rev-parse", "HEAD"]);

    submit_and_approve(&fix, "win-fail-shim", "./fail-shim.cmd", None);
    let locked = fix
        .broker
        .lock_pdd_spec(&coord, "win-fail-shim", Some(head.clone()))
        .expect("lock");
    assert_eq!(locked.locked_commit.as_deref(), Some(head.as_str()));

    for (id, cmd) in [
        (
            "win-sh-syntax",
            r#"test -f win-go && if [ -n "$PATH" ]; then echo sh-ok; fi"#,
        ),
        ("win-pass-shim", "test -f win-go && ./pass-shim.cmd"),
        (
            "win-quoted-space-shim",
            r#"test -f win-go && "./tool dir/pass-shim.cmd""#,
        ),
        ("win-npm-version", "test -f win-go && npm --version"),
    ] {
        submit_and_approve(&fix, id, cmd, None);
        fix.broker
            .lock_pdd_spec(&coord, id, Some(head.clone()))
            .expect("lock windows spec");
    }
    fs::write(fix.repo.join("win-go"), "1").expect("marker");
    for id in [
        "win-sh-syntax",
        "win-pass-shim",
        "win-quoted-space-shim",
        "win-npm-version",
    ] {
        let ok = fix
            .broker
            .record_pdd_verification(&qa, id, &l1_pass())
            .expect("Windows sh must pass L1");
        assert_eq!(ok.spec_id, id);
        let ledger = fix.broker.get_verification_ledger().expect("ledger");
        assert!(
            ledger
                .proofs
                .iter()
                .any(|p| { p.kind == ProofKind::SpecTests && p.spec_id() == Some(id) && p.passed })
        );
    }
    fs::remove_file(fix.repo.join("win-go")).expect("cleanup marker");

    submit_and_approve(
        &fix,
        "win-missing",
        "definitely-not-a-real-command-xyz",
        None,
    );
    let err = fix
        .broker
        .lock_pdd_spec(&coord, "win-missing", Some(head))
        .expect_err("refuse")
        .to_string();
    assert!(err.to_ascii_lowercase().contains("could not run"), "{err}");
}
