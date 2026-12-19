//! `gc --prune`: removing workspaces of runs that are no longer needed.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use swarm_core::ids::{RepoId, RunId};

use crate::cmd::{git, git_bool, remove_path};
use crate::error::GitError;
use crate::layout::{
    BLIND_EXPORTS_DIR, PR_BABYSIT_DIR, WorkspaceRoot, repo_id_from_path, run_branch_name,
};

/// One `<root>/<repo-id>/<run-id>/` directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceEntry {
    pub repo_id: RepoId,
    pub run_id: RunId,
    pub path: PathBuf,
    pub modified: SystemTime,
}

/// What [`prune_workspaces`] removed (or, with `dry_run`, would remove).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcReport {
    pub scanned_runs: usize,
    pub removed_dirs: Vec<PathBuf>,
    pub pruned_worktrees: Vec<PathBuf>,
    pub deleted_branches: Vec<String>,
    /// Branches of removed runs kept because they are neither merged into `HEAD` nor listed
    /// as deletable cancelled runs (their commits may still need applying).
    pub kept_branches: Vec<String>,
}

/// Lists every run directory under `layout`; folders whose names are not valid ids (and the
/// reserved `blind-exports` and `pr-babysit` folders) are skipped.
pub async fn scan_workspaces(layout: &WorkspaceRoot) -> Result<Vec<WorkspaceEntry>, GitError> {
    let mut found = Vec::new();
    for (repo_name, repo_dir) in subdirs(layout.path()).await? {
        let Ok(repo_id) = RepoId::parse(&repo_name) else {
            continue;
        };
        if repo_name == BLIND_EXPORTS_DIR || repo_name == PR_BABYSIT_DIR {
            continue;
        }
        for (run_name, path) in subdirs(&repo_dir).await? {
            let Ok(run_id) = RunId::parse(&run_name) else {
                continue;
            };
            let modified = tokio::fs::metadata(&path).await?.modified()?;
            found.push(WorkspaceEntry {
                repo_id: repo_id.clone(),
                run_id,
                path,
                modified,
            });
        }
    }
    found.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(found)
}

async fn subdirs(dir: &Path) -> Result<Vec<(String, PathBuf)>, GitError> {
    let mut out = Vec::new();
    let mut entries = match tokio::fs::read_dir(dir).await {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e.into()),
    };
    while let Some(entry) = entries.next_entry().await? {
        if entry.file_type().await?.is_dir() {
            out.push((
                entry.file_name().to_string_lossy().into_owned(),
                entry.path(),
            ));
        }
    }
    Ok(out)
}

/// Removes run directories (and their blind exports) not in `active_runs` (and, with
/// `older_than_days`, not modified in that many days), then for each of `repo_paths` prunes
/// worktree registrations that pointed into them (or anywhere already gone).
///
/// A removed run's `swarm/<run-id>` branch of a matching repo is deleted only when it is
/// already an ancestor of that repo's `HEAD` (merged or applied) or the run is listed in
/// `deletable_cancelled_runs`; any other branch (say, a finished run not applied yet) is kept
/// and reported in `kept_branches`. `dry_run` reports without changing anything.
pub async fn prune_workspaces(
    layout: &WorkspaceRoot,
    active_runs: &BTreeSet<RunId>,
    deletable_cancelled_runs: &BTreeSet<RunId>,
    repo_paths: &[PathBuf],
    older_than_days: Option<u32>,
    dry_run: bool,
) -> Result<GcReport, GitError> {
    let entries = scan_workspaces(layout).await?;
    let cutoff = older_than_days.map(|d| {
        let age = Duration::from_secs(u64::from(d) * 86_400);
        SystemTime::now()
            .checked_sub(age)
            .unwrap_or(SystemTime::UNIX_EPOCH)
    });
    let mut report = GcReport {
        scanned_runs: entries.len(),
        ..GcReport::default()
    };
    let mut removed = Vec::new();
    let worktree_guard = crate::workspaces::lock_worktrees().await;
    for entry in entries {
        if active_runs.contains(&entry.run_id) || cutoff.is_some_and(|c| entry.modified > c) {
            continue;
        }
        let canonical = std::fs::canonicalize(&entry.path)?;
        if !dry_run {
            remove_path(&entry.path).await?;
            remove_path(&layout.blind_export_dir(&entry.repo_id, &entry.run_id)).await?;
        }
        report.removed_dirs.push(entry.path.clone());
        removed.push((entry, canonical));
    }
    for repo in repo_paths {
        let repo_id = repo_id_from_path(repo)?;
        let dirs: Vec<&Path> = removed
            .iter()
            .filter(|(e, _)| e.repo_id == repo_id)
            .map(|(_, c)| c.as_path())
            .collect();
        report
            .pruned_worktrees
            .extend(stale_worktrees(repo, &dirs).await?);
        if !dry_run {
            git(repo, &["worktree", "prune"]).await?;
        }
        for (entry, _) in removed.iter().filter(|(e, _)| e.repo_id == repo_id) {
            let branch = run_branch_name(&entry.run_id);
            let full = format!("refs/heads/{branch}");
            if !git_bool(repo, &["show-ref", "--verify", "--quiet", &full]).await? {
                continue;
            }
            let landed = git_bool(repo, &["merge-base", "--is-ancestor", &full, "HEAD"]).await?;
            if !landed && !deletable_cancelled_runs.contains(&entry.run_id) {
                report.kept_branches.push(branch);
                continue;
            }
            if !dry_run {
                git(repo, &["update-ref", "-d", &full]).await?;
            }
            report.deleted_branches.push(branch);
        }
    }
    drop(worktree_guard);
    Ok(report)
}

/// Registered worktrees of `repo` that live under one of `removed` or are already missing.
async fn stale_worktrees(repo: &Path, removed: &[&Path]) -> Result<Vec<PathBuf>, GitError> {
    let listing = git(repo, &["worktree", "list", "--porcelain"]).await?;
    Ok(listing
        .lines()
        .filter_map(|l| l.strip_prefix("worktree "))
        .map(PathBuf::from)
        .filter(|p| match std::fs::canonicalize(p) {
            Ok(real) => removed.iter().any(|r| real.starts_with(r)),
            Err(_missing) => true,
        })
        .collect())
}
