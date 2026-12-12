//! PDD specification tests for Ticket T3 (`opt-06-pdd-lifecycle-friction`):
//!
//! 1. `INV-T3-1` — Multi-ticket `specs_for_member` scoping & `jigs.rs` locked-spec guard:
//!    - Builders with 0 assigned specs do not inherit unrelated tickets' locked specs falsely.
//!    - `jigs.rs` guards locked-spec diffing with ancestor / cherry-pick / blob checks so
//!      unrelated branches never trigger false-positive `locked_spec_violations`, while real
//!      tampering (dirty edit, committed edit, or deletion) still fails 100%.
//! 2. `INV-T3-2` — Builder worktree base, cherry-picked locked specs, and `broker_merge.rs`:
//!    - New builder worktrees fork from their ticket's `locked_commit` when present (single-
//!      and multi-ticket runs), falling back to root `HEAD` when no spec is locked.
//!    - Both `jigs.rs` and `broker_merge.rs` exempt untouched locked-spec files for both
//!      ancestor and cherry-picked locked commits via blob comparison (`HEAD:<path> == <lock>:<path>`),
//!      while tampered locked specs or modified unowned files still fail 100%.
//! 3. `INV-T3-3` — `lock_spec` post-build artifact tolerance & pre-lock fmt/clippy validation:
//!    - `lock_pdd_spec` checks worktree cleanliness before running `build_command` and tolerates
//!      untracked build output directories (e.g. `ios/.build/`, `target/`) generated during
//!      `build_command`, while still refusing pre-lock dirty trees and tracked-file mutations.
//!    - `lock_pdd_spec` catches `rustfmt` and `clippy` defects in locked Rust test files BEFORE
//!      locking, while allowing cleanly formatted, clippy-clean failing tests to lock.
//! 4. `INV-T3-4` — Companion lockfiles, extensionless scripts, and `max_files_per_worker`:
//!    - `verify_owned_paths` auto-allows companion lockfiles (`Cargo.lock`, `Package.resolved`,
//!      `package-lock.json`, `pnpm-lock.yaml`, `bun.lock`, `bun.lockb`) iff their parent
//!      manifest in the same directory is covered by `owned_paths`.
//!    - `extract_brief_owned_paths` extracts extensionless script paths (e.g.
//!      `packs/jigs/openapi/check`, `.swarm/verify/<pack>/ctl`, `.swarm/bench/<bench>/bench`)
//!      without extracting prose slashes/ratios/URLs.
//!    - `jigs.rs` excludes locked spec/test files from `blast_radius.max_files_per_worker`
//!      while preserving unfiltered `blast_radius.files_changed` (`INV-OF3`) and still
//!      enforcing the cap on production files.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::too_many_lines,
    reason = "PDD specification tests use expect/unwrap for direct failure diagnostics"
)]

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use tempfile::TempDir;

use swarm_runner::adapters::broker::{AddWorkerParams, MergeReport, SwarmBroker};
use swarm_runner::adapters::config::{ModelsConfig, ProjectConfig};
use swarm_runner::adapters::git;
use swarm_runner::adapters::jigs::{CheckStatus, OwnershipFence, run_check_suite_with_fence};
use swarm_runner::adapters::packs_loader::PacksLoader;
use swarm_runner::core::advisor::{BriefProposal, BriefStatus};
use swarm_runner::core::checks::{BlastRadiusConfig, FindingKind, verify_owned_paths};
use swarm_runner::core::path_overlap::{extract_brief_owned_paths, paths_overlap};
use swarm_runner::core::pdd::PddSpec;
use swarm_runner::core::ticket::Ticket;
use swarm_runner::core::types::{MemberName, ProofTier, RoleId, WorkflowMode, WorkspaceMode};

// ============================================================================
// Portable git & broker helpers (macOS + Linux + Windows)
// ============================================================================

fn git_cmd(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=pdd-t3",
            "-c",
            "user.email=pdd-t3@swarm-runner.local",
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.eol=lf",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(path, content).expect("write file");
}

fn commit_files(dir: &Path, files: &[(&str, &str)], message: &str) -> String {
    for (rel, body) in files {
        write_file(&dir.join(rel), body);
    }
    git_cmd(dir, &["add", "-A"]);
    git_cmd(dir, &["commit", "-q", "-m", message]);
    git_cmd(dir, &["rev-parse", "HEAD"])
}

fn init_repo_at(repo: &Path, initial_files: &[(&str, &str)]) -> String {
    fs::create_dir_all(repo).expect("mkdir repo");
    git_cmd(repo, &["init", "-q", "-b", "main"]);
    // Persist line-ending hygiene in `.git/config` for cross-platform CI (Windows + macOS).
    git_cmd(repo, &["config", "core.autocrlf", "false"]);
    git_cmd(repo, &["config", "core.eol", "lf"]);
    git_cmd(repo, &["config", "user.name", "pdd-t3"]);
    git_cmd(repo, &["config", "user.email", "pdd-t3@swarm-runner.local"]);
    commit_files(repo, initial_files, "initial baseline")
}

fn init_standard_repo() -> (TempDir, PathBuf, String) {
    let tmp = TempDir::new().expect("create tempdir");
    let repo = tmp.path().join("repo");
    let c0 = init_repo_at(
        &repo,
        &[
            ("README.md", "# opt-06 fixture\n"),
            ("src/core/lib.rs", "pub fn core_val() -> u32 { 1 }\n"),
            (
                "src/adapters/shared.rs",
                "pub fn adapter_val() -> u32 { 1 }\n",
            ),
            ("src/cli/main_cmd.rs", "pub fn cli_val() -> u32 { 1 }\n"),
        ],
    );
    (tmp, repo, c0)
}

fn open_broker(repo: &Path, run_dir: &Path, mode: WorkflowMode, tier: ProofTier) -> SwarmBroker {
    fs::create_dir_all(run_dir).expect("mkdir run_dir");
    let (broker, _) = SwarmBroker::open_in_memory_with_models_config(
        repo.to_path_buf(),
        run_dir.to_path_buf(),
        ModelsConfig::default(),
    )
    .expect("open_in_memory broker");
    broker.set_workflow_mode(mode).expect("set workflow mode");
    broker.set_proof_tier(tier).expect("set proof tier");
    broker
}

fn member(raw: &str) -> MemberName {
    MemberName::parse_any(raw).expect("valid member name")
}

fn locked_spec(id: &str, commit: Option<&str>, locked_paths: &[&str]) -> PddSpec {
    let mut spec = PddSpec::new(
        id.to_owned(),
        ProofTier::Standard,
        member("spec-author"),
        vec!["T3 spec invariant".to_owned()],
        locked_paths.iter().map(|p| (*p).to_owned()).collect(),
    );
    spec.locked_commit = commit.map(ToOwned::to_owned);
    spec
}

fn add_member(
    broker: &SwarmBroker,
    name: &str,
    role: RoleId,
    workspace: WorkspaceMode,
    channels: &[&str],
    owned_paths: &[&str],
    ticket: Option<&str>,
) -> PathBuf {
    let added = broker
        .add_worker_on_ticket(
            &MemberName::coordinator(),
            AddWorkerParams {
                name: name.to_owned(),
                role,
                brief: format!("T3 brief for {name}"),
                model: None,
                workspace,
                channels: channels.iter().map(|c| (*c).to_owned()).collect(),
                fork: None,
                owned_paths: owned_paths.iter().map(|p| (*p).to_owned()).collect(),
            },
            ticket,
        )
        .expect("add_worker_on_ticket");
    PathBuf::from(added.workspace_path)
}

fn submit_approve_and_lock(
    broker: &SwarmBroker,
    author: &str,
    reviewer: &str,
    spec_id: &str,
    locked_paths: &[&str],
    commit_sha: &str,
    test_cmd: &str,
) -> PddSpec {
    broker
        .submit_pdd_spec(
            &member(author),
            spec_id.to_owned(),
            vec![format!("Invariant for {spec_id}")],
            locked_paths.iter().map(|p| (*p).to_owned()).collect(),
            Some(ProofTier::Standard),
            Some(test_cmd.to_owned()),
            None,
        )
        .expect("submit_pdd_spec");
    broker
        .approve_invariants_as_member(&member(reviewer), spec_id)
        .expect("approve_invariants_as_member");
    broker
        .lock_pdd_spec(
            &MemberName::coordinator(),
            spec_id,
            Some(commit_sha.to_owned()),
        )
        .expect("lock_pdd_spec")
}

