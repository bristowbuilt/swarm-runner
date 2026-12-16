//! `.git`-free snapshots of a revision for blind judges.

use std::path::{Path, PathBuf};

use crate::cmd::{TempPath, git_env, remove_path, utf8};
use crate::error::GitError;
use crate::tree::rev_parse;
use crate::workspaces::RunWorkspaces;

/// A plain directory holding a revision's files and no git metadata. Deleted on
/// [`cleanup`](Self::cleanup) or (best effort) on drop.
#[derive(Debug)]
pub struct BlindExport {
    path: PathBuf,
    armed: bool,
}

impl BlindExport {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Deletes the export directory.
    pub async fn cleanup(mut self) -> Result<(), GitError> {
        self.armed = false;
        remove_path(&self.path).await
    }
}

impl Drop for BlindExport {
    fn drop(&mut self) {
        if self.armed {
            let _ignored = std::fs::remove_dir_all(&self.path);
        }
    }
}

impl RunWorkspaces {
    /// Writes the files of `rev` to `<blind_export_root>/<export_id>/` via a throwaway index
    /// (`read-tree` + `checkout-index`). Git never writes a `.git` entry from a tree, and any
    /// entry named `.git` (any case) is still swept afterwards, so the export cannot reveal
    /// history, branches or authorship. A symlink resolving outside the export (or dangling)
    /// fails the export with [`GitError::InvalidPath`], so a judge can never be led out of it.
    pub async fn export_blind_tree(
        &self,
        rev: &str,
        export_id: &str,
    ) -> Result<BlindExport, GitError> {
        let valid = !export_id.is_empty()
            && export_id.len() <= 64
            && export_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            && !export_id.starts_with('-');
        if !valid {
            return Err(GitError::InvalidPath(format!("export id {export_id:?}")));
        }
        let path = self.blind_export_root().join(export_id);
        if tokio::fs::symlink_metadata(&path).await.is_ok() {
            return Err(GitError::InvalidPath(format!(
                "blind export already exists: {}",
                path.display()
            )));
        }
        let sha = rev_parse(&self.repo_path, rev).await?;
        tokio::fs::create_dir_all(&path).await?;
        let export = BlindExport { path, armed: true };
        let index = TempPath::new("blind-index")?;
        let env = [("GIT_INDEX_FILE", utf8(index.path())?)];
        git_env(&self.repo_path, &["read-tree", sha.as_str()], &env).await?;
        let prefix = format!("--prefix={}/", utf8(&export.path)?);
        git_env(
            &self.repo_path,
            &["checkout-index", "-a", "-f", prefix.as_str()],
            &env,
        )
        .await?;
        sweep_git_entries(&export.path).await?;
        Ok(export)
    }
}

/// Removes every entry named `.git` (case-insensitive) under `root`, never following symlinks,
/// and fails closed on any symlink whose target is missing or resolves outside `root`.
async fn sweep_git_entries(root: &Path) -> Result<(), GitError> {
    let real_root = tokio::fs::canonicalize(root).await?;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let mut entries = tokio::fs::read_dir(&dir).await?;
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            let kind = entry.file_type().await?;
            if entry.file_name().eq_ignore_ascii_case(".git") {
                remove_path(&path).await?;
            } else if kind.is_symlink() {
                let inside = tokio::fs::canonicalize(&path)
                    .await
                    .is_ok_and(|target| target.starts_with(&real_root));
                if !inside {
                    return Err(GitError::InvalidPath(format!(
                        "blind export symlink {} escapes the export",
                        path.display()
                    )));
                }
            } else if kind.is_dir() {
                stack.push(path);
            }
        }
    }
    Ok(())
}
