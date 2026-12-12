//! PDD Layer 1 executable proof suite for Ticket 02 (`opt/02-check-cache-failfast`):
//! Tree-SHA Jig Cache + Fail-Fast Static Short-Circuit + Diagnostic `record_signoff` +
//! `run_spec_tests` Cache.
//!
//! Proof Tier: `Standard`
//!
//! Invariants encoded:
//! - `INV-C1`: Jig cache key depends solely on `(tree_sha, mode, selected_jigs_sig)` — collision-free
//!   and invariant across `owned_paths` additions (`swarm.own`), fast-forward merges onto repo root,
//!   and distinct commits with identical git trees; invalidates on tree change, dirty tree, or
//!   `force=true`.
//! - `INV-C2`: Jig cache read/write gates require `plan.credited.is_full()` (`mode == Full &&
//!   run_jigs == true`), clean tree, `!force` (for reads), and passing jigs (for writes), so
//!   `run_jigs=false`, `CheckMode::Fast`, dirty trees, or partial sub-package jig selections never
//!   pollute or falsely satisfy a broader `Full` check.
//! - `INV-F1`: Fail-fast short-circuit — when `static_findings` (ratchet/deferral/ownership fence)
//!   or `locked_spec_violations` are non-empty, jigs are skipped (`0` jig executions) while
//!   preserving `CheckStatus::CodeFailure`.
//! - `INV-F2`: Zero weakened gates — native static checks, ownership fences, and locked-spec
//!   verification ALWAYS run live even when the jig cache is warm for the identical git tree, so a
//!   fence or locked-spec violation on a cached tree fails with `CheckStatus::CodeFailure` and `0`
//!   additional jig executions.
//! - `INV-D1`: Diagnostic `check_builder_commit` in `record_signoff` includes concise failing step
//!   name(s) and tail output (or static/ownership failure details) in the refusal error.
//! - `INV-S1`: `run_spec_tests` cache key `(spec_id, commit_sha, test_cmd_sig)` is collision-free
//!   across `(spec_id, commit_sha, build_command, test_command)`, reuses passing results on clean
//!   commits across independent verifiers and FF-merged workspaces, and still enforces role
//!   separation and records per-actor ledger proofs.
//! - `INV-S2`: `run_spec_tests` cache only caches passing results on clean commits and bypasses on
//!   `force=true`, dirty worktree, commit SHA change, command/spec change, or prior failure.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "PDD proof suite assertions use expect/unwrap/panic for counterexample diagnostics"
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use tempfile::TempDir;

use swarm_runner::adapters::broker::{AddWorkerParams, SwarmBroker};
use swarm_runner::adapters::config::{ModelsConfig, load_or_detect_project_config};
use swarm_runner::adapters::jigs::{
    CheckStatus, OwnershipFence, run_check_suite_with_fence_and_mode,
};
use swarm_runner::adapters::packs_loader::PacksLoader;
use swarm_runner::core::check_cache::{
    can_read_jig_cache, can_read_spec_tests_cache, can_write_jig_cache, can_write_spec_tests_cache,
    jig_cache_key, selected_jigs_signature, should_short_circuit_jigs, spec_test_command_signature,
    spec_tests_cache_key,
};
use swarm_runner::core::check_mode::{CheckMode, JigSpec};
use swarm_runner::core::checks::FindingKind;
use swarm_runner::core::completion::{ProofDetail, ProofKind};
use swarm_runner::core::pdd::PddSpec;
use swarm_runner::core::types::{MemberName, ProofTier, RoleId, WorkflowMode, WorkspaceMode};

// ============================================================================
// Portable git & fixture helpers
// ============================================================================

fn sh_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=pdd-spec",
            "-c",
            "user.email=pdd-spec@swarm-runner.local",
            "-c",
            "core.autocrlf=false",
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

#[cfg(unix)]
fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path).expect("metadata").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).expect("set_permissions");
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) {}

fn write_executable(path: &Path, content: &str) {
    write_file(path, content);
    make_executable(path);
}

fn commit_files(dir: &Path, files: &[(&str, &str)], message: &str) -> String {
    for (rel, body) in files {
        write_file(&dir.join(rel), body);
    }
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", message]);
    git(dir, &["rev-parse", "HEAD"])
}

fn count_lines(path: &Path) -> usize {
    fs::read_to_string(path).map_or(0, |s| s.lines().count())
}

fn member(raw: &str) -> MemberName {
    MemberName::parse_any(raw).expect("valid member")
}

fn counter_jig_script(count_file: &Path) -> String {
    format!(
        "#!/bin/sh\necho run >> \"{}\"\nexit 0\n",
        sh_path(count_file)
    )
}

struct RepoBrokerFixture {
    tmp: TempDir,
    repo: PathBuf,
    count_file: PathBuf,
    broker: SwarmBroker,
    initial_head: String,
}

fn setup_counter_broker(
    extra_files: &[(&str, &str)],
    swarm_toml: Option<&str>,
) -> RepoBrokerFixture {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    let run_dir = tmp.path().join("run");
    let count_file = tmp.path().join("jig_runs.count");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&run_dir).expect("mkdir run");

    git(&repo, &["init", "-q"]);
    write_executable(
        &repo.join(".swarm/jigs/counter/check"),
        &counter_jig_script(&count_file),
    );
    let toml_body =
        swarm_toml.unwrap_or("[project]\nname = \"cache-test\"\njigs = [\"counter\"]\n");
    write_file(&repo.join(".swarm.toml"), toml_body);
    write_file(&repo.join("README.md"), "# ticket 02 test\n");
    for (rel, body) in extra_files {
        write_file(&repo.join(rel), body);
    }
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "initial"]);
    let initial_head = git(&repo, &["rev-parse", "HEAD"]);

    let (broker, _tok) =
        SwarmBroker::open_with_models_config(repo.clone(), run_dir, ModelsConfig::default())
            .expect("open broker");
    broker
        .set_workflow_mode(WorkflowMode::Standard)
        .expect("workflow mode");
    broker.set_proof_tier(ProofTier::Standard).expect("tier");
    broker
        .set_inherit_workspace_consent(true)
        .expect("inherit consent");

    RepoBrokerFixture {
        tmp,
        repo,
        count_file,
        broker,
        initial_head,
    }
}

