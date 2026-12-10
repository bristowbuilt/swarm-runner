//! PDD rules: a spec must fail against its outlines at lock (one command, no extra agents), and
//! only independent checkers record verification and visual QA results.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration tests assert directly"
)]

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

use swarm_runner::adapters::broker::{AddWorkerParams, LegacyPddVerificationArgs, SwarmBroker};
use swarm_runner::adapters::jigs::CheckStatus;
use swarm_runner::adapters::mcp::build_mcp_router;
use swarm_runner::adapters::store::BoardStore;
use swarm_runner::core::completion::ProofKind;
use swarm_runner::core::pdd::{InvariantSignOff, PddSpec, SignOffMode};
use swarm_runner::core::types::{MemberName, ProofTier, RoleId, WorkspaceMode};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git");
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn name(raw: &str) -> MemberName {
    MemberName::parse_any(raw).expect("name")
}

struct Setup {
    tmp: TempDir,
    repo: std::path::PathBuf,
    broker: SwarmBroker,
    head: String,
}

/// A Stateful run in a one-commit git repo, with a spec author, reviewer, qa, tester, builder
/// and helper; every worker shares the repo as its workspace.
fn setup() -> Setup {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).expect("mkdir");
    git(&repo, &["init", "-q"]);
    std::fs::write(repo.join("lib.txt"), "outline\n").expect("write");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "spec and outlines"]);
    let head = git(&repo, &["rev-parse", "HEAD"]);
    let hub_home = tmp.path().join("hub");
    let run_dir = tmp.path().join("run");
    std::fs::create_dir_all(&run_dir).expect("mkdir run");
    let (broker, _) = SwarmBroker::open_for_hub(
        repo.clone(),
        run_dir,
        &crate::with_saved_models(hub_home.clone()),
    )
    .expect("broker");
    broker.set_proof_tier(ProofTier::Standard).expect("tier");
    broker
        .set_inherit_workspace_consent(true)
        .expect("inherit consent");
    for (worker, role) in [
        ("spec-auth", RoleId::SpecAuthor),
        ("rev", RoleId::Reviewer),
        ("qa-1", RoleId::Qa),
        ("critic-1", RoleId::VisualCritic),
        ("builder-1", RoleId::Builder),
        ("helper-1", RoleId::Helper),
    ] {
        broker
            .add_worker(
                &MemberName::coordinator(),
                AddWorkerParams {
                    name: worker.to_owned(),
                    role,
                    brief: "t8".to_owned(),
                    model: None,
                    workspace: WorkspaceMode::Inherit,
                    channels: vec!["main".to_owned()],
                    fork: None,
                    owned_paths: Vec::new(),
                },
            )
            .expect("add worker");
    }
    Setup {
        tmp,
        repo,
        broker,
        head,
    }
}

/// Submits and approves spec `id` with the given commands.
fn approved_spec(s: &Setup, id: &str, test: &str, build: Option<&str>) {
    s.broker
        .submit_pdd_spec(
            &name("spec-auth"),
            id.to_owned(),
            vec!["law".to_owned()],
            vec![],
            None,
            Some(test.to_owned()),
            build.map(ToOwned::to_owned),
        )
        .expect("submit");
    s.broker
        .approve_invariants_as_member(&name("rev"), id)
        .expect("approve");
}

fn lock(s: &Setup, id: &str, sha: &str) -> Result<PddSpec, String> {
    s.broker
        .lock_pdd_spec(&MemberName::coordinator(), id, Some(sha.to_owned()))
        .map_err(|e| e.to_string())
}

#[test]
fn lock_succeeds_only_when_the_spec_fails_against_the_outlines() {
    let s = setup();
    approved_spec(&s, "hollow", "echo all green", None);
    let err = lock(&s, "hollow", &s.head).unwrap_err();
    assert!(err.contains("hollow") && err.contains("all green"), "{err}");
    assert!(
        s.broker.list_pdd_specs().unwrap()[0]
            .locked_commit
            .is_none()
    );

    approved_spec(&s, "real", "echo not implemented; exit 101", Some("true"));
    let spec = lock(&s, "real", &s.head).expect("lock");
    assert_eq!(spec.locked_commit.as_deref(), Some(s.head.as_str()));
}

#[test]
fn lock_refused_when_the_build_command_fails() {
    let s = setup();
    approved_spec(&s, "s", "false", Some("echo type error; exit 1"));
    let err = lock(&s, "s", &s.head).unwrap_err();
    assert!(
        err.contains("does not build") && err.contains("type error"),
        "{err}"
    );
}

