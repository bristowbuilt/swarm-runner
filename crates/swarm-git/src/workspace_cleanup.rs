//! Best-effort cleanup of builder worktrees and their sibling build caches
//! (`<worktree>.target`, `<worktree>.swift-build`), plus the `.build` staging exclusions.

use std::path::{Path, PathBuf};

use swarm_core::ids::TicketId;

use crate::cmd::remove_path;
use crate::error::GitError;
use crate::workspaces::{RunWorkspaces, prune_worktrees, target_dir_for_check_worktree};

/// Pathspecs that keep `SwiftPM` `.build` directories (top-level and nested) out of staging.
pub(crate) const BUILD_DIR_EXCLUDES: [&str; 4] = [
    ":(exclude).build",
    ":(exclude,glob).build/**",
    ":(exclude,glob)**/.build",
    ":(exclude,glob)**/.build/**",
];

/// Sibling `SwiftPM` scratch path for one isolated check worktree (`<worktree>.swift-build`).
pub fn swift_scratch_dir_for_check_worktree(worktree: &Path) -> PathBuf {
    let mut os = worktree.as_os_str().to_os_string();
    os.push(".swift-build");
    PathBuf::from(os)
}

/// Removes the sibling cache directories of `worktree` (not the worktree itself).
pub(crate) async fn remove_sibling_caches(worktree: &Path) -> Result<(), GitError> {
    remove_path(&target_dir_for_check_worktree(worktree)).await?;
    remove_path(&swift_scratch_dir_for_check_worktree(worktree)).await
}

/// Blocking variant for `Drop` impls; errors are ignored.
pub(crate) fn remove_sibling_caches_blocking(worktree: &Path) {
    let _ = std::fs::remove_dir_all(target_dir_for_check_worktree(worktree));
    let _ = std::fs::remove_dir_all(swift_scratch_dir_for_check_worktree(worktree));
}

impl RunWorkspaces {
    /// Prepares a fresh `SWARM_SWIFT_SCRATCH_DIR` owned by `worktree` (`<worktree>.swift-build`).
    pub async fn prepare_check_swift_scratch_dir(
        &self,
        worktree: &Path,
    ) -> Result<PathBuf, GitError> {
        let dir = swift_scratch_dir_for_check_worktree(worktree);
        tokio::fs::create_dir_all(&dir).await?;
        Ok(dir)
    }

    /// Best-effort sweep of every `builders/*` worktree and sibling cache; `run-root` is never
    /// touched. Call only when no task is running in the builders. Returns how many worktrees
    /// were removed.
    pub async fn sweep_builder_worktrees(&self) -> usize {
        let Ok(mut entries) = tokio::fs::read_dir(self.builders_dir()).await else {
            return 0;
        };
        let (mut paths, mut caches) = (Vec::new(), Vec::new());
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            // Caches are siblings inside `builders/`; they go with their worktree below.
            if path
                .extension()
                .is_some_and(|e| e == "target" || e == "swift-build")
            {
                caches.push(path);
            } else {
                paths.push(path);
            }
        }
        let mut removed = 0;
        for path in paths {
            let removed_ok = match remove_path(&path).await {
                Ok(()) => true,
                Err(e) => {
                    tracing::warn!(error = %e, path = %path.display(), "builder sweep failed");
                    false
                }
            };
            if let Err(e) = remove_sibling_caches(&path).await {
                tracing::warn!(error = %e, path = %path.display(), "cache sweep failed");
            }
            removed += usize::from(removed_ok);
        }
        for cache in caches {
            let _ = remove_path(&cache).await;
        }
        if let Err(e) = prune_worktrees(&self.repo_path).await {
            tracing::warn!(error = %e, "worktree prune failed after builder sweep");
        }
        removed
    }

    /// Removes `builders/<ticket>` and its sibling caches; failures are logged, never returned.
    pub async fn remove_ticket_worktree_best_effort(&self, ticket_id: &TicketId) {
        if let Err(e) = self.remove_ticket_worktree(ticket_id).await {
            tracing::warn!(error = %e, ticket = %ticket_id, "cannot remove builder worktree");
        }
    }
}
