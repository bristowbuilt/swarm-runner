//! Build-cache reuse for fresh worktrees: APFS copy-on-write clones and `sccache`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use swarm_core::ids::CommitSha;

use crate::cmd::{git_bool, remove_path};
use crate::error::GitError;

/// A temporary detached worktree (used by `swarm check` and `doctor --baseline`) that cleans
/// itself up on [`Self::cleanup`].
#[derive(Debug)]
pub struct DetachedTempWorktree {
    repo: PathBuf,
    dir: PathBuf,
    worktree: PathBuf,
}

impl DetachedTempWorktree {
    /// Creates a detached worktree at `head` under the system temp dir, warms caches, and
    /// returns a guard.
    pub async fn create(repo: &Path, head: &CommitSha, tag: &str) -> Result<Self, GitError> {
        Self::create_in(&std::env::temp_dir(), repo, head, tag).await
    }

    /// Creates a detached worktree at `head` under `parent` (creating `parent` as needed),
    /// warms caches, and returns a guard.
    pub async fn create_in(
        parent: &Path,
        repo: &Path,
        head: &CommitSha,
        tag: &str,
    ) -> Result<Self, GitError> {
        tokio::fs::create_dir_all(parent).await?;
        let dir = swarm_sandbox::platform::create_private_dir(parent, tag)?;
        let add = {
            let _guard = crate::workspaces::lock_worktrees().await;
            swarm_sandbox::platform::command_with_path("git")
                .current_dir(repo)
                .args(["worktree", "add", "--detach"])
                .arg(&dir)
                .arg(head.as_str())
                .stdin(Stdio::null())
                .output()
                .await?
        };
        if !add.status.success() {
            let _ = tokio::fs::remove_dir_all(&dir).await;
            return Err(GitError::InvalidPath(format!(
                "git worktree add failed for {head}: {}",
                String::from_utf8_lossy(&add.stderr).trim()
            )));
        }
        let worktree = tokio::fs::canonicalize(&dir)
            .await
            .map_or_else(|_| dir.clone(), swarm_sandbox::win::strip_verbatim_prefix);
        let _ = warm_worktree_caches(repo, &worktree).await;
        Ok(Self {
            repo: repo.to_path_buf(),
            dir,
            worktree,
        })
    }

    pub fn path(&self) -> &Path {
        &self.worktree
    }

    pub async fn cleanup(self) {
        let guard = crate::workspaces::lock_worktrees().await;
        let _ = swarm_sandbox::platform::command_with_path("git")
            .current_dir(&self.repo)
            .args(["worktree", "remove", "--force"])
            .arg(&self.worktree)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        drop(guard);
        let _ = tokio::fs::remove_dir_all(&self.dir).await;
    }
}

/// Git-ignored build caches cloned from the owner's checkout into a new worktree.
pub const WARM_CACHE_DIRS: &[&str] = &["target", "node_modules"];

/// CoW-clones each [`WARM_CACHE_DIRS`] entry that exists and is git-ignored in `repo_root` but
/// absent from `worktree`, using `cp -cR` (macOS APFS; a safe no-op returning `false`
/// elsewhere). Cargo `incremental/` caches are stripped from a cloned `target/`: they are keyed
/// to the source path and only pin stale blocks. Returns whether anything was cloned.
/// ponytail: no size cap on `target/`; a copy-on-write clone costs nothing until rebuilt.
pub async fn warm_worktree_caches(repo_root: &Path, worktree: &Path) -> Result<bool, GitError> {
    warm_named_caches(repo_root, worktree, WARM_CACHE_DIRS).await
}

/// Like [`warm_worktree_caches`], for throwaway check worktrees: clones only `node_modules`,
/// leaving Cargo to use the check's isolated `CARGO_TARGET_DIR`.
pub async fn warm_check_worktree_caches(
    repo_root: &Path,
    worktree: &Path,
) -> Result<bool, GitError> {
    warm_named_caches(repo_root, worktree, &["node_modules"]).await
}