#[test]
fn lock_refused_when_the_author_workspace_is_not_at_the_commit_or_is_dirty() {
    let s = setup();
    approved_spec(&s, "s", "false", None);
    let first = s.head.clone();
    git(&s.repo, &["commit", "-q", "--allow-empty", "-m", "later"]);
    let err = lock(&s, "s", &first).unwrap_err();
    assert!(err.contains("lock at"), "{err}");

    let now = git(&s.repo, &["rev-parse", "HEAD"]);
    std::fs::write(s.repo.join("lib.txt"), "edited\n").expect("write");
    let err = lock(&s, "s", &now).unwrap_err();
    assert!(err.contains("uncommitted"), "{err}");

    git(&s.repo, &["commit", "-q", "-am", "commit it"]);
    let now = git(&s.repo, &["rev-parse", "HEAD"]);
    assert!(lock(&s, "s", &now).is_ok());
}

#[test]
fn submit_needs_a_test_command_unless_the_tier_is_none() {
    let s = setup();
    let submit = |id: &str, test: Option<&str>| {
        s.broker.submit_pdd_spec(
            &name("spec-auth"),
            id.to_owned(),
            vec!["law".to_owned()],
            vec![],
            None,
            test.map(ToOwned::to_owned),
            None,
        )
    };
    let err = submit("a", None).unwrap_err().to_string();
    assert!(err.contains("test_command"), "{err}");
    assert!(submit("b", Some("  ")).is_err());
    assert_eq!(s.broker.list_pdd_specs().unwrap().len(), 0);

    s.broker.set_proof_tier(ProofTier::Fast).expect("tier");
    let spec = submit("c", None).expect("tier fast needs no command");
    assert!(spec.test_command.is_none());
    assert!(lock(&s, "c", &s.head).is_ok());
}

#[test]
fn spec_stored_without_test_command_still_loads_and_locks() {
    let s = setup();
    let tmp = TempDir::new().expect("tempdir");
    let run_dir = tmp.path().join("run");
    std::fs::create_dir_all(&run_dir).expect("mkdir");
    let (broker, _) = SwarmBroker::open_for_hub(
        s.repo.clone(),
        run_dir.clone(),
        &crate::with_saved_models(tmp.path().join("hub")),
    )
    .expect("broker");
    // Written the way a store held specs before `test_command` existed.
    let mut legacy = PddSpec::new(
        "legacy".to_owned(),
        ProofTier::Standard,
        name("spec-auth"),
        vec!["law".to_owned()],
        vec![],
    );
    legacy.sign_off = Some(InvariantSignOff {
        mode: SignOffMode::Autonomous,
        approver: "rev".to_owned(),
        approved_at_utc: "2026-12-01T00:00:00Z".to_owned(),
    });
    let mut raw = serde_json::to_value(&legacy).expect("json");
    let obj = raw.as_object_mut().expect("object");
    obj.remove("test_command");
    obj.remove("build_command");
    let stored: PddSpec = serde_json::from_value(raw).expect("old shape loads");
    BoardStore::open(&run_dir.join("run.db"))
        .expect("store")
        .save_pdd_spec(&stored)
        .expect("save");

    // The repo is dirty, which would refuse a spec that has a test command.
    std::fs::write(s.repo.join("lib.txt"), "edited\n").expect("write");
    let spec = broker
        .lock_pdd_spec(&MemberName::coordinator(), "legacy", Some(s.head.clone()))
        .expect("legacy spec locks as before");
    assert!(spec.is_locked());
}