fn add_worker(
    broker: &SwarmBroker,
    name: &str,
    role: RoleId,
    workspace: WorkspaceMode,
    owned_paths: Vec<String>,
) -> PathBuf {
    let coord = MemberName::coordinator();
    let added = broker
        .add_worker(
            &coord,
            AddWorkerParams {
                name: name.to_owned(),
                role,
                brief: format!("ticket 02 {name}"),
                model: None,
                workspace,
                channels: vec!["main".to_owned()],
                fork: None,
                owned_paths,
            },
        )
        .expect("add worker");
    PathBuf::from(added.workspace_path)
}

// ============================================================================
// Layer 1A: Seeded proptest pure invariants (`swarm_runner::core::check_cache`)
// ============================================================================

fn arb_check_mode() -> impl Strategy<Value = CheckMode> {
    prop_oneof![Just(CheckMode::Fast), Just(CheckMode::Full)]
}

fn arb_jig_spec() -> impl Strategy<Value = JigSpec> {
    (
        "[a-z][a-z0-9_-]{0,8}",
        prop::option::of("[a-z][a-z0-9_-]{0,8}(/[a-z][a-z0-9_-]{0,6})?"),
    )
        .prop_map(|(kind, dir)| match dir {
            Some(d) => JigSpec::in_dir(kind, d),
            None => JigSpec::root(kind),
        })
}