async fn warm_named_caches(
    repo_root: &Path,
    worktree: &Path,
    names: &[&str],
) -> Result<bool, GitError> {
    if !cfg!(target_os = "macos") {
        return Ok(false);
    }
    let mut warmed = false;
    for rel in names {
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

pub use crate::dep_seed::{promote_check_dep_seed, warm_check_target_dir};

/// Removes `target/<profile>/incremental` and `target/<triple>/<profile>/incremental`.
pub(crate) async fn strip_incremental(target: &Path) -> Result<(), GitError> {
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
    sccache_env_for_sandbox(path_env, swarm_core::types::SandboxMode::Off)
}

/// Like [`sccache_env_in_path`], refusing to inject `RUSTC_WRAPPER=sccache` under
/// `SandboxMode::Enforced` when no unsandboxed `sccache` daemon is listening.
pub fn sccache_env_for_sandbox(
    path_env: &str,
    sandbox_mode: swarm_core::types::SandboxMode,
) -> BTreeMap<String, String> {
    let preset = std::env::var_os("RUSTC_WRAPPER").is_some_and(|v| !v.is_empty());
    let daemon_reachable = !preset
        && sandbox_mode == swarm_core::types::SandboxMode::Enforced
        && swarm_sandbox::sccache::sccache_server_is_reachable_host_in_enforced_sandbox();
    sccache_env_in_path_with_probe(path_env, sandbox_mode, preset, daemon_reachable)
}

/// Pure core of [`sccache_env_for_sandbox`]: injects `RUSTC_WRAPPER=<bin>` only when not
/// already preset, `sccache` resolves on `path_env`, and either `sandbox_mode == SandboxMode::Off`
/// or `daemon_reachable` is `true`.
pub fn sccache_env_in_path_with_probe(
    path_env: &str,
    sandbox_mode: swarm_core::types::SandboxMode,
    preset: bool,
    daemon_reachable: bool,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    let allowed = sandbox_mode == swarm_core::types::SandboxMode::Off || daemon_reachable;
    if !preset
        && allowed
        && let Some(bin) = swarm_sandbox::platform::resolve_executable_in_path("sccache", path_env)
    {
        env.insert(
            "RUSTC_WRAPPER".to_owned(),
            bin.to_string_lossy().into_owned(),
        );
    }
    env
}

#[cfg(test)]
mod tests {
    use swarm_core::types::SandboxMode;

    use super::sccache_env_in_path_with_probe;

    #[test]
    fn sccache_env_in_path_with_probe_skips_enforced_when_daemon_unreachable()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let bin_name = if cfg!(windows) {
            "sccache.exe"
        } else {
            "sccache"
        };
        let bin = dir.path().join(bin_name);
        std::fs::write(&bin, "#!/bin/sh\nexit 0\n")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&bin)?.permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&bin, perms)?;
        }
        let path_env = dir.path().to_string_lossy();
        let expected = bin.to_string_lossy().into_owned();

        let cases = [
            (SandboxMode::Off, false, false, true),
            (SandboxMode::Off, false, true, true),
            (SandboxMode::Off, true, false, false),
            (SandboxMode::Off, true, true, false),
            (SandboxMode::Enforced, false, false, false),
            (SandboxMode::Enforced, false, true, true),
            (SandboxMode::Enforced, true, false, false),
            (SandboxMode::Enforced, true, true, false),
        ];
        for (mode, preset, reachable, want_present) in cases {
            let env = sccache_env_in_path_with_probe(&path_env, mode, preset, reachable);
            let actual = env.get("RUSTC_WRAPPER").map(String::as_str);
            if want_present {
                assert!(
                    actual.is_some_and(|got| {
                        if cfg!(windows) {
                            got.eq_ignore_ascii_case(&expected)
                        } else {
                            got == expected
                        }
                    }),
                    "mode={mode:?} preset={preset} reachable={reachable} expected={expected} actual={actual:?}"
                );
            } else {
                assert_eq!(
                    actual, None,
                    "mode={mode:?} preset={preset} reachable={reachable}"
                );
            }
        }
        Ok(())
    }
}
