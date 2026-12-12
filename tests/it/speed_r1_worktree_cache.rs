#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration tests use expect/unwrap for explicit failure diagnostics"
)]

use std::fs;
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

use swarm_runner::adapters::config::{CacheConfig, load_or_detect_project_config};
use swarm_runner::adapters::git::{create_worktree, is_working_tree_clean, remove_worktree};
use swarm_runner::adapters::worktree_cache::{
    WarmCacheStrategy, build_cache_env_overrides_with_env, warm_worktree_caches_with_limits,
    warm_worktree_caches_with_mode,
};

fn init_repo_with_caches(dir: &Path) {
    fs::create_dir_all(dir).expect("mkdir repo");
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "r1@test.local"][..],
        &["config", "user.name", "R1 Test"][..],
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

    fs::write(
        dir.join(".gitignore"),
        "target/\nnode_modules/\n.next/\n.turbo/\n.venv/\n",
    )
    .expect("gitignore");
    fs::write(dir.join("package-lock.json"), "{\"lockfileVersion\":3}\n").expect("pkg lock");
    fs::write(dir.join("uv.lock"), "version = 1\n").expect("uv lock");
    fs::write(dir.join("README.md"), "# r1\n").expect("readme");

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
            .args(["commit", "-q", "-m", "init"])
            .current_dir(dir)
            .status()
            .expect("git commit")
            .success()
    );

    // Populate ignored build cache directories in root repo.
    fs::create_dir_all(dir.join("target/debug")).expect("target");
    fs::write(dir.join("target/debug/stamp.txt"), "root-build-artifact").expect("target stamp");
    fs::create_dir_all(dir.join("node_modules/pkg")).expect("node_modules");
    fs::write(dir.join("node_modules/pkg/index.js"), "module.exports = 1;").expect("pkg js");
    fs::create_dir_all(dir.join(".next/cache")).expect(".next/cache");
    fs::write(dir.join(".next/cache/chunk.bin"), "next-cache").expect("next chunk");
    fs::create_dir_all(dir.join(".turbo")).expect(".turbo");
    fs::write(dir.join(".turbo/state.json"), "{}").expect("turbo");
    fs::create_dir_all(dir.join(".venv/bin")).expect(".venv");
    fs::write(dir.join(".venv/bin/python"), "#!/bin/sh\n").expect("venv py");
}

#[test]
fn create_worktree_warms_caches_and_isolates_writes_on_macos_apfs() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    let wt = tmp.path().join("wt-worker-1");
    init_repo_with_caches(&repo);

    create_worktree(&repo, &wt, "swarm/worker-1").expect("create_worktree");

    // All 5 caches are present in the worktree (on macOS APFS via cp -cR).
    assert!(wt.join("target/debug/stamp.txt").is_file());
    assert!(wt.join("node_modules/pkg/index.js").is_file());
    assert!(wt.join(".next/cache/chunk.bin").is_file());
    assert!(wt.join(".turbo/state.json").is_file());
    assert!(wt.join(".venv/bin/python").is_file());

    // Mutating worktree target/ must NEVER mutate root repo target/ (zero contention).
    fs::write(wt.join("target/debug/stamp.txt"), "worker-1-build").expect("mutate wt target");
    assert_eq!(
        fs::read_to_string(repo.join("target/debug/stamp.txt")).expect("read root target"),
        "root-build-artifact"
    );

    // Git working tree remains clean because all warmed dirs are git-ignored.
    assert!(is_working_tree_clean(&wt).expect("clean wt"));

    remove_worktree(&repo, &wt).expect("remove_worktree");
    assert!(!wt.exists());
    assert!(repo.join("target/debug/stamp.txt").is_file());
    assert!(repo.join("node_modules/pkg/index.js").is_file());
}

#[test]
fn non_apfs_fallback_symlinks_only_matching_lockfile_deps_and_preserves_root_on_cleanup() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    let wt = tmp.path().join("wt-fallback");
    init_repo_with_caches(&repo);

    // Create bare git worktree with warming disabled via config.
    fs::write(
        repo.join(".swarm.toml"),
        "[cache]\nwarm_worktrees = false\n",
    )
    .expect("swarm.toml");
    create_worktree(&repo, &wt, "swarm/fallback").expect("create bare wt");
    assert!(!wt.join("target").exists());
    assert!(!wt.join("node_modules").exists());

    // Simulate mismatched Python lockfile, matching Node lockfile.
    fs::write(wt.join("uv.lock"), "version = 2-diverged\n").expect("diverge uv.lock");

    let outcomes = warm_worktree_caches_with_mode(&repo, &wt, false);
    let strategy_of = |p: &str| {
        outcomes
            .iter()
            .find(|o| o.rel_path == p)
            .map(|o| o.strategy)
            .expect("outcome present")
    };

    assert_eq!(strategy_of("target"), WarmCacheStrategy::Skipped);
    assert_eq!(strategy_of(".next/cache"), WarmCacheStrategy::Skipped);
    assert_eq!(strategy_of(".turbo"), WarmCacheStrategy::Skipped);
    assert_eq!(
        strategy_of("node_modules"),
        WarmCacheStrategy::SymlinkFallback
    );
    assert_eq!(strategy_of(".venv"), WarmCacheStrategy::Skipped);

    assert!(
        fs::symlink_metadata(wt.join("node_modules"))
            .expect("meta")
            .file_type()
            .is_symlink()
    );
    assert!(!wt.join("target").exists());
    assert!(!wt.join(".venv").exists());

    // Cleanup unlinks symlink and leaves root repo node_modules completely intact.
    remove_worktree(&repo, &wt).expect("remove_worktree");
    assert!(repo.join("node_modules/pkg/index.js").is_file());
    assert_eq!(
        fs::read_to_string(repo.join("node_modules/pkg/index.js")).expect("root pkg"),
        "module.exports = 1;"
    );
}