/// Waits (bounded, so a bug fails instead of hanging) until `path` exists.
fn wait_for_file(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "{} never appeared",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A shell snippet that creates `started` and then waits until `release` exists. Both live
/// outside the repository so the workspace stays untouched. It also stops once the temp
/// directory is gone, so a failed assertion cannot leave it looping until the check timeout.
fn hold_until_released(s: &Setup) -> (std::path::PathBuf, std::path::PathBuf, String) {
    let started = s.tmp.path().join("started");
    let release = s.tmp.path().join("release");
    let script = format!(
        "touch '{}'; while [ ! -f '{}' ] && [ -d '{}' ]; do sleep 0.02; done",
        started.display(),
        release.display(),
        s.tmp.path().display()
    );
    (started, release, script)
}

/// Makes board calls from another thread while a spec command is held running; panics if they
/// do not finish (they would wait on the store guard if the command held it).
fn board_calls_finish(broker: &Arc<SwarmBroker>) {
    let (tx, rx) = mpsc::channel();
    let b = Arc::clone(broker);
    std::thread::spawn(move || {
        let posted = b.post_message(&name("qa-1"), Some("main"), "still here");
        let listed = b.list_pdd_specs();
        let _ = tx.send(posted.is_ok() && listed.is_ok());
    });
    let done = rx.recv_timeout(Duration::from_secs(30));
    assert!(
        matches!(done, Ok(true)),
        "board calls blocked while the command ran"
    );
}

#[test]
fn board_stays_usable_while_the_lock_command_runs() {
    let s = setup();
    let (started, release, hold) = hold_until_released(&s);
    approved_spec(&s, "slow", &format!("{hold}; exit 1"), None);
    let head = s.head.clone();
    let broker = Arc::new(s.broker);
    let locker = {
        let broker = Arc::clone(&broker);
        std::thread::spawn(move || {
            broker.lock_pdd_spec(&MemberName::coordinator(), "slow", Some(head))
        })
    };
    wait_for_file(&started);
    board_calls_finish(&broker);
    assert!(
        !locker.is_finished(),
        "lock finished before it was released"
    );
    std::fs::write(&release, "").expect("release");
    assert!(locker.join().expect("join").is_ok());
}

#[test]
fn untracked_files_refuse_the_lock_but_ignored_files_and_the_run_dir_do_not() {
    let s = setup();
    std::fs::write(s.repo.join(".gitignore"), "target/\n").expect("write");
    git(&s.repo, &["add", "."]);
    git(&s.repo, &["commit", "-q", "-m", "ignore target"]);
    let head = git(&s.repo, &["rev-parse", "HEAD"]);
    approved_spec(&s, "s", "false", None);
    std::fs::create_dir_all(s.repo.join("target")).expect("mkdir");
    std::fs::write(s.repo.join("target/build.o"), "x").expect("write");
    std::fs::create_dir_all(s.repo.join(".swarm/run")).expect("mkdir");
    std::fs::write(s.repo.join(".swarm/run/run.db"), "x").expect("write");
    std::fs::write(s.repo.join("auth_spec.rs"), "never committed").expect("write");
    let err = lock(&s, "s", &head).unwrap_err();
    assert!(err.contains("untracked"), "{err}");

    std::fs::remove_file(s.repo.join("auth_spec.rs")).expect("rm");
    assert!(lock(&s, "s", &head).is_ok());
}

#[test]
fn lock_refused_when_the_commands_move_or_dirty_the_workspace() {
    let s = setup();
    approved_spec(
        &s,
        "moves",
        "git -c user.name=t -c user.email=t@t commit -q --allow-empty -m moved; exit 1",
        None,
    );
    let err = lock(&s, "moves", &s.head).unwrap_err();
    assert!(err.contains("after the spec's commands ran"), "{err}");

    let head = git(&s.repo, &["rev-parse", "HEAD"]);
    approved_spec(&s, "writes", "echo generated >> lib.txt; exit 1", None);
    let err = lock(&s, "writes", &head).unwrap_err();
    assert!(err.contains("after the spec's commands ran"), "{err}");
}

/// Adds a spec author working in its own worktree and returns that worktree.
fn worktree_author(s: &Setup, who: &str) -> std::path::PathBuf {
    s.broker
        .add_worker(
            &MemberName::coordinator(),
            AddWorkerParams {
                name: who.to_owned(),
                role: RoleId::SpecAuthor,
                brief: "t8".to_owned(),
                model: None,
                workspace: WorkspaceMode::Branch,
                channels: vec!["main".to_owned()],
                fork: None,
                owned_paths: Vec::new(),
            },
        )
        .expect("add worker");
    s.broker
        .member_workspace_path(&name(who))
        .expect("workspace")
}

fn submit_as(s: &Setup, who: &str, id: &str, test: &str) {
    s.broker
        .submit_pdd_spec(
            &name(who),
            id.to_owned(),
            vec!["law".to_owned()],
            vec![],
            None,
            Some(test.to_owned()),
            None,
        )
        .expect("submit");
    s.broker
        .approve_invariants_as_member(&name("rev"), id)
        .expect("approve");
}

#[test]
fn lock_without_a_commit_uses_the_author_worktree_head() {
    let s = setup();
    let wt = worktree_author(&s, "wt-auth");
    assert_ne!(wt, s.repo);
    std::fs::write(wt.join("auth_spec.rs"), "spec").expect("write");
    git(&wt, &["add", "auth_spec.rs"]);
    git(&wt, &["commit", "-q", "-m", "spec"]);
    let wt_head = git(&wt, &["rev-parse", "HEAD"]);
    assert_ne!(wt_head, s.head);
    submit_as(&s, "wt-auth", "s", "false");
    let spec = s
        .broker
        .lock_pdd_spec(&MemberName::coordinator(), "s", None)
        .expect("lock");
    assert_eq!(spec.locked_commit.as_deref(), Some(wt_head.as_str()));

    // A named `HEAD` means the author's HEAD too, not the main checkout's.
    submit_as(&s, "wt-auth", "h", "false");
    let spec = s
        .broker
        .lock_pdd_spec(&MemberName::coordinator(), "h", Some("HEAD".to_owned()))
        .expect("lock at the author's HEAD");
    assert_eq!(spec.locked_commit.as_deref(), Some(wt_head.as_str()));
}

/// A full pass saved before a spec was locked is not a pass once the lock makes the same commit
/// a violation.
#[test]
fn a_check_pass_from_before_the_lock_is_not_reused_after_it() {
    let s = setup();
    // The author stays at the first commit in its own worktree; the main checkout moves on and
    // changes the file the spec will lock.
    worktree_author(&s, "wt-auth");
    s.broker
        .submit_pdd_spec(
            &name("wt-auth"),
            "s".to_owned(),
            vec!["law".to_owned()],
            vec!["lib.txt".to_owned()],
            None,
            Some("false".to_owned()),
            None,
        )
        .expect("submit");
    s.broker
        .approve_invariants_as_member(&name("rev"), "s")
        .expect("approve");
    std::fs::write(s.repo.join("lib.txt"), "changed\n").expect("write");
    git(&s.repo, &["commit", "-q", "-a", "-m", "change"]);
    let passes = || {
        let coord = MemberName::coordinator();
        let report = s
            .broker
            .run_checks(&coord, None, true, None)
            .expect("check");
        report.status == CheckStatus::Pass
    };
    assert!(passes(), "nothing is locked yet");
    s.broker
        .lock_pdd_spec(&MemberName::coordinator(), "s", None)
        .expect("lock");
    assert!(!passes(), "the lock makes this commit a violation");
}

#[test]
fn lock_refused_when_the_author_worktree_is_gone() {
    let s = setup();
    let wt = worktree_author(&s, "gone-auth");
    submit_as(&s, "gone-auth", "s", "false");
    std::fs::remove_dir_all(&wt).expect("rm worktree");
    // The main checkout is at the commit and clean, so only the missing worktree refuses.
    let err = lock(&s, "s", &s.head).unwrap_err();
    assert!(err.contains("no workspace directory"), "{err}");
    assert!(
        s.broker.list_pdd_specs().unwrap()[0]
            .locked_commit
            .is_none()
    );
}

fn l1(pass: bool) -> LegacyPddVerificationArgs {
    LegacyPddVerificationArgs {
        l1_pass: Some(pass),
        ..LegacyPddVerificationArgs::default()
    }
}

fn latest_spec_test_passed(broker: &SwarmBroker, spec_id: &str) -> Option<bool> {
    broker
        .get_verification_ledger()
        .expect("ledger")
        .proofs
        .iter()
        .rev()
        .find(|p| p.kind == ProofKind::SpecTests && p.spec_id() == Some(spec_id))
        .map(|p| p.passed)
}

#[test]
fn layer1_pass_runs_the_spec_command_in_the_verifier_workspace() {
    let s = setup();
    let log = s.tmp.path().join("runs.log");
    let runs = || {
        std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .count()
    };
    approved_spec(
        &s,
        "s",
        &format!("echo run >> '{}'; test -f built.txt", log.display()),
        Some("true"),
    );
    lock(&s, "s", &s.head).expect("lock");
    assert_eq!(runs(), 1);

    // Recording anything but a pass runs nothing.
    assert!(
        s.broker
            .record_pdd_verification(&name("qa-1"), "s", &l1(false))
            .is_ok()
    );
    assert_eq!(runs(), 1);

    // A caller who may not record is refused before anything runs.
    assert!(
        s.broker
            .record_pdd_verification(&name("builder-1"), "s", &l1(true))
            .is_err()
    );
    assert_eq!(runs(), 1);

    // A pass with the work not built is refused, with the command's output.
    let err = s
        .broker
        .record_pdd_verification(&name("qa-1"), "s", &l1(true))
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("Layer 1 not recorded") && err.contains("workspace"),
        "{err}"
    );
    assert_eq!(runs(), 2);
    assert_eq!(latest_spec_test_passed(&s.broker, "s"), Some(false));

    std::fs::write(s.repo.join("built.txt"), "").expect("write");
    let spec = s
        .broker
        .record_pdd_verification(&name("qa-1"), "s", &l1(true))
        .expect("pass records once the tests pass");
    assert_eq!(spec.spec_id, "s");
    assert_eq!(latest_spec_test_passed(&s.broker, "s"), Some(true));

    // A failing build refuses the pass too.
    std::fs::remove_file(s.repo.join("built.txt")).expect("rm");
    approved_spec(&s, "b", "test -f built.txt", Some("test ! -f broken"));
    lock(&s, "b", &s.head).expect("lock");
    std::fs::write(s.repo.join("built.txt"), "").expect("write");
    std::fs::write(s.repo.join("broken"), "").expect("write");
    let err = s
        .broker
        .record_pdd_verification(&name("qa-1"), "b", &l1(true))
        .unwrap_err()
        .to_string();
    assert!(err.contains("test ! -f broken"), "{err}");
}