fn status_of(report: &MergeReport, builder: &str) -> (String, String) {
    let entry = report
        .builders
        .iter()
        .find(|b| b.builder.as_str() == builder)
        .expect("builder in merge report");
    (entry.status.to_owned(), entry.detail.clone())
}

fn run_fence_check(
    repo: &Path,
    config: &ProjectConfig,
    base_sha: Option<&str>,
    owner_base_sha: &str,
    owned_paths: &[String],
    locked_specs: &[PddSpec],
) -> swarm_runner::adapters::jigs::CheckSuiteReport {
    let packs = PacksLoader::new(repo.join("no-packs"));
    run_check_suite_with_fence(
        repo,
        config,
        &packs,
        base_sha,
        locked_specs,
        false,
        OwnershipFence {
            owned_paths,
            base_sha: Some(owner_base_sha),
        },
    )
}

fn make_brief(goal: &str, locked_decisions: Vec<String>) -> BriefProposal {
    BriefProposal {
        id: "brief-t3".to_owned(),
        title: "T3 Path Extraction".to_owned(),
        goal: goal.to_owned(),
        locked_decisions,
        proof_tier: ProofTier::Standard,
        workflow_mode: WorkflowMode::Standard,
        benchmark_required: false,
        status: BriefStatus::Pending,
        launched_run_id: None,
        created_at_utc: "2026-12-12T00:00:00Z".to_owned(),
    }
}

// ============================================================================
// INV-T3-1: Multi-ticket `specs_for_member` & `jigs.rs` non-ancestor guard
// ============================================================================

#[test]
fn inv_t3_1a_builder_with_zero_assigned_specs_ignores_other_tickets_locked_specs() {
    let (tmp, repo, _c0) = init_standard_repo();
    let broker = open_broker(
        &repo,
        &tmp.path().join("run"),
        WorkflowMode::Standard,
        ProofTier::Standard,
    );
    broker
        .set_tickets(&[
            Ticket::new("t1", "Ticket One", WorkflowMode::Standard, Vec::new()),
            Ticket::new("t2", "Ticket Two", WorkflowMode::Standard, Vec::new()),
        ])
        .expect("set_tickets");

    let spec_t1_wt = add_member(
        &broker,
        "spec-t1",
        RoleId::SpecAuthor,
        WorkspaceMode::Share,
        &["t1-alpha"],
        &[],
        Some("t1"),
    );
    let _rev_t1 = add_member(
        &broker,
        "rev-t1",
        RoleId::Reviewer,
        WorkspaceMode::Inherit,
        &["t1-alpha"],
        &[],
        Some("t1"),
    );
    let _rev_t2 = add_member(
        &broker,
        "rev-t2",
        RoleId::Reviewer,
        WorkspaceMode::Inherit,
        &["t2-beta"],
        &[],
        Some("t2"),
    );

    // Ticket 1 locks its spec on `spec-t1`'s branch (NOT on root HEAD or builder-t2's branch).
    let l1 = commit_files(
        &spec_t1_wt,
        &[("tests/pdd_t1_only.rs", "#[test] fn t1_only() {}\n")],
        "lock spec t1",
    );
    submit_approve_and_lock(
        &broker,
        "spec-t1",
        "rev-t1",
        "campaign-t1-alpha",
        &["tests/pdd_t1_only.rs"],
        &l1,
        "echo t1 fails && exit 1",
    );

    // Ticket 1 builder is assigned `campaign-t1-alpha`.
    let b1_wt = add_member(
        &broker,
        "builder-t1",
        RoleId::Builder,
        WorkspaceMode::Share,
        &["t1-alpha"],
        &["src/core/**"],
        Some("t1"),
    );
    broker
        .assign_pdd_builder(
            &MemberName::coordinator(),
            "campaign-t1-alpha",
            &member("builder-t1"),
        )
        .expect("assign builder-t1");

    // Ticket 2 also locks an UNASSIGNED spec (`assigned_builders == []`) on `spec-t2`'s branch.
    let spec_t2_wt = add_member(
        &broker,
        "spec-t2",
        RoleId::SpecAuthor,
        WorkspaceMode::Share,
        &["t2-beta"],
        &[],
        Some("t2"),
    );
    let l2_unassigned = commit_files(
        &spec_t2_wt,
        &[(
            "tests/pdd_t2_unassigned.rs",
            "#[test] fn t2_unassigned() {}\n",
        )],
        "lock unassigned spec t2",
    );
    submit_approve_and_lock(
        &broker,
        "spec-t2",
        "rev-t2",
        "campaign-t2-beta",
        &["tests/pdd_t2_unassigned.rs"],
        &l2_unassigned,
        "echo t2 fails && exit 1",
    );

    // Ticket 2 builder has 0 assigned specs (`campaign-t2-beta` stays unassigned) and carries
    // `l2_unassigned` on its branch (while `l1` from Ticket 1 is NOT on its branch).
    let b2_wt = add_member(
        &broker,
        "builder-t2",
        RoleId::Builder,
        WorkspaceMode::Share,
        &["t2-beta"],
        &["src/cli/**"],
        Some("t2"),
    );
    if !git::is_ancestor(&b2_wt, &l2_unassigned, "HEAD") {
        git_cmd(&b2_wt, &["merge", "-q", "--no-edit", &l2_unassigned]);
    }
    commit_files(
        &b2_wt,
        &[("src/cli/main_cmd.rs", "pub fn cli_val() -> u32 { 2 }\n")],
        "builder-t2 owned work",
    );

    // Builder-t2 has 0 assigned specs: checking itself or being checked by rev-t2 must NOT
    // falsely flag Ticket 1's locked spec (`tests/pdd_t1_only.rs`).
    let self_report = broker
        .run_checks(&member("builder-t2"), None, false, None)
        .expect("run_checks builder-t2");
    assert!(
        self_report.locked_spec_violations.is_empty(),
        "builder with 0 assigned specs must not inherit other tickets' locked specs, got {:?}",
        self_report.locked_spec_violations
    );
    assert!(
        self_report.blast_radius.ownership_violations.is_empty(),
        "builder-t2 ownership violations should be empty, got {:?}",
        self_report.blast_radius.ownership_violations
    );
    assert_eq!(self_report.status, CheckStatus::Pass);

    let rev_report = broker
        .run_checks(&member("rev-t2"), None, false, Some(&member("builder-t2")))
        .expect("rev-t2 run_checks targeting builder-t2");
    assert!(
        rev_report.locked_spec_violations.is_empty(),
        "reviewer checking builder-t2 must see 0 locked_spec_violations, got {:?}",
        rev_report.locked_spec_violations
    );
    assert_eq!(rev_report.status, CheckStatus::Pass);

    // Negative control: builder-t2 STILL has 0 assigned specs, yet tampering with an unassigned
    // locked spec that IS on its branch MUST be caught (defeating a lazy `specs_for_member` that
    // returns `[]` for 0-assigned builders).
    write_file(
        &b2_wt.join("tests/pdd_t2_unassigned.rs"),
        "#[test] fn t2_unassigned() { /* tampered by unassigned builder */ }\n",
    );
    let b2_tampered = broker
        .run_checks(&member("builder-t2"), None, false, None)
        .expect("run_checks tampered builder-t2");
    assert!(
        !b2_tampered.locked_spec_violations.is_empty(),
        "builder with 0 assigned specs must still enforce unassigned locked specs present on its branch"
    );
    assert_eq!(b2_tampered.status, CheckStatus::CodeFailure);

    let rev_tampered = broker
        .run_checks(&member("rev-t2"), None, false, Some(&member("builder-t2")))
        .expect("rev-t2 run_checks on tampered builder-t2");
    assert!(
        !rev_tampered.locked_spec_violations.is_empty(),
        "reviewer checking builder-t2 must catch tampering on unassigned locked spec"
    );
    assert_eq!(rev_tampered.status, CheckStatus::CodeFailure);

    // Meanwhile, tampering with Ticket 1's locked spec on builder-t1 MUST still be caught 100%.
    if !b1_wt.join("tests/pdd_t1_only.rs").exists() {
        git_cmd(&b1_wt, &["merge", "-q", "--no-edit", &l1]);
    }
    write_file(
        &b1_wt.join("tests/pdd_t1_only.rs"),
        "#[test] fn t1_only() { /* tampered */ }\n",
    );
    let b1_tampered = broker
        .run_checks(&member("builder-t1"), None, false, None)
        .expect("run_checks tampered builder-t1");
    assert!(
        !b1_tampered.locked_spec_violations.is_empty(),
        "real tampering on assigned locked spec must fail 100%"
    );
    assert_eq!(b1_tampered.status, CheckStatus::CodeFailure);
}

