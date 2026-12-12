//! PDD Layer 1 proof suite for T3 (`opt-05-worker-build-cache`), Proof Tier: `Standard`.
//!
//! Covers:
//! - `INV-T3-1`: Auto-enable `sccache` when installed on `PATH` unless explicitly opted out via
//!   `[cache] sccache = false` in `.swarm.toml` or `SWARM_SCCACHE=false`, plus seeded `proptest`
//!   over full `CARGO_TARGET_DIR` & `RUSTC_WRAPPER` precedence rules, AND `None`-config callers
//!   (`apply_build_cache_env` / `apply_build_cache_env_tokio` used by `codex_cli`, `pi_pool`, etc.)
//!   resolving `.swarm.toml` from `repo_root` so `sccache = false` never leaks through `None`.
//! - `INV-T3-2`: `CacheConfig` (`Some(&project_config.cache)`) propagated into `claude_cli.rs`
//!   (`prepare_claude_command` cross-platform + live `ClaudeCliDriver` subprocesses on Unix),
//!   including explicit `sccache = false` opt-out and caller env preservation.
//! - `INV-T3-3`: `CacheConfig` (`Some(&project_config.cache)`) propagated into `acp.rs`
//!   live `AcpDriver` / `MultiDriverExecutor` subprocesses (repo checkout, linked git worktree,
//!   explicit `sccache = false` opt-out, and caller env preservation).
//! - `INV-T3-4`: `CacheConfig` (`Some(&project_config.cache)`) propagated into `verify_pack.rs`
//!   `run_verification_pack` subprocess steps (`up`, `seed`, `doctor`, `verify`, `down`),
//!   including explicit `sccache = false` opt-out and caller env preservation.
//! - `INV-T3-5`: `SwiftPM` `.build` and `ios/.build` included in `WARM_CACHE_PATHS`, respecting
//!   git-ignore guards, non-APFS never-symlink guards, warm-size caps (`max_target_bytes`), and
//!   APFS copy-on-write isolation on macOS.
//! - `INV-T3-6`: `packs/roles/reviewer.md` (and Tier-3 embedded `PacksLoader::load_role_persona`)
//!   forbids `/tmp` cold git clones and clarifies skipping unrequested mutation testing when
//!   `mutation_testing = false`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "PDD proof suite assertions use expect/unwrap/panic for explicit failure diagnostics"
)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use tempfile::TempDir;

use swarm_runner::adapters::config::{CacheConfig, load_or_detect_project_config};
use swarm_runner::adapters::drivers::TurnRequest;
use swarm_runner::adapters::drivers::claude_cli::prepare_claude_command;
use swarm_runner::adapters::packs_loader::PacksLoader;
use swarm_runner::adapters::platform::canonicalize;
use swarm_runner::adapters::worktree_cache::{
    WARM_CACHE_PATHS, WarmCacheStrategy, apply_build_cache_env, apply_build_cache_env_tokio,
    build_cache_env_overrides_with_env, warm_worktree_caches_with_limits,
};
use swarm_runner::core::providers::Billing;
use swarm_runner::core::types::{MemberName, RoleId};

#[cfg(unix)]
use swarm_runner::adapters::drivers::acp::AcpDriver;
#[cfg(unix)]
use swarm_runner::adapters::drivers::claude_cli::ClaudeCliDriver;
#[cfg(unix)]
use swarm_runner::adapters::drivers::{MultiDriverExecutor, TurnExecutor};
#[cfg(unix)]
use swarm_runner::adapters::git::{create_worktree, remove_worktree};
#[cfg(unix)]
use swarm_runner::adapters::verify_pack::{VerifyPackRunOptions, run_verification_pack};

#[cfg(target_os = "macos")]
use swarm_runner::adapters::git::is_working_tree_clean;

const PROBE_ENV_KEY: &str = "SWARM_T3_PROBE_ACTIVE";

/// Initializes a cross-platform git repo with deterministic LF line endings in `.git/config`
/// so linked worktrees on Windows never suffer CRLF diffs.
fn init_git_repo(dir: &Path) {
    fs::create_dir_all(dir).expect("mkdir repo");
    for args in [
        &["init", "-q"][..],
        &["config", "core.autocrlf", "false"][..],
        &["config", "core.eol", "lf"][..],
        &["config", "user.email", "t3@test.local"][..],
        &["config", "user.name", "T3 Test"][..],
    ] {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("spawn git");
        assert!(status.success(), "git {args:?} failed in {}", dir.display());
    }
}

fn git_commit_all(dir: &Path, message: &str) {
    for args in [&["add", "."][..], &["commit", "-q", "-m", message][..]] {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("spawn git");
        assert!(status.success(), "git {args:?} failed in {}", dir.display());
    }
}

fn canonical_tempdir() -> (TempDir, PathBuf) {
    let tmp = TempDir::new().expect("tempdir");
    let root = canonicalize(tmp.path()).unwrap_or_else(|_| tmp.path().to_path_buf());
    (tmp, root)
}

/// Creates a fake executable `sccache` shim inside `bin_dir` (cross-platform: `sccache` +
/// `sccache.exe` on Windows, chmod `0o755` on Unix).
fn create_fake_sccache_bin(bin_dir: &Path) -> PathBuf {
    fs::create_dir_all(bin_dir).expect("mkdir fake bin");
    let unix_bin = bin_dir.join("sccache");
    fs::write(&unix_bin, "#!/bin/sh\nexit 0\n").expect("write fake sccache");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&unix_bin, fs::Permissions::from_mode(0o755))
            .expect("chmod fake sccache");
    }
    #[cfg(windows)]
    {
        let exe_bin = bin_dir.join("sccache.exe");
        fs::write(&exe_bin, b"fake-sccache-exe").expect("write fake sccache.exe");
    }
    unix_bin
}

fn prepend_to_path(dir: &Path) -> std::ffi::OsString {
    let orig = std::env::var_os("PATH").unwrap_or_default();
    let entries = std::iter::once(dir.to_path_buf()).chain(std::env::split_paths(&orig));
    std::env::join_paths(entries).expect("join PATH")
}