/// The normal flow: the builder commits in its own worktree and QA, in the main checkout, records
/// the pass before anything is merged.
#[test]
fn layer1_pass_runs_where_the_built_work_is() {
    let s = setup();
    s.broker
        .add_worker(
            &MemberName::coordinator(),
            AddWorkerParams {
                name: "builder-2".to_owned(),
                role: RoleId::Builder,
                brief: "t8".to_owned(),
                model: None,
                workspace: WorkspaceMode::Share,
                channels: vec!["main".to_owned()],
                fork: None,
                owned_paths: Vec::new(),
            },
        )
        .expect("add worker");
    let builder = name("builder-2");
    let worktree = s.broker.member_workspace_path(&builder).expect("workspace");
    assert_ne!(worktree, s.repo, "the builder has its own worktree");
    approved_spec(&s, "w", "test -f built.txt", None);
    lock(&s, "w", "HEAD").expect("lock");
    s.broker
        .assign_pdd_builder(&MemberName::coordinator(), "w", &builder)
        .expect("assign");
    std::fs::write(worktree.join("built.txt"), "").expect("write");
    git(&worktree, &["add", "."]);
    git(&worktree, &["commit", "-q", "-m", "build"]);

    // QA's own workspace has no built work, and naming it says so.
    let qa = name("qa-1");
    let err = s
        .broker
        .record_pdd_verification_in(&qa, "w", &l1(true), Some(&qa))
        .unwrap_err()
        .to_string();
    assert!(err.contains("@qa-1's workspace"), "{err}");
    // Naming the builder runs them on the built work.
    assert!(
        s.broker
            .record_pdd_verification_in(&qa, "w", &l1(true), Some(&builder))
            .is_ok()
    );
    // With no member named, the spec's one assigned builder is where the tests run.
    let spec = s
        .broker
        .record_pdd_verification(&qa, "w", &l1(true))
        .expect("pass recorded against the builder's worktree");
    assert_eq!(spec.spec_id, "w");
    assert_eq!(latest_spec_test_passed(&s.broker, "w"), Some(true));

    // A builder whose worktree is gone is refused, never swapped for the main checkout.
    std::fs::write(s.repo.join("built.txt"), "").expect("write");
    std::fs::remove_dir_all(&worktree).expect("rm worktree");
    let err = s
        .broker
        .record_pdd_verification(&qa, "w", &l1(true))
        .unwrap_err()
        .to_string();
    assert!(err.contains("no workspace directory"), "{err}");
}

