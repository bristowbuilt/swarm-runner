//! Shared fixtures: a temp repo with one commit plus a temp workspace root.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use swarm_core::ids::{CommitSha, RepoId, RunId, TicketId};
use swarm_git::{RunWorkspaces, WorkspaceRoot};
use tempfile::TempDir;

pub(crate) type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
pub(crate) type TestResult = Res<()>;

/// A repo at `<tmp>/repo` on `main` and a workspace root at `<tmp>/ws`.
pub(crate) struct Fixture {
    _tmp: TempDir,
    pub(crate) repo: PathBuf,
    pub(crate) ws_root: PathBuf,
}

impl Fixture {
    pub(crate) fn new() -> Res<Self> {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("repo");
        let ws_root = tmp.path().join("ws");
        std::fs::create_dir_all(&repo)?;
        sh_git(&repo, &["init", "-q", "-b", "main"])?;
        for (k, v) in [
            ("user.name", "Owner"),
            ("user.email", "owner@example.com"),
            ("commit.gpgsign", "false"),
            ("core.autocrlf", "false"),
        ] {
            sh_git(&repo, &["config", k, v])?;
        }
        write(&repo, "src/lib.rs", "pub fn a() {}\n")?;
        write(&repo, ".gitignore", "target/\n")?;
        commit_all(&repo, "initial")?;
        Ok(Self {
            _tmp: tmp,
            repo,
            ws_root,
        })
    }

    pub(crate) fn layout(&self) -> WorkspaceRoot {
        WorkspaceRoot::from_path(self.ws_root.clone())
    }

    pub(crate) async fn run(&self, run: &str) -> Res<RunWorkspaces> {
        Ok(
            RunWorkspaces::init_run_root(
                self.layout(),
                &self.repo,
                &repo_id()?,
                &rid(run)?,
                "main",
            )
            .await?,
        )
    }
}

pub(crate) fn repo_id() -> Res<RepoId> {
    Ok(RepoId::parse("repo-1")?)
}

pub(crate) fn rid(raw: &str) -> Res<RunId> {
    Ok(RunId::parse(raw)?)
}

pub(crate) fn tid(raw: &str) -> Res<TicketId> {
    Ok(TicketId::parse(raw)?)
}

/// Runs git synchronously, hook-free and non-interactive; fails on a non-zero exit.
pub(crate) fn sh_git(dir: &Path, args: &[&str]) -> Res<String> {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()?;
    if !out.status.success() {
        return Err(format!(
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

pub(crate) fn write(dir: &Path, rel: &str, body: &str) -> TestResult {
    let path = dir.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, body)?;
    Ok(())
}

pub(crate) fn commit_all(dir: &Path, msg: &str) -> Res<CommitSha> {
    sh_git(dir, &["add", "-A"])?;
    sh_git(dir, &["commit", "-q", "-m", msg])?;
    head(dir)
}

pub(crate) fn head(dir: &Path) -> Res<CommitSha> {
    Ok(CommitSha::parse(&sh_git(dir, &["rev-parse", "HEAD"])?)?)
}

/// Writes `rel` in a fresh builder worktree for `ticket` off `start` and commits it.
pub(crate) async fn ticket_commit(
    ws: &RunWorkspaces,
    ticket: &str,
    start: &CommitSha,
    rel: &str,
    body: &str,
) -> Res<CommitSha> {
    let wt = ws
        .create_ticket_worktree(&tid(ticket)?, start, false)
        .await?;
    write(&wt, rel, body)?;
    commit_all(&wt, ticket)
}