/// Runs an `#[ignore]` child probe inside a clean re-exec of this test binary so ambient
/// `CARGO_TARGET_DIR`, `SWARM_CARGO_TARGET_DIR`, `RUSTC_WRAPPER`, `SWARM_SCCACHE`, and host
/// `sccache` cannot pollute or mask test results (with zero `unsafe` env mutation).
fn run_hermetic_probe(probe_name: &str, fake_bin: Option<&Path>, extra_env: &[(&str, &str)]) {
    let exe = std::env::current_exe().expect("current_exe");
    let mut cmd = Command::new(exe);
    cmd.args(["--exact", probe_name, "--ignored", "--nocapture"])
        .env(PROBE_ENV_KEY, "1")
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("SWARM_CARGO_TARGET_DIR")
        .env_remove("RUSTC_WRAPPER")
        .env_remove("SWARM_SCCACHE");
    if let Some(bin_dir) = fake_bin {
        cmd.env("PATH", prepend_to_path(bin_dir));
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn hermetic probe");
    assert!(
        out.status.success(),
        "hermetic probe `{probe_name}` failed (exit {:?}):\n--- stdout ---\n{}\n--- stderr ---\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

fn is_fake_sccache_path(actual: &str, expected_bin_dir: &Path) -> bool {
    let p = Path::new(actual);
    let stem_ok = p
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("sccache"));
    let parent_ok = p.parent().is_some_and(|parent| {
        let canon_parent = canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
        let canon_expected =
            canonicalize(expected_bin_dir).unwrap_or_else(|_| expected_bin_dir.to_path_buf());
        canon_parent == canon_expected
    });
    stem_ok && parent_ok
}

fn paths_match(actual: &str, expected: &Path) -> bool {
    let actual_p = Path::new(actual);
    if actual_p == expected {
        return true;
    }
    let norm = |p: &Path| {
        if let Ok(c) = canonicalize(p) {
            return c;
        }
        if let (Some(parent), Some(name)) = (p.parent(), p.file_name())
            && let Ok(cp) = canonicalize(parent)
        {
            return cp.join(name);
        }
        p.to_path_buf()
    };
    norm(actual_p) == norm(expected)
}

fn make_turn_request(cwd: &Path, run_dir: &Path, driver: &str, cmd: Vec<String>) -> TurnRequest {
    TurnRequest {
        member: MemberName::parse_worker("builder-t3").expect("valid member"),
        role: RoleId::Builder,
        driver: driver.to_owned(),
        model: String::new(),
        acp_command: cmd,
        billing: Some(Billing::ApiKey),
        cwd: cwd.to_path_buf(),
        run_dir: run_dir.to_path_buf(),
        system_prompt: String::new(),
        user_message: "probe cache env".to_owned(),
        attachments: Vec::new(),
        mcp_url: String::new(),
        mcp_token: String::new(),
        resume_session_id: None,
        fork_session: false,
        read_only: false,
        keep_warm: false,
        reasoning_effort: None,
        activity_tx: None,
    }
}

fn write_cache_toml(repo: &Path, cargo_target_dir: Option<&Path>, sccache: Option<bool>) {
    let mut lines = vec!["[cache]".to_owned()];
    if let Some(dir) = cargo_target_dir {
        let encoded = toml::Value::String(dir.to_string_lossy().into_owned()).to_string();
        lines.push(format!("cargo_target_dir = {encoded}"));
    }
    if let Some(flag) = sccache {
        lines.push(format!("sccache = {flag}"));
    }
    lines.push(String::new());
    fs::write(repo.join(".swarm.toml"), lines.join("\n")).expect("write .swarm.toml");
}

// ============================================================================
// INV-T3-1: Auto-enable `sccache` when installed on PATH + proptest precedence
// ============================================================================

#[test]
fn inv_t3_1_auto_enables_sccache_by_default_and_respects_explicit_opt_out() {
    let (_tmp, root) = canonical_tempdir();
    let fake_sccache = Path::new("/opt/fake/bin/sccache");

    // 1. Default config (`None` or `CacheConfig::default()`) with sccache on PATH -> auto-enabled.
    let from_none =
        build_cache_env_overrides_with_env(None, &root, None, None, None, None, Some(fake_sccache));
    assert_eq!(
        from_none,
        vec![("RUSTC_WRAPPER", fake_sccache.to_string_lossy().into_owned())],
        "sccache must auto-enable when installed on PATH and config is None"
    );

    let default_cfg = CacheConfig::default();
    let from_default = build_cache_env_overrides_with_env(
        Some(&default_cfg),
        &root,
        None,
        None,
        None,
        None,
        Some(fake_sccache),
    );
    assert_eq!(
        from_default,
        vec![("RUSTC_WRAPPER", fake_sccache.to_string_lossy().into_owned())],
        "sccache must auto-enable when installed on PATH and CacheConfig is default"
    );

    // 2. Repo with no `.swarm.toml` -> load_or_detect_project_config enables sccache when installed.
    let bare_repo = root.join("bare-repo");
    fs::create_dir_all(&bare_repo).expect("mkdir bare_repo");
    let bare_cfg = load_or_detect_project_config(&bare_repo).expect("load bare config");
    let bare_overrides = build_cache_env_overrides_with_env(
        Some(&bare_cfg.cache),
        &bare_repo,
        None,
        None,
        None,
        None,
        Some(fake_sccache),
    );
    assert_eq!(
        bare_overrides,
        vec![("RUSTC_WRAPPER", fake_sccache.to_string_lossy().into_owned())],
        "repo without .swarm.toml must auto-enable sccache when installed on PATH"
    );

    // 3. Repo with `.swarm.toml` setting `[cache]` cargo_target_dir but omitting `sccache` -> both set.
    let target_only_repo = root.join("target-only");
    fs::create_dir_all(&target_only_repo).expect("mkdir target_only");
    write_cache_toml(&target_only_repo, Some(Path::new(".shared-target")), None);
    let target_only_cfg = load_or_detect_project_config(&target_only_repo).expect("load config");
    let target_only_overrides = build_cache_env_overrides_with_env(
        Some(&target_only_cfg.cache),
        &target_only_repo,
        None,
        None,
        None,
        None,
        Some(fake_sccache),
    );
    assert_eq!(
        target_only_overrides,
        vec![
            (
                "CARGO_TARGET_DIR",
                target_only_repo
                    .join(".shared-target")
                    .to_string_lossy()
                    .into_owned()
            ),
            ("RUSTC_WRAPPER", fake_sccache.to_string_lossy().into_owned()),
        ],
        "omitting sccache in [cache] must still auto-enable sccache when installed"
    );

    // 4. Explicit opt-out via `sccache = false` in `.swarm.toml` disables RUSTC_WRAPPER.
    let opt_out_repo = root.join("opt-out");
    fs::create_dir_all(&opt_out_repo).expect("mkdir opt_out");
    write_cache_toml(
        &opt_out_repo,
        Some(Path::new(".shared-target")),
        Some(false),
    );
    let opt_out_cfg = load_or_detect_project_config(&opt_out_repo).expect("load opt-out");
    assert_eq!(opt_out_cfg.cache.sccache, Some(false));
    let opt_out_overrides = build_cache_env_overrides_with_env(
        Some(&opt_out_cfg.cache),
        &opt_out_repo,
        None,
        None,
        None,
        None,
        Some(fake_sccache),
    );
    assert_eq!(
        opt_out_overrides,
        vec![(
            "CARGO_TARGET_DIR",
            opt_out_repo
                .join(".shared-target")
                .to_string_lossy()
                .into_owned()
        )],
        "explicit `sccache = false` must suppress RUSTC_WRAPPER while keeping CARGO_TARGET_DIR"
    );

    // 5. Missing sccache binary on PATH never emits RUSTC_WRAPPER even when enabled.
    let no_bin = build_cache_env_overrides_with_env(
        Some(&CacheConfig {
            warm_worktrees: true,
            cargo_target_dir: None,
            sccache: Some(true),
        }),
        &root,
        None,
        None,
        None,
        Some("1"),
        None,
    );
    assert!(
        no_bin.is_empty(),
        "RUSTC_WRAPPER must never be set when sccache is not installed: {no_bin:?}"
    );
}

#[test]
fn inv_t3_1_proptest_build_cache_env_precedence() {
    let mut cfg = ProptestConfig::with_cases(128);
    cfg.rng_seed = RngSeed::Fixed(0x5433_0005);
    cfg.failure_persistence = None;

    let env_bool_strategy = prop_oneof![
        Just(None),
        Just(Some("true")),
        Just(Some("1")),
        Just(Some("yes")),
        Just(Some("on")),
        Just(Some("false")),
        Just(Some("0")),
        Just(Some("no")),
        Just(Some("off")),
        Just(Some("  ")),
        Just(Some("invalid")),
    ];

    let opt_str = prop_oneof![
        Just(None),
        Just(Some(String::new())),
        Just(Some("   ".to_owned())),
        "[a-z0-9_-]{1,12}".prop_map(Some),
    ];

    let cfg_target_strategy = prop_oneof![
        Just(None),
        "[a-z0-9_-]{1,12}".prop_map(Some),
        "[a-z0-9_-]{1,12}".prop_map(|s| {
            #[cfg(windows)]
            {
                Some(format!(r"C:\abs\{s}"))
            }
            #[cfg(not(windows))]
            {
                Some(format!("/abs/{s}"))
            }
        }),
    ];

    proptest!(cfg, |(
        existing_target in opt_str.clone(),
        swarm_target in opt_str.clone(),
        cfg_target in cfg_target_strategy,
        existing_wrapper in opt_str,
        swarm_sccache in env_bool_strategy,
        cfg_sccache in prop::option::of(any::<bool>()),
        has_sccache in any::<bool>(),
        use_none_cfg in any::<bool>(),
    )| {
        let repo_root = Path::new("/repo/root");
        let sccache_bin = Path::new("/opt/bin/sccache");
        let cache_cfg = CacheConfig {
            warm_worktrees: true,
            cargo_target_dir: cfg_target.as_ref().map(PathBuf::from),
            sccache: cfg_sccache,
        };
        let cfg_opt = if use_none_cfg { None } else { Some(&cache_cfg) };

        let got: BTreeMap<&str, String> = build_cache_env_overrides_with_env(
            cfg_opt,
            repo_root,
            existing_target.as_deref(),
            swarm_target.as_deref(),
            existing_wrapper.as_deref(),
            swarm_sccache,
            has_sccache.then_some(sccache_bin),
        )
        .into_iter()
        .collect();

        // Expected CARGO_TARGET_DIR precedence:
        // existing non-empty env -> do not override; else SWARM_CARGO_TARGET_DIR -> cfg.cargo_target_dir.
        let existing_target_present = existing_target.as_deref().is_some_and(|v| !v.trim().is_empty());
        let expected_target = if existing_target_present {
            None
        } else {
            swarm_target
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .or_else(|| cfg_opt.and_then(|c| c.cargo_target_dir.clone()))
                .map(|dir| {
                    let resolved = if dir.is_absolute() { dir } else { repo_root.join(dir) };
                    resolved.to_string_lossy().into_owned()
                })
        };
        prop_assert_eq!(got.get("CARGO_TARGET_DIR").cloned(), expected_target);

        // Expected RUSTC_WRAPPER precedence:
        // existing non-empty env -> do not override; else SWARM_SCCACHE -> cfg.sccache -> true (auto).
        let existing_wrapper_present = existing_wrapper.as_deref().is_some_and(|v| !v.trim().is_empty());
        let parsed_env = swarm_sccache.and_then(|raw| match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Some(true),
            "0" | "false" | "no" | "off" => Some(false),
            _ => None,
        });
        let sccache_enabled = parsed_env
            .or_else(|| cfg_opt.and_then(|c| c.sccache))
            .unwrap_or(true);
        let expected_wrapper = (!existing_wrapper_present && sccache_enabled && has_sccache)
            .then(|| sccache_bin.to_string_lossy().into_owned());
        prop_assert_eq!(got.get("RUSTC_WRAPPER").cloned(), expected_wrapper);
    });
}

#[test]
fn inv_t3_1_none_config_callers_resolve_repo_swarm_toml_and_respect_sccache_opt_out() {
    let (_tmp, root) = canonical_tempdir();
    let fake_bin = root.join("fake-bin");
    create_fake_sccache_bin(&fake_bin);
    let bin_str = fake_bin.to_string_lossy().into_owned();

    run_hermetic_probe(
        "probe_none_config_callers_resolve_project_cache",
        Some(&fake_bin),
        &[("SWARM_T3_FAKE_BIN", &bin_str)],
    );
}

#[test]
#[ignore = "hermetic child probe executed by inv_t3_1_none_config_callers_resolve_repo_swarm_toml_and_respect_sccache_opt_out"]
fn probe_none_config_callers_resolve_project_cache() {
    if std::env::var_os(PROBE_ENV_KEY).is_none() {
        return;
    }
    let fake_bin = PathBuf::from(std::env::var("SWARM_T3_FAKE_BIN").expect("SWARM_T3_FAKE_BIN"));
    let (_tmp, root) = canonical_tempdir();

    let collect_std_envs = |cmd: &Command| -> BTreeMap<String, Option<String>> {
        cmd.get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|val| val.to_string_lossy().into_owned()),
                )
            })
            .collect()
    };

    // Case 1: `.swarm.toml` sets `cargo_target_dir` and omits `sccache` -> both `apply_build_cache_env`
    // and `apply_build_cache_env_tokio` with `None` resolve `.swarm.toml` and auto-enable sccache.
    let repo_auto = root.join("repo-none-auto");
    fs::create_dir_all(&repo_auto).expect("mkdir repo_auto");
    write_cache_toml(&repo_auto, Some(Path::new(".none-caller-target")), None);

    let mut std_auto = Command::new("cargo");
    apply_build_cache_env(&mut std_auto, None, &repo_auto);
    let mut tokio_auto = tokio::process::Command::new("cargo");
    apply_build_cache_env_tokio(&mut tokio_auto, None, &repo_auto);

    for (label, envs) in [
        ("apply_build_cache_env(None)", collect_std_envs(&std_auto)),
        (
            "apply_build_cache_env_tokio(None)",
            collect_std_envs(tokio_auto.as_std()),
        ),
    ] {
        let target = envs
            .get("CARGO_TARGET_DIR")
            .and_then(Option::as_deref)
            .unwrap_or_else(|| {
                panic!("{label} must resolve CARGO_TARGET_DIR from repo .swarm.toml")
            });
        assert!(
            paths_match(target, &repo_auto.join(".none-caller-target")),
            "{label} expected CARGO_TARGET_DIR={}, got {target}",
            repo_auto.join(".none-caller-target").display()
        );
        let wrapper = envs
            .get("RUSTC_WRAPPER")
            .and_then(Option::as_deref)
            .unwrap_or_else(|| {
                panic!("{label} must auto-enable RUSTC_WRAPPER when sccache is on PATH")
            });
        assert!(
            is_fake_sccache_path(wrapper, &fake_bin),
            "{label} expected RUSTC_WRAPPER inside {}, got {wrapper}",
            fake_bin.display()
        );
    }

    // Case 2: `.swarm.toml` explicitly opts out (`sccache = false`) -> `None` callers (such as
    // `codex_cli.rs` and `pi_pool.rs`) MUST NOT leak `RUSTC_WRAPPER`, while keeping `CARGO_TARGET_DIR`.
    let repo_opt_out = root.join("repo-none-opt-out");
    fs::create_dir_all(&repo_opt_out).expect("mkdir repo_opt_out");
    write_cache_toml(
        &repo_opt_out,
        Some(Path::new(".none-opt-out-target")),
        Some(false),
    );

    let mut std_opt_out = Command::new("cargo");
    apply_build_cache_env(&mut std_opt_out, None, &repo_opt_out);
    let mut tokio_opt_out = tokio::process::Command::new("cargo");
    apply_build_cache_env_tokio(&mut tokio_opt_out, None, &repo_opt_out);

    for (label, envs) in [
        (
            "apply_build_cache_env(None, opt-out)",
            collect_std_envs(&std_opt_out),
        ),
        (
            "apply_build_cache_env_tokio(None, opt-out)",
            collect_std_envs(tokio_opt_out.as_std()),
        ),
    ] {
        let target = envs
            .get("CARGO_TARGET_DIR")
            .and_then(Option::as_deref)
            .unwrap_or_else(|| {
                panic!("{label} must resolve CARGO_TARGET_DIR from repo .swarm.toml")
            });
        assert!(
            paths_match(target, &repo_opt_out.join(".none-opt-out-target")),
            "{label} expected CARGO_TARGET_DIR={}, got {target}",
            repo_opt_out.join(".none-opt-out-target").display()
        );
        assert!(
            !envs.contains_key("RUSTC_WRAPPER"),
            "{label} must NOT set or remove RUSTC_WRAPPER when .swarm.toml sets sccache = false; got {envs:?}"
        );
    }

    // Case 3: Repo without `.swarm.toml` -> `None` callers still auto-enable sccache.
    let repo_bare = root.join("repo-none-bare");
    fs::create_dir_all(&repo_bare).expect("mkdir repo_bare");
    let mut tokio_bare = tokio::process::Command::new("cargo");
    apply_build_cache_env_tokio(&mut tokio_bare, None, &repo_bare);
    let bare_envs = collect_std_envs(tokio_bare.as_std());
    assert!(!bare_envs.contains_key("CARGO_TARGET_DIR"));
    let bare_wrapper = bare_envs
        .get("RUSTC_WRAPPER")
        .and_then(Option::as_deref)
        .expect("bare repo must auto-enable RUSTC_WRAPPER when sccache is on PATH");
    assert!(is_fake_sccache_path(bare_wrapper, &fake_bin));
}

