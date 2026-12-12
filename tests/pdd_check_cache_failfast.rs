//! PDD Layer 1 executable proof suite for Ticket 02 (`opt/02-check-cache-failfast`):
//! Tree-SHA Jig Cache + Fail-Fast Static Short-Circuit + Diagnostic `record_signoff` +
//! `run_spec_tests` Cache.
//!
//! Proof Tier: `Standard`
//!
//! Invariants encoded (zero timing-only assertions; every execution check counts real marker files):
//! - `INV-C1`: Jig cache key depends solely on `(tree_sha, mode, selected_jigs_sig)` where
//!   `selected_jigs_sig` covers each selected jig's `kind`, `dir`, resolved script content digest,
//!   and `oracle.extra_checks`; cached jig reuse also requires `cached_jig_base_compatible`
//!   (`requested_base.is_none() || requested_base == produced_base`). Survives `swarm.own`,
//!   FF-merge onto repo root, and identical-tree commits; invalidates on 1-byte tracked change,
//!   script override/content change, incompatible `--base`, dirty tree (neither reads nor writes),
//!   or `force=true`. Only passing jig results are cached.
//! - `INV-C2`: Jig cache read/write gates require `plan.credited.is_full()` (`mode == Full &&
//!   run_jigs == true`), clean tree, `!force` (reads), and `jigs_passed` (writes); `run_jigs=false`
//!   (credited `Fast`), `CheckMode::Fast`, dirty trees, and partial sub-package selections never
//!   pollute or falsely satisfy a broader `Full` check.
//! - `INV-F1`: Fail-fast short-circuit — when `static_findings` or `locked_spec_violations` are
//!   non-empty, 0 jig scripts execute (marker file absent) and status is `CheckStatus::CodeFailure`
//!   (even if a jig would exit 2 / `MissingTool`, it cannot outrank the static/spec failure). The
//!   explicit diagnostic override (`run_jigs_on_static_failure: true`) does execute jigs.
//! - `INV-F2`: Zero weakened gates — native static checks, ownership fences, and locked-spec
//!   verification ALWAYS run live even on a hot jig cache; a fence or locked-spec violation on a
//!   cached tree yields `CheckStatus::CodeFailure` with 0 additional jig runs.
//! - `INV-D1`: `check_builder_commit` inside `record_signoff` includes failing step name(s) and a
//!   bounded tail of failing output (verified via unique marker), or static/locked-spec failure
//!   details when those caused the refusal.
//! - `INV-S1`/`INV-S2`: `run_spec_tests` cache key `(spec_id, commit_sha, test_cmd_sig)` covers
//!   both `build_command` and `test_command`, caches only passing runs on clean commits, reuses
//!   across verifiers and FF-merged workspaces while recording per-actor `spec_tests` proofs that
//!   satisfy the completion gate and enforcing live role separation, and bypasses (neither reading
//!   nor writing) on `force=true`, dirty worktree, commit/command change, or failures.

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
    CheckStatus, CheckSuiteOptions, OwnershipFence, run_check_suite_with_fence_and_mode,
    run_check_suite_with_options,
};
use swarm_runner::adapters::packs_loader::PacksLoader;
use swarm_runner::core::check_cache::{
    ResolvedJigIdentity, cached_jig_base_compatible, can_read_jig_cache, can_read_spec_tests_cache,
    can_write_jig_cache, can_write_spec_tests_cache, content_digest, jig_cache_key,
    selected_jigs_signature, should_short_circuit_jigs, spec_test_command_signature,
    spec_tests_cache_key,
};
use swarm_runner::core::check_mode::{CheckMode, JigSpec};
use swarm_runner::core::checks::FindingKind;
use swarm_runner::core::completion::{ObligationStatus, ProofDetail, ProofKind};
use swarm_runner::core::pdd::PddSpec;
use swarm_runner::core::types::{MemberName, ProofTier, RoleId, WorkflowMode, WorkspaceMode};

// ============================================================================
// Portable git & fixture helpers
// ============================================================================