/// A spec with a build command but no test command (tier `fast`) runs nothing on a pass.
#[test]
fn layer1_pass_without_a_test_command_runs_no_build_command() {
    let s = setup();
    s.broker.set_proof_tier(ProofTier::Fast).expect("tier");
    let ran = s.tmp.path().join("ran");
    s.broker
        .submit_pdd_spec(
            &name("spec-auth"),
            "n".to_owned(),
            vec!["law".to_owned()],
            vec![],
            None,
            None,
            Some(format!("touch '{}'", ran.display())),
        )
        .expect("submit");
    lock(&s, "n", &s.head).expect("lock");
    assert!(
        s.broker
            .record_pdd_verification(&name("qa-1"), "n", &l1(true))
            .is_ok()
    );
    assert!(!ran.exists());
}

#[test]
fn layer1_pass_for_a_spec_without_a_command_records_as_before() {
    let s = setup();
    s.broker.set_proof_tier(ProofTier::Fast).expect("tier");
    s.broker
        .submit_pdd_spec(
            &name("spec-auth"),
            "plain".to_owned(),
            vec!["law".to_owned()],
            vec![],
            None,
            None,
            None,
        )
        .expect("submit");
    // Dirty and untracked: nothing is run or checked for a spec without a command.
    std::fs::write(s.repo.join("stray.txt"), "x").expect("write");
    lock(&s, "plain", &s.head).expect("lock");
    let spec = s
        .broker
        .record_pdd_verification(&name("qa-1"), "plain", &l1(true))
        .expect("record");
    assert_eq!(spec.spec_id, "plain");
    assert_eq!(latest_spec_test_passed(&s.broker, "plain"), Some(true));
}