#[test]
fn inv_t3_1b_jigs_locked_spec_diff_guards_non_ancestor_branches_and_catches_real_tampering() {
    let (_tmp, repo, c0) = init_standard_repo();
    let cfg = ProjectConfig::default();

    // Ticket 1 locks a spec on its own unmerged branch off c0.
    git_cmd(&repo, &["checkout", "-qb", "spec-t1-branch", &c0]);
    let l1 = commit_files(
        &repo,
        &[("tests/pdd_t1_spec.rs", "#[test] fn t1_invariant() {}\n")],
        "ticket 1 locked spec",
    );

    // Ticket 2 works on a separate branch off c0 (L1 is NOT an ancestor, file does not exist).
    git_cmd(&repo, &["checkout", "-qb", "builder-t2-branch", &c0]);
    commit_files(
        &repo,
        &[("src/cli/main_cmd.rs", "pub fn cli_val() -> u32 { 7 }\n")],
        "ticket 2 work",
    );

    let specs = [locked_spec("spec-t1", Some(&l1), &["tests/pdd_t1_spec.rs"])];
    let owned_t2 = vec!["src/cli/**".to_owned()];

    // Non-ancestor unrelated locked spec must produce 0 locked_spec_violations.
    let unrelated = run_fence_check(&repo, &cfg, Some(&c0), &c0, &owned_t2, &specs);
    assert!(
        unrelated.locked_spec_violations.is_empty(),
        "unrelated branch without locked commit must have 0 locked_spec_violations, got {:?}",
        unrelated.locked_spec_violations
    );
    assert_eq!(unrelated.status, CheckStatus::Pass);

    // Now switch to a branch where L1 IS an ancestor and verify tampering detection.
    git_cmd(&repo, &["checkout", "-qb", "builder-t1-branch", &l1]);
    commit_files(
        &repo,
        &[("src/core/lib.rs", "pub fn core_val() -> u32 { 42 }\n")],
        "ticket 1 implementation",
    );
    let owned_t1 = vec!["src/core/**".to_owned()];

    let clean = run_fence_check(&repo, &cfg, Some(&c0), &c0, &owned_t1, &specs);
    assert!(
        clean.locked_spec_violations.is_empty(),
        "expected no locked_spec_violations on clean ancestor branch, got {:?}",
        clean.locked_spec_violations
    );
    assert_eq!(clean.status, CheckStatus::Pass);

    // 1) Dirty edit to locked file -> caught.
    write_file(
        &repo.join("tests/pdd_t1_spec.rs"),
        "#[test] fn t1_invariant() { /* dirty tamper */ }\n",
    );
    let dirty = run_fence_check(&repo, &cfg, Some(&c0), &c0, &owned_t1, &specs);
    assert!(
        !dirty.locked_spec_violations.is_empty(),
        "dirty modification of locked spec must fail"
    );
    assert_eq!(dirty.status, CheckStatus::CodeFailure);

    // 2) Committed edit to locked file -> caught.
    git_cmd(&repo, &["add", "tests/pdd_t1_spec.rs"]);
    git_cmd(&repo, &["commit", "-q", "-m", "committed tamper"]);
    let committed = run_fence_check(&repo, &cfg, Some(&c0), &c0, &owned_t1, &specs);
    assert!(
        !committed.locked_spec_violations.is_empty(),
        "committed modification of locked spec must fail"
    );
    assert_eq!(committed.status, CheckStatus::CodeFailure);

    // 3) Deleting locked file -> caught.
    git_cmd(&repo, &["rm", "-q", "tests/pdd_t1_spec.rs"]);
    git_cmd(&repo, &["commit", "-q", "-m", "delete locked spec"]);
    let deleted = run_fence_check(&repo, &cfg, Some(&c0), &c0, &owned_t1, &specs);
    assert!(
        !deleted.locked_spec_violations.is_empty(),
        "deletion of locked spec must fail"
    );
    assert_eq!(deleted.status, CheckStatus::CodeFailure);
}

// ============================================================================
// INV-T3-2: Worktree base on locked_commit, cherry-pick, and `broker_merge.rs`
// ============================================================================

#[test]
fn inv_t3_2a_builder_worktree_bases_on_ticket_locked_commit_single_and_multi_ticket() {
    // Part A: Single-ticket run bases builder worktree on the run's locked_commit.
    {
        let (tmp, repo, c0) = init_standard_repo();
        let broker = open_broker(
            &repo,
            &tmp.path().join("run-single"),
            WorkflowMode::Standard,
            ProofTier::Standard,
        );
        let spec_wt = add_member(
            &broker,
            "spec-1",
            RoleId::SpecAuthor,
            WorkspaceMode::Share,
            &["main"],
            &[],
            None,
        );
        let _rev = add_member(
            &broker,
            "rev-1",
            RoleId::Reviewer,
            WorkspaceMode::Inherit,
            &["main"],
            &[],
            None,
        );
        let l1 = commit_files(
            &spec_wt,
            &[("tests/pdd_single.rs", "#[test] fn single_spec() {}\n")],
            "single spec locked commit",
        );
        submit_approve_and_lock(
            &broker,
            "spec-1",
            "rev-1",
            "spec-single",
            &["tests/pdd_single.rs"],
            &l1,
            "echo fails && exit 1",
        );
        assert_eq!(
            git::head_sha(&repo).expect("root head"),
            c0,
            "root HEAD remains at pre-spec c0"
        );

        let b1_wt = add_member(
            &broker,
            "builder-1",
            RoleId::Builder,
            WorkspaceMode::Share,
            &["main"],
            &["src/core/**"],
            None,
        );
        let b1_head = git::head_sha(&b1_wt).expect("builder-1 head");
        assert_eq!(
            b1_head, l1,
            "single-ticket builder worktree must start at locked_commit {l1}, not pre-spec {c0}"
        );
        assert!(
            b1_wt.join("tests/pdd_single.rs").is_file(),
            "locked spec file must already be checked out in builder-1's worktree"
        );
    }

    // Part B: Multi-ticket run bases each builder on its OWN ticket's locked_commit (or root HEAD
    // if that ticket has no locked spec yet).
    {
        let (tmp, repo, c0) = init_standard_repo();
        let broker = open_broker(
            &repo,
            &tmp.path().join("run-multi"),
            WorkflowMode::Standard,
            ProofTier::Standard,
        );
        broker
            .set_tickets(&[
                Ticket::new("t1", "Alpha", WorkflowMode::Standard, Vec::new()),
                Ticket::new("t2", "Beta", WorkflowMode::Standard, Vec::new()),
                Ticket::new("t3", "Gamma", WorkflowMode::Standard, Vec::new()),
            ])
            .expect("set_tickets");

        let spec1_wt = add_member(
            &broker,
            "spec-t1",
            RoleId::SpecAuthor,
            WorkspaceMode::Share,
            &["t1-alpha"],
            &[],
            Some("t1"),
        );
        let spec2_wt = add_member(
            &broker,
            "spec-t2",
            RoleId::SpecAuthor,
            WorkspaceMode::Share,
            &["t2-beta"],
            &[],
            Some("t2"),
        );
        let _rev1 = add_member(
            &broker,
            "rev-t1",
            RoleId::Reviewer,
            WorkspaceMode::Inherit,
            &["t1-alpha"],
            &[],
            Some("t1"),
        );
        let _rev2 = add_member(
            &broker,
            "rev-t2",
            RoleId::Reviewer,
            WorkspaceMode::Inherit,
            &["t2-beta"],
            &[],
            Some("t2"),
        );

        let l1 = commit_files(
            &spec1_wt,
            &[("tests/pdd_t1.rs", "#[test] fn t1_spec() {}\n")],
            "lock t1 spec",
        );
        submit_approve_and_lock(
            &broker,
            "spec-t1",
            "rev-t1",
            "campaign-t1-alpha",
            &["tests/pdd_t1.rs"],
            &l1,
            "echo t1 fails && exit 1",
        );

        let l2 = commit_files(
            &spec2_wt,
            &[("tests/pdd_t2.rs", "#[test] fn t2_spec() {}\n")],
            "lock t2 spec",
        );
        submit_approve_and_lock(
            &broker,
            "spec-t2",
            "rev-t2",
            "campaign-t2-beta",
            &["tests/pdd_t2.rs"],
            &l2,
            "echo t2 fails && exit 1",
        );

        let b1_wt = add_member(
            &broker,
            "builder-t1",
            RoleId::Builder,
            WorkspaceMode::Share,
            &["t1-alpha"],
            &["src/core/**"],
            Some("t1"),
        );
        let b2_wt = add_member(
            &broker,
            "builder-t2",
            RoleId::Builder,
            WorkspaceMode::Share,
            &["t2-beta"],
            &["src/adapters/**"],
            Some("t2"),
        );
        let b3_wt = add_member(
            &broker,
            "builder-t3",
            RoleId::Builder,
            WorkspaceMode::Share,
            &["t3-gamma"],
            &["src/cli/**"],
            Some("t3"),
        );

        assert_eq!(
            git::head_sha(&b1_wt).expect("b1 head"),
            l1,
            "builder-t1 must fork from t1's locked_commit"
        );
        assert_eq!(
            git::head_sha(&b2_wt).expect("b2 head"),
            l2,
            "builder-t2 must fork from t2's locked_commit"
        );
        assert_eq!(
            git::head_sha(&b3_wt).expect("b3 head"),
            c0,
            "builder-t3 (no locked spec) must fall back to root HEAD"
        );
    }
}

