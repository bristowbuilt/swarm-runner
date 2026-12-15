use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::adapters::platform::{background_std_command, canonicalize};
use crate::core::blueprint::validate_new_project_name;

const GITIGNORE_TEMPLATE: &str = "\
# Swarm Runner local runtime state
.swarm/runs/
.swarm/mechanics/
.swarm/advisor.db*
";

#[derive(Debug, Error)]
pub enum ProjectInitError {
    #[error("invalid project name: {0}")]
    InvalidName(String),

    #[error("target directory '{0}' is not empty")]
    DirectoryNotEmpty(PathBuf),

    #[error("target path '{0}' already contains a git repository")]
    AlreadyGitRepo(PathBuf),

    #[error("target path '{0}' exists and is not a directory")]
    NotADirectory(PathBuf),

    #[error("git initialization failed: {0}")]
    GitFailed(String),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitializedProject {
    pub name: String,
    pub path: PathBuf,
    pub branch: String,
    pub initial_commit: String,
    pub created_files: Vec<String>,
}

/// Safely initializes a brand-new greenfield git repository with `.gitignore`, `README.md`,
/// `.swarm/advisor.md`, and an initial commit, rolling back any newly created directory on error.
pub fn init_greenfield_project(
    target_dir: &Path,
    project_name: Option<&str>,
) -> Result<InitializedProject, ProjectInitError> {
    init_greenfield_project_with_git(target_dir, project_name, OsStr::new("git"))
}

/// Same as [`init_greenfield_project`], parameterized over `git_program` so tests can inject
/// post-mkdir git failures deterministically; git spawn or non-zero exit failures return
/// [`ProjectInitError::GitFailed`] after rolling back any newly created directory (never deleting
/// pre-existing directories).
pub fn init_greenfield_project_with_git(
    target_dir: &Path,
    project_name: Option<&str>,
    git_program: &OsStr,
) -> Result<InitializedProject, ProjectInitError> {
    let raw_name = match project_name {
        Some(name) => name,
        None => target_dir.file_name().and_then(OsStr::to_str).unwrap_or(""),
    };
    let name = validate_new_project_name(raw_name)
        .map_err(|err| ProjectInitError::InvalidName(err.to_string()))?;

    let rollback_root = if target_dir.exists() {
        if !target_dir.is_dir() {
            return Err(ProjectInitError::NotADirectory(target_dir.to_path_buf()));
        }
        if target_dir.join(".git").exists() {
            return Err(ProjectInitError::AlreadyGitRepo(target_dir.to_path_buf()));
        }
        if fs::read_dir(target_dir)?.next().is_some() {
            return Err(ProjectInitError::DirectoryNotEmpty(
                target_dir.to_path_buf(),
            ));
        }
        None
    } else {
        let top_missing = first_missing_ancestor(target_dir);
        fs::create_dir_all(target_dir)?;
        top_missing
    };

    match populate_and_commit(target_dir, &name, git_program) {
        Ok(project) => Ok(project),
        Err(err) => {
            if let Some(root) = rollback_root {
                let _ = fs::remove_dir_all(root);
            } else {
                let _ = fs::remove_dir_all(target_dir.join(".git"));
                let _ = fs::remove_dir_all(target_dir.join(".swarm"));
                let _ = fs::remove_file(target_dir.join(".gitignore"));
                let _ = fs::remove_file(target_dir.join("README.md"));
            }
            Err(err)
        }
    }
}

fn first_missing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut cur = path;
    let mut top = None;
    while !cur.exists() {
        top = Some(cur.to_path_buf());
        match cur.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => cur = parent,
            _ => break,
        }
    }
    top
}