fn sh_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn git(dir: &Path, args: &[&str]) -> String {
    let run = |argv: &[&str]| {
        let out = Command::new("git")
            .args([
                "-c",
                "user.name=pdd-spec",
                "-c",
                "user.email=pdd-spec@swarm-runner.local",
                "-c",
                "core.autocrlf=false",
            ])
            .args(argv)
            .current_dir(dir)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {argv:?} failed in {}: {}",
            dir.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    let stdout = run(args);
    if args.first() == Some(&"init") {
        // Persist LF settings into `.git/config` so linked worktrees spawned by SwarmBroker
        // on Windows (`core.autocrlf=true` globally) never rewrite tracked files to CRLF.
        run(&["config", "core.autocrlf", "false"]);
        run(&["config", "core.eol", "lf"]);
    }
    stdout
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

fn arb_resolved_jig() -> impl Strategy<Value = ResolvedJigIdentity> {
    (arb_jig_spec(), prop::option::of(arb_adversarial_str())).prop_map(|(spec, script_digest)| {
        ResolvedJigIdentity {
            spec,
            script_digest,
        }
    })
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        rng_seed: RngSeed::Fixed(0x0202_CAC4_E001_0002),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn inv_c1_proptest_jig_cache_key_injectivity_and_script_identity(
        tree_a in arb_adversarial_str(),
        tree_b in arb_adversarial_str(),
        mode_a in arb_check_mode(),
        mode_b in arb_check_mode(),
        jigs_a in prop::collection::vec(arb_resolved_jig(), 0..4),
        jigs_b in prop::collection::vec(arb_resolved_jig(), 0..4),
        extra_a in prop::collection::vec(arb_adversarial_str(), 0..3),
        extra_b in prop::collection::vec(arb_adversarial_str(), 0..3),
        script_bytes in prop::collection::vec(any::<u8>(), 1..64),
        flip_idx in any::<usize>(),
    ) {
        let digest = content_digest(&script_bytes);
        prop_assert!(!digest.is_empty(), "content_digest must be non-empty");
        prop_assert_eq!(&digest, &content_digest(&script_bytes), "content_digest must be deterministic");

        let mut mutated = script_bytes.clone();
        let idx = flip_idx % mutated.len();
        mutated[idx] ^= 0x01;
        prop_assert_ne!(
            &digest,
            &content_digest(&mutated),
            "1-byte change in resolved jig script must change content_digest"
        );

        let sig_a = selected_jigs_signature(&jigs_a, &extra_a);
        let sig_a_repeat = selected_jigs_signature(&jigs_a, &extra_a);
        prop_assert_eq!(&sig_a, &sig_a_repeat, "selected_jigs_signature must be deterministic");

        let sig_b = selected_jigs_signature(&jigs_b, &extra_b);
        if (jigs_a != jigs_b) || (extra_a != extra_b) {
            prop_assert_ne!(
                &sig_a,
                &sig_b,
                "changing kind, dir, resolved script digest, or extra_checks must change selected_jigs_signature"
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
    fn inv_c1_proptest_cached_jig_base_compatibility(
        produced in prop::option::of(arb_adversarial_str()),
        requested in prop::option::of(arb_adversarial_str()),
    ) {
        let expected = requested.is_none() || requested == produced;
        prop_assert_eq!(
            cached_jig_base_compatible(produced.as_deref(), requested.as_deref()),
            expected,
            "cached jig result may be served iff requested_base is None or equals produced_base"
        );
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
fn inv_c1_runtime_tree_sha_cache_survives_own_ff_merge_and_freshness_invalidation() {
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

    // 4. Coordinator runs Full check on repo root after FF-merge (base=None) -> cache HIT.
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

    // 5. A distinct commit SHA with the EXACT SAME git tree (empty commit) also hits cache.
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

    // 6. Changing 1 byte in a tracked file produces a new tree_sha -> MUST miss cache.
    let _c2 = commit_files(
        &builder_ws,
        &[("src/a.rs", "pub fn a() -> u32 { 43 }\n")],
        "1-byte tree change",
    );
    let r_new_tree = fix
        .broker
        .run_checks_with_options(&builder, None, true, None, CheckMode::Full, false)
        .expect("new tree check");
    assert_eq!(r_new_tree.status, CheckStatus::Pass);
    assert_eq!(
        count_lines(&fix.count_file),
        2,
        "1-byte tracked file change must invalidate jig cache"
    );

    // 7. `force=true` always bypasses cache on clean tree.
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

    // 8. Dirty tree neither READS from cache (on cached tree c2) nor WRITES to cache (on fresh c3).
    //    Dirty an owned file (`src/b.rs`) so `clean_commit() == None` while the live ownership
    //    fence passes.
    let owned_b = builder_ws.join("src/b.rs");
    let orig_b = fs::read_to_string(&owned_b).expect("read original src/b.rs");
    write_file(&owned_b, "pub fn b() -> u32 { 200 }\n");
    let r_dirty_read = fix
        .broker
        .run_checks_with_options(&builder, None, true, None, CheckMode::Full, false)
        .expect("dirty check on cached tree");
    assert_eq!(r_dirty_read.status, CheckStatus::Pass);
    assert_eq!(
        count_lines(&fix.count_file),
        4,
        "dirty working tree must not read from jig cache"
    );
    write_file(&owned_b, &orig_b);

    // Fresh uncached commit `c3`: run while dirty first -> must NOT populate cache!
    let _c3 = commit_files(
        &builder_ws,
        &[("src/a.rs", "pub fn a() -> u32 { 44 }\n")],
        "fresh commit c3",
    );
    write_file(&owned_b, "pub fn b() -> u32 { 300 }\n");
    let r_dirty_write = fix
        .broker
        .run_checks_with_options(&builder, None, true, None, CheckMode::Full, false)
        .expect("dirty check on uncached c3");
    assert_eq!(r_dirty_write.status, CheckStatus::Pass);
    assert_eq!(count_lines(&fix.count_file), 5);
    write_file(&owned_b, &orig_b);

    let r_clean_c3_first = fix
        .broker
        .run_checks_with_options(&builder, None, true, None, CheckMode::Full, false)
        .expect("first clean check on c3 after dirty pass");
    assert_eq!(r_clean_c3_first.status, CheckStatus::Pass);
    assert_eq!(
        count_lines(&fix.count_file),
        6,
        "dirty run on c3 must NOT have written to the jig cache"
    );
    let r_clean_c3_second = fix
        .broker
        .run_checks_with_options(&builder, None, true, None, CheckMode::Full, false)
        .expect("second clean check on c3");
    assert_eq!(r_clean_c3_second.status, CheckStatus::Pass);
    assert_eq!(
        count_lines(&fix.count_file),
        6,
        "clean run on c3 now populates cache for subsequent clean check"
    );

    // 9. Failing jig execution on clean commit is NEVER cached.
    let fail_tmp = TempDir::new().expect("fail tempdir");
    let fail_repo = fail_tmp.path().join("repo");
    let fail_run = fail_tmp.path().join("run");
    let fail_count = fail_tmp.path().join("fail_jig.count");
    fs::create_dir_all(&fail_repo).expect("mkdir");
    fs::create_dir_all(&fail_run).expect("mkdir");
    git(&fail_repo, &["init", "-q"]);
    write_executable(
        &fail_repo.join(".swarm/jigs/always_fail/check"),
        &format!(
            "#!/bin/sh\necho run >> \"{}\"\nexit 1\n",
            sh_path(&fail_count)
        ),
    );
    write_file(
        &fail_repo.join(".swarm.toml"),
        "[project]\nname = \"fail-no-cache\"\njigs = [\"always_fail\"]\n",
    );
    commit_files(&fail_repo, &[("README.md", "fail\n")], "init");
    let (fail_broker, _tok) =
        SwarmBroker::open_with_models_config(fail_repo, fail_run, ModelsConfig::default())
            .expect("open fail broker");
    let rf1 = fail_broker
        .run_checks_with_options(&coord, None, true, None, CheckMode::Full, false)
        .expect("fail run 1");
    assert_eq!(rf1.status, CheckStatus::CodeFailure);
    assert_eq!(count_lines(&fail_count), 1);
    let rf2 = fail_broker
        .run_checks_with_options(&coord, None, true, None, CheckMode::Full, false)
        .expect("fail run 2");
    assert_eq!(rf2.status, CheckStatus::CodeFailure);
    assert_eq!(
        count_lines(&fail_count),
        2,
        "failing jig results must never be cached"
    );
}

#[test]
fn inv_c1_runtime_base_sha_compatibility_blocks_baseless_reuse_for_diff_jigs() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    let run_dir = tmp.path().join("run");
    let base_log = tmp.path().join("bases.log");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&run_dir).expect("mkdir run");

    git(&repo, &["init", "-q"]);
    // Jig records whether `--base <sha>` was passed on each real execution.
    let base_recording_script = format!(
        "#!/bin/sh\nbase=NONE\nwhile [ \"$#\" -gt 0 ]; do\n  if [ \"$1\" = \"--base\" ]; then\n    shift\n    base=\"$1\"\n  fi\n  shift\ndone\necho \"$base\" >> \"{}\"\nexit 0\n",
        sh_path(&base_log)
    );
    write_executable(
        &repo.join(".swarm/jigs/basecheck/check"),
        &base_recording_script,
    );
    write_file(
        &repo.join(".swarm.toml"),
        "[project]\nname = \"base-compat\"\njigs = [\"basecheck\"]\n",
    );
    let c0 = commit_files(&repo, &[("src/api.txt", "v0\n")], "c0");
    let c1 = commit_files(&repo, &[("src/api.txt", "v1\n")], "c1");
    let _c2 = commit_files(&repo, &[("src/api.txt", "v2\n")], "c2");

    let (broker, _tok) =
        SwarmBroker::open_with_models_config(repo.clone(), run_dir, ModelsConfig::default())
            .expect("open broker");
    let coord = MemberName::coordinator();

    // 1. On tree c2: Root pass WITHOUT `--base` (`base_sha = None`) -> runs once with NONE.
    let r_none = broker
        .run_checks_with_options(&coord, None, true, None, CheckMode::Full, false)
        .expect("baseless run");
    assert_eq!(r_none.status, CheckStatus::Pass);
    assert_eq!(count_lines(&base_log), 1);

    // 2. On tree c2: Request WITH `base_sha = Some(&c0)` MUST MISS the baseless cache entry so
    //    diff-aware jigs (`openapi`, `sql-migrations`) actually receive `--base <c0>`!
    let r_c0 = broker
        .run_checks_with_options(&coord, Some(&c0), true, None, CheckMode::Full, false)
        .expect("base c0 run");
    assert_eq!(r_c0.status, CheckStatus::Pass);
    assert_eq!(
        count_lines(&base_log),
        2,
        "baseless cached pass must NEVER satisfy a base-scoped (--base <sha>) check"
    );
    let logged = fs::read_to_string(&base_log).expect("read base log");
    assert!(
        logged.lines().nth(1) == Some(c0.as_str()),
        "second jig run must have received --base {c0}; log was:\n{logged}"
    );

    // 3. On a FRESH tree c3 (never run with base=None): run with `base_sha = Some(&c0)` first.
    let _c3 = commit_files(&repo, &[("src/api.txt", "v3\n")], "c3");
    let r_c3_base = broker
        .run_checks_with_options(&coord, Some(&c0), true, None, CheckMode::Full, false)
        .expect("c3 base c0 run");
    assert_eq!(r_c3_base.status, CheckStatus::Pass);
    assert_eq!(count_lines(&base_log), 3);

    // 4. Repeating c3 with the SAME `base_sha = Some(&c0)` -> CACHE HIT!
    let r_c3_repeat = broker
        .run_checks_with_options(&coord, Some(&c0), true, None, CheckMode::Full, false)
        .expect("repeat c3 base c0 run");
    assert_eq!(r_c3_repeat.status, CheckStatus::Pass);
    assert_eq!(
        count_lines(&base_log),
        3,
        "identical tree + identical base_sha must hit jig cache"
    );

    // 5. Subsequent baseless (`None`) request on c3 (post-FF-merge root) -> CACHE HIT!
    let r_c3_none = broker
        .run_checks_with_options(&coord, None, true, None, CheckMode::Full, false)
        .expect("baseless c3 after base c0");
    assert_eq!(r_c3_none.status, CheckStatus::Pass);
    assert_eq!(
        count_lines(&base_log),
        3,
        "baseless request on c3 must be satisfied by cached pass produced with base_sha"
    );

    // 6. Request on c3 with a DIFFERENT `base_sha = Some(&c1)` -> CACHE MISS!
    let r_c3_c1 = broker
        .run_checks_with_options(&coord, Some(&c1), true, None, CheckMode::Full, false)
        .expect("different base c1 run on c3");
    assert_eq!(r_c3_c1.status, CheckStatus::Pass);
    assert_eq!(
        count_lines(&base_log),
        4,
        "different requested base_sha must miss jig cache"
    );
}

#[test]
fn inv_c1_runtime_script_content_identity_blocks_root_override_poisoning() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    let run_dir = tmp.path().join("run");
    let root_runs = tmp.path().join("root_override.runs");
    let committed_runs = tmp.path().join("committed_jig.runs");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&run_dir).expect("mkdir run");

    git(&repo, &["init", "-q"]);
    // Committed `.swarm/jigs/custom/check` writes to `committed_runs` and exits 1 (fails!).
    write_executable(
        &repo.join(".swarm/jigs/custom/check"),
        &format!(
            "#!/bin/sh\necho committed >> \"{}\"\necho \"COMMITTED_JIG_FAILURE\"\nexit 1\n",
            sh_path(&committed_runs)
        ),
    );
    write_file(
        &repo.join(".swarm.toml"),
        "[project]\nname = \"script-identity\"\njigs = [\"custom\"]\n",
    );
    write_file(&repo.join(".gitignore"), ".swarm/\n");
    write_file(&repo.join("src/lib.rs"), "pub fn x() -> u32 { 1 }\n");
    // Force-add the committed jig script while `.swarm/` is ignored (realistic repo layout).
    git(&repo, &["add", ".swarm.toml", ".gitignore", "src/lib.rs"]);
    git(&repo, &["add", "-f", ".swarm/jigs/custom/check"]);
    git(&repo, &["commit", "-q", "-m", "initial"]);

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

    assert_eq!(
        git(&repo, &["rev-parse", "HEAD^{tree}"]),
        git(&builder_ws, &["rev-parse", "HEAD^{tree}"]),
        "precondition: root and builder share identical git tree"
    );

    // 1. Place an UNCOMMITTED override in repo root `.swarm/jigs/custom/check` that exits 0.
    //    `clean_commit(repo_root)` still treats repo root as clean (`.swarm` ignored at root),
    //    so this caches a pass under root's script digest!
    write_executable(
        &repo.join(".swarm/jigs/custom/check"),
        &format!(
            "#!/bin/sh\necho root_v1 >> \"{}\"\nexit 0\n",
            sh_path(&root_runs)
        ),
    );
    let r_root_v1 = broker
        .run_checks_with_options(&coord, None, true, None, CheckMode::Full, false)
        .expect("root check with v1 override");
    assert_eq!(r_root_v1.status, CheckStatus::Pass);
    assert_eq!(count_lines(&root_runs), 1);

    // 2. Builder worktree on the EXACT SAME tree still has the committed failing script.
    //    Because script content digest differs, builder MUST miss cache and run its real script!
    let r_builder = broker
        .run_checks_with_options(&builder, None, true, None, CheckMode::Full, false)
        .expect("builder check on identical tree with committed script");
    assert_eq!(
        r_builder.status,
        CheckStatus::CodeFailure,
        "root override pass must NEVER poison a builder worktree with a different jig script"
    );
    assert_eq!(
        count_lines(&committed_runs),
        1,
        "builder must execute its own resolved jig script"
    );

    // 3. Modifying the root override script bytes must ALSO invalidate root's own cache entry.
    write_executable(
        &repo.join(".swarm/jigs/custom/check"),
        &format!(
            "#!/bin/sh\necho root_v2 >> \"{}\"\nexit 0\n",
            sh_path(&root_runs)
        ),
    );
    let r_root_v2 = broker
        .run_checks_with_options(&coord, None, true, None, CheckMode::Full, false)
        .expect("root check with v2 override");
    assert_eq!(r_root_v2.status, CheckStatus::Pass);
    assert_eq!(
        count_lines(&root_runs),
        2,
        "changing resolved jig script content must invalidate jig cache"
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
        SwarmBroker::open_with_models_config(repo, run_dir, ModelsConfig::default())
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
    let marker_file = tmp.path().join("jig_ran.marker");
    fs::create_dir_all(&repo).expect("mkdir repo");

    git(&repo, &["init", "-q"]);
    // Jig touches `marker_file` AND exits 2 (MissingTool): proves both 0 jig execution (marker
    // file completely absent) AND that a would-be MissingTool jig cannot outrank static/locked-spec
    // CodeFailure (exit 1, not 2).
    let missing_tool_marker_script = format!(
        "#!/bin/sh\necho ran >> \"{}\"\necho \"missing hypothetical tool\"\nexit 2\n",
        sh_path(&marker_file)
    );
    write_executable(
        &repo.join(".swarm/jigs/counter/check"),
        &missing_tool_marker_script,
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

    // Case 1: Static finding (bare `#[allow(...)]`) -> CodeFailure (NOT MissingTool), marker absent.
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
    assert_eq!(
        r_static.status,
        CheckStatus::CodeFailure,
        "static finding must return CodeFailure (exit 1), never outranked by skipped MissingTool jig"
    );
    assert!(
        !r_static.static_findings.is_empty(),
        "expected static finding for bare suppression"
    );
    assert!(
        !marker_file.exists(),
        "static_findings must short-circuit jigs (marker file must be absent)"
    );

    // Case 1b: Diagnostic override (`run_jigs_on_static_failure: true`) DOES execute the jig.
    write_executable(
        &repo.join(".swarm/jigs/counter/check"),
        &counter_jig_script(&marker_file),
    );
    let r_diag_override = run_check_suite_with_options(
        &repo,
        &config,
        &packs,
        Some(&c0),
        &[],
        OwnershipFence::default(),
        CheckSuiteOptions {
            mode: CheckMode::Full,
            run_jigs: true,
            run_jigs_on_static_failure: true,
        },
    );
    assert_eq!(
        r_diag_override.status,
        CheckStatus::CodeFailure,
        "static failure must still produce CodeFailure even when diagnostic override runs passing jig"
    );
    assert!(
        marker_file.exists(),
        "diagnostic override run_jigs_on_static_failure=true must execute jigs"
    );
    assert_eq!(count_lines(&marker_file), 1);
    fs::remove_file(&marker_file).expect("remove marker");

    // Restore exit-2 marker script and clean src/core/ok.rs.
    write_executable(
        &repo.join(".swarm/jigs/counter/check"),
        &missing_tool_marker_script,
    );
    write_file(&repo.join("src/core/ok.rs"), "pub fn ok() -> u32 { 1 }\n");

    // Case 2: Ownership fence violation -> CodeFailure (NOT MissingTool), marker absent.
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
    assert!(
        !marker_file.exists(),
        "ownership violation must short-circuit jigs (marker file must be absent)"
    );
    write_file(&repo.join("src/other.rs"), "pub fn other() -> u32 { 2 }\n");

    // Case 3: Locked spec violation -> CodeFailure (NOT MissingTool), marker absent.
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
    assert!(
        !marker_file.exists(),
        "locked_spec_violations must short-circuit jigs (marker file must be absent)"
    );
    write_file(&repo.join("tests/locked_spec.rs"), "// locked v0\n");

    // Case 4: Clean tree with zero static or locked-spec failures -> jig DOES run.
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
    assert_eq!(
        r_clean.status,
        CheckStatus::MissingTool,
        "when static/locked-spec pass, jig executes and reports its real MissingTool status"
    );
    assert!(marker_file.exists(), "clean suite must execute jigs");
    assert_eq!(count_lines(&marker_file), 1);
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

    // 1. Warm the jig cache on tree T1 via `builder-open` with base `initial_head` (matching
    //    `builder-fenced`'s fork point so base compatibility holds and only the fence differs!).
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
        .run_checks_with_options(
            &open,
            Some(&fix.initial_head),
            true,
            None,
            CheckMode::Full,
            false,
        )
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
        "once live fence passes, identical tree + matching base must reuse warm jig cache"
    );

    // 4. Now lock a PDD spec at ancestor `initial_head` guarding `tests/locked.rs`. Checking
    //    `builder-open` on the SAME warm tree T1 MUST now fail live with `locked_spec_violations`
    //    and 0 additional jig runs!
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
        "#!/bin/sh\necho run >> \"{}\"\necho \"HEAD_NOISE_LINE_001\"\ni=2\nwhile [ \"$i\" -le 120 ]; do\n  echo \"noise line $i padding padding padding\"\n  i=$((i + 1))\ndone\necho \"FAIL_TAIL_SENTINEL_9001: assertion failed in test_cache\" >&2\nexit 1\n",
        sh_path(&count_file)
    );
    write_executable(&repo.join(".swarm/jigs/failing_jig/check"), &failing_script);
    write_file(
        &repo.join(".swarm.toml"),
        "[project]\nname = \"diag-signoff\"\njigs = [\"failing_jig\"]\n",
    );
    let c0 = commit_files(
        &repo,
        &[
            ("src/owned.rs", "pub fn owned() -> u32 { 1 }\n"),
            ("src/unowned.rs", "pub fn unowned() -> u32 { 1 }\n"),
            ("tests/locked_diag.rs", "// locked v0\n"),
        ],
        "initial",
    );

    let (broker, _tok) =
        SwarmBroker::open_with_models_config(repo, run_dir, ModelsConfig::default())
            .expect("open broker");
    broker
        .set_workflow_mode(WorkflowMode::Standard)
        .expect("workflow mode");
    broker
        .set_inherit_workspace_consent(true)
        .expect("inherit consent");

    let coord = MemberName::coordinator();
    let _spec_ws = add_worker(
        &broker,
        "spec-auth",
        RoleId::SpecAuthor,
        WorkspaceMode::Share,
        Vec::new(),
    );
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
    let spec_auth = member("spec-auth");
    let builder = member("builder-1");
    let rev = member("rev-1");

    // Case 1: Failing jig -> signoff refusal names failing step and bounded tail output.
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
    assert!(
        !err_jig.contains("HEAD_NOISE_LINE_001") && err_jig.len() < 4000,
        "signoff refusal tail output must be bounded (not dump full log); len={}, got: {err_jig}",
        err_jig.len()
    );
    assert_eq!(count_lines(&count_file), 1);

    // Case 2: Static / ownership violation -> refusal reports static detail and skips jig.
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

    // Case 3: Locked-spec violation -> refusal reports locked-spec detail and skips jig.
    broker
        .add_owned_paths(
            &coord,
            "builder-1",
            vec![
                "src/unowned.rs".to_owned(),
                "tests/locked_diag.rs".to_owned(),
            ],
        )
        .expect("expand owned_paths");
    broker
        .submit_pdd_spec(
            &spec_auth,
            "diag-lock".to_owned(),
            vec!["INV: tests/locked_diag.rs immutable".to_owned()],
            vec!["tests/locked_diag.rs".to_owned()],
            Some(ProofTier::Standard),
            Some("test -f never_exists.flag".to_owned()),
            None,
        )
        .expect("submit diag-lock");
    broker
        .approve_invariants_as_member(&rev, "diag-lock")
        .expect("approve diag-lock");
    broker
        .lock_pdd_spec(&coord, "diag-lock", Some(c0))
        .expect("lock diag-lock");

    let _c3 = commit_files(
        &builder_ws,
        &[("tests/locked_diag.rs", "// tampered\n")],
        "tamper locked spec",
    );
    let err_locked = broker
        .record_qa_signoff(
            &rev,
            Some(&builder),
            true,
            "attempted signoff on locked-spec violation",
            "checked diff",
            vec!["diff".to_owned()],
        )
        .expect_err("signoff must fail on locked-spec violation")
        .to_string();
    assert!(
        err_locked.contains("tests/locked_diag.rs"),
        "signoff refusal must include locked-spec failure detail; got: {err_locked}"
    );
    assert_eq!(
        count_lines(&count_file),
        1,
        "locked-spec failure during check_builder_commit must short-circuit jigs"
    );
}

#[test]
fn inv_s1_s2_runtime_run_spec_tests_cache_reuse_invalidation_and_force() {
    let fix = setup_counter_broker(&[("src/lib.rs", "pub fn v() -> u32 { 1 }\n")], None);
    let coord = MemberName::coordinator();
    let first_build_log = fix.tmp.path().join("spec_a_build.runs");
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

    // Lock two specs at initial_head: `spec-a` has BOTH build_command and test_command; `spec-b`
    // has a distinct test_command (`impl.ok` absent -> both fail test_command at lock time).
    let build_first = format!("echo build_a >> \"{}\"", sh_path(&first_build_log));
    let cmd_first = format!(
        "echo a >> \"{}\"; test -f impl.ok",
        sh_path(&first_spec_log)
    );
    let cmd_second = format!(
        "echo b >> \"{}\"; test -f impl.ok",
        sh_path(&second_spec_log)
    );
    for (id, build_cmd, test_cmd) in [
        ("spec-a", Some(build_first.clone()), &cmd_first),
        ("spec-b", None, &cmd_second),
    ] {
        fix.broker
            .submit_pdd_spec(
                &spec_auth,
                id.to_owned(),
                vec![format!("INV: {id} requires impl.ok")],
                vec!["README.md".to_owned()],
                Some(ProofTier::Standard),
                Some(test_cmd.clone()),
                build_cmd,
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
    let lock_build_runs = count_lines(&first_build_log);
    let lock_first_runs = count_lines(&first_spec_log);
    let lock_second_runs = count_lines(&second_spec_log);
    assert_eq!(lock_build_runs, 1);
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
    assert_eq!(count_lines(&first_build_log), lock_build_runs + 1);
    assert_eq!(count_lines(&first_spec_log), lock_first_runs + 1);

    // 2. Second independent verifier (`rev`) runs `spec-a` on same clean commit -> CACHE HIT!
    //    Neither build_command nor test_command re-runs, and `rev`'s ledger proof is recorded.
    let (_, p_rev) = fix
        .broker
        .run_spec_tests(&rev, "spec-a", Some(&builder), None)
        .expect("rev cached run_spec_tests spec-a");
    assert!(p_rev.passed);
    assert_eq!(p_rev.runner, rev);
    assert_eq!(
        count_lines(&first_build_log),
        lock_build_runs + 1,
        "cached run_spec_tests hit must skip build_command too"
    );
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

    // 5. `force=true` bypasses the cache and re-executes both build_command and test_command.
    let (_, p_forced) = fix
        .broker
        .run_spec_tests_with_options(&qa, "spec-a", Some(&builder), None, true)
        .expect("forced run_spec_tests spec-a");
    assert!(p_forced.passed);
    assert_eq!(
        count_lines(&first_build_log),
        lock_build_runs + 2,
        "force=true must re-run build_command"
    );
    assert_eq!(
        count_lines(&first_spec_log),
        lock_first_runs + 2,
        "force=true must bypass run_spec_tests cache"
    );

    // 6. Dirty working tree bypasses reading the cache on warm `c1`.
    let dirty_c1 = builder_ws.join("dirty.tmp");
    write_file(&dirty_c1, "uncommitted\n");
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
    fs::remove_file(&dirty_c1).expect("remove dirty file");

    // 7. FF-merge `c1` onto repo root; running `spec-a` and `spec-b` against repo root at
    //    identical `c1` hits the commit-keyed cache AND keeps the completion gate's `spec_tests`
    //    obligation satisfied!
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
    let (_, p_root_a) = fix
        .broker
        .run_spec_tests(&qa, "spec-a", Some(&coord), None)
        .expect("root cached run_spec_tests spec-a");
    assert!(p_root_a.passed);
    assert_eq!(
        count_lines(&first_spec_log),
        lock_first_runs + 3,
        "FF-merged repo root at identical commit_sha must reuse run_spec_tests cache"
    );
    let (_, p_root_b) = fix
        .broker
        .run_spec_tests(&qa, "spec-b", Some(&coord), None)
        .expect("root cached run_spec_tests spec-b");
    assert!(p_root_b.passed);
    assert_eq!(count_lines(&second_spec_log), lock_second_runs + 1);

    let gate = fix
        .broker
        .evaluate_completion_gate(None)
        .expect("evaluate gate");
    let spec_obligation = gate
        .obligations
        .iter()
        .find(|o| o.id == "spec_tests")
        .expect("spec_tests obligation");
    assert_eq!(
        spec_obligation.status,
        ObligationStatus::Pass,
        "cached run_spec_tests hits must keep the completion gate's spec_tests obligation green"
    );

    // 8. Fresh commit `c2`: dirty run must NOT write to cache; subsequent clean run executes once
    //    and populates cache for the repeat clean run.
    let _c2 = commit_files(
        &builder_ws,
        &[("src/lib.rs", "pub fn v() -> u32 { 2 }\n")],
        "next commit c2",
    );
    let dirty_c2 = builder_ws.join("dirty_c2.tmp");
    write_file(&dirty_c2, "dirty on c2\n");
    let (_, p_c2_dirty) = fix
        .broker
        .run_spec_tests(&qa, "spec-a", Some(&builder), None)
        .expect("dirty c2 run_spec_tests");
    assert!(p_c2_dirty.passed);
    assert_eq!(count_lines(&first_spec_log), lock_first_runs + 4);
    fs::remove_file(&dirty_c2).expect("clean c2");

    let (_, p_c2_clean_1) = fix
        .broker
        .run_spec_tests(&qa, "spec-a", Some(&builder), None)
        .expect("first clean c2 run_spec_tests");
    assert!(p_c2_clean_1.passed);
    assert_eq!(
        count_lines(&first_spec_log),
        lock_first_runs + 5,
        "dirty run on c2 must NOT have written to run_spec_tests cache"
    );
    let (_, p_c2_clean_2) = fix
        .broker
        .run_spec_tests(&rev, "spec-a", Some(&builder), None)
        .expect("second clean c2 run_spec_tests");
    assert!(p_c2_clean_2.passed);
    assert_eq!(
        count_lines(&first_spec_log),
        lock_first_runs + 5,
        "clean run on c2 populates cache for subsequent verifier"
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
    assert_eq!(count_lines(&first_spec_log), lock_first_runs + 6);
    assert!(
        fix.broker
            .run_spec_tests(&qa, "spec-a", Some(&builder), None)
            .is_err()
    );
    assert_eq!(
        count_lines(&first_spec_log),
        lock_first_runs + 7,
        "failing run_spec_tests executions must never be cached"
    );
}