#[test]
fn inv_t3_2b_cherry_picked_locked_spec_passes_jigs_and_tampering_still_fails() {
    let (_tmp, repo, c0) = init_standard_repo();
    let cfg = ProjectConfig::default();

    // Spec commit on a separate branch introduces locked test + unowned outline.
    git_cmd(&repo, &["checkout", "-qb", "spec-branch", &c0]);
    let l1 = commit_files(
        &repo,
        &[
            ("tests/pdd_cp.rs", "#[test] fn cherry_picked_spec() {}\n"),
            (
                "src/adapters/outline_cp.rs",
                "fn outline_cp() -> u32 { 0 }\n",
            ),
        ],
        "locked spec commit l1",
    );

    // Builder starts on pre-spec base `c0`, commits owned edit, then cherry-picks `l1`.
    git_cmd(&repo, &["checkout", "-qb", "builder-branch", &c0]);
    commit_files(
        &repo,
        &[("src/core/lib.rs", "pub fn core_val() -> u32 { 11 }\n")],
        "builder owned edit before cherry-pick",
    );
    git_cmd(&repo, &["cherry-pick", &l1]);
    assert!(
        !git::is_ancestor(&repo, &l1, "HEAD"),
        "cherry-picked commit must have a distinct SHA so l1 is NOT an ancestor of HEAD"
    );

    let owned = vec!["src/core/**".to_owned()];
    let specs = [locked_spec("cp-spec", Some(&l1), &["tests/pdd_cp.rs"])];

    // Identical cherry-picked locked spec must pass BOTH OwnershipFence and locked_spec_violations.
    let pass_report = run_fence_check(&repo, &cfg, Some(&c0), &c0, &owned, &specs);
    assert!(
        pass_report.locked_spec_violations.is_empty(),
        "cherry-picked identical locked spec must have 0 locked_spec_violations, got {:?}",
        pass_report.locked_spec_violations
    );
    assert!(
        pass_report.blast_radius.ownership_violations.is_empty(),
        "cherry-picked identical locked spec must have 0 ownership_violations, got {:?}",
        pass_report.blast_radius.ownership_violations
    );
    assert_eq!(pass_report.status, CheckStatus::Pass);

    // Tampering with the cherry-picked locked test (dirty edit) MUST fail BOTH checks.
    write_file(
        &repo.join("tests/pdd_cp.rs"),
        "#[test] fn cherry_picked_spec() { /* tampered */ }\n",
    );
    let dirty_tamper = run_fence_check(&repo, &cfg, Some(&c0), &c0, &owned, &specs);
    assert!(
        !dirty_tamper.locked_spec_violations.is_empty(),
        "dirty tampering after cherry-pick must fail locked_spec_violations"
    );
    assert!(
        dirty_tamper
            .blast_radius
            .ownership_violations
            .iter()
            .any(|p| p == "tests/pdd_cp.rs"),
        "dirty tampering after cherry-pick must lose ownership exemption, got {:?}",
        dirty_tamper.blast_radius.ownership_violations
    );
    assert_eq!(dirty_tamper.status, CheckStatus::CodeFailure);

    // Committing the tampered locked test MUST still fail BOTH checks.
    git_cmd(&repo, &["add", "tests/pdd_cp.rs"]);
    git_cmd(&repo, &["commit", "-q", "-m", "tamper locked test"]);
    let committed_tamper = run_fence_check(&repo, &cfg, Some(&c0), &c0, &owned, &specs);
    assert!(
        !committed_tamper.locked_spec_violations.is_empty(),
        "committed tampering after cherry-pick must fail locked_spec_violations"
    );
    assert!(
        committed_tamper
            .blast_radius
            .ownership_violations
            .iter()
            .any(|p| p == "tests/pdd_cp.rs"),
        "committed tampering after cherry-pick must lose ownership exemption"
    );
    assert_eq!(committed_tamper.status, CheckStatus::CodeFailure);

    // Restore locked test to exact locked blob, then tamper with unowned outline file -> must fail ownership.
    commit_files(
        &repo,
        &[
            ("tests/pdd_cp.rs", "#[test] fn cherry_picked_spec() {}\n"),
            (
                "src/adapters/outline_cp.rs",
                "fn outline_cp() -> u32 { 999 }\n",
            ),
        ],
        "restore test but tamper outline",
    );
    let outline_tamper = run_fence_check(&repo, &cfg, Some(&c0), &c0, &owned, &specs);
    assert!(
        outline_tamper
            .blast_radius
            .ownership_violations
            .iter()
            .any(|p| p == "src/adapters/outline_cp.rs"),
        "modified unowned outline after cherry-pick must fail ownership_violations, got {:?}",
        outline_tamper.blast_radius.ownership_violations
    );
    assert_eq!(outline_tamper.status, CheckStatus::CodeFailure);
}