// ============================================================================
// INV-T3-2: `claude_cli.rs` propagates `[cache]` env (cross-platform + Unix live)
// ============================================================================

#[test]
fn inv_t3_2_claude_cli_propagates_project_cache_config_and_respects_opt_out() {
    let (_tmp, root) = canonical_tempdir();
    let fake_bin = root.join("fake-bin");
    create_fake_sccache_bin(&fake_bin);
    let bin_str = fake_bin.to_string_lossy().into_owned();

    run_hermetic_probe(
        "probe_claude_prepare_command_cache_env",
        Some(&fake_bin),
        &[("SWARM_T3_FAKE_BIN", &bin_str)],
    );
    run_hermetic_probe(
        "probe_claude_prepare_command_preserves_caller_env",
        Some(&fake_bin),
        &[
            ("CARGO_TARGET_DIR", "/caller/explicit-target"),
            ("RUSTC_WRAPPER", "/caller/explicit-wrapper"),
        ],
    );
}

#[test]
#[ignore = "hermetic child probe executed by inv_t3_2"]
fn probe_claude_prepare_command_cache_env() {
    if std::env::var_os(PROBE_ENV_KEY).is_none() {
        return;
    }
    let fake_bin = PathBuf::from(std::env::var("SWARM_T3_FAKE_BIN").expect("SWARM_T3_FAKE_BIN"));
    let (_tmp, root) = canonical_tempdir();
    let repo = root.join("repo-claude");
    let run_dir = root.join("run");
    let hub_home = root.join("hub");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&run_dir).expect("mkdir run_dir");

    // Case 1: `[cache]` with relative cargo_target_dir and default auto-sccache.
    write_cache_toml(&repo, Some(Path::new(".claude-target")), None);
    let req = make_turn_request(&repo, &run_dir, "claude", Vec::new());
    let prepared = prepare_claude_command(&req, &run_dir.join("mcp.json"), &hub_home, true)
        .expect("prepare_claude_command");
    let envs: BTreeMap<String, Option<String>> = prepared
        .command
        .as_std()
        .get_envs()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.map(|val| val.to_string_lossy().into_owned()),
            )
        })
        .collect();

    let got_target = envs
        .get("CARGO_TARGET_DIR")
        .and_then(Option::as_deref)
        .expect("prepare_claude_command must set CARGO_TARGET_DIR from .swarm.toml [cache]");
    assert!(
        paths_match(got_target, &repo.join(".claude-target")),
        "expected CARGO_TARGET_DIR={}, got {got_target}",
        repo.join(".claude-target").display()
    );

    let got_wrapper = envs
        .get("RUSTC_WRAPPER")
        .and_then(Option::as_deref)
        .expect("prepare_claude_command must auto-enable RUSTC_WRAPPER when sccache is on PATH");
    assert!(
        is_fake_sccache_path(got_wrapper, &fake_bin),
        "expected RUSTC_WRAPPER inside {}, got {got_wrapper}",
        fake_bin.display()
    );

    // Case 2: Explicit `sccache = false` in `.swarm.toml` disables RUSTC_WRAPPER while keeping CARGO_TARGET_DIR.
    write_cache_toml(&repo, Some(Path::new(".claude-target")), Some(false));
    let prepared_opt_out = prepare_claude_command(&req, &run_dir.join("mcp.json"), &hub_home, true)
        .expect("prepare_claude_command opt-out");
    let opt_out_envs: BTreeMap<String, Option<String>> = prepared_opt_out
        .command
        .as_std()
        .get_envs()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.map(|val| val.to_string_lossy().into_owned()),
            )
        })
        .collect();
    let got_target_opt_out = opt_out_envs
        .get("CARGO_TARGET_DIR")
        .and_then(Option::as_deref)
        .expect("CARGO_TARGET_DIR must still be set when sccache = false");
    assert!(paths_match(
        got_target_opt_out,
        &repo.join(".claude-target")
    ));
    assert!(
        !opt_out_envs.contains_key("RUSTC_WRAPPER"),
        "RUSTC_WRAPPER must NOT be set or removed when .swarm.toml sets sccache = false; got {:?}",
        opt_out_envs.get("RUSTC_WRAPPER")
    );
}

