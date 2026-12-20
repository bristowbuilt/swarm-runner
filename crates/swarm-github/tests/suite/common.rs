//! Shared fixtures: an owner repo with a bare `origin`, a `hub.db`, and PR detail builders.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use swarm_core::ids::{CommitSha, RepoId};
use swarm_github::{
    CiCheckSummary, MergeableState, PrDetails, PrState, PullRequestInfo, ReviewThreadSummary,
};
use swarm_store::{HubRepoEntry, HubStore};
use tempfile::TempDir;

pub(crate) type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
pub(crate) type TestResult = Res<()>;

/// `<tmp>/repo` on `main` pushed to the bare `<tmp>/origin.git`, plus `<tmp>/hub.db`.
pub(crate) struct Fixture {
    pub(crate) tmp: TempDir,
    pub(crate) repo: PathBuf,
    pub(crate) origin: PathBuf,
    pub(crate) hub: HubStore,
    pub(crate) repo_id: RepoId,
}

impl Fixture {
    pub(crate) async fn new() -> Res<Self> {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("repo");
        let origin = tmp.path().join("origin.git");
        std::fs::create_dir_all(&repo)?;
        sh_git(
            tmp.path(),
            &["init", "-q", "--bare", "-b", "main", "origin.git"],
        )?;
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
        commit_all(&repo, "initial")?;
        sh_git(&repo, &["remote", "add", "origin", path_str(&origin)?])?;
        sh_git(&repo, &["push", "-q", "origin", "main"])?;
        let hub = HubStore::open(tmp.path().join("hub.db")).await?;
        let repo_id = RepoId::parse("repo-1")?;
        hub.register_repo(&HubRepoEntry {
            id: repo_id.clone(),
            name: "repo".to_owned(),
            path: path_str(&repo)?.to_owned(),
            default_base_branch: "main".to_owned(),
            github_enabled: true,
            auto_land_pr: false,
            auto_babysit_pr: false,
            created_at_utc: "2026-01-01T00:00:00Z".to_owned(),
        })
        .await?;
        Ok(Self {
            tmp,
            repo,
            origin,
            hub,
            repo_id,
        })
    }

    /// Commits `rel` on a new branch `name`, pushes it, and returns to `main`.
    pub(crate) fn push_branch(&self, name: &str, rel: &str, body: &str) -> Res<CommitSha> {
        sh_git(&self.repo, &["checkout", "-q", "-b", name])?;
        write(&self.repo, rel, body)?;
        let sha = commit_all(&self.repo, name)?;
        sh_git(&self.repo, &["push", "-q", "origin", name])?;
        sh_git(&self.repo, &["checkout", "-q", "main"])?;
        Ok(sha)
    }

    /// The SHA of `branch` in `origin`, if it exists there.
    pub(crate) fn origin_head(&self, branch: &str) -> Option<String> {
        let full = format!("refs/heads/{branch}");
        sh_git(&self.origin, &["rev-parse", "--verify", "--quiet", &full]).ok()
    }
}

pub(crate) fn path_str(path: &Path) -> Res<&str> {
    path.to_str().ok_or_else(|| "non-UTF-8 path".into())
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
    Ok(CommitSha::parse(&sh_git(dir, &["rev-parse", "HEAD"])?)?)
}

pub(crate) fn check(name: &str, status: &str, conclusion: Option<&str>) -> CiCheckSummary {
    CiCheckSummary {
        name: name.to_owned(),
        status: status.to_owned(),
        conclusion: conclusion.map(str::to_owned),
        details_url: None,
    }
}

pub(crate) fn thread(id: &str, resolved: bool, outdated: bool) -> ReviewThreadSummary {
    ReviewThreadSummary {
        id: id.to_owned(),
        path: "src/lib.rs".to_owned(),
        line: Some(1),
        author: "reviewer".to_owned(),
        body: format!("please change {id}"),
        is_resolved: resolved,
        is_outdated: outdated,
        trusted: true,
    }
}

/// An open, mergeable PR `#number` from `head_ref` at `head_sha` into `main`.
pub(crate) fn pr(number: u64, head_ref: &str, head_sha: &str) -> PrDetails {
    PrDetails {
        info: PullRequestInfo {
            number,
            url: format!("https://github.com/o/r/pull/{number}"),
            title: "PR".to_owned(),
            state: PrState::Open,
            head_ref: head_ref.to_owned(),
            base_ref: "main".to_owned(),
            head_sha: head_sha.to_owned(),
            mergeable: MergeableState::Mergeable,
            is_draft: false,
        },
        checks: Vec::new(),
        review_threads: Vec::new(),
        reviews_approved_count: 0,
        reviews_changes_requested_count: 0,
    }
}

/// `pr` with all checks green.
pub(crate) fn green(number: u64, head_ref: &str, head_sha: &str) -> PrDetails {
    let mut d = pr(number, head_ref, head_sha);
    d.checks = vec![check("ci/test", "completed", Some("success"))];
    d
}