#[test]
fn inv_t3_2c_broker_merge_exempts_untouched_locked_spec_ancestor_and_cherry_pick_but_refuses_tampering()
 {
    // Case 1: Ancestor locked spec (not yet on root HEAD) merges cleanly through `broker_merge.rs`.
    {
        let (tmp, repo, _c0) = init_standard_repo();
        let broker = open_broker(
            &repo,
            &tmp.path().join("run-ancestor"),
            WorkflowMode::Standard,
            ProofTier::Standard,
        );
        let spec_wt = add_member(
            &broker,
            "spec-1",
            RoleId::SpecAuthor,
            WorkspaceMode::Share,
            &["main"],
            &[],
            None,
        );
        let _rev = add_member(
            &broker,
            "rev-1",
            RoleId::Reviewer,
            WorkspaceMode::Inherit,
            &["main"],
            &[],
            None,
        );
        let l1 = commit_files(
            &spec_wt,
            &[
                ("tests/pdd_merge_anc.rs", "#[test] fn anc_spec() {}\n"),
                (
                    "src/adapters/outline_anc.rs",
                    "fn anc_outline() -> u32 { 0 }\n",
                ),
            ],
            "spec ancestor commit",
        );
        submit_approve_and_lock(
            &broker,
            "spec-1",
            "rev-1",
            "spec-anc",
            &["tests/pdd_merge_anc.rs"],
            &l1,
            "echo fails && exit 1",
        );

        let b1_wt = add_member(
            &broker,
            "builder-1",
            RoleId::Builder,
            WorkspaceMode::Share,
            &["main"],
            &["src/core/**"],
            None,
        );
        broker
            .assign_pdd_builder(&MemberName::coordinator(), "spec-anc", &member("builder-1"))
            .expect("assign builder");
        if !git::is_ancestor(&b1_wt, &l1, "HEAD") {
            git_cmd(&b1_wt, &["merge", "-q", "--no-edit", &l1]);
        }
        let b1_sha = commit_files(
            &b1_wt,
            &[("src/core/lib.rs", "pub fn core_val() -> u32 { 100 }\n")],
            "builder-1 implements core",
        );

        let (_, report) = broker
            .record_signoff_and_merge(
                &member("rev-1"),
                Some(&member("builder-1")),
                false,
                true,
                "approved ancestor spec branch",
                "verified",
                Vec::new(),
            )
            .expect("signoff and merge must succeed");
        let (status, detail) = status_of(&report.expect("merge report"), "builder-1");
        assert_eq!(
            status, "merged",
            "broker_merge must exempt untouched ancestor locked-spec files: {detail}"
        );
        assert!(
            git::is_ancestor(&repo, &b1_sha, "HEAD"),
            "root HEAD must contain merged builder-1 commit"
        );
        assert!(repo.join("tests/pdd_merge_anc.rs").is_file());
    }

    // Case 2: Cherry-picked locked spec (builder forked pre-spec) merges cleanly through `broker_merge.rs`.
    {
        let (tmp, repo, _c0) = init_standard_repo();
        let broker = open_broker(
            &repo,
            &tmp.path().join("run-cherry"),
            WorkflowMode::Standard,
            ProofTier::Standard,
        );
        let spec_wt = add_member(
            &broker,
            "spec-1",
            RoleId::SpecAuthor,
            WorkspaceMode::Share,
            &["main"],
            &[],
            None,
        );
        let _rev = add_member(
            &broker,
            "rev-1",
            RoleId::Reviewer,
            WorkspaceMode::Inherit,
            &["main"],
            &[],
            None,
        );
        // Spawn builder BEFORE spec is locked so it forks from pre-spec c0.
        let b1_wt = add_member(
            &broker,
            "builder-1",
            RoleId::Builder,
            WorkspaceMode::Share,
            &["main"],
            &["src/core/**"],
            None,
        );
        let l2 = commit_files(
            &spec_wt,
            &[
                ("tests/pdd_merge_cp.rs", "#[test] fn cp_spec() {}\n"),
                (
                    "src/adapters/outline_cp.rs",
                    "fn cp_outline() -> u32 { 0 }\n",
                ),
            ],
            "spec cherry-pick commit",
        );
        submit_approve_and_lock(
            &broker,
            "spec-1",
            "rev-1",
            "spec-cp",
            &["tests/pdd_merge_cp.rs"],
            &l2,
            "echo fails && exit 1",
        );
        broker
            .assign_pdd_builder(&MemberName::coordinator(), "spec-cp", &member("builder-1"))
            .expect("assign builder");

        commit_files(
            &b1_wt,
            &[("src/core/lib.rs", "pub fn core_val() -> u32 { 200 }\n")],
            "builder-1 core edit",
        );
        git_cmd(&b1_wt, &["cherry-pick", &l2]);
        let b1_sha = git::head_sha(&b1_wt).expect("b1 sha");
        assert!(!git::is_ancestor(&b1_wt, &l2, "HEAD"));

        let (_, report) = broker
            .record_signoff_and_merge(
                &member("rev-1"),
                Some(&member("builder-1")),
                false,
                true,
                "approved cherry-picked spec branch",
                "verified",
                Vec::new(),
            )
            .expect("signoff and merge must succeed for cherry-picked locked spec");
        let (status, detail) = status_of(&report.expect("merge report"), "builder-1");
        assert_eq!(
            status, "merged",
            "broker_merge must exempt untouched cherry-picked locked-spec files: {detail}"
        );
        assert!(
            git::is_ancestor(&repo, &b1_sha, "HEAD"),
            "root HEAD must contain cherry-picked builder-1 commit"
        );
        assert!(repo.join("tests/pdd_merge_cp.rs").is_file());
    }

    // Case 3: Tampered locked spec or unowned non-spec file MUST NOT merge onto root HEAD.
    {
        let (tmp, repo, _c0) = init_standard_repo();
        let broker = open_broker(
            &repo,
            &tmp.path().join("run-tamper"),
            WorkflowMode::Standard,
            ProofTier::Standard,
        );
        let spec_wt = add_member(
            &broker,
            "spec-1",
            RoleId::SpecAuthor,
            WorkspaceMode::Share,
            &["main"],
            &[],
            None,
        );
        let _rev = add_member(
            &broker,
            "rev-1",
            RoleId::Reviewer,
            WorkspaceMode::Inherit,
            &["main"],
            &[],
            None,
        );
        let l3 = commit_files(
            &spec_wt,
            &[("tests/pdd_tamper.rs", "#[test] fn original() {}\n")],
            "spec tamper baseline",
        );
        submit_approve_and_lock(
            &broker,
            "spec-1",
            "rev-1",
            "spec-tamper",
            &["tests/pdd_tamper.rs"],
            &l3,
            "echo fails && exit 1",
        );
        let b1_wt = add_member(
            &broker,
            "builder-1",
            RoleId::Builder,
            WorkspaceMode::Share,
            &["main"],
            &["src/core/**"],
            None,
        );
        broker
            .assign_pdd_builder(
                &MemberName::coordinator(),
                "spec-tamper",
                &member("builder-1"),
            )
            .expect("assign builder");
        if !git::is_ancestor(&b1_wt, &l3, "HEAD") {
            git_cmd(&b1_wt, &["cherry-pick", &l3]);
        }
        let bad_sha = commit_files(
            &b1_wt,
            &[
                ("src/core/lib.rs", "pub fn core_val() -> u32 { 300 }\n"),
                ("tests/pdd_tamper.rs", "#[test] fn weakened() {}\n"),
            ],
            "builder tampers locked test",
        );

        let res = broker.record_signoff_and_merge(
            &member("rev-1"),
            Some(&member("builder-1")),
            false,
            true,
            "attempt signoff on tampered branch",
            "",
            Vec::new(),
        );
        if let Ok((_, Some(report))) = res {
            let (status, detail) = status_of(&report, "builder-1");
            assert_eq!(
                status, "failed",
                "tampered branch must fail merge: {detail}"
            );
        }
        assert!(
            !git::is_ancestor(&repo, &bad_sha, "HEAD"),
            "tampered locked-spec commit must never land on root HEAD"
        );
    }
}

// ============================================================================
// INV-T3-3: `lock_spec` post-build artifact tolerance & pre-lock fmt/clippy
// ============================================================================