#[test]
#[ignore = "hermetic child probe executed by inv_t3_2"]
fn probe_claude_prepare_command_preserves_caller_env() {
    if std::env::var_os(PROBE_ENV_KEY).is_none() {
        return;
    }
    let (_tmp, root) = canonical_tempdir();
    let repo = root.join("repo-claude-caller");
    let run_dir = root.join("run");
    let hub_home = root.join("hub");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&run_dir).expect("mkdir run_dir");

    write_cache_toml(&repo, Some(Path::new(".should-not-override")), Some(true));
    let req = make_turn_request(&repo, &run_dir, "claude", Vec::new());
    let prepared = prepare_claude_command(&req, &run_dir.join("mcp.json"), &hub_home, true)
        .expect("prepare_claude_command");
    let overrides: BTreeMap<String, Option<String>> = prepared
        .command
        .as_std()
        .get_envs()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.map(|val| val.to_string_lossy().into_owned()),
            )
        })
        .collect();
    assert!(
        !overrides.contains_key("CARGO_TARGET_DIR"),
        "explicit caller CARGO_TARGET_DIR must not be overwritten or removed: {overrides:?}"
    );
    assert!(
        !overrides.contains_key("RUSTC_WRAPPER"),
        "explicit caller RUSTC_WRAPPER must not be overwritten or removed: {overrides:?}"
    );
}