fn arb_adversarial_str() -> impl Strategy<Value = String> {
    prop_oneof![
        "[a-f0-9]{8,40}",
        "[a-zA-Z0-9_:\\|/.,; -]{0,24}",
        Just(String::new()),
        Just("a:b|c".to_owned()),
        Just("a:b".to_owned()),
        Just("b|c".to_owned()),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        rng_seed: RngSeed::Fixed(0x0202_CAC4_E001_0001),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn inv_c1_proptest_jig_cache_key_injectivity_and_determinism(
        tree_a in arb_adversarial_str(),
        tree_b in arb_adversarial_str(),
        mode_a in arb_check_mode(),
        mode_b in arb_check_mode(),
        jigs_a in prop::collection::vec(arb_jig_spec(), 0..4),
        jigs_b in prop::collection::vec(arb_jig_spec(), 0..4),
        extra_a in prop::collection::vec(arb_adversarial_str(), 0..3),
        extra_b in prop::collection::vec(arb_adversarial_str(), 0..3),
    ) {
        let sig_a = selected_jigs_signature(&jigs_a, &extra_a);
        let sig_a_repeat = selected_jigs_signature(&jigs_a, &extra_a);
        prop_assert_eq!(&sig_a, &sig_a_repeat, "selected_jigs_signature must be deterministic");

        let sig_b = selected_jigs_signature(&jigs_b, &extra_b);
        if (jigs_a != jigs_b) || (extra_a != extra_b) {
            prop_assert_ne!(
                &sig_a,
                &sig_b,
                "distinct (selected_jigs, extra_checks) must not collide"
            );
        } else {
            prop_assert_eq!(&sig_a, &sig_b);
        }

        let key_a = jig_cache_key(&tree_a, mode_a, &sig_a);
        let key_a_repeat = jig_cache_key(&tree_a, mode_a, &sig_a);
        prop_assert_eq!(&key_a, &key_a_repeat, "jig_cache_key must be deterministic");

        let key_b = jig_cache_key(&tree_b, mode_b, &sig_b);
        if (tree_a, mode_a, &sig_a) == (tree_b, mode_b, &sig_b) {
            prop_assert_eq!(&key_a, &key_b);
        } else {
            prop_assert_ne!(
                &key_a,
                &key_b,
                "distinct (tree_sha, mode, selected_jigs_sig) must never collide"
            );
        }
    }

    #[test]
    fn inv_c2_proptest_jig_cache_read_write_gates(
        credited in arb_check_mode(),
        clean_tree in any::<bool>(),
        force in any::<bool>(),
        jigs_passed in any::<bool>(),
    ) {
        prop_assert_eq!(
            can_read_jig_cache(credited, clean_tree, force),
            credited.is_full() && clean_tree && !force,
            "jig cache read requires credited.is_full() && clean_tree && !force"
        );
        prop_assert_eq!(
            can_write_jig_cache(credited, clean_tree, jigs_passed),
            credited.is_full() && clean_tree && jigs_passed,
            "jig cache write requires credited.is_full() && clean_tree && jigs_passed"
        );
    }

    #[test]
    fn inv_f1_proptest_short_circuit_policy(
        static_findings_count in 0usize..16,
        locked_spec_violations_count in 0usize..16,
        allow_jigs_on_static_failure in any::<bool>(),
    ) {
        let expected = !allow_jigs_on_static_failure
            && (static_findings_count > 0 || locked_spec_violations_count > 0);
        prop_assert_eq!(
            should_short_circuit_jigs(
                static_findings_count,
                locked_spec_violations_count,
                allow_jigs_on_static_failure,
            ),
            expected,
            "jigs must short-circuit iff static or locked-spec checks failed and override is false"
        );
    }

    #[test]
    fn inv_s1_proptest_spec_tests_cache_key_and_gates(
        spec_a in arb_adversarial_str(),
        spec_b in arb_adversarial_str(),
        commit_a in arb_adversarial_str(),
        commit_b in arb_adversarial_str(),
        build_a in prop::option::of(arb_adversarial_str()),
        build_b in prop::option::of(arb_adversarial_str()),
        test_a in prop::option::of(arb_adversarial_str()),
        test_b in prop::option::of(arb_adversarial_str()),
        clean_commit in any::<bool>(),
        force in any::<bool>(),
        passed in any::<bool>(),
    ) {
        let cmd_sig_a = spec_test_command_signature(build_a.as_deref(), test_a.as_deref());
        let cmd_sig_a_repeat = spec_test_command_signature(build_a.as_deref(), test_a.as_deref());
        prop_assert_eq!(&cmd_sig_a, &cmd_sig_a_repeat);

        let cmd_sig_b = spec_test_command_signature(build_b.as_deref(), test_b.as_deref());
        if (build_a, test_a) == (build_b, test_b) {
            prop_assert_eq!(&cmd_sig_a, &cmd_sig_b);
        } else {
            prop_assert_ne!(
                &cmd_sig_a,
                &cmd_sig_b,
                "distinct (build_command, test_command) must not collide (including None vs Some(\"\"))"
            );
        }

        let key_a = spec_tests_cache_key(&spec_a, &commit_a, &cmd_sig_a);
        let key_a_repeat = spec_tests_cache_key(&spec_a, &commit_a, &cmd_sig_a);
        prop_assert_eq!(&key_a, &key_a_repeat);

        let key_b = spec_tests_cache_key(&spec_b, &commit_b, &cmd_sig_b);
        if (spec_a, commit_a, &cmd_sig_a) == (spec_b, commit_b, &cmd_sig_b) {
            prop_assert_eq!(&key_a, &key_b);
        } else {
            prop_assert_ne!(
                &key_a,
                &key_b,
                "distinct (spec_id, commit_sha, test_cmd_sig) must never collide"
            );
        }

        prop_assert_eq!(
            can_read_spec_tests_cache(clean_commit, force),
            clean_commit && !force
        );
        prop_assert_eq!(
            can_write_spec_tests_cache(clean_commit, passed),
            clean_commit && passed
        );
    }
}

// ============================================================================
// Layer 1B: Real Runtime Integration Invariants
// ============================================================================

#[test]
fn inv_c1_runtime_tree_sha_cache_survives_own_ff_merge_and_identical_tree_commits() {
    let fix = setup_counter_broker(
        &[
            ("src/a.rs", "pub fn a() -> u32 { 1 }\n"),
            ("src/b.rs", "pub fn b() -> u32 { 2 }\n"),
        ],
        None,
    );
    let coord = MemberName::coordinator();
    let builder_ws = add_worker(
        &fix.broker,
        "builder-1",
        RoleId::Builder,
        WorkspaceMode::Share,
        vec!["src/a.rs".to_owned()],
    );
    let _qa_ws = add_worker(
        &fix.broker,
        "qa-1",
        RoleId::Qa,
        WorkspaceMode::Inherit,
        Vec::new(),
    );
    let builder = member("builder-1");
    let qa = member("qa-1");

    // 1. Builder commits clean work and runs Full check -> executes jig once.
    let c1 = commit_files(
        &builder_ws,
        &[("src/a.rs", "pub fn a() -> u32 { 42 }\n")],
        "builder change",
    );
    let r1 = fix
        .broker
        .run_checks_with_options(&builder, None, true, None, CheckMode::Full, false)
        .expect("builder full check");
    assert_eq!(r1.status, CheckStatus::Pass);
    assert_eq!(
        count_lines(&fix.count_file),
        1,
        "initial clean commit runs jig once"
    );

    // 2. Adding an owned path via `swarm.own` must NOT invalidate the jig cache on the same tree.
    fix.broker
        .add_owned_paths(&coord, "builder-1", vec!["src/b.rs".to_owned()])
        .expect("add owned path");
    let r2 = fix
        .broker
        .run_checks_with_options(&qa, None, true, Some(&builder), CheckMode::Full, false)
        .expect("qa check after swarm.own");
    assert_eq!(r2.status, CheckStatus::Pass);
    assert_eq!(
        count_lines(&fix.count_file),
        1,
        "swarm.own must reuse passing jig execution on identical tree"
    );

    // 3. Sign off builder -> triggers check_builder_commit (cache hit) + FF-merge to repo root.
    let (_signoff, merge) = fix
        .broker
        .record_signoff_and_merge(
            &qa,
            Some(&builder),
            false,
            true,
            "verified clean builder tip",
            "full check passed",
            vec!["run_check".to_owned()],
        )
        .expect("signoff and merge");
    assert!(
        merge.is_some(),
        "signoff on builder worktree should run merge queue"
    );
    assert_eq!(
        git(&fix.repo, &["rev-parse", "HEAD"]),
        c1,
        "repo root should fast-forward to builder commit"
    );
    assert_eq!(
        count_lines(&fix.count_file),
        1,
        "check_builder_commit during signoff must reuse cached jig pass"
    );

    // 4. Coordinator runs Full check on repo root after FF-merge -> cache HIT (still 1 jig run).
    let r_root = fix
        .broker
        .run_checks_with_options(&coord, None, true, None, CheckMode::Full, false)
        .expect("root check after FF-merge");
    assert_eq!(r_root.status, CheckStatus::Pass);
    assert_eq!(
        count_lines(&fix.count_file),
        1,
        "post-FF-merge root run_check must reuse cached jig pass on identical tree"
    );
    let has_root_proof = fix
        .broker
        .get_verification_ledger()
        .expect("ledger")
        .proofs
        .iter()
        .any(|p| {
            p.kind == ProofKind::FullCheck
                && p.passed
                && p.commit_sha.as_deref() == Some(c1.as_str())
                && p.detail
                    == ProofDetail::FullCheck {
                        mode: CheckMode::Full,
                        clean_commit: true,
                        on_repo_root: true,
                    }
        });
    assert!(
        has_root_proof,
        "post-FF-merge root cache hit must still record on_repo_root=true FullCheck proof"
    );

    // 5. A distinct commit SHA with the EXACT SAME git tree (e.g., empty commit) also hits cache.
    git(
        &builder_ws,
        &["commit", "--allow-empty", "-q", "-m", "same tree"],
    );
    assert_ne!(git(&builder_ws, &["rev-parse", "HEAD"]), c1);
    assert_eq!(
        git(&builder_ws, &["rev-parse", "HEAD^{tree}"]),
        git(&fix.repo, &["rev-parse", "HEAD^{tree}"])
    );
    let r_same_tree = fix
        .broker
        .run_checks_with_options(&builder, None, true, None, CheckMode::Full, false)
        .expect("same-tree new commit check");
    assert_eq!(r_same_tree.status, CheckStatus::Pass);
    assert_eq!(
        count_lines(&fix.count_file),
        1,
        "different commit SHA with identical tree_sha must reuse jig cache"
    );

    // 6. Changing a file (new tree_sha) MUST invalidate cache and run jig fresh.
    let _c2 = commit_files(
        &builder_ws,
        &[("src/a.rs", "pub fn a() -> u32 { 99 }\n")],
        "new tree",
    );
    let r_new_tree = fix
        .broker
        .run_checks_with_options(&builder, None, true, None, CheckMode::Full, false)
        .expect("new tree check");
    assert_eq!(r_new_tree.status, CheckStatus::Pass);
    assert_eq!(
        count_lines(&fix.count_file),
        2,
        "tree change must invalidate jig cache"
    );

    // 7. force=true bypasses cache on clean tree.
    let r_force = fix
        .broker
        .run_checks_with_options(&builder, None, true, None, CheckMode::Full, true)
        .expect("forced check");
    assert_eq!(r_force.status, CheckStatus::Pass);
    assert_eq!(
        count_lines(&fix.count_file),
        3,
        "force=true must bypass jig cache"
    );

    // 8. Dirty tree bypasses cache.
    write_file(&builder_ws.join("untracked.tmp"), "dirty\n");
    let r_dirty = fix
        .broker
        .run_checks_with_options(&builder, None, true, None, CheckMode::Full, false)
        .expect("dirty check");
    assert_eq!(r_dirty.status, CheckStatus::Pass);
    assert_eq!(
        count_lines(&fix.count_file),
        4,
        "dirty working tree must bypass jig cache"
    );
}

#[test]
fn inv_c2_runtime_non_full_credited_and_subpackage_selection_never_pollute_jig_cache() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    let run_dir = tmp.path().join("run");
    let root_count = tmp.path().join("root.count");
    let sub_count = tmp.path().join("sub.count");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&run_dir).expect("mkdir run");

    git(&repo, &["init", "-q"]);
    write_executable(
        &repo.join(".swarm/jigs/counter/check"),
        &counter_jig_script(&root_count),
    );
    write_executable(
        &repo.join(".swarm/jigs/subcounter/check"),
        &counter_jig_script(&sub_count),
    );
    write_file(
        &repo.join(".swarm.toml"),
        "[project]\nname = \"subpkg-cache\"\njigs = [\"counter\", { kind = \"subcounter\", dir = \"sub\" }]\n",
    );
    write_file(&repo.join("root.txt"), "v0\n");
    write_file(&repo.join("sub/lib.txt"), "v0\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "initial"]);
    let c0 = git(&repo, &["rev-parse", "HEAD"]);

    let (broker, _tok) =
        SwarmBroker::open_with_models_config(repo.clone(), run_dir, ModelsConfig::default())
            .expect("open broker");
    broker
        .set_workflow_mode(WorkflowMode::Standard)
        .expect("workflow mode");
    broker
        .set_inherit_workspace_consent(true)
        .expect("inherit consent");

    let coord = MemberName::coordinator();
    let builder_ws = add_worker(
        &broker,
        "builder-1",
        RoleId::Builder,
        WorkspaceMode::Share,
        Vec::new(),
    );
    let builder = member("builder-1");

    // 1. `mode == Full` with `run_jigs == false` (`!plan.credited.is_full()`) must NOT pollute
    //    the jig cache for subsequent `run_jigs == true` runs.
    let r_no_jigs = broker
        .run_checks_with_options(&coord, None, false, None, CheckMode::Full, false)
        .expect("no-jigs check");
    assert_eq!(r_no_jigs.status, CheckStatus::Pass);
    assert_eq!(count_lines(&root_count), 0);
    assert_eq!(count_lines(&sub_count), 0);

    // 2. `CheckMode::Fast` with `run_jigs == true` must NOT pollute the `Full` jig cache.
    let r_fast = broker
        .run_checks_with_options(&coord, None, true, None, CheckMode::Fast, false)
        .expect("fast check");
    assert_eq!(r_fast.status, CheckStatus::Pass);
    assert_eq!(count_lines(&root_count), 1);
    assert_eq!(count_lines(&sub_count), 1);

    let r_full = broker
        .run_checks_with_options(&coord, None, true, None, CheckMode::Full, false)
        .expect("full check after fast & no-jigs");
    assert_eq!(r_full.status, CheckStatus::Pass);
    assert_eq!(
        count_lines(&root_count),
        2,
        "Full check must not reuse Fast or run_jigs=false results"
    );
    assert_eq!(count_lines(&sub_count), 2);

    // 3. Diff-scoped run touching only `root.txt` selects ONLY `counter` (not `subcounter@sub`).
    //    An unscoped Full run on the SAME tree selects BOTH `counter` and `subcounter@sub`, so
    //    `selected_jigs_sig` differs and MUST NOT reuse the partial-selection cache entry.
    let _c1 = commit_files(&builder_ws, &[("root.txt", "v1\n")], "touch root only");
    let r_partial = broker
        .run_checks_with_options(&builder, Some(&c0), true, None, CheckMode::Full, false)
        .expect("diff-scoped partial jig check");
    assert_eq!(r_partial.status, CheckStatus::Pass);
    assert_eq!(count_lines(&root_count), 3);
    assert_eq!(
        count_lines(&sub_count),
        2,
        "subcounter should not be selected when only root.txt changed"
    );

    let r_all = broker
        .run_checks_with_options(&coord, None, true, Some(&builder), CheckMode::Full, false)
        .expect("unscoped full check selecting all jigs");
    assert_eq!(r_all.status, CheckStatus::Pass);
    assert_eq!(
        count_lines(&sub_count),
        3,
        "different selected_jigs_sig must miss partial cache and execute subcounter"
    );
    assert_eq!(count_lines(&root_count), 4);

    // 4. Another commit with the EXACT SAME tree and the same full `selected_jigs_sig` hits cache.
    git(
        &builder_ws,
        &["commit", "--allow-empty", "-q", "-m", "identical tree"],
    );
    let r_hit = broker
        .run_checks_with_options(&coord, None, true, Some(&builder), CheckMode::Full, false)
        .expect("identical tree + identical selected_jigs_sig cache hit");
    assert_eq!(r_hit.status, CheckStatus::Pass);
    assert_eq!(
        count_lines(&root_count),
        4,
        "identical (tree_sha, Full, selected_jigs_sig) must hit jig cache"
    );
    assert_eq!(count_lines(&sub_count), 3);
}