#[test]
fn inv_t3_3a_lock_spec_tolerates_post_build_untracked_artifacts_but_refuses_dirty_pre_lock_and_tracked_edits()
 {
    let (tmp, repo, _base) = init_standard_repo();
    let c0 = commit_files(
        &repo,
        &[("tests/non_rust_spec.txt", "non-rust spec placeholder\n")],
        "commit non-rust spec placeholder",
    );
    let broker = open_broker(
        &repo,
        &tmp.path().join("run"),
        WorkflowMode::Standard,
        ProofTier::Standard,
    );
    broker
        .set_inherit_workspace_consent(true)
        .expect("inherit consent");

    let _spec_auth = add_member(
        &broker,
        "spec-auth",
        RoleId::SpecAuthor,
        WorkspaceMode::Inherit,
        &["main"],
        &[],
        None,
    );
    let _rev = add_member(
        &broker,
        "rev-1",
        RoleId::Reviewer,
        WorkspaceMode::Inherit,
        &["main"],
        &[],
        None,
    );
    let coord = MemberName::coordinator();

    // 1) Pre-lock dirty/untracked file MUST still be refused before build runs.
    broker
        .submit_pdd_spec(
            &member("spec-auth"),
            "pre-dirty".to_owned(),
            vec!["pre-lock cleanliness".to_owned()],
            vec!["tests/non_rust_spec.txt".to_owned()],
            Some(ProofTier::Standard),
            Some("echo fails && exit 1".to_owned()),
            Some("echo build ok".to_owned()),
        )
        .expect("submit pre-dirty");
    broker
        .approve_invariants_as_member(&member("rev-1"), "pre-dirty")
        .expect("approve pre-dirty");
    write_file(&repo.join("untracked_before_lock.txt"), "dirty\n");
    let pre_dirty_err = broker
        .lock_pdd_spec(&coord, "pre-dirty", Some(c0.clone()))
        .expect_err("dirty workspace before lock_spec must be refused");
    assert!(
        pre_dirty_err.to_string().contains("uncommitted")
            || pre_dirty_err.to_string().contains("untracked"),
        "expected dirty pre-lock refusal, got: {pre_dirty_err}"
    );
    fs::remove_file(repo.join("untracked_before_lock.txt")).expect("remove scratch");

    // 2) Clean pre-lock workspace where `build_command` generates untracked build output
    //    artifacts (`ios/.build/debug/artifact.o` and `target/debug/stamp.bin`, NOT in `.gitignore`)
    //    MUST succeed and lock at `c0`.
    broker
        .submit_pdd_spec(
            &member("spec-auth"),
            "post-build-artifacts".to_owned(),
            vec!["post-build artifact tolerance".to_owned()],
            vec!["tests/non_rust_spec.txt".to_owned()],
            Some(ProofTier::Standard),
            Some("echo test fails against outlines && exit 1".to_owned()),
            Some(
                "mkdir -p ios/.build/debug target/debug && echo art > ios/.build/debug/artifact.o && echo bin > target/debug/stamp.bin"
                    .to_owned(),
            ),
        )
        .expect("submit post-build-artifacts");
    broker
        .approve_invariants_as_member(&member("rev-1"), "post-build-artifacts")
        .expect("approve post-build-artifacts");
    let locked = broker
        .lock_pdd_spec(&coord, "post-build-artifacts", Some(c0.clone()))
        .expect("lock_spec must tolerate untracked build artifacts created by build_command");
    assert_eq!(locked.locked_commit.as_deref(), Some(c0.as_str()));
    fs::remove_dir_all(repo.join("ios")).expect("cleanup ios/.build");
    fs::remove_dir_all(repo.join("target")).expect("cleanup target");

    // 3) Clean pre-lock workspace where `build_command` mutates a TRACKED file (`README.md`)
    //    MUST still be refused.
    broker
        .submit_pdd_spec(
            &member("spec-auth"),
            "tracked-mutation".to_owned(),
            vec!["tracked files immutable during lock".to_owned()],
            vec!["tests/non_rust_spec.txt".to_owned()],
            Some(ProofTier::Standard),
            Some("echo test fails && exit 1".to_owned()),
            Some("echo mutated >> README.md".to_owned()),
        )
        .expect("submit tracked-mutation");
    broker
        .approve_invariants_as_member(&member("rev-1"), "tracked-mutation")
        .expect("approve tracked-mutation");
    let tracked_err = broker
        .lock_pdd_spec(&coord, "tracked-mutation", Some(c0))
        .expect_err("mutating tracked files during lock_spec must still be refused");
    assert!(
        !tracked_err.to_string().is_empty(),
        "expected tracked-file mutation refusal"
    );
    let specs = broker.list_pdd_specs().expect("list specs");
    assert!(
        specs
            .iter()
            .find(|s| s.spec_id == "tracked-mutation")
            .expect("tracked-mutation spec")
            .locked_commit
            .is_none(),
        "refused spec must remain unlocked"
    );
}

#[test]
fn inv_t3_3b_lock_spec_catches_rustfmt_and_clippy_defects_in_locked_tests_before_locking() {
    let tmp = TempDir::new().expect("create tempdir");
    let repo = tmp.path().join("crate-repo");

    // Build a real zero-dependency Cargo crate with tracked `Cargo.lock` and `.gitignore` for `target/`.
    fs::create_dir_all(repo.join("src")).expect("mkdir src");
    write_file(&repo.join(".gitignore"), "target/\n");
    write_file(
        &repo.join("Cargo.toml"),
        "[package]\nname = \"pdd_lint_fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    write_file(
        &repo.join("src/lib.rs"),
        "pub fn add(a: i32, b: i32) -> i32 {\n    let _ = (a, b);\n    todo!(\"outline\")\n}\n",
    );
    let lock_out = Command::new("cargo")
        .arg("generate-lockfile")
        .current_dir(&repo)
        .output()
        .expect("run cargo generate-lockfile");
    assert!(
        lock_out.status.success(),
        "cargo generate-lockfile failed: {}",
        String::from_utf8_lossy(&lock_out.stderr)
    );

    git_cmd(&repo, &["init", "-q", "-b", "main"]);
    git_cmd(&repo, &["config", "core.autocrlf", "false"]);
    git_cmd(&repo, &["config", "core.eol", "lf"]);
    git_cmd(&repo, &["config", "user.name", "pdd-t3"]);
    git_cmd(
        &repo,
        &["config", "user.email", "pdd-t3@swarm-runner.local"],
    );
    git_cmd(&repo, &["add", "-A"]);
    git_cmd(&repo, &["commit", "-q", "-m", "initial cargo crate"]);

    let broker = open_broker(
        &repo,
        &tmp.path().join("run"),
        WorkflowMode::Standard,
        ProofTier::Standard,
    );
    let spec_wt = add_member(
        &broker,
        "spec-rust",
        RoleId::SpecAuthor,
        WorkspaceMode::Share,
        &["main"],
        &[],
        None,
    );
    let _rev = add_member(
        &broker,
        "rev-rust",
        RoleId::Reviewer,
        WorkspaceMode::Inherit,
        &["main"],
        &[],
        None,
    );
    let coord = MemberName::coordinator();
    let build_cmd = Some("cargo test --test pdd_demo_spec --no-run".to_owned());
    let test_cmd = Some("cargo test --test pdd_demo_spec".to_owned());

    // 1) Unformatted locked Rust test -> MUST be caught BEFORE lock_spec locks.
    let unformatted_sha = commit_files(
        &spec_wt,
        &[(
            "tests/pdd_demo_spec.rs",
            "#[test]\nfn demo_fails(){assert_eq!(pdd_lint_fixture::add(1,2),3);}\n",
        )],
        "add unformatted locked spec",
    );
    broker
        .submit_pdd_spec(
            &member("spec-rust"),
            "lint-fmt-defect".to_owned(),
            vec!["add sums two integers".to_owned()],
            vec!["tests/pdd_demo_spec.rs".to_owned()],
            Some(ProofTier::Standard),
            test_cmd.clone(),
            build_cmd.clone(),
        )
        .expect("submit fmt defect spec");
    broker
        .approve_invariants_as_member(&member("rev-rust"), "lint-fmt-defect")
        .expect("approve fmt defect spec");
    let fmt_err = broker
        .lock_pdd_spec(&coord, "lint-fmt-defect", Some(unformatted_sha))
        .expect_err("unformatted locked test file MUST be rejected before lock_spec locks");
    let fmt_msg = fmt_err.to_string().to_ascii_lowercase();
    assert!(
        fmt_msg.contains("fmt") || fmt_msg.contains("format"),
        "expected rustfmt diagnostic in lock refusal, got: {fmt_err}"
    );
    assert!(
        broker
            .list_pdd_specs()
            .expect("list")
            .iter()
            .find(|s| s.spec_id == "lint-fmt-defect")
            .expect("spec")
            .locked_commit
            .is_none(),
        "spec with formatting defect must remain unlocked"
    );

    // 2) Properly formatted locked Rust test with a clippy warning (`clippy::len_zero`) ->
    //    MUST be caught BEFORE lock_spec locks.
    let clippy_sha = commit_files(
        &spec_wt,
        &[(
            "tests/pdd_demo_spec.rs",
            "#[test]\nfn demo_fails() {\n    let items: Vec<i32> = Vec::new();\n    assert!(items.len() == 0);\n    assert_eq!(pdd_lint_fixture::add(1, 2), 3);\n}\n",
        )],
        "format test but include clippy warning",
    );
    broker
        .submit_pdd_spec(
            &member("spec-rust"),
            "lint-clippy-defect".to_owned(),
            vec!["add sums two integers".to_owned()],
            vec!["tests/pdd_demo_spec.rs".to_owned()],
            Some(ProofTier::Standard),
            test_cmd.clone(),
            build_cmd.clone(),
        )
        .expect("submit clippy defect spec");
    broker
        .approve_invariants_as_member(&member("rev-rust"), "lint-clippy-defect")
        .expect("approve clippy defect spec");
    let clippy_err = broker
        .lock_pdd_spec(&coord, "lint-clippy-defect", Some(clippy_sha))
        .expect_err("clippy-broken locked test file MUST be rejected before lock_spec locks");
    let clippy_msg = clippy_err.to_string().to_ascii_lowercase();
    assert!(
        clippy_msg.contains("clippy") || clippy_msg.contains("lint"),
        "expected clippy diagnostic in lock refusal, got: {clippy_err}"
    );
    assert!(
        broker
            .list_pdd_specs()
            .expect("list")
            .iter()
            .find(|s| s.spec_id == "lint-clippy-defect")
            .expect("spec")
            .locked_commit
            .is_none(),
        "spec with clippy defect must remain unlocked"
    );

    // 3) Cleanly formatted AND clippy-clean failing test -> MUST lock cleanly.
    let clean_sha = commit_files(
        &spec_wt,
        &[(
            "tests/pdd_demo_spec.rs",
            "#[test]\nfn demo_fails() {\n    assert_eq!(pdd_lint_fixture::add(1, 2), 3);\n}\n",
        )],
        "cleanly formatted clippy-clean spec",
    );
    broker
        .submit_pdd_spec(
            &member("spec-rust"),
            "lint-clean-spec".to_owned(),
            vec!["add sums two integers".to_owned()],
            vec!["tests/pdd_demo_spec.rs".to_owned()],
            Some(ProofTier::Standard),
            test_cmd,
            build_cmd,
        )
        .expect("submit clean spec");
    broker
        .approve_invariants_as_member(&member("rev-rust"), "lint-clean-spec")
        .expect("approve clean spec");
    let locked = broker
        .lock_pdd_spec(&coord, "lint-clean-spec", Some(clean_sha.clone()))
        .expect("cleanly formatted and clippy-clean failing spec must lock");
    assert_eq!(locked.locked_commit.as_deref(), Some(clean_sha.as_str()));
}