#[test]
fn cache_config_and_env_overrides_support_cargo_target_dir_and_sccache() {
    let tmp = TempDir::new().expect("tempdir");
    fs::write(
        tmp.path().join(".swarm.toml"),
        "[cache]\ncargo_target_dir = \".shared-target\"\nsccache = true\n",
    )
    .expect("write .swarm.toml");

    let cfg = load_or_detect_project_config(tmp.path()).expect("load config");
    assert!(cfg.cache.warm_worktrees);
    assert_eq!(
        cfg.cache.cargo_target_dir.as_deref(),
        Some(Path::new(".shared-target"))
    );
    assert_eq!(cfg.cache.sccache, Some(true));

    let fake_sccache = Path::new("/usr/local/bin/sccache");
    let overrides = build_cache_env_overrides_with_env(
        Some(&cfg.cache),
        tmp.path(),
        None,
        None,
        None,
        None,
        Some(fake_sccache),
    );
    assert_eq!(
        overrides,
        vec![
            (
                "CARGO_TARGET_DIR",
                tmp.path()
                    .join(".shared-target")
                    .to_string_lossy()
                    .into_owned()
            ),
            ("RUSTC_WRAPPER", "/usr/local/bin/sccache".to_owned()),
        ]
    );

    // Explicit caller env vars are never overwritten.
    let preserved = build_cache_env_overrides_with_env(
        Some(&CacheConfig {
            warm_worktrees: true,
            cargo_target_dir: Some(Path::new("target-cfg").to_path_buf()),
            sccache: Some(true),
        }),
        tmp.path(),
        Some("/explicit/target"),
        Some("/swarm/target"),
        Some("/explicit/wrapper"),
        Some("1"),
        Some(fake_sccache),
    );
    assert_eq!(preserved, Vec::<(&str, String)>::new());
}

#[test]
fn target_warming_strips_incremental_and_skips_oversized_targets() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    init_repo_with_caches(&repo);

    // Populate a Cargo incremental cache inside root target/debug/incremental.
    fs::create_dir_all(repo.join("target/debug/incremental/session-1")).expect("mkdir inc");
    fs::write(
        repo.join("target/debug/incremental/session-1/dep-graph.bin"),
        vec![0_u8; 256],
    )
    .expect("write inc");

    // 1. When target/ is within the size cap, target/ clones without incremental/,
    //    while root repo incremental/ remains intact.
    let wt_small = tmp.path().join("wt-small");
    fs::create_dir_all(&wt_small).expect("mkdir wt-small");
    let outcomes = warm_worktree_caches_with_limits(&repo, &wt_small, true, Some(1024 * 1024));
    let target_outcome = outcomes
        .iter()
        .find(|o| o.rel_path == "target")
        .expect("target outcome");
    assert_eq!(target_outcome.strategy, WarmCacheStrategy::ApfsClone);
    assert!(wt_small.join("target/debug/stamp.txt").is_file());
    assert!(!wt_small.join("target/debug/incremental").exists());
    assert!(
        repo.join("target/debug/incremental/session-1/dep-graph.bin")
            .is_file()
    );

    // 2. When target/ exceeds the size cap, target/ is skipped while other caches still warm.
    let wt_capped = tmp.path().join("wt-capped");
    fs::create_dir_all(&wt_capped).expect("mkdir wt-capped");
    let capped = warm_worktree_caches_with_limits(&repo, &wt_capped, true, Some(64));
    let capped_target = capped
        .iter()
        .find(|o| o.rel_path == "target")
        .expect("target outcome");
    let capped_node = capped
        .iter()
        .find(|o| o.rel_path == "node_modules")
        .expect("node_modules outcome");
    assert_eq!(capped_target.strategy, WarmCacheStrategy::Skipped);
    assert!(!wt_capped.join("target").exists());
    assert_eq!(capped_node.strategy, WarmCacheStrategy::ApfsClone);
}