#[test]
fn inv_f1_runtime_static_and_locked_spec_failures_short_circuit_jigs() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    let count_file = tmp.path().join("short_circuit.count");
    fs::create_dir_all(&repo).expect("mkdir repo");

    git(&repo, &["init", "-q"]);
    write_executable(
        &repo.join(".swarm/jigs/counter/check"),
        &counter_jig_script(&count_file),
    );
    write_file(
        &repo.join(".swarm.toml"),
        "[project]\nname = \"failfast-test\"\nposture = \"greenfield\"\njigs = [\"counter\"]\n",
    );
    let c0 = commit_files(
        &repo,
        &[
            ("src/core/ok.rs", "pub fn ok() -> u32 { 1 }\n"),
            ("src/other.rs", "pub fn other() -> u32 { 2 }\n"),
            ("tests/locked_spec.rs", "// locked v0\n"),
        ],
        "initial clean",
    );

    let config = load_or_detect_project_config(&repo).expect("config");
    let packs = PacksLoader::default_from_env_or_cwd();

    // Case 1: Static finding (bare `#[allow(...)]` suppression in production source) ->
    // CodeFailure, 0 jig executions.
    write_file(
        &repo.join("src/core/ok.rs"),
        "#[allow(dead_code)]\npub fn ok() -> u32 { 1 }\n",
    );
    let r_static = run_check_suite_with_fence_and_mode(
        &repo,
        &config,
        &packs,
        Some(&c0),
        &[],
        true,
        OwnershipFence::default(),
        CheckMode::Full,
    );
    assert_eq!(r_static.status, CheckStatus::CodeFailure);
    assert!(
        !r_static.static_findings.is_empty(),
        "expected static finding for bare suppression"
    );
    assert_eq!(
        count_lines(&count_file),
        0,
        "static_findings must short-circuit jigs (0 jig executions)"
    );
    // Restore clean src/core/ok.rs.
    write_file(&repo.join("src/core/ok.rs"), "pub fn ok() -> u32 { 1 }\n");

    // Case 2: Ownership fence violation -> CodeFailure, 0 jig executions.
    write_file(&repo.join("src/other.rs"), "pub fn other() -> u32 { 99 }\n");
    let owned = vec!["src/core/ok.rs".to_owned()];
    let r_fence = run_check_suite_with_fence_and_mode(
        &repo,
        &config,
        &packs,
        Some(&c0),
        &[],
        true,
        OwnershipFence {
            owned_paths: &owned,
            base_sha: Some(&c0),
        },
        CheckMode::Full,
    );
    assert_eq!(r_fence.status, CheckStatus::CodeFailure);
    assert!(
        r_fence
            .blast_radius
            .ownership_violations
            .iter()
            .any(|p| p == "src/other.rs"),
        "expected ownership violation for src/other.rs"
    );
    assert_eq!(
        count_lines(&count_file),
        0,
        "ownership violation must short-circuit jigs (0 jig executions)"
    );
    write_file(&repo.join("src/other.rs"), "pub fn other() -> u32 { 2 }\n");

    // Case 3: Locked spec violation -> CodeFailure, 0 jig executions.
    write_file(&repo.join("tests/locked_spec.rs"), "// tampered!\n");
    let mut locked_spec = PddSpec::new(
        "s-locked".to_owned(),
        ProofTier::Standard,
        member("spec-author"),
        vec!["INV: immutable".to_owned()],
        vec!["tests/locked_spec.rs".to_owned()],
    );
    locked_spec.locked_commit = Some(c0.clone());
    let r_locked = run_check_suite_with_fence_and_mode(
        &repo,
        &config,
        &packs,
        Some(&c0),
        &[locked_spec],
        true,
        OwnershipFence::default(),
        CheckMode::Full,
    );
    assert_eq!(r_locked.status, CheckStatus::CodeFailure);
    assert!(
        !r_locked.locked_spec_violations.is_empty(),
        "expected locked_spec_violations when locked file is modified"
    );
    assert_eq!(
        count_lines(&count_file),
        0,
        "locked_spec_violations must short-circuit jigs (0 jig executions)"
    );
    write_file(&repo.join("tests/locked_spec.rs"), "// locked v0\n");

    // Case 4: Clean tree with zero static or locked-spec failures -> jig DOES run and passes.
    let r_clean = run_check_suite_with_fence_and_mode(
        &repo,
        &config,
        &packs,
        Some(&c0),
        &[],
        true,
        OwnershipFence::default(),
        CheckMode::Full,
    );
    assert_eq!(r_clean.status, CheckStatus::Pass);
    assert_eq!(
        count_lines(&count_file),
        1,
        "clean suite with no static/spec failures must execute jigs"
    );
}

