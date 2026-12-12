//! PDD Layer 1 executable proof suite for T1 (`opt-09-launch-preflight-docs-skip`):
//! Launch-Time Dirty-Root & Build-Cache Preflight + Expanded `run-root` Isolation +
//! Host Cache Permission Classification + Docs-Only Jig Skip.
//!
//! Proof Tier: `Standard`
//!
//! Invariants encoded:
//! - `INV-LP1`: Pure launch isolation & preflight policy (`is_swarm_internal_path`,
//!   `decide_run_root_isolation`, `evaluate_launch_preflight`):
//!   - `.swarm` and `.swarm/**` are recognized as internal runtime state (never `.swarm.toml`
//!     or `.swarm_extra/**`).
//!   - `decide_run_root_isolation` isolates git repos with a HEAD commit whenever
//!     `(pr_per_swarm && current_branch == base_branch)` OR `root_dirty` (covering dirty
//!     feature branches, dirty non-base branches, and dirty non-PR runs while preserving
//!     clean non-PR / clean feature-branch / non-git root behavior).
//!   - `evaluate_launch_preflight` flags `DirtyRoot` iff `!isolated_run_root` and at least one
//!     non-`.swarm/` dirty path exists, and flags `UnwritableBuildCache` for every unwritable
//!     cache probe regardless of isolation.
//! - `INV-LP2`: Adapter `run_launch_preflight` detects dirty root checkouts (when not isolated)
//!   and unwritable build-cache / `DerivedData` directories (always) in `< 2s`, ignores `.swarm/`
//!   metadata, and leaves zero probe files behind on pass.
//! - `INV-LP3`: End-to-end Hub (`SwarmHub::launch_brief` / `launch_brief_group`) isolates dirty
//!   feature-branch and non-PR root checkouts into `<run_dir>/worktrees/run-root` without
//!   touching the owner's uncommitted files, retains commits made inside `run-root` on the
//!   `swarm/...` branch after cleanup and surfaces that branch name in the final run summary &
//!   `run_summary` advisor message for non-PR runs, rejects unwritable `[cache] cargo_target_dir`
//!   at launch in `< 2s` with zero side effects (brief stays `Pending`, no active swarm, no
//!   leftover `.swarm/runs/` entries or worktrees), and CLI `SwarmSupervisor::run` fails fast in
//!   `< 2s` on dirty root or unwritable build cache with 0 agent turns.
//! - `INV-EF1`: Pure `is_host_cache_permission_error` and `classify_jig_outcome` route
//!   `NSCocoaErrorDomain Code=513` and `Permission denied` / `EACCES` / `Operation not permitted`
//!   / `Access is denied` / `Read-only file system` on build-cache / `DerivedData` / `ModuleCache` /
//!   Cargo / sccache paths (across any non-zero exit code and even with ANSI escapes) as
//!   `CheckStatus::EnvironmentFailure` (never `CodeFailure`), while `exit_code == 0` ALWAYS yields
//!   `CheckStatus::Pass`, normal compile/test/HTTP-403 failures stay `CheckStatus::CodeFailure`,
//!   and non-cache exit 2 stays `CheckStatus::MissingTool`.
//! - `INV-EF2`: End-to-end jig execution (`run_check_suite_with_mode`, `SwarmBroker::run_checks_with_options`,
//!   `oracle.extra_checks`, and `swarm-runner check --json` CLI) classifies real `Code=513` and
//!   `CARGO_TARGET_DIR` permission failures (even when followed by >60 lines of output) as
//!   `EnvironmentFailure` with CLI exit code `2` and JSON `"environment_failure"`, gives
//!   `EnvironmentFailure` precedence over `CodeFailure` in multi-jig suites, and keeps normal
//!   test failures as `CodeFailure` with CLI exit code `1`.
//! - `INV-DS1`: Pure `is_docs_only_path`, `is_docs_only_diff`, `is_doc_jig_kind`, and
//!   `select_jigs_for_diff_with_policy` skip code jigs (`rust`, `typescript`, `xcode`, `python`,
//!   `swift`, etc.) iff `!force` and `changed_files` is non-empty and every path is `*.md` or a
//!   doc/image file under `docs/` (`md`, `mdx`, `markdown`, `txt`, `rst`, `adoc`, `png`, `jpg`,
//!   `jpeg`, `gif`, `svg`, `webp`) — failing closed on code/config files under `docs/` (such as
//!   `docs/src/index.tsx`, `docs/conf.py`, `docs/package.json`), `None`, empty diff, mixed
//!   doc+code diff, sibling prefixes like `docs-code/lib.rs`, `README.md.rs`, path traversal
//!   `docs/../src/lib.rs`, or `force=true` — while retaining doc-scoped jigs (`docs`, `markdown`,
//!   `markdownlint`) and preserving `select_jigs_for_diff` backward compatibility.
//! - `INV-DS2`: End-to-end docs-only `run_check{mode:"full"}` executes **0** code jigs on clean
//!   docs-only diffs (both fenced workers and unfenced coordinator/reviewer), still runs native
//!   static/ownership/locked-spec checks (failing on violations), still credits `FullCheck`
//!   honestly on pass, still runs doc-scoped jigs when configured, runs sub-package code jigs
//!   (e.g. `typescript@docs`) when code files under `docs/` (`docs/src/index.tsx`) change, and
//!   NEVER skips code jigs when `force=true`, when any non-doc file changed, or when an
//!   uncommitted dirty code file exists.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "PDD proof suite assertions use expect/unwrap/panic for explicit counterexample diagnostics"
)]

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use tempfile::TempDir;

use swarm_runner::adapters::broker::{AddWorkerParams, SwarmBroker};
use swarm_runner::adapters::config::{
    ModelsConfig, ProjectConfig, load_or_detect_project_config, save_global_models_config,
};
use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::git as git_ops;
use swarm_runner::adapters::hub::{AdvisorStore, SwarmHub};
use swarm_runner::adapters::jigs::{CheckStatus, classify_jig_outcome, run_check_suite_with_mode};
use swarm_runner::adapters::packs_loader::PacksLoader;
use swarm_runner::adapters::supervisor::{RunOptions, SwarmSupervisor};
use swarm_runner::adapters::worktree_cache::{format_launch_preflight_error, run_launch_preflight};
use swarm_runner::core::advisor::BriefStatus;
use swarm_runner::core::check_mode::{
    CacheWritabilityProbe, CheckMode, JigSpec, LaunchPreflightInput, LaunchPreflightIssueKind,
    RepoCheckoutState, RunRootIsolationDecision, RunRootIsolationInput, decide_run_root_isolation,
    evaluate_launch_preflight, is_doc_jig_kind, is_docs_only_diff, is_docs_only_path,
    is_host_cache_permission_error, is_swarm_internal_path, select_jigs_for_diff,
    select_jigs_for_diff_with_policy,
};
use swarm_runner::core::checks::FindingKind;
use swarm_runner::core::completion::{ProofDetail, ProofKind};
use swarm_runner::core::github::build_swarm_pr_branch;
use swarm_runner::core::integrations::{GitHubRepoBinding, RepoIntegrationsConfig};
use swarm_runner::core::pdd::PddSpec;
use swarm_runner::core::types::{MemberName, ProofTier, RoleId, WorkflowMode, WorkspaceMode};

const LAUNCH_PREFLIGHT_BUDGET: Duration = Duration::from_secs(2);

// ============================================================================
// Portable git, filesystem, & test harness helpers (Windows + macOS + Linux)
// ============================================================================

