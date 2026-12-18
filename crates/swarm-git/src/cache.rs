//! Build-cache reuse for fresh worktrees: APFS copy-on-write clones and `sccache`.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;

use crate::cmd::{git_bool, remove_path};
use crate::error::GitError;

/// Git-ignored build caches cloned from the owner's checkout into a new worktree.
pub const WARM_CACHE_DIRS: &[&str] = &["target", "node_modules"];

/// CoW-clones each [`WARM_CACHE_DIRS`] entry that exists and is git-ignored in `repo_root` but
/// absent from `worktree`, using `cp -cR` (macOS APFS; a safe no-op returning `false`
/// elsewhere). Cargo `incremental/` caches are stripped from a cloned `target/`: they are keyed
/// to the source path and only pin stale blocks. Returns whether anything was cloned.
/// ponytail: no size cap on `target/`; a copy-on-write clone costs nothing until rebuilt.
pub async fn warm_worktree_caches(repo_root: &Path, worktree: &Path) -> Result<bool, GitError> {
    if !cfg!(target_os = "macos") {
        return Ok(false);
    }
    let mut warmed = false;
    for rel in WARM_CACHE_DIRS {
        let (src, dst) = (repo_root.join(rel), worktree.join(rel));
        if !src.is_dir() || tokio::fs::symlink_metadata(&dst).await.is_ok() {
            continue;
        }
        if !git_bool(repo_root, &["check-ignore", "-q", "--", rel]).await? {
            continue;
        }
        let status = swarm_sandbox::platform::command_with_path("cp")
            .arg("-cR")
            .arg("--")
            .arg(&src)
            .arg(&dst)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .status()
            .await?;
        if !status.success() {
            remove_path(&dst).await?;
            continue;
        }
        if *rel == "target" {
            strip_incremental(&dst).await?;
        }
        warmed = true;
    }
    Ok(warmed)
}

/// Seeds a shared Cargo `target` directory at `dest` from `repo_root/target` via APFS `CoW`
/// (macOS only, when `target` is git-ignored and `dest` does not exist yet), stripping
/// path-keyed `incremental/` subdirs; otherwise creates an empty `dest`.
pub async fn ensure_shared_target_dir(repo_root: &Path, dest: &Path) -> Result<(), GitError> {
    if tokio::fs::symlink_metadata(dest).await.is_ok() {
        return Ok(());
    }
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    if cfg!(target_os = "macos") {
        let src = repo_root.join("target");
        if src.is_dir() && git_bool(repo_root, &["check-ignore", "-q", "--", "target"]).await? {
            let status = swarm_sandbox::platform::command_with_path("cp")
                .arg("-cR")
                .arg("--")
                .arg(&src)
                .arg(dest)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .status()
                .await?;
            if status.success() {
                strip_incremental(dest).await?;
                return Ok(());
            }
            let _ = remove_path(dest).await;
        }
    }
    tokio::fs::create_dir_all(dest).await?;
    Ok(())
}

/// Removes `target/<profile>/incremental` and `target/<triple>/<profile>/incremental`.
async fn strip_incremental(target: &Path) -> Result<(), GitError> {
    let mut level1 = tokio::fs::read_dir(target).await?;
    while let Some(a) = level1.next_entry().await? {
        if !a.file_type().await?.is_dir() {
            continue;
        }
        remove_path(&a.path().join("incremental")).await?;
        let mut level2 = tokio::fs::read_dir(a.path()).await?;
        while let Some(b) = level2.next_entry().await? {
            if b.file_type().await?.is_dir() {
                remove_path(&b.path().join("incremental")).await?;
            }
        }
    }
    Ok(())
}

/// `RUSTC_WRAPPER=<sccache>` when `sccache` is installed on the login `PATH` and the caller's
/// environment does not already set a wrapper; empty otherwise.
pub fn sccache_env() -> BTreeMap<String, String> {
    sccache_env_in_path(&swarm_sandbox::platform::login_shell_path())
}

/// Like [`sccache_env`], searching for `sccache` on the explicit `path_env` (e.g.
/// `declared_path(&config.env.path)`).
pub fn sccache_env_in_path(path_env: &str) -> BTreeMap<String, String> {
    let preset = std::env::var_os("RUSTC_WRAPPER").is_some_and(|v| !v.is_empty());
    let mut env = BTreeMap::new();
    if !preset
        && let Some(bin) = swarm_sandbox::platform::resolve_executable_in_path("sccache", path_env)
    {
        env.insert(
            "RUSTC_WRAPPER".to_owned(),
            bin.to_string_lossy().into_owned(),
        );
    }
    env
}
