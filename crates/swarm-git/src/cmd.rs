//! Non-interactive `git` invocation and temp-path helpers shared by every module.

use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

use crate::error::GitError;

/// Inherited variables that would redirect git away from the directory we run it in.
const SCRUBBED_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
];

/// A path whose existence guarantees no hook is ever found under it.
const NO_HOOKS: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

/// Fixed identity for commits `swarm-git` makes itself (speculative merge commits).
pub(crate) const SWARM_IDENTITY: &[(&str, &str)] = &[
    ("GIT_AUTHOR_NAME", "swarm-runner"),
    ("GIT_AUTHOR_EMAIL", "swarm-runner@localhost"),
    ("GIT_COMMITTER_NAME", "swarm-runner"),
    ("GIT_COMMITTER_EMAIL", "swarm-runner@localhost"),
];

/// Runs `git args...` in `dir` and returns its raw output whatever the exit status.
///
/// `hooks: false` (every internal workspace operation) points `core.hooksPath` at a path that
/// can hold no hooks; `true` keeps the owner's hooks (landing onto their checkout). Auto-gc is
/// always off so concurrent runs never race a background repack, and `core.fsmonitor` is always
/// off so no configured monitor command ever runs.
pub(crate) async fn git_output(
    dir: &Path,
    args: &[&str],
    env: &[(&str, &str)],
    hooks: bool,
) -> Result<Output, GitError> {
    let mut cmd = swarm_sandbox::platform::command_with_path("git");
    cmd.current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .args([
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
            "-c",
            "core.fsmonitor=false",
        ]);
    if !hooks {
        cmd.arg("-c").arg(format!("core.hooksPath={NO_HOOKS}"));
    }
    cmd.args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .env("GIT_MERGE_AUTOEDIT", "no")
        .env("LC_ALL", "C");
    for key in SCRUBBED_ENV {
        cmd.env_remove(key);
    }
    cmd.envs(env.iter().copied());
    Ok(cmd.output().await?)
}

/// Builds [`GitError::CommandFailed`] from a finished command; conflicts land on stdout only.
pub(crate) fn failure(args: &[&str], out: &Output) -> GitError {
    let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    let std_out = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    let stderr = match (err.is_empty(), std_out.is_empty()) {
        (true, _) => std_out,
        (false, true) => err,
        (false, false) => format!("{std_out}\n{err}"),
    };
    GitError::CommandFailed {
        args: args.iter().map(|a| (*a).to_owned()).collect(),
        status: out.status.code(),
        stderr,
    }
}

/// Internal (hook-free) git returning stdout bytes, failing on a non-zero exit.
pub(crate) async fn git_bytes(
    dir: &Path,
    args: &[&str],
    env: &[(&str, &str)],
) -> Result<Vec<u8>, GitError> {
    let out = git_output(dir, args, env, false).await?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(failure(args, &out))
    }
}

/// Internal (hook-free) git with `input` written to stdin, returning stdout bytes.
pub(crate) async fn git_bytes_with_stdin(
    dir: &Path,
    args: &[&str],
    input: &[u8],
) -> Result<Vec<u8>, GitError> {
    use tokio::io::AsyncWriteExt;
    let mut cmd = swarm_sandbox::platform::command_with_path("git");
    cmd.current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .args([
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
            "-c",
            "core.fsmonitor=false",
            "-c",
            &format!("core.hooksPath={NO_HOOKS}"),
        ])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .env("GIT_MERGE_AUTOEDIT", "no")
        .env("LC_ALL", "C");
    for key in SCRUBBED_ENV {
        cmd.env_remove(key);
    }
    let mut child = cmd.spawn()?;
    let stdin = child.stdin.take();
    // Write stdin concurrently with draining stdout/stderr so large inputs (e.g. thousands of
    // paths fed to `git check-attr --stdin`) cannot deadlock on full pipe buffers.
    let write_stdin = async move {
        if let Some(mut stdin) = stdin {
            let _ = stdin.write_all(input).await;
            let _ = stdin.shutdown().await;
        }
    };
    let ((), out) = tokio::join!(write_stdin, child.wait_with_output());
    let out = out?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(failure(args, &out))
    }
}

/// [`git_bytes`] decoded lossily as UTF-8.
pub(crate) async fn git_env(
    dir: &Path,
    args: &[&str],
    env: &[(&str, &str)],
) -> Result<String, GitError> {
    git_bytes(dir, args, env)
        .await
        .map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// [`git_env`] with no extra environment.
pub(crate) async fn git(dir: &Path, args: &[&str]) -> Result<String, GitError> {
    git_env(dir, args, &[]).await
}

/// Exit 0 → `true`, exit 1 → `false`, anything else → error (`merge-base --is-ancestor` etc.).
pub(crate) async fn git_bool(dir: &Path, args: &[&str]) -> Result<bool, GitError> {
    let out = git_output(dir, args, &[], false).await?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(failure(args, &out)),
    }
}

/// `path` as UTF-8, required because every path is passed to git as an argument.
pub(crate) fn utf8(path: &Path) -> Result<&str, GitError> {
    path.to_str()
        .ok_or_else(|| GitError::InvalidPath(format!("non-UTF-8 path: {}", path.display())))
}

/// `NUL`-separated git output split into owned strings, empties dropped.
pub(crate) fn nul_split(raw: &[u8]) -> Vec<String> {
    raw.split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect()
}

/// Removes `path` (file or directory tree) if present; symlinks are removed, never followed.
pub(crate) async fn remove_path(path: &Path) -> Result<(), GitError> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(meta) if meta.is_dir() => Ok(tokio::fs::remove_dir_all(path).await?),
        Ok(_) => Ok(tokio::fs::remove_file(path).await?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// A unique, not-yet-existing file path inside a fresh private directory under the hub's
/// runtime scratch root (never writable by sandboxed children); the directory is deleted
/// (best effort) on drop.
#[derive(Debug)]
pub(crate) struct TempPath {
    dir: PathBuf,
    file: PathBuf,
}

impl TempPath {
    pub(crate) fn new(tag: &str) -> Result<Self, GitError> {
        let dir = swarm_sandbox::platform::create_runtime_scratch_dir(&format!("swarm-git-{tag}"))?;
        let file = dir.join(tag);
        Ok(Self { dir, file })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.file
    }
}

impl Drop for TempPath {
    fn drop(&mut self) {
        let _ignored = std::fs::remove_dir_all(&self.dir);
    }
}