fn populate_and_commit(
    target_dir: &Path,
    name: &str,
    git_program: &OsStr,
) -> Result<InitializedProject, ProjectInitError> {
    init_git_repo(target_dir, git_program)?;

    let gitignore_path = target_dir.join(".gitignore");
    fs::write(&gitignore_path, GITIGNORE_TEMPLATE)?;

    let readme_path = target_dir.join("README.md");
    let readme = format!("# {name}\n\nInitialized with `swarm-runner init`.\n");
    fs::write(&readme_path, readme)?;

    let swarm_dir = target_dir.join(".swarm");
    fs::create_dir_all(&swarm_dir)?;
    let advisor_md = format!(
        "## Architecture\n\
         - Greenfield repository (`{name}`): use the Blueprint Workshop to lock layers, contracts, invariants, and `.swarm.toml` rules before implementation.\n\n\
         ## Conventions\n\
         - (Record style rules, testing patterns, and verification commands here.)\n\n\
         ## Active Focus\n\
         - Day-0 repository initialized; ready for initial architecture Blueprint.\n\n\
         ## Pitfalls\n\
         - (Record repo-specific traps and lessons learned from past swarms here.)\n"
    );
    fs::write(swarm_dir.join("advisor.md"), advisor_md)?;

    run_git_ok(
        git_program,
        target_dir,
        &["add", ".gitignore", "README.md", ".swarm/advisor.md"],
    )?;

    ensure_git_identity(git_program, target_dir)?;

    run_git_ok(
        git_program,
        target_dir,
        &["commit", "-m", "chore: initialize repository"],
    )?;

    let branch = run_git_ok(
        git_program,
        target_dir,
        &["rev-parse", "--abbrev-ref", "HEAD"],
    )?;
    let initial_commit = run_git_ok(git_program, target_dir, &["rev-parse", "HEAD"])?;
    let path = canonicalize(target_dir).unwrap_or_else(|_| target_dir.to_path_buf());

    Ok(InitializedProject {
        name: name.to_owned(),
        path,
        branch,
        initial_commit,
        created_files: vec![
            ".gitignore".to_owned(),
            "README.md".to_owned(),
            ".swarm/advisor.md".to_owned(),
        ],
    })
}

fn init_git_repo(target_dir: &Path, git_program: &OsStr) -> Result<(), ProjectInitError> {
    let out = background_std_command(git_program)
        .args(["init", "-b", "main"])
        .current_dir(target_dir)
        .output()
        .map_err(|err| ProjectInitError::GitFailed(format!("failed to spawn git: {err}")))?;

    if out.status.success() {
        return Ok(());
    }

    // Fallback for older git versions without `git init -b <branch>`.
    run_git_ok(git_program, target_dir, &["init"])?;
    let _ = run_git_ok(
        git_program,
        target_dir,
        &["symbolic-ref", "HEAD", "refs/heads/main"],
    );
    Ok(())
}

fn ensure_git_identity(git_program: &OsStr, target_dir: &Path) -> Result<(), ProjectInitError> {
    if !run_git_ok(git_program, target_dir, &["config", "user.name"]).is_ok_and(|s| !s.is_empty()) {
        run_git_ok(
            git_program,
            target_dir,
            &["config", "user.name", "Swarm Runner"],
        )?;
    }
    if !run_git_ok(git_program, target_dir, &["config", "user.email"]).is_ok_and(|s| !s.is_empty())
    {
        run_git_ok(
            git_program,
            target_dir,
            &["config", "user.email", "swarm-runner@local"],
        )?;
    }
    Ok(())
}

fn run_git_ok(
    git_program: &OsStr,
    target_dir: &Path,
    args: &[&str],
) -> Result<String, ProjectInitError> {
    let out = background_std_command(git_program)
        .args(args)
        .current_dir(target_dir)
        .output()
        .map_err(|err| ProjectInitError::GitFailed(format!("failed to spawn git: {err}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        let detail = if stderr.is_empty() { stdout } else { stderr };
        return Err(ProjectInitError::GitFailed(format!(
            "git {} exited with {}: {detail}",
            args.join(" "),
            out.status
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "unit test assertions fail loudly")]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn rejects_file_path_and_preserves_preexisting_empty_dir_on_git_failure() {
        let tmp = TempDir::new().expect("tempdir");

        let file_path = tmp.path().join("not-a-dir");
        fs::write(&file_path, "hello").expect("write");
        let err = init_greenfield_project(&file_path, Some("valid")).expect_err("not a dir");
        assert!(matches!(err, ProjectInitError::NotADirectory(_)));

        let empty_dir = tmp.path().join("preexisting-empty");
        fs::create_dir_all(&empty_dir).expect("mkdir");
        let git_err = init_greenfield_project_with_git(
            &empty_dir,
            Some("preexisting-empty"),
            OsStr::new("git-missing-for-test"),
        )
        .expect_err("git missing");
        assert!(matches!(git_err, ProjectInitError::GitFailed(_)));
        assert!(
            empty_dir.is_dir(),
            "pre-existing empty directory must not be deleted on rollback"
        );
        assert!(fs::read_dir(&empty_dir).expect("read_dir").next().is_none());

        let nested = tmp.path().join("new-parent").join("nested-child");
        let nested_err = init_greenfield_project_with_git(
            &nested,
            Some("nested-child"),
            OsStr::new("git-missing-for-test"),
        )
        .expect_err("nested git missing");
        assert!(matches!(nested_err, ProjectInitError::GitFailed(_)));
        assert!(!tmp.path().join("new-parent").exists());
    }
}