#[cfg(unix)]
#[test]
fn inv_t3_2_claude_cli_live_subprocess_observes_cache_env() {
    let (_tmp, root) = canonical_tempdir();
    let fake_bin = root.join("fake-bin");
    create_fake_sccache_bin(&fake_bin);
    let bin_str = fake_bin.to_string_lossy().into_owned();

    run_hermetic_probe(
        "probe_claude_live_subprocess_cache_env",
        Some(&fake_bin),
        &[("SWARM_T3_FAKE_BIN", &bin_str)],
    );
}

#[cfg(unix)]
#[test]
#[ignore = "hermetic child probe executed by inv_t3_2_claude_cli_live_subprocess_observes_cache_env"]
fn probe_claude_live_subprocess_cache_env() {
    if std::env::var_os(PROBE_ENV_KEY).is_none() {
        return;
    }
    let fake_bin = PathBuf::from(std::env::var("SWARM_T3_FAKE_BIN").expect("SWARM_T3_FAKE_BIN"));
    let (_tmp, root) = canonical_tempdir();
    let repo = root.join("repo-claude-live");
    let run_dir = root.join("run");
    let hub_home = root.join("hub");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&run_dir).expect("mkdir run_dir");

    let claude_script = r#"printf '{"type":"result","session_id":"c1","result":"%s|%s"}\n' "${CARGO_TARGET_DIR:-MISSING}" "${RUSTC_WRAPPER:-MISSING}""#;
    let driver = ClaudeCliDriver::with_hub_home(hub_home);
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");

    // 1. Auto-sccache + relative cargo_target_dir
    write_cache_toml(&repo, Some(Path::new(".live-claude-target")), None);
    let req = make_turn_request(
        &repo,
        &run_dir,
        "claude",
        vec!["sh".to_owned(), "-c".to_owned(), claude_script.to_owned()],
    );
    let out = rt
        .block_on(driver.run_turn(req.clone()))
        .expect("claude turn");
    let (got_target, got_wrapper) = out
        .final_text
        .split_once('|')
        .expect("target|wrapper output");
    assert!(
        paths_match(got_target, &repo.join(".live-claude-target")),
        "live claude subprocess expected CARGO_TARGET_DIR={}, got {got_target}",
        repo.join(".live-claude-target").display()
    );
    assert!(
        is_fake_sccache_path(got_wrapper, &fake_bin),
        "live claude subprocess expected RUSTC_WRAPPER inside {}, got {got_wrapper}",
        fake_bin.display()
    );

    // 2. Explicit `sccache = false` opt-out
    write_cache_toml(&repo, Some(Path::new(".live-claude-target")), Some(false));
    let out_opt = rt
        .block_on(driver.run_turn(req))
        .expect("claude opt-out turn");
    let (got_target2, got_wrapper2) = out_opt
        .final_text
        .split_once('|')
        .expect("target|wrapper output");
    assert!(paths_match(got_target2, &repo.join(".live-claude-target")));
    assert_eq!(
        got_wrapper2, "MISSING",
        "live claude subprocess must omit RUSTC_WRAPPER when sccache = false"
    );
}

// ============================================================================
// INV-T3-3: `acp.rs` propagates `[cache]` env into live ACP subprocesses
// ============================================================================

#[cfg(unix)]
const ACP_ENV_PROBE_SCRIPT: &str = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"authMethods":[]}}\n' ;;
    *'"method":"session/new"'*) printf '{"jsonrpc":"2.0","id":3,"result":{"sessionId":"s1"}}\n' ;;
    *'"method":"session/prompt"'*)
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"%s|%s"}}}}\n' "${CARGO_TARGET_DIR:-MISSING}" "${RUSTC_WRAPPER:-MISSING}"
      printf '{"jsonrpc":"2.0","id":5,"result":{"stopReason":"end_turn"}}\n'
      exit 0
      ;;
  esac
done
"#;

#[cfg(unix)]
#[test]
fn inv_t3_3_acp_propagates_project_cache_config_to_live_subprocesses() {
    let (_tmp, root) = canonical_tempdir();
    let fake_bin = root.join("fake-bin");
    create_fake_sccache_bin(&fake_bin);
    let bin_str = fake_bin.to_string_lossy().into_owned();

    run_hermetic_probe(
        "probe_acp_live_subprocess_cache_env",
        Some(&fake_bin),
        &[("SWARM_T3_FAKE_BIN", &bin_str)],
    );
    run_hermetic_probe(
        "probe_acp_preserves_caller_env",
        Some(&fake_bin),
        &[
            ("CARGO_TARGET_DIR", "/caller/acp-target"),
            ("RUSTC_WRAPPER", "/caller/acp-wrapper"),
        ],
    );
}