#[test]
fn inv_f2_runtime_hot_jig_cache_never_bypasses_live_fence_or_locked_spec_checks() {
    let fix = setup_counter_broker(
        &[
            ("src/inside.rs", "pub fn inside() -> u32 { 1 }\n"),
            ("src/outside.rs", "pub fn outside() -> u32 { 1 }\n"),
            ("tests/locked.rs", "// v0\n"),
        ],
        None,
    );
    let coord = MemberName::coordinator();
    let unrestricted_ws = add_worker(
        &fix.broker,
        "builder-open",
        RoleId::Builder,
        WorkspaceMode::Share,
        Vec::new(),
    );
    let fenced_ws = add_worker(
        &fix.broker,
        "builder-fenced",
        RoleId::Builder,
        WorkspaceMode::Share,
        vec!["src/inside.rs".to_owned()],
    );
    let _spec_ws = add_worker(
        &fix.broker,
        "spec-auth",
        RoleId::SpecAuthor,
        WorkspaceMode::Share,
        Vec::new(),
    );
    let _rev_ws = add_worker(
        &fix.broker,
        "rev-1",
        RoleId::Reviewer,
        WorkspaceMode::Inherit,
        Vec::new(),
    );

    let open = member("builder-open");
    let fenced = member("builder-fenced");
    let spec_auth = member("spec-auth");
    let rev = member("rev-1");

    // 1. Warm the jig cache on tree T1 via `builder-open` (which modifies `src/outside.rs` and
    //    `tests/locked.rs`).
    let _c_open = commit_files(
        &unrestricted_ws,
        &[
            ("src/outside.rs", "pub fn outside() -> u32 { 7 }\n"),
            ("tests/locked.rs", "// modified\n"),
        ],
        "open change",
    );
    let r_warm = fix
        .broker
        .run_checks_with_options(&open, None, true, None, CheckMode::Full, false)
        .expect("warm jig cache");
    assert_eq!(r_warm.status, CheckStatus::Pass);
    assert_eq!(count_lines(&fix.count_file), 1);

    // 2. `builder-fenced` commits the EXACT SAME git tree T1, violating its `owned_paths`.
    let _c_fenced = commit_files(
        &fenced_ws,
        &[
            ("src/outside.rs", "pub fn outside() -> u32 { 7 }\n"),
            ("tests/locked.rs", "// modified\n"),
        ],
        "fenced identical tree",
    );
    assert_eq!(
        git(&unrestricted_ws, &["rev-parse", "HEAD^{tree}"]),
        git(&fenced_ws, &["rev-parse", "HEAD^{tree}"]),
        "precondition: both worktrees must share the identical git tree SHA"
    );

    let r_fence_fail = fix
        .broker
        .run_checks_with_options(&fenced, None, true, None, CheckMode::Full, false)
        .expect("fenced check on cached tree");
    assert_eq!(
        r_fence_fail.status,
        CheckStatus::CodeFailure,
        "warm jig cache must NEVER bypass live ownership fence check"
    );
    assert!(
        r_fence_fail
            .static_findings
            .iter()
            .any(|f| f.kind == FindingKind::OwnershipViolation && f.path == "src/outside.rs"),
        "live fence must report OwnershipViolation for src/outside.rs: {:?}",
        r_fence_fail.static_findings
    );
    assert_eq!(
        count_lines(&fix.count_file),
        1,
        "live fence failure must short-circuit with 0 additional jig executions"
    );

    // 3. Expanding `owned_paths` makes live fence pass AND hits the already-warm jig cache!
    fix.broker
        .add_owned_paths(
            &coord,
            "builder-fenced",
            vec!["src/outside.rs".to_owned(), "tests/locked.rs".to_owned()],
        )
        .expect("expand owned_paths");
    let r_fence_fixed = fix
        .broker
        .run_checks_with_options(&fenced, None, true, None, CheckMode::Full, false)
        .expect("fenced check after own expansion");
    assert_eq!(r_fence_fixed.status, CheckStatus::Pass);
    assert_eq!(
        count_lines(&fix.count_file),
        1,
        "once live fence passes, identical tree must reuse warm jig cache"
    );

    // 4. Now lock a PDD spec at ancestor `initial_head` guarding `tests/locked.rs` (unassigned so
    //    it applies to every member). Checking `builder-open` on the SAME warm tree T1 MUST now
    //    fail live with `locked_spec_violations` and 0 additional jig runs!
    fix.broker
        .submit_pdd_spec(
            &spec_auth,
            "spec-lock".to_owned(),
            vec!["INV: tests/locked.rs stays immutable".to_owned()],
            vec!["tests/locked.rs".to_owned()],
            Some(ProofTier::Standard),
            Some("test -f never_exists.flag".to_owned()),
            None,
        )
        .expect("submit spec");
    fix.broker
        .approve_invariants_as_member(&rev, "spec-lock")
        .expect("approve invariants");
    fix.broker
        .lock_pdd_spec(&coord, "spec-lock", Some(fix.initial_head.clone()))
        .expect("lock spec at initial_head");

    let r_spec_fail = fix
        .broker
        .run_checks_with_options(&open, None, true, None, CheckMode::Full, false)
        .expect("check on cached tree with newly locked spec");
    assert_eq!(
        r_spec_fail.status,
        CheckStatus::CodeFailure,
        "warm jig cache must NEVER bypass live locked-spec verification"
    );
    assert!(
        !r_spec_fail.locked_spec_violations.is_empty(),
        "expected live locked_spec_violations for modified tests/locked.rs"
    );
    assert_eq!(
        count_lines(&fix.count_file),
        1,
        "live locked-spec failure must short-circuit with 0 additional jig executions"
    );
}