#[test]
fn board_stays_usable_while_the_layer1_command_runs() {
    let s = setup();
    let (started, release, hold) = hold_until_released(&s);
    approved_spec(
        &s,
        "slow",
        &format!("test -f built.txt || exit 1; {hold}; exit 0"),
        None,
    );
    lock(&s, "slow", &s.head).expect("lock");
    std::fs::write(s.repo.join("built.txt"), "").expect("write");
    let broker = Arc::new(s.broker);
    let recorder = {
        let broker = Arc::clone(&broker);
        std::thread::spawn(move || broker.record_pdd_verification(&name("qa-1"), "slow", &l1(true)))
    };
    wait_for_file(&started);
    board_calls_finish(&broker);
    assert!(
        !recorder.is_finished(),
        "record finished before it was released"
    );
    std::fs::write(&release, "").expect("release");
    assert!(recorder.join().expect("join").is_ok());
}

#[test]
fn only_independent_checkers_record_verification() {
    let s = setup();
    approved_spec(&s, "s", "test -f built.txt", None);
    lock(&s, "s", &s.head).expect("lock");
    std::fs::write(s.repo.join("built.txt"), "").expect("write");
    let update = l1(true);
    for who in ["coordinator", "spec-auth", "helper-1", "builder-1"] {
        assert!(
            s.broker
                .record_pdd_verification(&name(who), "s", &update)
                .is_err(),
            "{who} recorded verification"
        );
    }
    for who in ["qa-1", "critic-1", "rev"] {
        assert!(
            s.broker
                .record_pdd_verification(&name(who), "s", &update)
                .is_ok(),
            "{who} was refused"
        );
    }
}

async fn visual_qa_as(broker: &Arc<SwarmBroker>, who: &str) -> Value {
    let token = broker
        .list_members_with_tokens()
        .expect("members")
        .into_iter()
        .find(|(m, _)| m.name.as_str() == who)
        .map(|(_, t)| t)
        .expect("token");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let app = build_mcp_router(Arc::clone(broker));
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let resp: Value = reqwest::Client::new()
        .post(format!("http://{addr}/mcp"))
        .bearer_auth(token)
        .json(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "run_visual_qa", "arguments": { "url": "javascript:alert(1)" } }
        }))
        .send()
        .await
        .expect("call")
        .json()
        .await
        .expect("json");
    server.abort();
    resp
}

#[tokio::test]
async fn builder_cannot_run_visual_qa_for_the_gate() {
    let s = setup();
    let broker = Arc::new(s.broker);
    for who in ["builder-1", "coordinator", "spec-auth", "helper-1"] {
        let resp = visual_qa_as(&broker, who).await;
        assert_eq!(resp["result"]["isError"], true, "{who}");
        let text = resp["result"]["content"][0]["text"].as_str().unwrap_or("");
        assert!(text.contains("cannot run visual QA"), "{who}: {text}");
    }
    // A QA role gets past the role check (this URL is then refused on its own merits).
    let resp = visual_qa_as(&broker, "qa-1").await;
    let text = resp["result"]["content"][0]["text"].as_str().unwrap_or("");
    assert!(!text.contains("cannot run visual QA"), "{text}");
}
