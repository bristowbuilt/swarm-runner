//! Council runtime adapters: detached `.swarm/`-free blind snapshot materialization.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use thiserror::Error;
use uuid::Uuid;

/// Errors raised while preparing blind council snapshots or running council adapter steps.
#[derive(Debug, Error)]
pub enum CouncilAdapterError {
    #[error("I/O error in council adapter: {0}")]
    Io(#[from] std::io::Error),
    #[error("git error in council adapter: {0}")]
    Git(String),
    #[error("council adapter operation not implemented: {0}")]
    Unimplemented(&'static str),
}

/// Detached read-only snapshot of `commit_ref` with `.swarm/` physically excluded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlindSnapshot {
    pub root: PathBuf,
    pub commit_sha: String,
}

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn run_git_capture(
    repo_root: &Path,
    args: &[&str],
    index_file: Option<&Path>,
) -> Result<String, CouncilAdapterError> {
    let mut cmd = Command::new("git");
    cmd.args(args).current_dir(repo_root);
    if let Some(idx) = index_file {
        cmd.env("GIT_INDEX_FILE", idx);
    }
    let output = cmd.output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(CouncilAdapterError::Git(format!(
            "git {} failed (exit {:?}): {stderr}",
            args.join(" "),
            output.status.code()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn strip_forbidden_dirs_recursive(dir: &Path) -> Result<(), std::io::Error> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let meta = fs::symlink_metadata(&path)?;
        if name_str.eq_ignore_ascii_case(".swarm") || name_str.eq_ignore_ascii_case(".git") {
            if meta.is_dir() && !meta.file_type().is_symlink() {
                fs::remove_dir_all(&path)?;
            } else {
                fs::remove_file(&path)?;
            }
            continue;
        }
        if meta.is_dir() && !meta.file_type().is_symlink() {
            strip_forbidden_dirs_recursive(&path)?;
        }
    }
    Ok(())
}

/// Materializes a clean detached snapshot of `commit_ref` into `dest_dir` with `.swarm/`
/// physically excluded/removed so blind judges cannot access `run.db`, `plan.json`,
/// `notes/*.md`, `.swarm/advisor.md`, or board chatter.
pub fn materialize_blind_snapshot(
    repo_root: &Path,
    commit_ref: &str,
    dest_dir: &Path,
) -> Result<BlindSnapshot, CouncilAdapterError> {
    let trimmed_ref = commit_ref.trim();
    if trimmed_ref.is_empty() {
        return Err(CouncilAdapterError::Git(
            "commit_ref must not be empty".to_owned(),
        ));
    }
    let rev_spec = format!("{trimmed_ref}^{{commit}}");
    let commit_sha = run_git_capture(repo_root, &["rev-parse", "--verify", &rev_spec], None)?;
    if commit_sha.is_empty() {
        return Err(CouncilAdapterError::Git(format!(
            "failed to resolve commit_ref '{trimmed_ref}'"
        )));
    }

    if dest_dir.exists() {
        fs::remove_dir_all(dest_dir)?;
    }
    fs::create_dir_all(dest_dir)?;

    let abs_dest = crate::adapters::platform::canonicalize(dest_dir)
        .unwrap_or_else(|_| dest_dir.to_path_buf());
    let mut prefix = abs_dest.to_string_lossy().replace('\\', "/");
    if !prefix.ends_with('/') {
        prefix.push('/');
    }

    let tmp_idx = std::env::temp_dir().join(format!(
        "swarm-blind-index-{}-{}.idx",
        std::process::id(),
        Uuid::new_v4()
    ));
    let _idx_guard = TempFileGuard(tmp_idx.clone());

    let extract_res = (|| -> Result<(), CouncilAdapterError> {
        run_git_capture(repo_root, &["read-tree", &commit_sha], Some(&tmp_idx))?;
        let prefix_arg = format!("--prefix={prefix}");
        run_git_capture(
            repo_root,
            &["checkout-index", "-a", "-f", &prefix_arg],
            Some(&tmp_idx),
        )?;
        strip_forbidden_dirs_recursive(dest_dir)?;
        Ok(())
    })();

    if let Err(err) = extract_res {
        let _ = fs::remove_dir_all(dest_dir);
        return Err(err);
    }

    Ok(BlindSnapshot {
        root: dest_dir.to_path_buf(),
        commit_sha,
    })
}

/// Allocates a fresh blind-snapshot directory strictly OUTSIDE `repo_root` (under the OS temp
/// directory's `swarm-runner-council-snapshots/` folder) so walking up from the snapshot can never
/// reach `repo_root/.git` or `<repo>/.swarm/runs/.../run.db`.
pub fn allocate_blind_snapshot_dir(
    repo_root: &Path,
    run_dir: &Path,
    label: &str,
) -> Result<PathBuf, CouncilAdapterError> {
    let base = std::env::temp_dir().join("swarm-runner-council-snapshots");
    fs::create_dir_all(&base)?;
    let run_slug: String = run_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("run")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let dir_name = format!("{run_slug}-{label}-{}", Uuid::new_v4().simple());
    let candidate = base.join(dir_name);
    let canon_repo = crate::adapters::platform::canonicalize(repo_root)
        .unwrap_or_else(|_| repo_root.to_path_buf());
    let canon_base =
        crate::adapters::platform::canonicalize(&base).unwrap_or_else(|_| base.clone());
    if canon_base.starts_with(&canon_repo) {
        return Err(CouncilAdapterError::Git(format!(
            "refusing to create blind snapshot inside repo_root '{}'",
            canon_repo.display()
        )));
    }
    Ok(candidate)
}

fn clear_dir_children(dir: &Path) -> Result<(), std::io::Error> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_dir() && !meta.file_type().is_symlink() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// Refreshes an existing blind snapshot directory **in place** (preserving the directory path and
/// inode so an already-spawned judge actor whose `cwd` is `existing_dir` immediately sees the
/// updated fixed files). Materializes into a sibling staging directory first so a git failure
/// never corrupts or empties `existing_dir`.
pub fn refresh_blind_snapshot_in_place(
    repo_root: &Path,
    commit_ref: &str,
    existing_dir: &Path,
) -> Result<BlindSnapshot, CouncilAdapterError> {
    if !existing_dir.is_dir() {
        return materialize_blind_snapshot(repo_root, commit_ref, existing_dir);
    }
    let parent = existing_dir.parent().ok_or_else(|| {
        CouncilAdapterError::Git(format!(
            "blind snapshot '{}' has no parent directory",
            existing_dir.display()
        ))
    })?;
    let staging = parent.join(format!(".council-staging-{}", Uuid::new_v4().simple()));
    let staged = materialize_blind_snapshot(repo_root, commit_ref, &staging)?;

    let swap_res = (|| -> Result<(), std::io::Error> {
        clear_dir_children(existing_dir)?;
        for entry in fs::read_dir(&staging)? {
            let entry = entry?;
            let dest = existing_dir.join(entry.file_name());
            fs::rename(entry.path(), dest)?;
        }
        Ok(())
    })();

    let _ = fs::remove_dir_all(&staging);
    swap_res?;

    Ok(BlindSnapshot {
        root: existing_dir.to_path_buf(),
        commit_sha: staged.commit_sha,
    })
}

/// Materializes a clean detached snapshot of `commit_ref` into `dest_dir` with `.swarm/`
/// physically excluded, and when `base_ref` is `Some(base)` and valid, emits
/// `.council-diff/CHANGED_FILES.txt` and `.council-diff/DIFF.patch` for `base..commit_sha`
/// strictly excluding `.swarm/**`.
pub fn materialize_blind_snapshot_with_base(
    _repo_root: &Path,
    _base_ref: Option<&str>,
    _commit_ref: &str,
    _dest_dir: &Path,
) -> Result<BlindSnapshot, CouncilAdapterError> {
    Err(CouncilAdapterError::Unimplemented(
        "materialize_blind_snapshot_with_base",
    ))
}

/// Refreshes an existing blind snapshot directory **in place** while regenerating
/// `.council-diff/CHANGED_FILES.txt` and `.council-diff/DIFF.patch` against `base_ref`
/// (strictly excluding `.swarm/**`).
pub fn refresh_blind_snapshot_with_base_in_place(
    _repo_root: &Path,
    _base_ref: Option<&str>,
    _commit_ref: &str,
    _existing_dir: &Path,
) -> Result<BlindSnapshot, CouncilAdapterError> {
    Err(CouncilAdapterError::Unimplemented(
        "refresh_blind_snapshot_with_base_in_place",
    ))
}