// ============================================================================
// INV-T3-4: Companion lockfiles, extensionless scripts, & max_files_per_worker
// ============================================================================

const COMPANION_LOCKFILE_PAIRS: [(&str, &str); 6] = [
    ("Cargo.toml", "Cargo.lock"),
    ("Package.swift", "Package.resolved"),
    ("package.json", "package-lock.json"),
    ("package.json", "pnpm-lock.yaml"),
    ("package.json", "bun.lock"),
    ("package.json", "bun.lockb"),
];

#[test]
fn inv_t3_4a_companion_lockfiles_auto_allowed_in_checks_and_merge_queue() {
    // 1) Pure `verify_owned_paths` checks at both repo root and nested subdirectories.
    for prefix in ["", "desktop/", "apps/web/"] {
        for (manifest, lockfile) in COMPANION_LOCKFILE_PAIRS {
            let owned_manifest = format!("{prefix}{manifest}");
            let changed_lock = format!("{prefix}{lockfile}");

            let allowed = verify_owned_paths(
                std::slice::from_ref(&owned_manifest),
                std::slice::from_ref(&changed_lock),
            );
            assert!(
                allowed.is_empty(),
                "owning '{owned_manifest}' must auto-allow companion '{changed_lock}', got {allowed:?}"
            );

            // Owning a non-manifest path must NOT allow the lockfile.
            let denied_unrelated = verify_owned_paths(
                &["src/core/**".to_owned()],
                std::slice::from_ref(&changed_lock),
            );
            assert_eq!(
                denied_unrelated.len(),
                1,
                "unowned manifest must still reject '{changed_lock}'"
            );
            assert_eq!(denied_unrelated[0].kind, FindingKind::OwnershipViolation);

            // Owning the manifest in a DIFFERENT directory must NOT allow this lockfile.
            let other_dir_manifest = format!("other_pkg/{manifest}");
            let denied_wrong_dir =
                verify_owned_paths(&[other_dir_manifest], std::slice::from_ref(&changed_lock));
            assert_eq!(
                denied_wrong_dir.len(),
                1,
                "manifest in different directory must not allow '{changed_lock}'"
            );

            // Owning the manifest must NOT allow unrelated sibling files.
            let unrelated_sibling = format!("{prefix}README.md");
            let denied_sibling = verify_owned_paths(&[owned_manifest], &[unrelated_sibling]);
            assert_eq!(denied_sibling.len(), 1);
            assert_eq!(denied_sibling[0].kind, FindingKind::OwnershipViolation);
        }
    }

    // Cross-ecosystem mismatch: owning Cargo.toml must NOT allow package-lock.json or Package.resolved.
    for foreign in [
        "package-lock.json",
        "pnpm-lock.yaml",
        "bun.lock",
        "bun.lockb",
        "Package.resolved",
    ] {
        let findings = verify_owned_paths(&["Cargo.toml".to_owned()], &[foreign.to_owned()]);
        assert_eq!(
            findings.len(),
            1,
            "owning Cargo.toml must not allow unrelated lockfile '{foreign}'"
        );
    }

    // 2) End-to-end check suite (`jigs.rs`) + merge queue (`broker_merge.rs`) with companion lockfiles.
    let (tmp, repo, _c0) = init_standard_repo();
    commit_files(
        &repo,
        &[
            ("ios/Package.swift", "// swift-tools-version: 5.9\n"),
            ("ios/Package.resolved", "{ \"pins\": [] }\n"),
            ("apps/web/package.json", "{ \"name\": \"web\" }\n"),
            ("apps/web/package-lock.json", "{ \"lockfileVersion\": 3 }\n"),
        ],
        "add manifests and lockfiles",
    );
    let broker = open_broker(
        &repo,
        &tmp.path().join("run"),
        WorkflowMode::QuickFix,
        ProofTier::Fast,
    );
    let b1_wt = add_member(
        &broker,
        "builder-1",
        RoleId::Builder,
        WorkspaceMode::Share,
        &["main"],
        &["ios/Package.swift", "apps/web/package.json"],
        None,
    );
    let _rev = add_member(
        &broker,
        "rev-1",
        RoleId::Reviewer,
        WorkspaceMode::Inherit,
        &["main"],
        &[],
        None,
    );

    let sha = commit_files(
        &b1_wt,
        &[
            ("ios/Package.swift", "// swift-tools-version: 6.0\n"),
            ("ios/Package.resolved", "{ \"pins\": [\"dep\"] }\n"),
            (
                "apps/web/package.json",
                "{ \"name\": \"web\", \"version\": \"1.0.1\" }\n",
            ),
            (
                "apps/web/package-lock.json",
                "{ \"lockfileVersion\": 3, \"name\": \"web\" }\n",
            ),
        ],
        "update manifests and companion lockfiles",
    );

    let check_report = broker
        .run_checks(&member("builder-1"), None, false, None)
        .expect("run_checks builder-1");
    assert!(
        check_report.blast_radius.ownership_violations.is_empty(),
        "companion lockfiles must pass OwnershipFence, got {:?}",
        check_report.blast_radius.ownership_violations
    );
    assert_eq!(check_report.status, CheckStatus::Pass);

    let (_, merge_report) = broker
        .record_signoff_and_merge(
            &member("rev-1"),
            Some(&member("builder-1")),
            false,
            true,
            "approved companion lockfiles",
            "verified",
            Vec::new(),
        )
        .expect("signoff and merge must allow companion lockfiles");
    let (status, detail) = status_of(&merge_report.expect("merge report"), "builder-1");
    assert_eq!(
        status, "merged",
        "broker_merge must allow companion lockfiles when parent manifest is owned: {detail}"
    );
    assert!(git::is_ancestor(&repo, &sha, "HEAD"));
}

#[test]
fn inv_t3_4b_extensionless_scripts_extracted_by_path_overlap_without_prose_false_positives() {
    let brief = make_brief(
        "Fix `packs/jigs/openapi/check`, packs/jigs/sql-migrations/check, and `packs/jigs/rust/check:42`.\n\
         Also update `.swarm/verify/swarm-runner-verification/ctl` and .swarm/bench/hotpaths/bench plus `scripts/ci/release`.\n\
         Ignore prose read/write, pass/fail, and/or, true/false, 5/10, 409/400/404, /api/v1/users/profile, https://example.com/a/b/c, ../escape/script, foo:bar, and example.com.",
        vec!["Keep `packs/jigs/openapi/check` POSIX-compatible.".to_owned()],
    );

    let paths = extract_brief_owned_paths(&brief);
    for expected in [
        "packs/jigs/openapi/check",
        "packs/jigs/sql-migrations/check",
        "packs/jigs/rust/check",
        ".swarm/verify/swarm-runner-verification/ctl",
        ".swarm/bench/hotpaths/bench",
        "scripts/ci/release",
    ] {
        assert!(
            paths.contains(&expected.to_owned()),
            "missing extensionless script path '{expected}' in {paths:?}"
        );
    }

    for rejected in [
        "read/write",
        "pass/fail",
        "and/or",
        "true/false",
        "5/10",
        "409/400/404",
        "/api/v1/users/profile",
        "https://example.com/a/b/c",
        "../escape/script",
        "foo:bar",
        "example.com",
    ] {
        assert!(
            !paths.iter().any(|p| p == rejected || p.contains("..")),
            "must not extract prose/noise '{rejected}': {paths:?}"
        );
    }

    assert!(paths_overlap(
        "packs/jigs/openapi/check",
        "packs/jigs/openapi/**"
    ));
    assert!(paths_overlap(
        "packs/jigs/openapi/check",
        "packs/jigs/openapi/check"
    ));
    assert!(!paths_overlap(
        "packs/jigs/openapi/check",
        "packs/jigs/rust/check"
    ));
}