#[cfg(unix)]
#[test]
#[ignore = "hermetic child probe executed by inv_t3_3"]
fn probe_acp_live_subprocess_cache_env() {
    if std::env::var_os(PROBE_ENV_KEY).is_none() {
        return;
    }
    let fake_bin = PathBuf::from(std::env::var("SWARM_T3_FAKE_BIN").expect("SWARM_T3_FAKE_BIN"));
    let (_tmp, root) = canonical_tempdir();
    let repo = root.join("repo-acp");
    let run_dir = root.join("run");
    let hub_home = root.join("hub");
    init_git_repo(&repo);
    fs::create_dir_all(&run_dir).expect("mkdir run_dir");

    let acp_cmd = vec![
        "sh".to_owned(),
        "-c".to_owned(),
        ACP_ENV_PROBE_SCRIPT.to_owned(),
    ];
    let driver = AcpDriver::with_hub_home(hub_home.clone());
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");

    // 1. Direct repo checkout with relative cargo_target_dir + auto-sccache.
    write_cache_toml(&repo, Some(Path::new(".acp-target")), None);
    let out = rt
        .block_on(driver.run_turn(make_turn_request(&repo, &run_dir, "acp", acp_cmd.clone())))
        .expect("acp turn");
    let (got_target, got_wrapper) = out
        .final_text
        .split_once('|')
        .expect("target|wrapper output");
    assert!(
        paths_match(got_target, &repo.join(".acp-target")),
        "ACP subprocess expected CARGO_TARGET_DIR={}, got {got_target}",
        repo.join(".acp-target").display()
    );
    assert!(
        is_fake_sccache_path(got_wrapper, &fake_bin),
        "ACP subprocess expected RUSTC_WRAPPER inside {}, got {got_wrapper}",
        fake_bin.display()
    );

    // 2. Explicit `sccache = false` opt-out in `.swarm.toml`.
    write_cache_toml(&repo, Some(Path::new(".acp-target")), Some(false));
    let out_opt = rt
        .block_on(driver.run_turn(make_turn_request(&repo, &run_dir, "acp", acp_cmd.clone())))
        .expect("acp opt-out turn");
    let (got_target2, got_wrapper2) = out_opt
        .final_text
        .split_once('|')
        .expect("target|wrapper output");
    assert!(paths_match(got_target2, &repo.join(".acp-target")));
    assert_eq!(
        got_wrapper2, "MISSING",
        "ACP subprocess must omit RUSTC_WRAPPER when .swarm.toml sets sccache = false"
    );

    // 3. Linked git worktree with committed `.swarm.toml` routed via MultiDriverExecutor.
    let shared_target = root.join("shared-wt-target");
    write_cache_toml(&repo, Some(&shared_target), None);
    git_commit_all(&repo, "add swarm cache config");
    let wt = root.join("wt-acp-worker");
    create_worktree(&repo, &wt, "swarm/t3-acp-wt").expect("create_worktree");

    let executor = MultiDriverExecutor::with_hub_home(hub_home);
    let wt_out = rt
        .block_on(executor.execute_turn(make_turn_request(&wt, &run_dir, "acp", acp_cmd)))
        .expect("worktree acp turn");
    let (wt_target, wt_wrapper) = wt_out
        .final_text
        .split_once('|')
        .expect("target|wrapper output");
    assert!(
        paths_match(wt_target, &shared_target),
        "worktree ACP subprocess expected CARGO_TARGET_DIR={}, got {wt_target}",
        shared_target.display()
    );
    assert!(
        is_fake_sccache_path(wt_wrapper, &fake_bin),
        "worktree ACP subprocess expected RUSTC_WRAPPER inside {}, got {wt_wrapper}",
        fake_bin.display()
    );
    remove_worktree(&repo, &wt).expect("remove_worktree");
}

#[cfg(unix)]
#[test]
#[ignore = "hermetic child probe executed by inv_t3_3"]
fn probe_acp_preserves_caller_env() {
    if std::env::var_os(PROBE_ENV_KEY).is_none() {
        return;
    }
    let (_tmp, root) = canonical_tempdir();
    let repo = root.join("repo-acp-caller");
    let run_dir = root.join("run");
    let hub_home = root.join("hub");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&run_dir).expect("mkdir run_dir");
    write_cache_toml(&repo, Some(Path::new(".ignored-target")), Some(true));

    let driver = AcpDriver::with_hub_home(hub_home);
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let out = rt
        .block_on(driver.run_turn(make_turn_request(
            &repo,
            &run_dir,
            "acp",
            vec![
                "sh".to_owned(),
                "-c".to_owned(),
                ACP_ENV_PROBE_SCRIPT.to_owned(),
            ],
        )))
        .expect("acp caller env turn");
    assert_eq!(out.final_text, "/caller/acp-target|/caller/acp-wrapper");
}

// ============================================================================
// INV-T3-4: `verify_pack.rs` propagates `[cache]` env to all `ctl` subprocesses
// ============================================================================

#[cfg(unix)]
#[test]
fn inv_t3_4_verify_pack_propagates_project_cache_config_to_all_ctl_steps() {
    let (_tmp, root) = canonical_tempdir();
    let fake_bin = root.join("fake-bin");
    create_fake_sccache_bin(&fake_bin);
    let bin_str = fake_bin.to_string_lossy().into_owned();

    run_hermetic_probe(
        "probe_verify_pack_cache_env",
        Some(&fake_bin),
        &[("SWARM_T3_FAKE_BIN", &bin_str)],
    );
    run_hermetic_probe(
        "probe_verify_pack_preserves_caller_env",
        Some(&fake_bin),
        &[
            ("CARGO_TARGET_DIR", "/caller/vpack-target"),
            ("RUSTC_WRAPPER", "/caller/vpack-wrapper"),
        ],
    );
}

#[cfg(unix)]
fn install_env_logging_pack(repo: &Path, pack_name: &str, log_path: &Path) {
    use std::os::unix::fs::PermissionsExt;

    let pack_dir = repo.join(".swarm/verify").join(pack_name);
    fs::create_dir_all(&pack_dir).expect("mkdir pack");
    let ctl = pack_dir.join("ctl");
    let script = format!(
        "#!/bin/sh\n\
         printf '%s|%s|%s\\n' \"$1\" \"${{CARGO_TARGET_DIR:-MISSING}}\" \"${{RUSTC_WRAPPER:-MISSING}}\" >> \"{}\"\n\
         case \"$1\" in\n\
           help) echo \"up seed doctor verify down\" ;;\n\
           verify) echo '{{\"features\":[{{\"id\":\"cache-env\",\"passed\":true}}]}}' > \"$6/summary.json\" ;;\n\
           down) echo '{{\"lingeringProcesses\":0}}' ;;\n\
         esac\n",
        log_path.display()
    );
    fs::write(&ctl, script).expect("write ctl");
    fs::set_permissions(&ctl, fs::Permissions::from_mode(0o755)).expect("chmod ctl");
}