#[test]
fn inv_d1_runtime_record_signoff_refusal_includes_failing_step_and_tail_output() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    let run_dir = tmp.path().join("run");
    let count_file = tmp.path().join("diag_jig.count");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&run_dir).expect("mkdir run");

    git(&repo, &["init", "-q"]);
    let failing_script = format!(
        "#!/bin/sh\necho run >> \"{}\"\ni=1\nwhile [ \"$i\" -le 25 ]; do\n  echo \"noise line $i\"\n  i=$((i + 1))\ndone\necho \"FAIL_TAIL_SENTINEL_9001: assertion failed in test_cache\" >&2\nexit 1\n",
        sh_path(&count_file)
    );
    write_executable(&repo.join(".swarm/jigs/failing_jig/check"), &failing_script);
    write_file(
        &repo.join(".swarm.toml"),
        "[project]\nname = \"diag-signoff\"\njigs = [\"failing_jig\"]\n",
    );
    let _c0 = commit_files(
        &repo,
        &[
            ("src/owned.rs", "pub fn owned() -> u32 { 1 }\n"),
            ("src/unowned.rs", "pub fn unowned() -> u32 { 1 }\n"),
        ],
        "initial",
    );

    let (broker, _tok) =
        SwarmBroker::open_with_models_config(repo.clone(), run_dir, ModelsConfig::default())
            .expect("open broker");
    broker
        .set_workflow_mode(WorkflowMode::Standard)
        .expect("workflow mode");
    broker
        .set_inherit_workspace_consent(true)
        .expect("inherit consent");

    let builder_ws = add_worker(
        &broker,
        "builder-1",
        RoleId::Builder,
        WorkspaceMode::Share,
        vec!["src/owned.rs".to_owned()],
    );
    let _rev_ws = add_worker(
        &broker,
        "rev-1",
        RoleId::Reviewer,
        WorkspaceMode::Inherit,
        Vec::new(),
    );
    let builder = member("builder-1");
    let rev = member("rev-1");

    // Case 1: Failing jig -> signoff refusal must include failing step name and tail output.
    let _c1 = commit_files(
        &builder_ws,
        &[("src/owned.rs", "pub fn owned() -> u32 { 2 }\n")],
        "clean owned edit with failing jig",
    );
    let err_jig = broker
        .record_qa_signoff(
            &rev,
            Some(&builder),
            true,
            "attempted signoff",
            "checked diff",
            vec!["diff".to_owned()],
        )
        .expect_err("signoff must fail when jig fails")
        .to_string();
    assert!(
        err_jig.contains("jig:failing_jig"),
        "signoff refusal must name the failing jig step; got: {err_jig}"
    );
    assert!(
        err_jig.contains("FAIL_TAIL_SENTINEL_9001"),
        "signoff refusal must include the failing step's tail output; got: {err_jig}"
    );
    assert_eq!(count_lines(&count_file), 1);

    // Case 2: Static / ownership violation -> signoff refusal reports static detail and skips jig.
    let _c2 = commit_files(
        &builder_ws,
        &[("src/unowned.rs", "pub fn unowned() -> u32 { 99 }\n")],
        "unowned edit",
    );
    let err_static = broker
        .record_qa_signoff(
            &rev,
            Some(&builder),
            true,
            "attempted signoff on static violation",
            "checked diff",
            vec!["diff".to_owned()],
        )
        .expect_err("signoff must fail on ownership violation")
        .to_string();
    assert!(
        err_static.contains("src/unowned.rs"),
        "signoff refusal must include static/ownership failure detail; got: {err_static}"
    );
    assert_eq!(
        count_lines(&count_file),
        1,
        "static failure during check_builder_commit must short-circuit jigs"
    );
}