fn sh_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn git(dir: &Path, args: &[&str]) -> String {
    let run = |argv: &[&str]| {
        let out = Command::new("git")
            .args([
                "-c",
                "user.name=pdd-t1",
                "-c",
                "user.email=pdd-t1@swarm-runner.local",
                "-c",
                "core.autocrlf=false",
            ])
            .args(argv)
            .current_dir(dir)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {argv:?} failed in {}: stdout={} stderr={}",
            dir.display(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    let stdout = run(args);
    if args.first() == Some(&"init") {
        // Cross-platform CI hygiene: persist LF settings in `.git/config` so linked worktrees
        // on Windows never rewrite tracked files to CRLF.
        run(&["config", "core.autocrlf", "false"]);
        run(&["config", "core.eol", "lf"]);
    }
    stdout
}

fn init_git_repo(dir: &Path) -> String {
    fs::create_dir_all(dir).expect("mkdir repo");
    git(dir, &["init", "-q", "-b", "main"]);
    write_file(&dir.join("README.md"), "# opt-09 spec test\n");
    write_file(&dir.join("src/lib.rs"), "pub fn ok() -> u32 {\n    1\n}\n");
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "initial"]);
    git(dir, &["rev-parse", "HEAD"])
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

fn counter_jig_script(count_file: &Path, label: &str) -> String {
    format!(
        "#!/bin/sh\necho \"{label}\" >> \"{}\"\nexit 0\n",
        sh_path(count_file)
    )
}

fn assert_same_path(a: &Path, b: &Path, msg: &str) {
    let ca = fs::canonicalize(a).unwrap_or_else(|_| a.to_path_buf());
    let cb = fs::canonicalize(b).unwrap_or_else(|_| b.to_path_buf());
    assert_eq!(ca, cb, "{msg}: {} != {}", ca.display(), cb.display());
}

fn save_gh_binding(repo_dir: &Path, pr_per_swarm: bool, base_branch: Option<&str>) {
    let store = AdvisorStore::open(repo_dir).expect("open advisor store");
    store
        .save_repo_integrations(&RepoIntegrationsConfig {
            github: Some(GitHubRepoBinding {
                owner: "acme".into(),
                repo: "opt09-repo".into(),
                pr_per_swarm,
                draft_pr_default: true,
                base_branch: base_branch.map(str::to_owned),
                auto_detected: false,
                ..Default::default()
            }),
            linear: None,
        })
        .expect("save github binding");
}

async fn wait_for_run_status(repo_dir: &Path, run_id: &str, want: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let last = AdvisorStore::open(repo_dir)
            .expect("open store")
            .list_run_records()
            .expect("list runs")
            .into_iter()
            .find(|r| r.run_id == run_id)
            .map(|r| r.status);
        if last.as_deref() == Some(want) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "run {run_id} never reached status '{want}' (last: {last:?})"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            let _ = chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[derive(Debug, Default)]
struct CountingNoopExecutor {
    turns: AtomicUsize,
}

impl TurnExecutor for CountingNoopExecutor {
    fn execute_turn(&self, _req: TurnRequest) -> BoxTurnFuture<'_> {
        self.turns.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            Ok(TurnOutcome {
                session_id: Some("opt09-noop".to_owned()),
                final_text: "end_turn".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

#[cfg(unix)]
struct RestoreDirPerms {
    path: PathBuf,
}

#[cfg(unix)]
impl Drop for RestoreDirPerms {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o755));
    }
}

#[cfg(unix)]
fn running_as_root() -> bool {
    Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .is_some_and(|s| s.trim() == "0")
}

// ============================================================================
// INV-LP1: Pure launch-isolation & launch-preflight policy (seeded proptest)
// ============================================================================

#[test]
fn inv_lp1_swarm_internal_path_exact_boundary() {
    for internal in [
        ".swarm",
        ".swarm/",
        ".swarm/advisor.db",
        ".swarm/runs/run-123/run.db",
        "./.swarm/notes/coordinator.md",
        r".swarm\runs\r1\run.db",
        r".\.swarm\advisor.db",
    ] {
        assert!(
            is_swarm_internal_path(internal),
            "expected internal .swarm path: {internal:?}"
        );
    }

    for external in [
        "",
        ".swarm.toml",
        ".swarm_extra/lib.rs",
        "src/.swarm/foo.rs",
        "README.md",
        "docs/guide.md",
        "Cargo.toml",
    ] {
        assert!(
            !is_swarm_internal_path(external),
            "must NOT treat non-.swarm path as internal: {external:?}"
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 96,
        rng_seed: RngSeed::Fixed(0x0909_1A01_0001_0001),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn inv_lp1_proptest_decide_run_root_isolation(
        checkout_state in prop_oneof![
            Just(RepoCheckoutState::NotGitRepo),
            Just(RepoCheckoutState::UnbornHead),
            Just(RepoCheckoutState::Clean),
            Just(RepoCheckoutState::Dirty),
        ],
        pr_per_swarm in any::<bool>(),
        current_branch in prop::option::of(prop_oneof![
            Just("main".to_owned()),
            Just("develop".to_owned()),
            Just("feat/user-work".to_owned()),
            Just("opt/batch-910-final".to_owned()),
        ]),
        base_branch in prop::option::of(prop_oneof![
            Just("main".to_owned()),
            Just("develop".to_owned()),
        ]),
    ) {
        let input = RunRootIsolationInput {
            checkout_state,
            pr_per_swarm,
            current_branch: current_branch.as_deref(),
            base_branch: base_branch.as_deref(),
        };
        let decision = decide_run_root_isolation(&input);

        let expected = match checkout_state {
            RepoCheckoutState::NotGitRepo | RepoCheckoutState::UnbornHead => {
                RunRootIsolationDecision::UseRepoRoot
            }
            RepoCheckoutState::Dirty => RunRootIsolationDecision::IsolateRunRoot,
            RepoCheckoutState::Clean => {
                if pr_per_swarm && current_branch.is_some() && current_branch == base_branch {
                    RunRootIsolationDecision::IsolateRunRoot
                } else {
                    RunRootIsolationDecision::UseRepoRoot
                }
            }
        };

        prop_assert_eq!(
            decision,
            expected,
            "mismatch for input={:?}",
            input
        );
    }

    #[test]
    fn inv_lp1_proptest_evaluate_launch_preflight(
        isolated_run_root in any::<bool>(),
        dirty_paths in prop::collection::vec(
            prop_oneof![
                Just(".swarm/advisor.db".to_owned()),
                Just(".swarm/runs/r1/run.db".to_owned()),
                Just(".swarm.toml".to_owned()),
                Just("src/lib.rs".to_owned()),
                Just("README.md".to_owned()),
                Just("docs/plan.md".to_owned()),
            ],
            0..=6
        ),
        probes in prop::collection::vec(
            (
                prop_oneof![
                    Just("/tmp/cargo-target".to_owned()),
                    Just("/Users/dev/Library/Developer/Xcode/DerivedData".to_owned()),
                    Just("/shared/sccache".to_owned()),
                ],
                any::<bool>(),
                prop::option::of(Just("Permission denied (os error 13)".to_owned())),
            ),
            0..=4
        ),
    ) {
        let cache_probes: Vec<CacheWritabilityProbe> = probes
            .into_iter()
            .map(|(path, writable, error)| CacheWritabilityProbe {
                path,
                writable,
                error: if writable { None } else { error },
            })
            .collect();
        let input = LaunchPreflightInput {
            isolated_run_root,
            dirty_paths: dirty_paths.clone(),
            cache_probes: cache_probes.clone(),
        };
        let issues = evaluate_launch_preflight(&input);

        let non_swarm_dirty: Vec<&String> = dirty_paths
            .iter()
            .filter(|p| !is_swarm_internal_path(p))
            .collect();
        let dirty_issues: Vec<_> = issues
            .iter()
            .filter(|i| i.kind == LaunchPreflightIssueKind::DirtyRoot)
            .collect();
        if isolated_run_root || non_swarm_dirty.is_empty() {
            prop_assert!(
                dirty_issues.is_empty(),
                "must not flag DirtyRoot when isolated={} or non_swarm_dirty={:?}; got {:?}",
                isolated_run_root,
                non_swarm_dirty,
                issues
            );
        } else {
            prop_assert!(
                !dirty_issues.is_empty(),
                "must flag DirtyRoot when not isolated and dirty={:?}",
                non_swarm_dirty
            );
        }

        let expected_unwritable: Vec<&str> = cache_probes
            .iter()
            .filter(|p| !p.writable)
            .map(|p| p.path.as_str())
            .collect();
        let cache_issues: Vec<_> = issues
            .iter()
            .filter(|i| i.kind == LaunchPreflightIssueKind::UnwritableBuildCache)
            .collect();
        prop_assert_eq!(
            cache_issues.len(),
            expected_unwritable.len(),
            "every unwritable cache probe must emit an UnwritableBuildCache issue: issues={:?}",
            issues
        );
        for path in expected_unwritable {
            prop_assert!(
                cache_issues.iter().any(|i| i.path == path),
                "missing UnwritableBuildCache issue for path={:?} in {:?}",
                path,
                cache_issues
            );
        }
    }
}

// ============================================================================
// INV-LP2: Adapter `run_launch_preflight` (< 2s dirty-root & cache writability)
// ============================================================================

#[test]
fn inv_lp2_run_launch_preflight_catches_dirty_root_and_unwritable_caches_under_2s() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    init_git_repo(&repo);

    // Writable cache dirs + internal `.swarm/` metadata must pass cleanly with zero leaked probe files.
    let writable_target = tmp.path().join("writable-target");
    let writable_derived = tmp.path().join("writable-derived");
    fs::create_dir_all(&writable_target).expect("mkdir writable target");
    fs::create_dir_all(&writable_derived).expect("mkdir writable derived");
    write_file(&repo.join(".swarm/advisor.db"), "internal-metadata\n");

    let mut cfg = ProjectConfig::default();
    cfg.cache.cargo_target_dir = Some(writable_target.clone());

    let t0 = Instant::now();
    let ok_res = run_launch_preflight(&repo, &cfg, false, std::slice::from_ref(&writable_derived));
    let elapsed_ok = t0.elapsed();
    assert!(
        ok_res.is_ok(),
        "clean repo + writable caches + .swarm/ files must pass preflight: {ok_res:?}"
    );
    assert!(
        elapsed_ok < LAUNCH_PREFLIGHT_BUDGET,
        "clean preflight exceeded 2s budget: {elapsed_ok:?}"
    );
    assert_eq!(
        fs::read_dir(&writable_target)
            .expect("read writable target")
            .count(),
        0,
        "writability probe must leave zero files behind in cargo_target_dir"
    );
    assert_eq!(
        fs::read_dir(&writable_derived)
            .expect("read writable derived")
            .count(),
        0,
        "writability probe must leave zero files behind in DerivedData dir"
    );

    // 1. Dirty root (modified tracked file) caught when NOT isolated, bypassed when isolated.
    write_file(&repo.join("src/lib.rs"), "pub fn ok() -> u32 { 2 }\n");
    let t1 = Instant::now();
    let dirty_err = run_launch_preflight(&repo, &cfg, false, &[])
        .expect_err("dirty root must fail preflight when not isolated");
    let elapsed_dirty = t1.elapsed();
    assert!(
        elapsed_dirty < LAUNCH_PREFLIGHT_BUDGET,
        "dirty-root preflight exceeded 2s budget: {elapsed_dirty:?}"
    );
    assert!(
        dirty_err.iter().any(|i| {
            i.kind == LaunchPreflightIssueKind::DirtyRoot
                && (i.path.contains("src/lib.rs") || i.detail.contains("src/lib.rs"))
        }),
        "dirty-root issue must name modified file src/lib.rs: {dirty_err:?}"
    );
    let formatted_dirty = format_launch_preflight_error(&dirty_err);
    assert!(
        !formatted_dirty.trim().is_empty() && formatted_dirty.contains("src/lib.rs"),
        "formatted preflight error must be actionable and mention src/lib.rs: {formatted_dirty:?}"
    );

    let t2 = Instant::now();
    let isolated_res = run_launch_preflight(&repo, &cfg, true, &[]);
    assert!(
        isolated_res.is_ok(),
        "dirty root must pass preflight when isolated_run_root=true: {isolated_res:?}"
    );
    assert!(t2.elapsed() < LAUNCH_PREFLIGHT_BUDGET);

    // Restore clean working tree, then also verify untracked non-ignored user file is caught.
    git(&repo, &["checkout", "--", "src/lib.rs"]);
    write_file(
        &repo.join("src/untracked_wip.rs"),
        "pub fn wip() -> u32 { 0 }\n",
    );
    let untracked_err = run_launch_preflight(&repo, &cfg, false, &[])
        .expect_err("untracked user file must fail preflight when not isolated");
    assert!(
        untracked_err.iter().any(|i| {
            i.kind == LaunchPreflightIssueKind::DirtyRoot
                && (i.path.contains("untracked_wip.rs") || i.detail.contains("untracked_wip.rs"))
        }),
        "untracked dirty-root issue must name src/untracked_wip.rs: {untracked_err:?}"
    );
    fs::remove_file(repo.join("src/untracked_wip.rs")).expect("remove untracked file");

    // 2. Cross-platform unwritable cache: a regular file standing where a cache dir (or parent)
    //    must be created fails deterministically on macOS, Linux, and Windows (even as root).
    let blocker_file = tmp.path().join("blocked-cache-file");
    write_file(&blocker_file, "not-a-directory\n");
    let blocked_derived = blocker_file.join("DerivedData");
    let mut bad_cfg = ProjectConfig::default();
    bad_cfg.cache.cargo_target_dir = Some(blocker_file.clone());

    for isolated in [false, true] {
        let t_cache = Instant::now();
        let err = run_launch_preflight(
            &repo,
            &bad_cfg,
            isolated,
            std::slice::from_ref(&blocked_derived),
        )
        .expect_err("unwritable build caches must fail preflight regardless of isolation");
        assert!(
            t_cache.elapsed() < LAUNCH_PREFLIGHT_BUDGET,
            "unwritable cache preflight exceeded 2s budget"
        );
        let cache_issues: Vec<_> = err
            .iter()
            .filter(|i| i.kind == LaunchPreflightIssueKind::UnwritableBuildCache)
            .collect();
        assert_eq!(
            cache_issues.len(),
            2,
            "both blocked cargo_target_dir and blocked DerivedData must be reported: {err:?}"
        );
        let msg = format_launch_preflight_error(&err);
        assert!(
            msg.contains("blocked-cache-file"),
            "formatted error must name unwritable cache path: {msg:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn inv_lp2_unix_readonly_chmod_555_derived_data_and_target_caught_under_2s() {
    use std::os::unix::fs::PermissionsExt;

    if running_as_root() {
        return;
    }

    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo-ro");
    init_git_repo(&repo);

    let ro_derived = tmp.path().join("DerivedData");
    let ro_target = tmp.path().join("cargo-target-ro");
    fs::create_dir_all(&ro_derived).expect("mkdir DerivedData");
    fs::create_dir_all(&ro_target).expect("mkdir target");
    fs::set_permissions(&ro_derived, fs::Permissions::from_mode(0o555)).expect("chmod 555");
    fs::set_permissions(&ro_target, fs::Permissions::from_mode(0o555)).expect("chmod 555");
    let _guard_derived = RestoreDirPerms {
        path: ro_derived.clone(),
    };
    let _guard_target = RestoreDirPerms {
        path: ro_target.clone(),
    };

    let mut cfg = ProjectConfig::default();
    cfg.cache.cargo_target_dir = Some(ro_target.clone());

    let started = Instant::now();
    let issues = run_launch_preflight(&repo, &cfg, true, std::slice::from_ref(&ro_derived))
        .expect_err("chmod 0o555 DerivedData and cargo_target_dir must fail launch preflight");
    assert!(
        started.elapsed() < LAUNCH_PREFLIGHT_BUDGET,
        "readonly cache preflight exceeded 2s budget"
    );
    assert!(
        issues.iter().any(|i| {
            i.kind == LaunchPreflightIssueKind::UnwritableBuildCache
                && i.path.contains("DerivedData")
        }),
        "expected UnwritableBuildCache for DerivedData: {issues:?}"
    );
    assert!(
        issues.iter().any(|i| {
            i.kind == LaunchPreflightIssueKind::UnwritableBuildCache
                && i.path.contains("cargo-target-ro")
        }),
        "expected UnwritableBuildCache for cargo-target-ro: {issues:?}"
    );
}

// ============================================================================
// INV-LP3: End-to-end Hub dirty-root isolation, cache fail-fast, & CLI run guard
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inv_lp3_hub_isolates_dirty_feature_and_non_pr_roots_and_rejects_unwritable_cache() {
    let tmp = TempDir::new().expect("tempdir");
    let hub_home = tmp.path().join("hub-home");
    save_global_models_config(&hub_home, &ModelsConfig::default()).expect("save global models");
    let exec = Arc::new(CountingNoopExecutor::default());
    let hub = Arc::new(SwarmHub::open(hub_home, Arc::clone(&exec)).expect("open hub"));

    // Case A: Dirty feature branch with `pr_per_swarm = false` -> MUST isolate into `run-root`
    // and leave the owner's uncommitted changes untouched.
    let repo_dirty_feat = tmp.path().join("repo-dirty-feat");
    let head_a = init_git_repo(&repo_dirty_feat);
    git(
        &repo_dirty_feat,
        &["checkout", "-q", "-b", "feat/wip-dirty"],
    );
    let dirty_body = "// owner uncommitted WIP\npub fn ok() -> u32 { 42 }\n";
    write_file(&repo_dirty_feat.join("src/lib.rs"), dirty_body);
    let reg_a = hub.register_repo(&repo_dirty_feat).expect("register repo");
    save_gh_binding(&repo_dirty_feat, false, Some("main"));
    let brief_a = hub
        .create_brief_proposal(
            &reg_a.id,
            "Dirty Feature Isolation",
            "Verify dirty feature branch isolates into run-root.",
            &[],
            ProofTier::Fast,
        )
        .expect("create brief");

    let run_a = hub
        .launch_brief(&reg_a.id, &brief_a.id, None, None, None)
        .expect("dirty feature branch launch must succeed via run-root isolation");
    let expected_run_root_a = repo_dirty_feat
        .join(".swarm/runs")
        .join(&run_a.run_id)
        .join("worktrees/run-root");
    assert!(
        expected_run_root_a.is_dir(),
        "dirty feature branch with pr_per_swarm=false must create run-root worktree"
    );
    let broker_a = hub.active_swarm(&reg_a.id).expect("active swarm").broker;
    assert_same_path(
        broker_a.repo_root(),
        &expected_run_root_a,
        "broker.repo_root() must target run-root for dirty feature branch",
    );
    let expected_branch_a = build_swarm_pr_branch(&run_a.run_id, &run_a.title);
    assert_eq!(
        git_ops::current_branch(&expected_run_root_a).as_deref(),
        Some(expected_branch_a.as_str())
    );
    assert!(
        git_ops::is_working_tree_clean(&expected_run_root_a).expect("clean run-root"),
        "isolated run-root worktree must start with a clean working tree"
    );
    // Commit real work inside run-root before stopping to prove the commit survives cleanup
    // AND the non-PR run surfaces the retained `swarm/...` branch name in its final summary.
    let isolated_commit_sha = commit_files(
        &expected_run_root_a,
        &[("isolated_delivery.txt", "delivered in run-root\n")],
        "feat: isolated delivery on dirty feature branch",
    );
    assert_ne!(isolated_commit_sha, head_a);
    assert!(!repo_dirty_feat.join("isolated_delivery.txt").exists());

    // Owner's checkout stays on feat/wip-dirty with uncommitted edit intact.
    assert_eq!(
        git_ops::current_branch(&repo_dirty_feat).as_deref(),
        Some("feat/wip-dirty")
    );
    assert_eq!(git_ops::head_sha(&repo_dirty_feat).expect("head"), head_a);
    assert_eq!(
        fs::read_to_string(repo_dirty_feat.join("src/lib.rs")).expect("read owner file"),
        dirty_body,
        "owner's dirty file must remain untouched"
    );
    hub.stop_active_swarm(&reg_a.id).expect("stop swarm");
    wait_for_run_status(&repo_dirty_feat, &run_a.run_id, "stopped").await;
    assert!(!expected_run_root_a.exists(), "stop must clean up run-root");
    assert!(
        git_ops::branch_exists(&repo_dirty_feat, &expected_branch_a),
        "isolated non-PR branch {expected_branch_a} must remain intact after cleanup"
    );
    assert_eq!(
        git_ops::resolve_commit_sha(&repo_dirty_feat, &format!("refs/heads/{expected_branch_a}"))
            .expect("resolve isolated branch tip"),
        isolated_commit_sha,
        "isolated non-PR branch must retain the commit made inside run-root"
    );
    let store_a = AdvisorStore::open(&repo_dirty_feat).expect("open store a");
    let finished_a = store_a
        .list_run_records()
        .expect("list runs a")
        .into_iter()
        .find(|r| r.run_id == run_a.run_id)
        .expect("finished run record a");
    assert!(
        finished_a.summary.contains(&expected_branch_a),
        "non-PR isolated run summary must tell the owner which branch holds their work ({expected_branch_a}): {:?}",
        finished_a.summary
    );
    let summary_msgs_a = store_a.list_messages(50).expect("list messages a");
    assert!(
        summary_msgs_a.iter().any(|m| {
            m.card_type.as_deref() == Some("run_summary")
                && m.card_id.as_deref() == Some(run_a.run_id.as_str())
                && m.content.contains(&expected_branch_a)
        }),
        "run_summary system message must name retained isolated branch {expected_branch_a}: {summary_msgs_a:?}"
    );
    assert_eq!(
        fs::read_to_string(repo_dirty_feat.join("src/lib.rs")).expect("read owner file after stop"),
        dirty_body,
        "owner's dirty file must still be untouched after stop"
    );

    // Case B: Dirty `main` with NO GitHub binding at all -> MUST also isolate into `run-root`.
    let repo_dirty_main = tmp.path().join("repo-dirty-main");
    init_git_repo(&repo_dirty_main);
    write_file(&repo_dirty_main.join("untracked_wip.txt"), "owner draft\n");
    let reg_b = hub
        .register_repo(&repo_dirty_main)
        .expect("register dirty main");
    let brief_b = hub
        .create_brief_proposal(
            &reg_b.id,
            "Dirty Main Isolation",
            "Verify dirty non-PR main checkout isolates into run-root.",
            &[],
            ProofTier::Fast,
        )
        .expect("create brief b");
    let run_b = hub
        .launch_brief(&reg_b.id, &brief_b.id, None, None, None)
        .expect("dirty main launch must isolate into run-root");
    let run_root_b = repo_dirty_main
        .join(".swarm/runs")
        .join(&run_b.run_id)
        .join("worktrees/run-root");
    assert!(
        run_root_b.is_dir(),
        "dirty non-PR main checkout must create run-root worktree"
    );
    let broker_b = hub.active_swarm(&reg_b.id).expect("active b").broker;
    assert_same_path(
        broker_b.repo_root(),
        &run_root_b,
        "broker_b targets run-root",
    );
    assert!(repo_dirty_main.join("untracked_wip.txt").is_file());
    hub.stop_active_swarm(&reg_b.id).expect("stop b");
    wait_for_run_status(&repo_dirty_main, &run_b.run_id, "stopped").await;

    // Case B2: `launch_brief_group` on dirty feature branch with `pr_per_swarm = true`
    // MUST also isolate into `run-root`.
    let repo_dirty_batch = tmp.path().join("repo-dirty-batch");
    init_git_repo(&repo_dirty_batch);
    git(
        &repo_dirty_batch,
        &["checkout", "-q", "-b", "feat/batch-wip"],
    );
    write_file(
        &repo_dirty_batch.join("src/lib.rs"),
        "pub fn ok() -> u32 { 77 }\n",
    );
    let reg_batch = hub
        .register_repo(&repo_dirty_batch)
        .expect("register dirty batch");
    save_gh_binding(&repo_dirty_batch, true, Some("main"));
    let bb1 = hub
        .create_brief_proposal(
            &reg_batch.id,
            "Batch Dirty 1",
            "Ticket 1",
            &[],
            ProofTier::Fast,
        )
        .expect("bb1");
    let bb2 = hub
        .create_brief_proposal(
            &reg_batch.id,
            "Batch Dirty 2",
            "Ticket 2",
            &[],
            ProofTier::Fast,
        )
        .expect("bb2");
    let run_batch = hub
        .launch_brief_group(
            &reg_batch.id,
            &[bb1.id, bb2.id],
            Some("Dirty Feature Batch".to_owned()),
            None,
        )
        .expect("launch_brief_group on dirty feature branch must isolate");
    let run_root_batch = repo_dirty_batch
        .join(".swarm/runs")
        .join(&run_batch.run_id)
        .join("worktrees/run-root");
    assert!(
        run_root_batch.is_dir(),
        "launch_brief_group on dirty feature branch with pr_per_swarm=true must create run-root"
    );
    hub.stop_active_swarm(&reg_batch.id).expect("stop batch");
    wait_for_run_status(&repo_dirty_batch, &run_batch.run_id, "stopped").await;

    // Case C: Unwritable configured `[cache] cargo_target_dir` -> MUST fail fast in `< 2s`
    // with ZERO side effects (brief stays Pending, no active swarm, no leftover worktrees/runs).
    let repo_bad_cache = tmp.path().join("repo-bad-cache");
    init_git_repo(&repo_bad_cache);
    let blocker_file = tmp.path().join("unwritable-target-blocker");
    write_file(&blocker_file, "file-blocks-dir\n");
    write_file(
        &repo_bad_cache.join(".swarm.toml"),
        &format!(
            "[project]\nname = \"bad-cache\"\njigs = []\n\n[cache]\ncargo_target_dir = \"{}\"\n",
            sh_path(&blocker_file)
        ),
    );
    git(&repo_bad_cache, &["add", ".swarm.toml"]);
    git(
        &repo_bad_cache,
        &["commit", "-q", "-m", "configure bad cache"],
    );

    let reg_c = hub
        .register_repo(&repo_bad_cache)
        .expect("register bad cache repo");
    save_gh_binding(&repo_bad_cache, true, Some("main"));
    let brief_c = hub
        .create_brief_proposal(
            &reg_c.id,
            "Bad Cache Launch",
            "Should fail launch preflight in < 2s.",
            &[],
            ProofTier::Fast,
        )
        .expect("create brief c");

    let launch_started = Instant::now();
    let bad_res = hub.launch_brief(&reg_c.id, &brief_c.id, None, None, None);
    let launch_elapsed = launch_started.elapsed();
    let err = bad_res.expect_err("unwritable build cache must reject Hub launch");
    assert!(
        launch_elapsed < LAUNCH_PREFLIGHT_BUDGET,
        "unwritable cache launch rejection exceeded 2s budget: {launch_elapsed:?}"
    );
    let err_text = err.to_string();
    assert!(
        err_text.contains("unwritable-target-blocker")
            || err_text.to_ascii_lowercase().contains("cache")
            || err_text.to_ascii_lowercase().contains("writable"),
        "launch error must describe unwritable cache clearly: {err_text}"
    );
    assert!(!hub.has_active_swarm(&reg_c.id));
    let store_c = AdvisorStore::open(&repo_bad_cache).expect("open store c");
    assert_eq!(
        store_c
            .get_brief_proposal(&brief_c.id)
            .expect("get brief c")
            .status,
        BriefStatus::Pending,
        "rejected launch must leave brief Pending"
    );
    assert_eq!(
        git_ops::list_worktrees(&repo_bad_cache)
            .expect("worktrees")
            .len(),
        1,
        "rejected launch must leave zero extra worktrees"
    );
    let runs_dir_c = repo_bad_cache.join(".swarm/runs");
    let leftover_runs_c: Vec<PathBuf> = if runs_dir_c.exists() {
        fs::read_dir(&runs_dir_c)
            .expect("read .swarm/runs")
            .filter_map(Result::ok)
            .map(|e| e.path())
            .collect()
    } else {
        Vec::new()
    };
    assert!(
        leftover_runs_c.is_empty(),
        "rejected launch must leave zero leftover run dirs under .swarm/runs: {leftover_runs_c:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inv_lp3_cli_supervisor_run_rejects_dirty_root_and_unwritable_cache_in_under_2s() {
    let tmp = TempDir::new().expect("tempdir");

    // 1. Dirty root on CLI `SwarmSupervisor::run` (not isolated) fails fast in < 2s with 0 turns.
    let dirty_repo = tmp.path().join("cli-dirty");
    init_git_repo(&dirty_repo);
    write_file(
        &dirty_repo.join("src/lib.rs"),
        "pub fn ok() -> u32 { 999 }\n",
    );
    let exec_dirty = Arc::new(CountingNoopExecutor::default());
    let supervisor_dirty = SwarmSupervisor::new(Arc::clone(&exec_dirty));

    let t_dirty = Instant::now();
    let dirty_res = tokio::time::timeout(
        Duration::from_secs(4),
        supervisor_dirty.run(RunOptions {
            target: dirty_repo.clone(),
            run_dir: tmp.path().join("run-dirty"),
            goal: "Should fail dirty preflight immediately".to_owned(),
            port: 0,
            driver_override: None,
            model_override: None,
            proof_tier_override: Some(ProofTier::Fast),
            watchdog_interval: Duration::from_secs(60),
        }),
    )
    .await
    .expect("CLI supervisor.run must fail fast on dirty root without hanging");
    let dirty_elapsed = t_dirty.elapsed();
    let dirty_err = dirty_res.expect_err("CLI supervisor.run must fail fast on dirty root");
    assert!(
        dirty_elapsed < LAUNCH_PREFLIGHT_BUDGET,
        "CLI dirty-root rejection exceeded 2s: {dirty_elapsed:?}"
    );
    assert_eq!(
        exec_dirty.turns.load(Ordering::SeqCst),
        0,
        "dirty-root preflight failure must happen before any agent turn spawns"
    );
    assert!(
        dirty_err.to_string().contains("src/lib.rs")
            || dirty_err.to_string().to_ascii_lowercase().contains("dirty"),
        "CLI dirty-root error must explain dirty checkout: {dirty_err}"
    );

    // 2. Clean repo with unwritable `[cache] cargo_target_dir` fails fast in < 2s with 0 turns.
    let bad_cache_repo = tmp.path().join("cli-bad-cache");
    init_git_repo(&bad_cache_repo);
    let blocker = tmp.path().join("cli-cache-blocker");
    write_file(&blocker, "not-a-dir\n");
    write_file(
        &bad_cache_repo.join(".swarm.toml"),
        &format!(
            "[project]\nname = \"cli-bad-cache\"\njigs = []\n\n[cache]\ncargo_target_dir = \"{}\"\n",
            sh_path(&blocker)
        ),
    );
    git(&bad_cache_repo, &["add", ".swarm.toml"]);
    git(&bad_cache_repo, &["commit", "-q", "-m", "bad cache config"]);

    let exec_cache = Arc::new(CountingNoopExecutor::default());
    let supervisor_cache = SwarmSupervisor::new(Arc::clone(&exec_cache));
    let t_cache = Instant::now();
    let cache_res = tokio::time::timeout(
        Duration::from_secs(4),
        supervisor_cache.run(RunOptions {
            target: bad_cache_repo.clone(),
            run_dir: tmp.path().join("run-bad-cache"),
            goal: "Should fail unwritable cache preflight immediately".to_owned(),
            port: 0,
            driver_override: None,
            model_override: None,
            proof_tier_override: Some(ProofTier::Fast),
            watchdog_interval: Duration::from_secs(60),
        }),
    )
    .await
    .expect("CLI supervisor.run must fail fast on unwritable cache without hanging");
    let cache_elapsed = t_cache.elapsed();
    let cache_err = cache_res.expect_err("CLI supervisor.run must fail fast on unwritable cache");
    assert!(
        cache_elapsed < LAUNCH_PREFLIGHT_BUDGET,
        "CLI unwritable-cache rejection exceeded 2s: {cache_elapsed:?}"
    );
    assert_eq!(
        exec_cache.turns.load(Ordering::SeqCst),
        0,
        "unwritable-cache preflight failure must happen before any agent turn spawns"
    );
    assert!(
        cache_err.to_string().contains("cli-cache-blocker")
            || cache_err.to_string().to_ascii_lowercase().contains("cache"),
        "CLI cache error must name unwritable cache: {cache_err}"
    );
}

// ============================================================================
// INV-EF1: Pure host cache permission classification (seeded proptest)
// ============================================================================

#[test]
fn inv_ef1_concrete_host_cache_permission_errors_vs_code_failures() {
    let env_samples = [
        (
            65,
            r#"error: Error Domain=NSCocoaErrorDomain Code=513 "You don’t have permission to save the file “Build” in the folder “DerivedData”." UserInfo={NSFilePath=/Users/dev/Library/Developer/Xcode/DerivedData/App/Build}"#,
        ),
        (
            1,
            "\x1b[31mError Domain=NSCocoaErrorDomain Code=513\x1b[0m: cannot write cache",
        ),
        (
            65,
            "xcodebuild: error: /Users/dev/Library/Developer/Xcode/DerivedData/App-abc/ModuleCache.noindex: Permission denied",
        ),
        (
            101,
            "error: failed to create directory `/shared/cargo-target/debug`: Permission denied (os error 13)",
        ),
        (
            101,
            "error: failed to acquire package cache lock at `/Users/dev/.cargo/.package-cache`: Permission denied (os error 13)",
        ),
        (
            2,
            "sccache: error: failed to execute compile: EACCES: permission denied in /var/cache/sccache",
        ),
        (
            1,
            "EACCES: permission denied, mkdir '/repo/node_modules/.cache/turbo'",
        ),
        (
            1,
            "fatal: cannot write to /Users/dev/Library/Caches/org.swift.swiftpm: Operation not permitted",
        ),
        (
            1,
            "error: CARGO_TARGET_DIR=/mnt/ro/target: Read-only file system (os error 30)",
        ),
        (
            1,
            r"error: failed to write C:\build-cache\target\debug: Access is denied. (os error 5)",
        ),
    ];

    for (code, output) in env_samples {
        assert!(
            is_host_cache_permission_error(output),
            "expected host cache permission error for: {output}"
        );
        let status = classify_jig_outcome(code, output);
        assert_eq!(
            status,
            CheckStatus::EnvironmentFailure,
            "exit={code} output={output:?} must classify as EnvironmentFailure, NEVER CodeFailure"
        );
        // Exit 0 must ALWAYS pass even if output mentions these strings (e.g. unit test names/logs).
        assert_eq!(
            classify_jig_outcome(0, output),
            CheckStatus::Pass,
            "exit 0 must always yield CheckStatus::Pass"
        );
    }

    let code_failure_samples = [
        "error[E0308]: mismatched types\n  --> src/lib.rs:12:5",
        "test auth::tests::rejects_forbidden ... FAILED\nassertion failed: body == \"403 Permission denied\"",
        "AssertionError: expected HTTP 403 Permission denied, got 200 OK",
        "Sources/App.swift:14:9: error: cannot find 'missingSymbol' in scope",
        "FAIL tests/auth.spec.ts\n  Expected: 403 Operation not permitted",
    ];
    for output in code_failure_samples {
        assert!(
            !is_host_cache_permission_error(output),
            "normal code/test failure must NOT trigger host cache permission error: {output}"
        );
        assert_eq!(
            classify_jig_outcome(1, output),
            CheckStatus::CodeFailure,
            "normal code failure must remain CheckStatus::CodeFailure: {output}"
        );
        assert_eq!(
            classify_jig_outcome(2, output),
            CheckStatus::MissingTool,
            "non-cache exit 2 must remain CheckStatus::MissingTool: {output}"
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 96,
        rng_seed: RngSeed::Fixed(0x0909_EF01_0002_0001),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn inv_ef1_proptest_classification_invariants(
        exit_code in prop_oneof![Just(1), Just(2), Just(65), Just(101), Just(134)],
        prefix in "[a-zA-Z0-9 _:/.-]{0,40}",
        suffix in "[a-zA-Z0-9 _:/.-]{0,40}",
        cache_path in prop_oneof![
            Just("/Users/dev/Library/Developer/Xcode/DerivedData/MyApp"),
            Just("/Users/dev/Library/Caches/com.apple.dt.Xcode/ModuleCache.noindex"),
            Just("/shared/CARGO_TARGET_DIR/debug"),
            Just("/home/runner/.cargo/registry/cache"),
            Just("/var/cache/sccache/obj"),
            Just("/repo/node_modules/.cache/ts"),
            Just("/repo/.next/cache/webpack"),
            Just("/repo/.build/checkouts"),
        ],
        perm_marker in prop_oneof![
            Just("Permission denied"),
            Just("Operation not permitted"),
            Just("EACCES"),
            Just("Read-only file system"),
            Just("Access is denied"),
        ],
    ) {
        let cocoa_msg = format!("{prefix}\nError Domain=NSCocoaErrorDomain Code=513\n{suffix}");
        prop_assert!(is_host_cache_permission_error(&cocoa_msg));
        prop_assert_eq!(
            classify_jig_outcome(exit_code, &cocoa_msg),
            CheckStatus::EnvironmentFailure
        );
        prop_assert_eq!(classify_jig_outcome(0, &cocoa_msg), CheckStatus::Pass);

        let cache_msg = format!("{prefix}\n{cache_path}: {perm_marker}\n{suffix}");
        prop_assert!(is_host_cache_permission_error(&cache_msg));
        prop_assert_eq!(
            classify_jig_outcome(exit_code, &cache_msg),
            CheckStatus::EnvironmentFailure
        );
        prop_assert_eq!(classify_jig_outcome(0, &cache_msg), CheckStatus::Pass);
    }
}

// ============================================================================
// INV-EF2: End-to-end jig execution & CLI exit code 2 on Code=513 / EACCES
// ============================================================================

#[test]
fn inv_ef2_end_to_end_jig_and_cli_route_code513_and_cache_eacces_as_environment_failure() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo-xcode-513");
    init_git_repo(&repo);

    // Emit NSCocoaErrorDomain Code=513 followed by >70 lines so truncation cannot hide it.
    let mut xcode_script = String::from(
        "#!/bin/sh\necho 'Error Domain=NSCocoaErrorDomain Code=513 \"You do not have permission to save in DerivedData\"' >&2\n",
    );
    for i in 0..75 {
        let _ = writeln!(xcode_script, "echo 'trailing build line {i}'");
    }
    xcode_script.push_str("exit 65\n");

    write_executable(&repo.join(".swarm/jigs/xcode/check"), &xcode_script);
    write_file(
        &repo.join(".swarm.toml"),
        "[project]\nname = \"ios-app\"\njigs = [\"xcode\"]\n",
    );
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "add xcode 513 jig"]);

    let cfg = load_or_detect_project_config(&repo).expect("load config");
    let packs = PacksLoader::default_from_env_or_cwd();

    // 1. Direct `run_check_suite_with_mode` must classify as EnvironmentFailure (never CodeFailure).
    let report = run_check_suite_with_mode(&repo, &cfg, &packs, None, &[], true, CheckMode::Full);
    assert_eq!(
        report.status,
        CheckStatus::EnvironmentFailure,
        "Code=513 jig failure must yield CheckStatus::EnvironmentFailure: {report:?}"
    );
    assert!(
        report
            .jig_steps
            .iter()
            .any(|s| s.name == "jig:xcode" && s.status == CheckStatus::EnvironmentFailure),
        "jig:xcode step must carry CheckStatus::EnvironmentFailure: {report:?}"
    );

    // 2. `SwarmBroker::run_checks_with_options` must also return EnvironmentFailure and NOT credit pass.
    let run_dir = tmp.path().join("run-513");
    let (broker, _tok) =
        SwarmBroker::open_with_models_config(repo.clone(), run_dir, ModelsConfig::default())
            .expect("open broker");
    let coord = MemberName::coordinator();
    let broker_report = broker
        .run_checks_with_options(&coord, None, true, None, CheckMode::Full, false)
        .expect("run_checks_with_options");
    assert_eq!(
        broker_report.status,
        CheckStatus::EnvironmentFailure,
        "broker run_check must surface EnvironmentFailure: {broker_report:?}"
    );
    let has_passing_proof = broker
        .get_verification_ledger()
        .expect("ledger")
        .proofs
        .iter()
        .any(|p| p.kind == ProofKind::FullCheck && p.passed);
    assert!(
        !has_passing_proof,
        "EnvironmentFailure must never record a passing FullCheck proof"
    );

    // 3. Compiled CLI `swarm-runner check --target <repo> --json` must exit 2 and emit `"environment_failure"`.
    let bin = env!("CARGO_BIN_EXE_swarm-runner");
    let out = Command::new(bin)
        .args(["check", "--target"])
        .arg(&repo)
        .arg("--json")
        .env("NO_COLOR", "1")
        .output()
        .expect("run swarm-runner check");
    assert_eq!(
        out.status.code(),
        Some(2),
        "EnvironmentFailure must exit with code 2 (not 1); stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let clean_stdout = strip_ansi(&String::from_utf8_lossy(&out.stdout));
    let parsed: serde_json::Value =
        serde_json::from_str(&clean_stdout).expect("valid JSON stdout from check --json");
    assert_eq!(
        parsed["status"].as_str(),
        Some("environment_failure"),
        "JSON status must be environment_failure: {parsed}"
    );

    // 4. Real `CARGO_TARGET_DIR` Permission denied on rust jig also yields EnvironmentFailure.
    let repo_cargo = tmp.path().join("repo-cargo-eacces");
    init_git_repo(&repo_cargo);
    write_executable(
        &repo_cargo.join(".swarm/jigs/rust/check"),
        "#!/bin/sh\necho 'error: failed to create directory `/mnt/shared/CARGO_TARGET_DIR/debug`: Permission denied (os error 13)' >&2\nexit 101\n",
    );
    write_file(
        &repo_cargo.join(".swarm.toml"),
        "[project]\nname = \"rust-eacces\"\njigs = [\"rust\"]\n",
    );
    git(&repo_cargo, &["add", "-A"]);
    git(&repo_cargo, &["commit", "-q", "-m", "add rust eacces jig"]);
    let cfg_cargo = load_or_detect_project_config(&repo_cargo).expect("load cargo cfg");
    let cargo_rep = run_check_suite_with_mode(
        &repo_cargo,
        &cfg_cargo,
        &packs,
        None,
        &[],
        true,
        CheckMode::Full,
    );
    assert_eq!(
        cargo_rep.status,
        CheckStatus::EnvironmentFailure,
        "CARGO_TARGET_DIR Permission denied must classify as EnvironmentFailure: {cargo_rep:?}"
    );

    // 4b. `oracle.extra_checks` emitting NSCocoaErrorDomain Code=513 also routes as EnvironmentFailure.
    let mut cfg_oracle = ProjectConfig::default();
    cfg_oracle.oracle.extra_checks =
        vec!["echo 'Error Domain=NSCocoaErrorDomain Code=513 DerivedData' >&2; exit 65".to_owned()];
    let oracle_rep = run_check_suite_with_mode(
        &repo_cargo,
        &cfg_oracle,
        &packs,
        None,
        &[],
        true,
        CheckMode::Full,
    );
    assert_eq!(
        oracle_rep.status,
        CheckStatus::EnvironmentFailure,
        "oracle.extra_checks Code=513 must classify as EnvironmentFailure: {oracle_rep:?}"
    );

    // 4c. Combined precedence: when one jig reports EnvironmentFailure and another reports
    //     CodeFailure, EnvironmentFailure wins so agents escalate host mounts immediately.
    let repo_mixed_fail = tmp.path().join("repo-mixed-env-code-fail");
    init_git_repo(&repo_mixed_fail);
    write_executable(
        &repo_mixed_fail.join(".swarm/jigs/rust/check"),
        "#!/bin/sh\necho 'error[E0308]: mismatched types' >&2\nexit 1\n",
    );
    write_executable(
        &repo_mixed_fail.join(".swarm/jigs/xcode/check"),
        "#!/bin/sh\necho 'Error Domain=NSCocoaErrorDomain Code=513 DerivedData' >&2\nexit 65\n",
    );
    write_file(
        &repo_mixed_fail.join(".swarm.toml"),
        "[project]\nname = \"mixed-fail\"\njigs = [\"rust\", \"xcode\"]\n",
    );
    git(&repo_mixed_fail, &["add", "-A"]);
    git(&repo_mixed_fail, &["commit", "-q", "-m", "add mixed jigs"]);
    let cfg_mixed = load_or_detect_project_config(&repo_mixed_fail).expect("load mixed cfg");
    let mixed_rep = run_check_suite_with_mode(
        &repo_mixed_fail,
        &cfg_mixed,
        &packs,
        None,
        &[],
        true,
        CheckMode::Full,
    );
    assert_eq!(
        mixed_rep.status,
        CheckStatus::EnvironmentFailure,
        "EnvironmentFailure must take precedence over CodeFailure in combined suite status: {mixed_rep:?}"
    );

    // 5. Contrast: ordinary code/test failure still yields CodeFailure and CLI exit code 1.
    let repo_code_fail = tmp.path().join("repo-code-fail");
    init_git_repo(&repo_code_fail);
    write_executable(
        &repo_code_fail.join(".swarm/jigs/rust/check"),
        "#!/bin/sh\necho 'test auth::forbids_guest ... FAILED: expected 403 Permission denied' >&2\nexit 1\n",
    );
    write_file(
        &repo_code_fail.join(".swarm.toml"),
        "[project]\nname = \"code-fail\"\njigs = [\"rust\"]\n",
    );
    git(&repo_code_fail, &["add", "-A"]);
    git(
        &repo_code_fail,
        &["commit", "-q", "-m", "add code fail jig"],
    );
    let cfg_fail = load_or_detect_project_config(&repo_code_fail).expect("load fail cfg");
    let fail_rep = run_check_suite_with_mode(
        &repo_code_fail,
        &cfg_fail,
        &packs,
        None,
        &[],
        true,
        CheckMode::Full,
    );
    assert_eq!(fail_rep.status, CheckStatus::CodeFailure);
    let fail_cli = Command::new(bin)
        .args(["check", "--target"])
        .arg(&repo_code_fail)
        .arg("--json")
        .env("NO_COLOR", "1")
        .output()
        .expect("run swarm-runner check on code failure");
    assert_eq!(fail_cli.status.code(), Some(1));
}

// ============================================================================
// INV-DS1: Pure docs-only path/diff & jig policy (seeded proptest)
// ============================================================================

#[test]
fn inv_ds1_docs_only_path_and_policy_concrete_boundaries() {
    for doc in [
        "README.md",
        "CHANGELOG.MD",
        "notes/design.md",
        "./README.md",
        "docs/guide.md",
        "docs/page.mdx",
        "docs/readme.markdown",
        "docs/sub/architecture.txt",
        "docs/api.rst",
        "docs/manual.adoc",
        "docs/images/diagram.svg",
        "docs/images/shot.png",
        "docs/images/photo.jpg",
        "docs/images/hero.jpeg",
        "docs/images/anim.gif",
        "docs/images/icon.webp",
        "./docs/getting-started.md",
        r"docs\windows\setup.md",
        r".\docs\intro.md",
    ] {
        assert!(is_docs_only_path(doc), "expected docs-only path: {doc:?}");
    }

    for non_doc in [
        "",
        "   ",
        "src/lib.rs",
        "Cargo.toml",
        "package.json",
        "requirements.txt",
        ".swarm.toml",
        "docs-code/lib.rs",
        "my_docs/app.ts",
        "README.md.rs",
        "README.md.bak",
        "docs/../src/lib.rs",
        "/docs/absolute.md",
        r"C:\docs\guide.md",
        "migrations/001_init.sql",
        "docs/src/index.tsx",
        "docs/src/pages/index.tsx",
        "docs/conf.py",
        "docs/package.json",
        "docs/build.sh",
        "docs/Makefile",
    ] {
        assert!(
            !is_docs_only_path(non_doc),
            "must NOT classify non-doc path as docs-only: {non_doc:?}"
        );
    }

    // Fail-closed on None or empty diff.
    assert!(!is_docs_only_diff(None));
    assert!(!is_docs_only_diff(Some(&[])));

    // Doc-scoped jigs vs code jigs.
    for doc_jig in ["docs", "markdown", "markdownlint", "DOCS"] {
        assert!(is_doc_jig_kind(doc_jig), "expected doc jig kind: {doc_jig}");
    }
    for code_jig in [
        "rust",
        "typescript",
        "xcode",
        "python",
        "swift",
        "go",
        "openapi",
        "sql-migrations",
    ] {
        assert!(
            !is_doc_jig_kind(code_jig),
            "code jig must not be classified as doc jig: {code_jig}"
        );
    }

    // Preserve GH #39 `select_jigs_for_diff` backward compatibility (`INV-SJ3`).
    let auto_jigs = vec![
        JigSpec::root("typescript"),
        JigSpec::in_dir("rust", "engine"),
        JigSpec::in_dir("typescript", "server"),
    ];
    assert_eq!(
        select_jigs_for_diff(&auto_jigs, Some(&["server-docs/readme.md".to_owned()])),
        vec![JigSpec::root("typescript")],
        "legacy select_jigs_for_diff contract must stay backward-compatible"
    );
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 96,
        rng_seed: RngSeed::Fixed(0x0909_D0C5_0003_0001),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn inv_ds1_proptest_select_jigs_for_diff_with_policy(
        jigs in prop::collection::vec(
            prop_oneof![
                Just(JigSpec::root("rust")),
                Just(JigSpec::root("typescript")),
                Just(JigSpec::root("xcode")),
                Just(JigSpec::root("python")),
                Just(JigSpec::root("docs")),
                Just(JigSpec::root("markdown")),
                Just(JigSpec::in_dir("rust", "engine")),
                Just(JigSpec::in_dir("typescript", "server")),
                Just(JigSpec::in_dir("typescript", "docs")),
            ],
            0..=6
        ),
        doc_files in prop::collection::vec(
            prop_oneof![
                Just("README.md".to_owned()),
                Just("CHANGELOG.MD".to_owned()),
                Just("docs/guide.md".to_owned()),
                Just("docs/page.mdx".to_owned()),
                Just("docs/api/overview.txt".to_owned()),
                Just("docs/api/spec.rst".to_owned()),
                Just("docs/images/shot.png".to_owned()),
                Just(r"docs\win\notes.md".to_owned()),
                Just("./docs/arch.svg".to_owned()),
            ],
            1..=4
        ),
        non_doc_file in prop::collection::vec(
            prop_oneof![
                Just("src/lib.rs".to_owned()),
                Just("Cargo.toml".to_owned()),
                Just("server/src/index.ts".to_owned()),
                Just("engine/src/lib.rs".to_owned()),
                Just("docs-code/lib.rs".to_owned()),
                Just("docs/../src/lib.rs".to_owned()),
                Just("README.md.rs".to_owned()),
                Just("docs/src/index.tsx".to_owned()),
                Just("docs/conf.py".to_owned()),
                Just("docs/package.json".to_owned()),
            ],
            1..=1
        ).prop_map(|mut v| v.pop().expect("one non_doc_file")),
        force in any::<bool>(),
    ) {
        // 1. Pure docs-only diff.
        prop_assert!(is_docs_only_diff(Some(&doc_files)));
        let selected_docs = select_jigs_for_diff_with_policy(&jigs, Some(&doc_files), force);
        if force {
            prop_assert_eq!(
                selected_docs,
                select_jigs_for_diff(&jigs, Some(&doc_files)),
                "force=true must never skip code jigs on docs-only diff"
            );
        } else {
            let expected: Vec<JigSpec> = select_jigs_for_diff(&jigs, Some(&doc_files))
                .into_iter()
                .filter(|j| is_doc_jig_kind(&j.kind))
                .collect();
            prop_assert_eq!(
                selected_docs,
                expected,
                "force=false on docs-only diff must skip all code jigs and keep only doc jigs"
            );
        }

        // 2. Mixed diff (docs + even a single non-doc file) -> NEVER skips code jigs.
        let mut mixed = doc_files;
        mixed.push(non_doc_file);
        prop_assert!(!is_docs_only_diff(Some(&mixed)));
        prop_assert_eq!(
            select_jigs_for_diff_with_policy(&jigs, Some(&mixed), force),
            select_jigs_for_diff(&jigs, Some(&mixed)),
            "any non-doc file must run normal diff-selected code jigs"
        );

        // 3. None or empty diff -> NEVER skips code jigs.
        prop_assert_eq!(
            select_jigs_for_diff_with_policy(&jigs, None, force),
            select_jigs_for_diff(&jigs, None)
        );
        prop_assert_eq!(
            select_jigs_for_diff_with_policy(&jigs, Some(&[]), force),
            select_jigs_for_diff(&jigs, Some(&[]))
        );
    }
}

// ============================================================================
// INV-DS2: End-to-end docs-only `run_check{mode:"full"}` skip, FullCheck proof,
//          native static/fence/spec enforcement, & never-skip guards
// ============================================================================

#[test]
fn inv_ds2_docs_only_full_check_skips_code_jigs_credits_full_check_and_never_weakens_gates() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo-docs-skip");
    let run_dir = tmp.path().join("run-docs-skip");
    let code_count_file = tmp.path().join("code_jigs.count");
    let doc_count_file = tmp.path().join("doc_jigs.count");

    init_git_repo(&repo);
    for kind in ["rust", "typescript", "xcode", "python"] {
        write_executable(
            &repo.join(format!(".swarm/jigs/{kind}/check")),
            &counter_jig_script(&code_count_file, kind),
        );
    }
    write_file(
        &repo.join(".swarm.toml"),
        "[project]\nname = \"docs-skip\"\njigs = [\"rust\", \"typescript\", \"xcode\", \"python\"]\n",
    );
    write_file(&repo.join("docs/guide.md"), "# Guide v0\n");
    write_file(&repo.join("docs/locked_spec.md"), "# Locked spec v0\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "configure 4 code jigs"]);
    let base_sha = git(&repo, &["rev-parse", "HEAD"]);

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

    let coord = MemberName::coordinator();
    let builder_added = broker
        .add_worker(
            &coord,
            AddWorkerParams {
                name: "builder-docs".to_owned(),
                role: RoleId::Builder,
                brief: "Update documentation".to_owned(),
                model: None,
                workspace: WorkspaceMode::Share,
                channels: vec!["main".to_owned()],
                fork: None,
                owned_paths: vec!["README.md".to_owned(), "docs/guide.md".to_owned()],
            },
        )
        .expect("add builder-docs");
    let builder_ws = PathBuf::from(&builder_added.workspace_path);
    let builder = member("builder-docs");

    // 1. Clean docs-only commit in builder worktree: 0 code jigs execute, Pass, FullCheck credited.
    let docs_commit = commit_files(
        &builder_ws,
        &[
            ("README.md", "# opt-09 docs update\n"),
            ("docs/guide.md", "# Guide v1\nDetailed docs edit.\n"),
        ],
        "docs: update README and guide",
    );
    let rep_builder = broker
        .run_checks_with_options(&builder, None, true, None, CheckMode::Full, false)
        .expect("builder docs-only run_check");
    assert_eq!(
        rep_builder.status,
        CheckStatus::Pass,
        "clean docs-only full check must pass: {rep_builder:?}"
    );
    assert_eq!(
        count_lines(&code_count_file),
        0,
        "clean docs-only diff must execute 0 code jigs (rust/typescript/xcode/python)"
    );
    let has_builder_full_proof = broker
        .get_verification_ledger()
        .expect("ledger")
        .proofs
        .iter()
        .any(|p| {
            p.kind == ProofKind::FullCheck
                && p.passed
                && p.commit_sha.as_deref() == Some(docs_commit.as_str())
                && p.detail
                    == ProofDetail::FullCheck {
                        mode: CheckMode::Full,
                        clean_commit: true,
                        on_repo_root: false,
                    }
        });
    assert!(
        has_builder_full_proof,
        "docs-only full check pass must credit ProofKind::FullCheck (mode=Full, clean_commit=true)"
    );

    // 2. Same clean docs-only commit on repo root checked by unfenced `@coordinator` (no base_sha
    //    arg, no owned_paths) -> still detects docs-only diff against run base_sha, executes 0
    //    code jigs, and credits `on_repo_root: true` FullCheck!
    let root_docs_commit = commit_files(
        &repo,
        &[("docs/guide.md", "# Guide v1 on root\n")],
        "docs: root docs-only commit",
    );
    let rep_coord = broker
        .run_checks_with_options(&coord, None, true, None, CheckMode::Full, false)
        .expect("coordinator docs-only run_check");
    assert_eq!(rep_coord.status, CheckStatus::Pass, "{rep_coord:?}");
    assert_eq!(
        count_lines(&code_count_file),
        0,
        "unfenced coordinator docs-only full check must execute 0 code jigs"
    );
    let has_root_full_proof = broker
        .get_verification_ledger()
        .expect("ledger")
        .proofs
        .iter()
        .any(|p| {
            p.kind == ProofKind::FullCheck
                && p.passed
                && p.commit_sha.as_deref() == Some(root_docs_commit.as_str())
                && p.detail
                    == ProofDetail::FullCheck {
                        mode: CheckMode::Full,
                        clean_commit: true,
                        on_repo_root: true,
                    }
        });
    assert!(
        has_root_full_proof,
        "coordinator docs-only pass must credit on_repo_root=true FullCheck"
    );

    // 3. `force = true` on the EXACT same clean docs-only commit MUST run all 4 code jigs.
    let rep_forced = broker
        .run_checks_with_options(&builder, None, true, None, CheckMode::Full, true)
        .expect("forced run_check");
    assert_eq!(rep_forced.status, CheckStatus::Pass);
    assert_eq!(
        count_lines(&code_count_file),
        4,
        "force=true on docs-only diff must execute all 4 code jigs"
    );

    // 4. Uncommitted dirty code file on top of docs-only commit MUST run all 4 code jigs.
    //    Use a non-`pub` helper so native diff-scoped dead-export checks do not short-circuit jigs.
    write_file(&repo.join("src/dirty_code.rs"), "fn d() -> u32 { 7 }\n");
    let rep_dirty_code = broker
        .run_checks_with_options(&coord, Some(&base_sha), true, None, CheckMode::Full, false)
        .expect("dirty code run_check");
    assert_eq!(rep_dirty_code.status, CheckStatus::Pass);
    assert_eq!(
        count_lines(&code_count_file),
        8,
        "uncommitted code file must prevent docs-only skip and run all 4 code jigs"
    );
    fs::remove_file(repo.join("src/dirty_code.rs")).expect("remove dirty code file");

    // 5. Committed mixed diff (docs + code file) MUST run all 4 code jigs.
    let _mixed_sha = commit_files(
        &repo,
        &[
            ("docs/guide.md", "# Guide v2\n"),
            ("src/lib.rs", "pub fn ok() -> u32 {\n    2\n}\n"),
        ],
        "feat: mixed docs and code",
    );
    let rep_mixed = broker
        .run_checks_with_options(&coord, Some(&base_sha), true, None, CheckMode::Full, false)
        .expect("mixed diff run_check");
    assert_eq!(rep_mixed.status, CheckStatus::Pass);
    assert_eq!(
        count_lines(&code_count_file),
        12,
        "mixed docs+code diff must execute all 4 code jigs"
    );

    // 6. Native ownership fence STILL enforces on docs-only edits outside `owned_paths`.
    let fence_commit = commit_files(
        &builder_ws,
        &[("docs/unowned.md", "# Sneaky doc outside fence\n")],
        "docs: edit outside owned_paths",
    );
    let rep_fence = broker
        .run_checks_with_options(&builder, None, true, None, CheckMode::Full, false)
        .expect("fence check");
    assert_eq!(
        rep_fence.status,
        CheckStatus::CodeFailure,
        "ownership fence violation on docs-only diff must still fail"
    );
    assert!(
        rep_fence
            .static_findings
            .iter()
            .any(|f| f.kind == FindingKind::OwnershipViolation && f.path == "docs/unowned.md"),
        "expected OwnershipViolation for docs/unowned.md: {:?}",
        rep_fence.static_findings
    );
    assert_eq!(
        count_lines(&code_count_file),
        12,
        "ownership failure on docs-only diff must run 0 additional code jigs"
    );
    let credited_fence = broker
        .get_verification_ledger()
        .expect("ledger")
        .proofs
        .iter()
        .any(|p| {
            p.kind == ProofKind::FullCheck
                && p.passed
                && p.commit_sha.as_deref() == Some(fence_commit.as_str())
        });
    assert!(
        !credited_fence,
        "failed fence check must not credit FullCheck"
    );

    // 7. Native locked-spec immutability & static deferral scans STILL enforce on docs-only diffs.
    let repo_native = tmp.path().join("repo-native-gates");
    let native_base = init_git_repo(&repo_native);
    let count_native = tmp.path().join("native_code.count");
    write_executable(
        &repo_native.join(".swarm/jigs/rust/check"),
        &counter_jig_script(&count_native, "rust"),
    );
    write_file(
        &repo_native.join(".swarm.toml"),
        "[project]\nname = \"native-gates\"\njigs = [\"rust\"]\n",
    );
    write_file(&repo_native.join("docs/spec.md"), "# Locked v0\n");
    git(&repo_native, &["add", "-A"]);
    git(&repo_native, &["commit", "-q", "-m", "lock base"]);
    let lock_sha = git(&repo_native, &["rev-parse", "HEAD"]);

    let _tamper_sha = commit_files(
        &repo_native,
        &[("docs/spec.md", "# Tampered locked doc\n")],
        "docs: tamper locked spec",
    );
    let mut locked_spec = PddSpec::new(
        "doc-lock".to_owned(),
        ProofTier::Standard,
        member("spec-t1"),
        vec!["docs/spec.md immutable".to_owned()],
        vec!["docs/spec.md".to_owned()],
    );
    locked_spec.locked_commit = Some(lock_sha);

    let cfg_native = load_or_detect_project_config(&repo_native).expect("load native cfg");
    let packs = PacksLoader::default_from_env_or_cwd();
    let lock_rep = run_check_suite_with_mode(
        &repo_native,
        &cfg_native,
        &packs,
        Some(&native_base),
        &[locked_spec],
        true,
        CheckMode::Full,
    );
    assert_eq!(
        lock_rep.status,
        CheckStatus::CodeFailure,
        "locked-spec violation on docs-only diff must fail"
    );
    assert!(
        !lock_rep.locked_spec_violations.is_empty(),
        "expected locked_spec_violations on tampered docs/spec.md"
    );
    assert_eq!(count_lines(&count_native), 0);

    // 7b. Native static deferral scan (`todo!()`) STILL runs & fails on a docs-only diff.
    let repo_static = tmp.path().join("repo-static-deferral");
    init_git_repo(&repo_static);
    let count_static = tmp.path().join("static_code.count");
    write_executable(
        &repo_static.join(".swarm/jigs/rust/check"),
        &counter_jig_script(&count_static, "rust"),
    );
    write_file(
        &repo_static.join(".swarm.toml"),
        "[project]\nname = \"static-deferral\"\njigs = [\"rust\"]\n",
    );
    write_file(
        &repo_static.join("src/lib.rs"),
        "pub fn unfinished() -> u32 {\n    todo!()\n}\n",
    );
    git(&repo_static, &["add", "-A"]);
    git(&repo_static, &["commit", "-q", "-m", "base with todo"]);
    let static_base = git(&repo_static, &["rev-parse", "HEAD"]);
    commit_files(
        &repo_static,
        &[("docs/notes.md", "# Docs only edit on broken repo\n")],
        "docs: edit only docs",
    );
    let cfg_static = load_or_detect_project_config(&repo_static).expect("load static cfg");
    let static_rep = run_check_suite_with_mode(
        &repo_static,
        &cfg_static,
        &packs,
        Some(&static_base),
        &[],
        true,
        CheckMode::Full,
    );
    assert_eq!(
        static_rep.status,
        CheckStatus::CodeFailure,
        "native static deferral finding must still fail on docs-only diff: {static_rep:?}"
    );
    assert!(
        !static_rep.static_findings.is_empty(),
        "expected native static findings on docs-only diff"
    );
    assert_eq!(count_lines(&count_static), 0);

    // 8. Doc-scoped jig (`docs`) alongside code jigs (`rust`, `typescript`):
    //    clean docs-only diff skips `rust` & `typescript` (0 runs) while still running `docs` (1 run).
    let repo_with_doc_jig = tmp.path().join("repo-with-doc-jig");
    let doc_jig_base = init_git_repo(&repo_with_doc_jig);
    let code_only_count = tmp.path().join("code_only.count");
    write_executable(
        &repo_with_doc_jig.join(".swarm/jigs/rust/check"),
        &counter_jig_script(&code_only_count, "rust"),
    );
    write_executable(
        &repo_with_doc_jig.join(".swarm/jigs/typescript/check"),
        &counter_jig_script(&code_only_count, "typescript"),
    );
    write_executable(
        &repo_with_doc_jig.join(".swarm/jigs/docs/check"),
        &counter_jig_script(&doc_count_file, "docs"),
    );
    write_file(
        &repo_with_doc_jig.join(".swarm.toml"),
        "[project]\nname = \"with-doc-jig\"\njigs = [\"rust\", \"typescript\", \"docs\"]\n",
    );
    git(&repo_with_doc_jig, &["add", "-A"]);
    git(&repo_with_doc_jig, &["commit", "-q", "-m", "setup doc jig"]);
    let after_setup = git(&repo_with_doc_jig, &["rev-parse", "HEAD"]);
    let _ = doc_jig_base;

    commit_files(
        &repo_with_doc_jig,
        &[("docs/changelog.md", "# Changelog\n- Added docs\n")],
        "docs: add changelog",
    );
    let cfg_doc_jig = load_or_detect_project_config(&repo_with_doc_jig).expect("load doc jig cfg");
    let rep_doc_jig = run_check_suite_with_mode(
        &repo_with_doc_jig,
        &cfg_doc_jig,
        &packs,
        Some(&after_setup),
        &[],
        true,
        CheckMode::Full,
    );
    assert_eq!(rep_doc_jig.status, CheckStatus::Pass);
    assert_eq!(
        count_lines(&code_only_count),
        0,
        "code jigs (rust, typescript) must be skipped on docs-only diff"
    );
    assert_eq!(
        count_lines(&doc_count_file),
        1,
        "doc-scoped jig (`docs`) must still run on docs-only diff"
    );

    // 9. Code file under `docs/` (e.g. Docusaurus `docs/src/index.tsx`) MUST NOT be treated
    //    as docs-only: a sub-package jig `in_dir("typescript", "docs")` MUST run.
    let repo_docs_site = tmp.path().join("repo-docs-site");
    init_git_repo(&repo_docs_site);
    let docs_ts_count = tmp.path().join("docs_ts.count");
    write_executable(
        &repo_docs_site.join(".swarm/jigs/typescript/check"),
        &counter_jig_script(&docs_ts_count, "typescript@docs"),
    );
    write_file(
        &repo_docs_site.join(".swarm.toml"),
        "[project]\nname = \"docs-site\"\njigs = [{ kind = \"typescript\", dir = \"docs\" }]\n",
    );
    write_file(&repo_docs_site.join("docs/guide.md"), "# Site v0\n");
    write_file(
        &repo_docs_site.join("docs/src/index.tsx"),
        "export const Home = () => null;\n",
    );
    git(&repo_docs_site, &["add", "-A"]);
    git(&repo_docs_site, &["commit", "-q", "-m", "init docs site"]);
    let docs_site_base = git(&repo_docs_site, &["rev-parse", "HEAD"]);

    let cfg_docs_site = load_or_detect_project_config(&repo_docs_site).expect("load docs site cfg");

    // Pure markdown edit under docs/ skips `typescript@docs`.
    commit_files(
        &repo_docs_site,
        &[("docs/guide.md", "# Site v1\n")],
        "docs: markdown edit only",
    );
    let md_only_rep = run_check_suite_with_mode(
        &repo_docs_site,
        &cfg_docs_site,
        &packs,
        Some(&docs_site_base),
        &[],
        true,
        CheckMode::Full,
    );
    assert_eq!(md_only_rep.status, CheckStatus::Pass);
    assert_eq!(
        count_lines(&docs_ts_count),
        0,
        "pure docs/guide.md edit must skip typescript@docs code jig"
    );

    // Code edit `docs/src/index.tsx` MUST run `typescript@docs`.
    commit_files(
        &repo_docs_site,
        &[("docs/src/index.tsx", "export const Home = () => 1;\n")],
        "feat(docs): update Docusaurus TSX page",
    );
    let tsx_rep = run_check_suite_with_mode(
        &repo_docs_site,
        &cfg_docs_site,
        &packs,
        Some(&docs_site_base),
        &[],
        true,
        CheckMode::Full,
    );
    assert_eq!(tsx_rep.status, CheckStatus::Pass);
    assert_eq!(
        count_lines(&docs_ts_count),
        1,
        "editing docs/src/index.tsx must run jig:typescript@docs (never skip code files under docs/)"
    );
}
