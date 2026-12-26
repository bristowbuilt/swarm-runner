//! Shared fixtures: a temp git repo (also used as the worktree), executable scripts and a
//! `CheckContext` for a commit.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use swarm_checks::CheckContext;
use swarm_core::config::EffectiveConfig;
use swarm_core::ids::CommitSha;
use swarm_core::types::{Rigour, SandboxPolicy};
use swarm_git::tree::compute_code_tree_oid;
use tempfile::TempDir;

pub(crate) type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
pub(crate) type TestResult = Res<()>;

/// A repo at `<tmp>/repo` on `main`; `<tmp>` itself is scratch space outside the repo.
pub(crate) struct Repo {
    tmp: TempDir,
    pub(crate) path: PathBuf,
}

impl Repo {
    pub(crate) fn new() -> Res<Self> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("repo");
        std::fs::create_dir_all(&path)?;
        sh_git(&path, &["init", "-q", "-b", "main"])?;
        for (k, v) in [
            ("user.name", "Owner"),
            ("user.email", "owner@example.com"),
            ("commit.gpgsign", "false"),
            ("core.autocrlf", "false"),
        ] {
            sh_git(&path, &["config", k, v])?;
        }
        write(&path, "src/lib.rs", "pub fn a() {}\n")?;
        Ok(Self { tmp, path })
    }

    /// Scratch directory next to (outside) the repo.
    pub(crate) fn scratch(&self) -> &Path {
        self.tmp.path()
    }

    pub(crate) fn write(&self, rel: &str, body: &str) -> TestResult {
        write(&self.path, rel, body)
    }

    pub(crate) fn script(&self, rel: &str, body: &str) -> Res<PathBuf> {
        script(&self.path, rel, body)
    }

    pub(crate) fn commit(&self, msg: &str) -> Res<CommitSha> {
        sh_git(&self.path, &["add", "-A"])?;
        sh_git(&self.path, &["commit", "-q", "--allow-empty", "-m", msg])?;
        Ok(CommitSha::parse(&sh_git(
            &self.path,
            &["rev-parse", "HEAD"],
        )?)?)
    }

    /// A context checking `commit` in the repo's own checkout against `base`.
    pub(crate) async fn ctx(&self, base: &CommitSha, commit: &CommitSha) -> Res<CheckContext> {
        Ok(CheckContext {
            formal_proof: None,
            repo_path: self.path.clone(),
            worktree_path: self.path.clone(),
            base_sha: base.clone(),
            commit_sha: commit.clone(),
            code_tree_oid: compute_code_tree_oid(&self.path, commit.as_str()).await?,
            rigour: Rigour::Standard,
            effective_config: EffectiveConfig::default(),
            changed_files: Vec::new(),
            opt_in_flags: BTreeSet::new(),
            sandbox: SandboxPolicy::off(self.path.to_string_lossy()),
            env: std::collections::BTreeMap::new(),
            timeout: Duration::from_secs(60),
        })
    }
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

/// Writes an executable (`0755`) `#!/bin/sh` script with `body` at `dir/rel`.
pub(crate) fn script(dir: &Path, rel: &str, body: &str) -> Res<PathBuf> {
    write(dir, rel, &format!("#!/bin/sh\n{body}\n"))?;
    let path = dir.join(rel);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(path)
}

/// Shell snippet appending one line to `file` (an absolute path).
pub(crate) fn bump(file: &Path) -> String {
    format!("echo run >> '{}'", file.display())
}

/// Lines in `file` (0 when absent).
pub(crate) fn count(file: &Path) -> usize {
    std::fs::read_to_string(file).map_or(0, |s| s.lines().count())
}

#[cfg(unix)]
pub(crate) fn has_tool(name: &str) -> bool {
    swarm_sandbox::platform::resolve_executable(name).is_some()
}

#[cfg(unix)]
pub(crate) fn path_with_bin(bin: &Path) -> std::collections::BTreeMap<String, String> {
    let path = format!(
        "{}:{}",
        bin.display(),
        swarm_sandbox::platform::login_shell_path()
    );
    std::collections::BTreeMap::from([("PATH".to_owned(), path)])
}
