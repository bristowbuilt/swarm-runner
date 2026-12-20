//! The few git queries `swarm-git` does not expose: the host git version, current branch,
//! shared git dir and merge base.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use swarm_core::ids::CommitSha;

use crate::error::EngineError;

/// `merge-tree --write-tree` (the speculative merge train) needs git 2.38.
pub(crate) const MIN_GIT: (u32, u32) = (2, 38);

async fn git_stdout(cwd: Option<&Path>, args: &[&str]) -> Result<Option<String>, EngineError> {
    let mut cmd = swarm_sandbox::platform::command_with_path("git");
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env("GIT_TERMINAL_PROMPT", "0");
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let out = cmd.output().await?;
    Ok(out
        .status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned()))
}

/// `(major, minor)` from `git version 2.51.1` (vendor suffixes ignored).
pub(crate) fn parse_git_version(text: &str) -> Option<(u32, u32)> {
    let version = text.split_whitespace().nth(2)?;
    let mut parts = version.split('.').map(|p| {
        p.chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
            .parse::<u32>()
            .ok()
    });
    Some((parts.next()??, parts.next()??))
}

/// The host's `git --version` line, if git runs at all.
pub(crate) async fn git_version_line() -> Result<Option<String>, EngineError> {
    git_stdout(None, &["--version"]).await
}

/// Fails the launch preflight unless git >= 2.38 is installed.
pub(crate) async fn require_git() -> Result<(), EngineError> {
    let line = git_version_line()
        .await?
        .ok_or_else(|| EngineError::Preflight("git is not installed".to_owned()))?;
    match parse_git_version(&line) {
        Some(v) if v >= MIN_GIT => Ok(()),
        _ => Err(EngineError::Preflight(format!(
            "{line} is too old; swarm-runner needs git >= {}.{}",
            MIN_GIT.0, MIN_GIT.1
        ))),
    }
}

/// The branch checked out at `repo`, `None` on a detached HEAD.
pub(crate) async fn current_branch(repo: &Path) -> Result<Option<String>, EngineError> {
    git_stdout(Some(repo), &["symbolic-ref", "--quiet", "--short", "HEAD"]).await
}

/// The repository's shared git dir (outside the checkout when `repo` is a linked worktree).
pub(crate) async fn git_common_dir(repo: &Path) -> Result<Option<PathBuf>, EngineError> {
    let args = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
    Ok(git_stdout(Some(repo), &args)
        .await?
        .filter(|p| !p.is_empty())
        .map(PathBuf::from))
}

/// The best common ancestor of `a` and `b`, `None` when they share no history.
pub(crate) async fn merge_base(
    repo: &Path,
    a: &CommitSha,
    b: &CommitSha,
) -> Result<Option<CommitSha>, EngineError> {
    let out = git_stdout(Some(repo), &["merge-base", a.as_str(), b.as_str()]).await?;
    Ok(out.and_then(|sha| CommitSha::parse(&sha).ok()))
}

/// Returns `true` iff `ancestor` is an ancestor commit of `descendant` in `repo`.
/// Returns `false` if either commit is missing or unrelated (fail-safe for diff fallback).
pub(crate) async fn is_ancestor(
    repo: &Path,
    ancestor: &CommitSha,
    descendant: &CommitSha,
) -> Result<bool, EngineError> {
    let mut cmd = swarm_sandbox::platform::command_with_path("git");
    cmd.args([
        "merge-base",
        "--is-ancestor",
        ancestor.as_str(),
        descendant.as_str(),
    ])
    .current_dir(repo)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .env("GIT_TERMINAL_PROMPT", "0");
    let status = cmd.status().await?;
    Ok(status.success())
}

#[cfg(test)]
mod tests {
    use super::parse_git_version;

    #[test]
    fn parses_vendor_versions() {
        assert_eq!(parse_git_version("git version 2.51.1"), Some((2, 51)));
        assert_eq!(
            parse_git_version("git version 2.39.5 (Apple Git-154)"),
            Some((2, 39))
        );
        assert_eq!(
            parse_git_version("git version 2.37.0.windows.1"),
            Some((2, 37))
        );
        assert_eq!(parse_git_version("nonsense"), None);
    }
}