#[test]
fn inv_s1_s2_runtime_run_spec_tests_cache_reuse_invalidation_and_force() {
    let fix = setup_counter_broker(&[("src/lib.rs", "pub fn v() -> u32 { 1 }\n")], None);
    let coord = MemberName::coordinator();
    let first_spec_log = fix.tmp.path().join("spec_a.runs");
    let second_spec_log = fix.tmp.path().join("spec_b.runs");

    let _spec_ws = add_worker(
        &fix.broker,
        "spec-auth",
        RoleId::SpecAuthor,
        WorkspaceMode::Inherit,
        Vec::new(),
    );
    let builder_ws = add_worker(
        &fix.broker,
        "builder-1",
        RoleId::Builder,
        WorkspaceMode::Share,
        Vec::new(),
    );
    let _qa_ws = add_worker(
        &fix.broker,
        "qa-1",
        RoleId::Qa,
        WorkspaceMode::Inherit,
        Vec::new(),
    );
    let _rev_ws = add_worker(
        &fix.broker,
        "rev-1",
        RoleId::Reviewer,
        WorkspaceMode::Inherit,
        Vec::new(),
    );

    let spec_auth = member("spec-auth");
    let builder = member("builder-1");
    let qa = member("qa-1");
    let rev = member("rev-1");

    // Lock two distinct specs at initial_head (`impl.ok` absent -> both fail at lock time).
    let cmd_first = format!(
        "echo a >> \"{}\"; test -f impl.ok",
        sh_path(&first_spec_log)
    );
    let cmd_second = format!(
        "echo b >> \"{}\"; test -f impl.ok",
        sh_path(&second_spec_log)
    );
    for (id, cmd) in [("spec-a", &cmd_first), ("spec-b", &cmd_second)] {
        fix.broker
            .submit_pdd_spec(
                &spec_auth,
                id.to_owned(),
                vec![format!("INV: {id} requires impl.ok")],
                vec!["README.md".to_owned()],
                Some(ProofTier::Standard),
                Some(cmd.clone()),
                None,
            )
            .expect("submit spec");
        fix.broker
            .approve_invariants_as_member(&rev, id)
            .expect("approve invariants");
        fix.broker
            .assign_pdd_builder(&coord, id, &builder)
            .expect("assign builder");
        fix.broker
            .lock_pdd_spec(&coord, id, Some(fix.initial_head.clone()))
            .expect("lock spec");
    }
    let lock_first_runs = count_lines(&first_spec_log);
    let lock_second_runs = count_lines(&second_spec_log);
    assert_eq!(lock_first_runs, 1);
    assert_eq!(lock_second_runs, 1);

    // 1. Builder commits passing implementation cleanly -> `qa` runs `spec-a` (executes once).
    let c1 = commit_files(&builder_ws, &[("impl.ok", "ready\n")], "implement spec");
    let (_, p_qa) = fix
        .broker
        .run_spec_tests(&qa, "spec-a", Some(&builder), None)
        .expect("qa run_spec_tests spec-a");
    assert!(p_qa.passed);
    assert_eq!(p_qa.commit_sha.as_deref(), Some(c1.as_str()));
    assert_eq!(count_lines(&first_spec_log), lock_first_runs + 1);

    // 2. Second independent verifier (`rev`) runs `spec-a` on same clean commit -> CACHE HIT!
    //    Must not re-run command, and must still record `rev`'s own ledger proof.
    let (_, p_rev) = fix
        .broker
        .run_spec_tests(&rev, "spec-a", Some(&builder), None)
        .expect("rev cached run_spec_tests spec-a");
    assert!(p_rev.passed);
    assert_eq!(p_rev.runner, rev);
    assert_eq!(
        count_lines(&first_spec_log),
        lock_first_runs + 1,
        "repeated run_spec_tests on clean commit must hit cache"
    );
    let rev_recorded = fix
        .broker
        .get_verification_ledger()
        .expect("ledger")
        .proofs
        .iter()
        .any(|p| p.kind == ProofKind::SpecTests && p.runner == rev && p.passed);
    assert!(
        rev_recorded,
        "cache hit must still record caller's SpecTests proof in ledger"
    );

    // 3. Role separation MUST still be enforced live even when cache is warm.
    assert!(
        fix.broker
            .run_spec_tests(&builder, "spec-a", Some(&builder), None)
            .is_err(),
        "builder must remain blocked from verifying its own spec even on warm cache"
    );
    assert!(
        fix.broker
            .run_spec_tests(&spec_auth, "spec-a", Some(&builder), None)
            .is_err(),
        "spec author must remain blocked from running spec tests even on warm cache"
    );

    // 4. Different `spec_id` / `test_cmd_sig` (`spec-b`) on the same commit MUST miss cache.
    let (_, p_b) = fix
        .broker
        .run_spec_tests(&qa, "spec-b", Some(&builder), None)
        .expect("qa run_spec_tests spec-b");
    assert!(p_b.passed);
    assert_eq!(
        count_lines(&second_spec_log),
        lock_second_runs + 1,
        "distinct spec_id/test_cmd_sig must not reuse spec-a cache"
    );

    // 5. `force=true` bypasses the cache and re-executes `spec-a`.
    let (_, p_forced) = fix
        .broker
        .run_spec_tests_with_options(&qa, "spec-a", Some(&builder), None, true)
        .expect("forced run_spec_tests spec-a");
    assert!(p_forced.passed);
    assert_eq!(
        count_lines(&first_spec_log),
        lock_first_runs + 2,
        "force=true must bypass run_spec_tests cache"
    );

    // 6. Dirty working tree bypasses the cache (and does not break subsequent clean cache hit).
    let dirty_file = builder_ws.join("dirty.tmp");
    write_file(&dirty_file, "uncommitted\n");
    let (_, p_dirty) = fix
        .broker
        .run_spec_tests(&qa, "spec-a", Some(&builder), None)
        .expect("dirty run_spec_tests spec-a");
    assert!(p_dirty.passed);
    assert_eq!(
        count_lines(&first_spec_log),
        lock_first_runs + 3,
        "dirty working tree must bypass run_spec_tests cache"
    );
    fs::remove_file(&dirty_file).expect("remove dirty file");

    // 7. FF-merge `c1` onto repo root; running `spec-a` against repo root at identical `c1`
    //    hits the commit-keyed cache!
    let _ = fix
        .broker
        .record_signoff_and_merge(
            &qa,
            Some(&builder),
            false,
            true,
            "approve builder for FF-merge",
            "tests green",
            vec!["run_spec_tests".to_owned()],
        )
        .expect("signoff and merge");
    assert_eq!(git(&fix.repo, &["rev-parse", "HEAD"]), c1);
    let (_, p_root) = fix
        .broker
        .run_spec_tests(&qa, "spec-a", Some(&coord), None)
        .expect("root cached run_spec_tests spec-a");
    assert!(p_root.passed);
    assert_eq!(
        count_lines(&first_spec_log),
        lock_first_runs + 3,
        "FF-merged repo root at identical commit_sha must reuse run_spec_tests cache"
    );

    // 8. New commit SHA (`c2 != c1`) invalidates the cache and executes fresh.
    let _c2 = commit_files(
        &builder_ws,
        &[("src/lib.rs", "pub fn v() -> u32 { 2 }\n")],
        "next commit",
    );
    let (_, p_c2) = fix
        .broker
        .run_spec_tests(&qa, "spec-a", Some(&builder), None)
        .expect("c2 run_spec_tests spec-a");
    assert!(p_c2.passed);
    assert_eq!(
        count_lines(&first_spec_log),
        lock_first_runs + 4,
        "commit_sha change must invalidate run_spec_tests cache"
    );

    // 9. Failing run on clean commit `c3` is NEVER cached: repeating it re-executes the command.
    fs::remove_file(builder_ws.join("impl.ok")).expect("remove impl.ok");
    git(&builder_ws, &["add", "-A"]);
    git(&builder_ws, &["commit", "-q", "-m", "break spec"]);
    assert!(
        fix.broker
            .run_spec_tests(&qa, "spec-a", Some(&builder), None)
            .is_err()
    );
    assert_eq!(count_lines(&first_spec_log), lock_first_runs + 5);
    assert!(
        fix.broker
            .run_spec_tests(&qa, "spec-a", Some(&builder), None)
            .is_err()
    );
    assert_eq!(
        count_lines(&first_spec_log),
        lock_first_runs + 6,
        "failing run_spec_tests executions must never be cached"
    );
}