#[cfg(unix)]
#[test]
#[ignore = "hermetic child probe executed by inv_t3_4"]
fn probe_verify_pack_cache_env() {
    if std::env::var_os(PROBE_ENV_KEY).is_none() {
        return;
    }
    let fake_bin = PathBuf::from(std::env::var("SWARM_T3_FAKE_BIN").expect("SWARM_T3_FAKE_BIN"));
    let (_tmp, root) = canonical_tempdir();
    let repo = root.join("repo-vpack");
    let run_dir = root.join("run");
    let log_enabled = root.join("vpack-enabled.log");
    let log_opt_out = root.join("vpack-opt-out.log");
    fs::create_dir_all(&repo).expect("mkdir repo");

    // 1. `[cache]` with relative cargo_target_dir + auto-sccache
    write_cache_toml(&repo, Some(Path::new(".vpack-target")), None);
    install_env_logging_pack(&repo, "cache-probe", &log_enabled);
    let res = run_verification_pack(VerifyPackRunOptions {
        repo_root: repo.clone(),
        run_dir: run_dir.clone(),
        pack_name: "cache-probe".to_owned(),
        target: "all".to_owned(),
        seed: Some(true),
        runner: Some("qa".to_owned()),
    })
    .expect("run_verification_pack");
    assert!(res.passed, "expected verify pack pass, got {res:?}");

    let lines = fs::read_to_string(&log_enabled).expect("read enabled log");
    let mut seen_steps = Vec::new();
    for line in lines.lines().filter(|l| !l.trim().is_empty()) {
        let mut parts = line.splitn(3, '|');
        let step = parts.next().expect("step");
        let target = parts.next().expect("target");
        let wrapper = parts.next().expect("wrapper");
        seen_steps.push(step.to_owned());
        assert!(
            paths_match(target, &repo.join(".vpack-target")),
            "verify_pack step `{step}` expected CARGO_TARGET_DIR={}, got {target}",
            repo.join(".vpack-target").display()
        );
        assert!(
            is_fake_sccache_path(wrapper, &fake_bin),
            "verify_pack step `{step}` expected RUSTC_WRAPPER inside {}, got {wrapper}",
            fake_bin.display()
        );
    }
    assert_eq!(
        seen_steps,
        vec!["up", "seed", "doctor", "verify", "down"],
        "every verify_pack lifecycle step must run and observe [cache] env"
    );

    // 2. Explicit `sccache = false` opt-out in `.swarm.toml`
    write_cache_toml(&repo, Some(Path::new(".vpack-target")), Some(false));
    install_env_logging_pack(&repo, "cache-probe", &log_opt_out);
    let res_opt = run_verification_pack(VerifyPackRunOptions {
        repo_root: repo.clone(),
        run_dir,
        pack_name: "cache-probe".to_owned(),
        target: "all".to_owned(),
        seed: Some(false),
        runner: Some("qa".to_owned()),
    })
    .expect("run_verification_pack opt-out");
    assert!(res_opt.passed, "expected verify pack pass, got {res_opt:?}");

    let opt_lines = fs::read_to_string(&log_opt_out).expect("read opt-out log");
    let mut opt_steps = Vec::new();
    for line in opt_lines.lines().filter(|l| !l.trim().is_empty()) {
        let mut parts = line.splitn(3, '|');
        let step = parts.next().expect("step");
        let target = parts.next().expect("target");
        let wrapper = parts.next().expect("wrapper");
        opt_steps.push(step.to_owned());
        assert!(
            paths_match(target, &repo.join(".vpack-target")),
            "verify_pack opt-out step `{step}` lost CARGO_TARGET_DIR: got {target}"
        );
        assert_eq!(
            wrapper, "MISSING",
            "verify_pack step `{step}` must omit RUSTC_WRAPPER when sccache = false"
        );
    }
    assert_eq!(opt_steps, vec!["up", "doctor", "verify", "down"]);
}

#[cfg(unix)]
#[test]
#[ignore = "hermetic child probe executed by inv_t3_4"]
fn probe_verify_pack_preserves_caller_env() {
    if std::env::var_os(PROBE_ENV_KEY).is_none() {
        return;
    }
    let (_tmp, root) = canonical_tempdir();
    let repo = root.join("repo-vpack-caller");
    let run_dir = root.join("run");
    let log_path = root.join("vpack-caller.log");
    fs::create_dir_all(&repo).expect("mkdir repo");
    write_cache_toml(&repo, Some(Path::new(".ignored-vpack-target")), Some(true));
    install_env_logging_pack(&repo, "cache-probe", &log_path);

    let res = run_verification_pack(VerifyPackRunOptions {
        repo_root: repo,
        run_dir,
        pack_name: "cache-probe".to_owned(),
        target: "all".to_owned(),
        seed: Some(false),
        runner: Some("qa".to_owned()),
    })
    .expect("run_verification_pack caller env");
    assert!(res.passed);
    let lines = fs::read_to_string(&log_path).expect("read caller log");
    for line in lines.lines().filter(|l| !l.trim().is_empty()) {
        let mut parts = line.splitn(3, '|');
        let step = parts.next().expect("step");
        let target = parts.next().expect("target");
        let wrapper = parts.next().expect("wrapper");
        assert_eq!(target, "/caller/vpack-target", "step `{step}`");
        assert_eq!(wrapper, "/caller/vpack-wrapper", "step `{step}`");
    }
}

// ============================================================================
// INV-T3-5: SwiftPM `.build` and `ios/.build` in `WARM_CACHE_PATHS` + guards
// ============================================================================