#[test]
fn inv_t3_4c_locked_spec_test_files_excluded_from_max_files_per_worker_preserving_production_cap() {
    let (_tmp, repo, c0) = init_standard_repo();

    // Locked spec introduces 3 test files (by themselves > max_files_per_worker = 2).
    let l1 = commit_files(
        &repo,
        &[
            ("tests/pdd_cap_1.rs", "#[test] fn c1() {}\n"),
            ("tests/pdd_cap_2.rs", "#[test] fn c2() {}\n"),
            ("tests/pdd_cap_3.rs", "#[test] fn c3() {}\n"),
        ],
        "locked spec with 3 test files",
    );

    // Builder edits 2 production files (within cap = 2 once locked spec files are excluded).
    commit_files(
        &repo,
        &[
            ("src/core/lib.rs", "pub fn core_val() -> u32 { 10 }\n"),
            ("src/core/extra.rs", "fn extra_val() -> u32 { 20 }\n"),
        ],
        "builder edits 2 production files",
    );

    let cfg = ProjectConfig {
        blast_radius: BlastRadiusConfig {
            max_file_lines: None,
            max_files_per_worker: Some(2),
        },
        ..ProjectConfig::default()
    };
    let owned = vec![
        "src/core/**".to_owned(),
        "tests/pdd_unlocked_helper.rs".to_owned(),
    ];
    let specs = [locked_spec(
        "cap-spec",
        Some(&l1),
        &[
            "tests/pdd_cap_1.rs",
            "tests/pdd_cap_2.rs",
            "tests/pdd_cap_3.rs",
        ],
    )];

    let within_cap = run_fence_check(&repo, &cfg, Some(&c0), &c0, &owned, &specs);
    assert!(
        !within_cap
            .static_findings
            .iter()
            .any(|f| f.kind == FindingKind::BlastRadiusExceeded),
        "locked spec/test files must be excluded from max_files_per_worker, got {:?}",
        within_cap.static_findings
    );
    assert!(
        within_cap.blast_radius.ownership_violations.is_empty(),
        "ownership violations must stay empty, got {:?}",
        within_cap.blast_radius.ownership_violations
    );
    assert_eq!(
        within_cap.blast_radius.files_changed, 5,
        "INV-OF3: blast_radius.files_changed stays unfiltered (3 spec + 2 prod)"
    );
    assert_eq!(within_cap.status, CheckStatus::Pass);

    // Negative control: an UNLOCKED test file (`tests/pdd_unlocked_helper.rs`, owned so ownership
    // stays clean) MUST still count toward `max_files_per_worker = 2`, defeating a lazy exclusion
    // of all `tests/**` or `tests/pdd_*` files.
    let before_over_cap = git::head_sha(&repo).expect("head before over-cap");
    commit_files(
        &repo,
        &[(
            "tests/pdd_unlocked_helper.rs",
            "#[test] fn unlocked_helper() {}\n",
        )],
        "builder adds unlocked test file",
    );
    let over_cap_unlocked_test = run_fence_check(&repo, &cfg, Some(&c0), &c0, &owned, &specs);
    assert!(
        over_cap_unlocked_test
            .blast_radius
            .ownership_violations
            .is_empty(),
        "owned unlocked test must not fail ownership, got {:?}",
        over_cap_unlocked_test.blast_radius.ownership_violations
    );
    assert!(
        over_cap_unlocked_test
            .static_findings
            .iter()
            .any(|f| f.kind == FindingKind::BlastRadiusExceeded),
        "2 production + 1 unlocked test file must exceed max_files_per_worker = 2, got {:?}",
        over_cap_unlocked_test.static_findings
    );
    assert_eq!(over_cap_unlocked_test.status, CheckStatus::CodeFailure);

    // Reset back to the 2-prod-file commit and verify a 3rd production file also trips the cap.
    git_cmd(&repo, &["reset", "-q", "--hard", &before_over_cap]);
    commit_files(
        &repo,
        &[("src/core/third.rs", "fn third_val() -> u32 { 30 }\n")],
        "builder edits 3rd production file",
    );
    let over_cap = run_fence_check(&repo, &cfg, Some(&c0), &c0, &owned, &specs);
    assert!(
        over_cap
            .static_findings
            .iter()
            .any(|f| f.kind == FindingKind::BlastRadiusExceeded),
        "3 production files must still exceed max_files_per_worker = 2, got {:?}",
        over_cap.static_findings
    );
    assert_eq!(over_cap.status, CheckStatus::CodeFailure);
}

// ============================================================================
// Seeded Property Tests (PDD Layer 1)
// ============================================================================

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        rng_seed: RngSeed::Fixed(0x0006_0003_7301),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn inv_t3_4a_proptest_companion_lockfile_laws(
        dir_segs in prop::collection::vec("[a-z][a-z0-9_-]{0,8}", 0..=3),
        pair_idx in 0usize..COMPANION_LOCKFILE_PAIRS.len(),
        other_dir in "[a-z][a-z0-9]{1,8}",
    ) {
        let (manifest, lockfile) = COMPANION_LOCKFILE_PAIRS[pair_idx];
        let prefix = if dir_segs.is_empty() {
            String::new()
        } else {
            format!("{}/", dir_segs.join("/"))
        };
        let manifest_path = format!("{prefix}{manifest}");
        let lock_path = format!("{prefix}{lockfile}");

        // Exact manifest ownership auto-allows companion lockfile in the same directory.
        prop_assert!(
            verify_owned_paths(
                std::slice::from_ref(&manifest_path),
                std::slice::from_ref(&lock_path)
            )
            .is_empty()
        );

        // Recursive glob matching the manifest also auto-allows the companion lockfile.
        let glob_manifest = format!("**/{manifest}");
        prop_assert!(
            verify_owned_paths(&[glob_manifest], std::slice::from_ref(&lock_path)).is_empty()
        );

        // Unrelated directory owning the same manifest name does NOT allow this lockfile.
        let foreign_prefix = format!("{other_dir}_foreign/");
        prop_assert_eq!(
            verify_owned_paths(
                &[format!("{foreign_prefix}{manifest}")],
                std::slice::from_ref(&lock_path)
            )
            .len(),
            1
        );

        // Unrelated sibling file in the same directory is NEVER auto-allowed.
        let sibling = format!("{prefix}unrelated_sibling.txt");
        let sibling_findings = verify_owned_paths(&[manifest_path], &[sibling]);
        prop_assert_eq!(sibling_findings.len(), 1);
        prop_assert_eq!(sibling_findings[0].kind, FindingKind::OwnershipViolation);
    }

    #[test]
    fn inv_t3_4b_proptest_extensionless_script_extraction_and_overlap(
        root in prop_oneof![Just("packs"), Just("scripts"), Just("bin"), Just(".swarm")],
        sub1 in "[a-z][a-z0-9_-]{1,10}",
        sub2 in "[a-z][a-z0-9_-]{1,10}",
        script in "[a-z][a-z0-9_-]{1,10}",
        backticked in any::<bool>(),
    ) {
        let rel = format!("{root}/{sub1}/{sub2}/{script}");
        let goal = if backticked {
            format!("Update `{rel}` and verify read/write behavior.")
        } else {
            format!("Update {rel} and verify pass/fail behavior.")
        };
        let brief = make_brief(&goal, Vec::new());
        let extracted = extract_brief_owned_paths(&brief);
        let unique: BTreeSet<&str> = extracted.iter().map(String::as_str).collect();
        prop_assert_eq!(unique.len(), extracted.len(), "no duplicate paths");
        prop_assert!(
            extracted.contains(&rel),
            "extensionless script '{rel}' must be extracted from {goal:?}: {extracted:?}"
        );
        prop_assert!(
            !extracted.iter().any(|p| p == "read/write" || p == "pass/fail"),
            "prose ratios must not be extracted: {extracted:?}"
        );
        prop_assert!(paths_overlap(&rel, &rel));
        let dir_glob = format!("{root}/{sub1}/**");
        prop_assert!(paths_overlap(&dir_glob, &rel));
    }
}
