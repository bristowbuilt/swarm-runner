//! The few git queries `swarm-git` does not expose: the host git version and current branch.

use std::path::Path;
use std::process::Stdio;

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