#[test]
fn inv_t3_5_swift_build_paths_are_in_warm_cache_paths_and_respect_guards() {
    // 1. WARM_CACHE_PATHS must include `.build` and `ios/.build` plus all existing paths.
    for required in [
        "target",
        "node_modules",
        ".next/cache",
        ".turbo",
        ".venv",
        ".build",
        "ios/.build",
    ] {
        assert!(
            WARM_CACHE_PATHS.contains(&required),
            "WARM_CACHE_PATHS must contain `{required}`; got {WARM_CACHE_PATHS:?}"
        );
    }

    let (_tmp, root) = canonical_tempdir();
    let repo = root.join("swift-repo");
    init_git_repo(&repo);
    fs::write(
        repo.join(".gitignore"),
        "target/\nnode_modules/\n.build/\nios/.build/\n",
    )
    .expect("gitignore");
    fs::write(repo.join("Package.swift"), "// swift-tools-version: 5.9\n").expect("Package.swift");
    fs::create_dir_all(repo.join("ios")).expect("mkdir ios");
    fs::write(
        repo.join("ios/Package.swift"),
        "// swift-tools-version: 5.9\n",
    )
    .expect("ios Package.swift");
    git_commit_all(&repo, "init swift repo");

    // Populate git-ignored `.build`, `ios/.build`, and `node_modules` in root repo.
    fs::create_dir_all(repo.join(".build/arm64-apple-macosx/debug")).expect("mkdir .build");
    fs::write(
        repo.join(".build/arm64-apple-macosx/debug/App.swiftmodule"),
        vec![b'A'; 256],
    )
    .expect("write .build artifact");
    fs::create_dir_all(repo.join("ios/.build/arm64-apple-macosx/debug")).expect("mkdir ios/.build");
    fs::write(
        repo.join("ios/.build/arm64-apple-macosx/debug/IosApp.swiftmodule"),
        vec![b'B'; 256],
    )
    .expect("write ios/.build artifact");
    fs::create_dir_all(repo.join("node_modules/pkg")).expect("mkdir node_modules");
    fs::write(repo.join("node_modules/pkg/index.js"), "ok").expect("write pkg");

    let strategy_of = |outcomes: &[swarm_runner::adapters::worktree_cache::WarmCacheOutcome],
                       rel: &str| {
        outcomes.iter().find(|o| o.rel_path == rel).map_or_else(
            || panic!("missing WarmCacheOutcome for `{rel}`"),
            |o| o.strategy,
        )
    };

    // 2. Non-APFS mode must NEVER symlink `.build` or `ios/.build` (mutable build dirs).
    let wt_no_apfs = root.join("wt-no-apfs");
    fs::create_dir_all(&wt_no_apfs).expect("mkdir wt-no-apfs");
    let no_apfs = warm_worktree_caches_with_limits(&repo, &wt_no_apfs, false, Some(1024 * 1024));
    assert_eq!(strategy_of(&no_apfs, ".build"), WarmCacheStrategy::Skipped);
    assert_eq!(
        strategy_of(&no_apfs, "ios/.build"),
        WarmCacheStrategy::Skipped
    );
    assert!(!wt_no_apfs.join(".build").exists());
    assert!(!wt_no_apfs.join("ios/.build").exists());

    // 3. Oversized `.build` / `ios/.build` must respect `max_target_bytes` size-cap guard.
    let wt_capped = root.join("wt-capped");
    fs::create_dir_all(&wt_capped).expect("mkdir wt-capped");
    let capped = warm_worktree_caches_with_limits(&repo, &wt_capped, true, Some(64));
    assert_eq!(
        strategy_of(&capped, ".build"),
        WarmCacheStrategy::Skipped,
        "oversized `.build` (> 64 B) must be skipped by warm-size cap"
    );
    assert_eq!(
        strategy_of(&capped, "ios/.build"),
        WarmCacheStrategy::Skipped,
        "oversized `ios/.build` (> 64 B) must be skipped by warm-size cap"
    );
    assert!(!wt_capped.join(".build").exists());
    assert!(!wt_capped.join("ios/.build").exists());

    // 4. Unignored `.build` / `ios/.build` must NEVER be warmed.
    let unignored_repo = root.join("unignored-swift-repo");
    init_git_repo(&unignored_repo);
    fs::write(unignored_repo.join("README.md"), "# unignored\n").expect("readme");
    git_commit_all(&unignored_repo, "init unignored");
    fs::create_dir_all(unignored_repo.join(".build")).expect("mkdir unignored .build");
    fs::write(unignored_repo.join(".build/a.bin"), b"hi").expect("write a.bin");
    fs::create_dir_all(unignored_repo.join("ios/.build")).expect("mkdir unignored ios/.build");
    fs::write(unignored_repo.join("ios/.build/b.bin"), b"hi").expect("write b.bin");
    let wt_unignored = root.join("wt-unignored");
    fs::create_dir_all(&wt_unignored).expect("mkdir wt-unignored");
    let unignored_out =
        warm_worktree_caches_with_limits(&unignored_repo, &wt_unignored, true, Some(1024 * 1024));
    assert_eq!(
        strategy_of(&unignored_out, ".build"),
        WarmCacheStrategy::Skipped
    );
    assert_eq!(
        strategy_of(&unignored_out, "ios/.build"),
        WarmCacheStrategy::Skipped
    );
    assert!(!wt_unignored.join(".build").exists());
    assert!(!wt_unignored.join("ios/.build").exists());

    // 5. On macOS APFS: within size cap, `.build` and `ios/.build` CoW-clone cleanly with full
    //    write isolation from root repo, while oversized `.build` stays skipped and `node_modules` warms.
    #[cfg(target_os = "macos")]
    {
        assert_eq!(
            strategy_of(&capped, "node_modules"),
            WarmCacheStrategy::ApfsClone,
            "size-capped Swift/Cargo caches must not block node_modules warming"
        );

        let wt_warm = root.join("wt-warm");
        create_worktree(&repo, &wt_warm, "swarm/t3-swift-warm").expect("create_worktree");
        assert!(
            wt_warm
                .join(".build/arm64-apple-macosx/debug/App.swiftmodule")
                .is_file(),
            "create_worktree must warm git-ignored `.build`"
        );
        assert!(
            wt_warm
                .join("ios/.build/arm64-apple-macosx/debug/IosApp.swiftmodule")
                .is_file(),
            "create_worktree must warm git-ignored `ios/.build`"
        );

        // Mutating worktree Swift build caches must NEVER mutate root repo caches.
        fs::write(
            wt_warm.join(".build/arm64-apple-macosx/debug/App.swiftmodule"),
            b"worker-mutated-root-build",
        )
        .expect("mutate wt .build");
        fs::write(
            wt_warm.join("ios/.build/arm64-apple-macosx/debug/IosApp.swiftmodule"),
            b"worker-mutated-ios-build",
        )
        .expect("mutate wt ios/.build");

        assert_eq!(
            fs::read(repo.join(".build/arm64-apple-macosx/debug/App.swiftmodule"))
                .expect("read root .build"),
            vec![b'A'; 256],
            "worktree `.build` write must not leak into root repo"
        );
        assert_eq!(
            fs::read(repo.join("ios/.build/arm64-apple-macosx/debug/IosApp.swiftmodule"))
                .expect("read root ios/.build"),
            vec![b'B'; 256],
            "worktree `ios/.build` write must not leak into root repo"
        );
        assert!(is_working_tree_clean(&wt_warm).expect("clean wt"));
        remove_worktree(&repo, &wt_warm).expect("remove_worktree");
    }
}

// ============================================================================
// INV-T3-6: `packs/roles/reviewer.md` & Tier-3 persona rules
// ============================================================================

fn contains_any_ci(haystack_lower: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack_lower.contains(n))
}

#[test]
fn inv_t3_6_reviewer_role_forbids_tmp_cold_clones_and_unrequested_mutation_testing() {
    let (_tmp, root) = canonical_tempdir();
    let empty_target = root.join("empty-target");
    fs::create_dir_all(&empty_target).expect("mkdir empty_target");
    let nonexistent_packs = root.join("no-packs");

    let embedded =
        PacksLoader::new(nonexistent_packs).load_role_persona(&empty_target, RoleId::Reviewer);
    let disk_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("packs/roles/reviewer.md");
    let on_disk = fs::read_to_string(&disk_path).expect("read packs/roles/reviewer.md");
    assert_eq!(
        embedded, on_disk,
        "Tier-3 embedded reviewer persona must match packs/roles/reviewer.md"
    );

    // Existing structural sections must remain intact.
    for heading in [
        "## Reviewing and challenging specs",
        "## Reviewing builder diffs",
        "## Whole-run seam & blast-radius audit",
        "## Findings",
        "## Signing off",
    ] {
        assert!(
            embedded.contains(heading),
            "packs/roles/reviewer.md must retain `{heading}`"
        );
    }

    let lines_lower: Vec<String> = embedded.lines().map(str::to_ascii_lowercase).collect();

    // 1. A single line must explicitly forbid cold `/tmp` git clones.
    assert!(
        lines_lower.iter().any(|line| {
            line.contains("/tmp")
                && line.contains("clone")
                && contains_any_ci(line, &["never", "do not", "don't", "forbid"])
        }),
        "packs/roles/reviewer.md must have a line explicitly forbidding cold `/tmp` git clones (`/tmp` + `clone` + never/do not/don't/forbid)"
    );

    // 2. A single line must clarify skipping unrequested mutation testing when `mutation_testing = false`.
    assert!(
        lines_lower.iter().any(|line| {
            line.contains("mutation_testing")
                && line.contains("false")
                && contains_any_ci(line, &["skip", "do not", "don't"])
        }),
        "packs/roles/reviewer.md must have a line clarifying skipping mutation testing when `mutation_testing = false` (`mutation_testing` + `false` + skip/do not/don't)"
    );
}
