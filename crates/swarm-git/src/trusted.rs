//! Git on a run's linked worktrees (`run-root`, `builders/<ticket>`) through the trusted admin
//! dir the owner's repository registered for them, never through the worktree's own `.git`.
//!
//! A sandboxed builder writes freely inside its worktree; if hub git trusted `<worktree>/.git`,
//! a planted pointer could aim it at an attacker-controlled git dir (and its `core.fsmonitor`,
//! filter or hook settings). Every call here passes `--git-dir=<repo>/.git/worktrees/<name>`
//! and `--work-tree=<worktree>` explicitly, so git never discovers anything on its own.

use std::path::{Path, PathBuf};
use std::process::Output;

use swarm_core::ids::CommitSha;

use crate::cmd::{failure, git, git_output, utf8};
use crate::error::GitError;

/// The trusted `--git-dir` / `--work-tree` pair of one registered worktree.
#[derive(Debug, Clone)]
pub(crate) struct WorktreeGit {
    work_tree: PathBuf,
    prefix: [String; 2],
}

impl WorktreeGit {
    /// Finds the admin dir under `<common git dir>/worktrees/` whose hub-owned `gitdir` file
    /// records `<worktree>/.git`. Fails with [`GitError::NotARepo`] when `worktree` is not a
    /// registered worktree of `repo`.
    pub(crate) async fn resolve(repo: &Path, worktree: &Path) -> Result<Self, GitError> {
        let not_registered = || GitError::NotARepo(worktree.to_path_buf());
        let real_wt = tokio::fs::canonicalize(worktree)
            .await
            .map(swarm_sandbox::win::strip_verbatim_prefix)
            .map_err(|_missing| not_registered())?;
        let common = git(
            repo,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .await?;
        let admin_root = PathBuf::from(common.trim()).join("worktrees");
        let mut entries = match tokio::fs::read_dir(&admin_root).await {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(not_registered()),
            Err(e) => return Err(e.into()),
        };
        while let Some(entry) = entries.next_entry().await? {
            let Ok(raw) = tokio::fs::read_to_string(entry.path().join("gitdir")).await else {
                continue;
            };
            let recorded = PathBuf::from(raw.trim());
            let dir = recorded.parent().map(Path::to_path_buf);
            let same = match dir {
                Some(dir) => tokio::fs::canonicalize(&dir)
                    .await
                    .map(swarm_sandbox::win::strip_verbatim_prefix)
                    .is_ok_and(|real| real == real_wt),
                None => false,
            };
            if same && recorded.file_name().is_some_and(|n| n == ".git") {
                let git_dir = entry.path();
                let prefix = [
                    format!("--git-dir={}", utf8(&git_dir)?),
                    format!("--work-tree={}", utf8(&real_wt)?),
                ];
                return Ok(Self {
                    work_tree: real_wt,
                    prefix,
                });
            }
        }
        Err(not_registered())
    }

    /// The canonical worktree path.
    pub(crate) fn path(&self) -> &Path {
        &self.work_tree
    }

    /// Raw output of hook-free `git <args>` on this worktree, whatever the exit status.
    pub(crate) async fn output(
        &self,
        args: &[&str],
        env: &[(&str, &str)],
    ) -> Result<Output, GitError> {
        let mut full: Vec<&str> = self.prefix.iter().map(String::as_str).collect();
        full.extend_from_slice(args);
        git_output(&self.work_tree, &full, env, false).await
    }

    /// Stdout of `git <args>`, failing on a non-zero exit.
    pub(crate) async fn run(
        &self,
        args: &[&str],
        env: &[(&str, &str)],
    ) -> Result<String, GitError> {
        let out = self.output(args, env).await?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            Err(failure(args, &out))
        }
    }

    /// The worktree's `HEAD` commit.
    pub(crate) async fn head(&self) -> Result<CommitSha, GitError> {
        let sha = self
            .run(&["rev-parse", "--verify", "--quiet", "HEAD^{commit}"], &[])
            .await?;
        CommitSha::parse(sha.trim()).map_err(|e| GitError::InvalidRef(e.to_string()))
    }

    /// Whether `git status` reports changes, ignoring `SwiftPM` `.build` directories
    /// (which `commit_worktree` never stages).
    pub(crate) async fn dirty(&self) -> Result<bool, GitError> {
        let mut args = vec![
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--",
            ".",
        ];
        args.extend(crate::workspace_cleanup::BUILD_DIR_EXCLUDES);
        Ok(!self.run(&args, &[]).await?.is_empty())
    }
}
