//! Non-interactive, hook-free `git` for pushing run branches and for the babysitter's worktree.

use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use swarm_git::GitError;

use crate::error::GithubError;

/// Bound on any single git command (pushes and fetches go over the network).
const GIT_TIMEOUT: Duration = Duration::from_secs(300);

/// Inherited variables that would redirect git away from the directory we run it in.
const SCRUBBED_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
];

/// A path that can hold no hooks.
const NO_HOOKS: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

/// Identity of commits the babysitter makes.
pub(crate) const BOT_IDENTITY: &[(&str, &str)] = &[
    ("GIT_AUTHOR_NAME", "swarm-runner"),
    ("GIT_AUTHOR_EMAIL", "swarm-runner@localhost"),
    ("GIT_COMMITTER_NAME", "swarm-runner"),
    ("GIT_COMMITTER_EMAIL", "swarm-runner@localhost"),
];

/// Where git runs: a plain directory, or a worktree whose git dir was resolved by the hub
/// before any agent touched it (so the worktree's own `.git` pointer is never trusted again).
#[derive(Debug, Clone)]
pub(crate) struct Git {
    dir: PathBuf,
    git_dir: Option<PathBuf>,
}

impl Git {
    pub(crate) fn at(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
            git_dir: None,
        }
    }

    /// Pins `worktree` to its current admin dir (`rev-parse --absolute-git-dir`).
    pub(crate) async fn pinned(worktree: &Path) -> Result<Self, GithubError> {
        let raw = Self::at(worktree)
            .run(&["rev-parse", "--absolute-git-dir"], &[])
            .await?;
        Ok(Self {
            dir: worktree.to_path_buf(),
            git_dir: Some(PathBuf::from(raw.trim())),
        })
    }

    /// Raw output whatever the exit status; a timeout kills git and is an error.
    pub(crate) async fn output(
        &self,
        args: &[&str],
        env: &[(&str, &str)],
    ) -> Result<Output, GithubError> {
        let mut cmd = swarm_sandbox::platform::command_with_path("git");
        cmd.current_dir(&self.dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(git_dir) = &self.git_dir {
            cmd.arg("--git-dir").arg(git_dir);
            cmd.arg("--work-tree").arg(&self.dir);
        }
        cmd.args(["-c", "gc.auto=0", "-c", "maintenance.auto=false"])
            .args(["-c", "core.fsmonitor=false", "-c"])
            .arg(format!("core.hooksPath={NO_HOOKS}"))
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GCM_INTERACTIVE", "never")
            .env("GIT_MERGE_AUTOEDIT", "no")
            .env("LC_ALL", "C");
        for key in SCRUBBED_ENV {
            cmd.env_remove(key);
        }
        cmd.envs(env.iter().copied());
        let child = cmd.spawn()?;
        match tokio::time::timeout(GIT_TIMEOUT, child.wait_with_output()).await {
            Ok(out) => Ok(out?),
            Err(_) => Err(failure(args, None, "timed out".to_owned())),
        }
    }

    /// Stdout of a successful command.
    pub(crate) async fn run(
        &self,
        args: &[&str],
        env: &[(&str, &str)],
    ) -> Result<String, GithubError> {
        let out = self.output(args, env).await?;
        if out.status.success() {
            return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
        }
        let mut msg = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        if msg.is_empty() {
            String::from_utf8_lossy(&out.stdout)
                .trim()
                .clone_into(&mut msg);
        }
        Err(failure(args, out.status.code(), msg))
    }
}

fn failure(args: &[&str], status: Option<i32>, stderr: String) -> GithubError {
    GithubError::Git(GitError::CommandFailed {
        args: args.iter().map(|a| (*a).to_owned()).collect(),
        status,
        stderr,
    })
}

/// Rejects branch names git could read as an option or that are not valid ref names.
pub(crate) async fn check_branch(repo: &Path, branch: &str) -> Result<(), GithubError> {
    let ok = !branch.is_empty()
        && !branch.starts_with('-')
        && Git::at(repo)
            .output(&["check-ref-format", "--branch", branch], &[])
            .await?
            .status
            .success();
    if ok {
        Ok(())
    } else {
        Err(GitError::InvalidRef(format!("{branch:?}")).into())
    }
}

/// `git push origin <refspec>` from `git`; never forced, so a moved remote branch is refused.
pub(crate) async fn push(git: &Git, refspec: &str, set_upstream: bool) -> Result<(), GithubError> {
    let mut args = vec!["push", "--porcelain"];
    if set_upstream {
        args.push("--set-upstream");
    }
    args.extend(["origin", refspec]);
    git.run(&args, &[]).await.map(drop)
}
