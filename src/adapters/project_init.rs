use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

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
    _target_dir: &Path,
    _project_name: Option<&str>,
    _git_program: &OsStr,
) -> Result<InitializedProject, ProjectInitError> {
    todo!("init_greenfield_project_with_git")
}
