//! The public receipt and the owner-only apply and PR paths use the same
//! accepted result. Never infer a trusted result from a mutable branch name.
use std::{collections::BTreeSet, path::Path};

use crate::{error::EngineError, manager::EngineManager};
use swarm_core::{
    ids::{CommitSha, RunId},
    scheduler::{RunSnapshot, RunState},
    ticket::TicketState,
};
use swarm_git::tree::{changed_files_between, compute_code_tree_oid, hash_spec_files, rev_parse};
use swarm_store::{HubRunEntry, HubStore};

fn changed() -> EngineError {
    EngineError::Conflict("approved revision or evidence changed".into())
}

/// A read of an unlanded receipt and every owner delivery action require
/// the same live grant. History remains readable after a completed landing.
pub(crate) async fn check_current_scope(
    home: &Path,
    path: &Path,
    binding: &swarm_store::execution::Binding,
) -> Result<(), EngineError> {
    let context = crate::actions::resources::context(binding)?;
    let policy = serde_json::from_value(binding.policy["policy"].clone())?;
    crate::rigour_floor::revalidate_binding(home, path, binding, &context, &policy, None).await?;
    Ok(())
}

/// Only the exact approved starting point permits a new publication.
/// Git can also prove that an earlier operation already landed the tested head.
pub(crate) enum Target {
    AtBase(CommitSha),
    Contains(CommitSha),
    Moved,
}

impl EngineManager {
    /// Only owner actions consume this method. Reading evidence never grants
    /// publication permission. Unscoped historical runs keep their old rules.
    pub async fn reviewed_result(&self, run: &RunId) -> Result<Option<CommitSha>, EngineError> {
        match self.reviewed_target(run).await? {
            None => Ok(None),
            Some(Target::AtBase(head)) => Ok(Some(head)),
            Some(Target::Contains(_) | Target::Moved) => Err(changed()),
        }
    }

    pub(crate) async fn reviewed_target(&self, run: &RunId) -> Result<Option<Target>, EngineError> {
        let snap = self.snapshot(run).await?;
        let id = run.clone();
        let record = self.hub().execution_read(move |r| r.by_run(&id)).await?;
        crate::approved_design::check_snapshot(&snap, record.as_ref().map(|r| &r.binding))?;
        if let Some(record) = &record {
            let bound = record.binding.rigour_binding_or_legacy()?;
            if snap.delivery_scope != bound.delivery_scope {
                return Err(changed());
            }
            if bound.delivery_scope.is_some() {
                crate::rigour_floor::check_snapshot(&snap, &bound, false)?;
            }
        }
        let Some(scope) = &snap.delivery_scope else {
            return Ok(None);
        };
        let entry = self.get_run(run).await?;
        let repo = self
            .hub()
            .get_repo(&entry.repo_id)
            .await?
            .ok_or_else(changed)?;
        let path = Path::new(&repo.path);
        if let Some(record) = &record {
            check_current_scope(&self.options().hub_home, path, &record.binding).await?;
        } else {
            let bound = crate::rigour_floor::resolve_ordinary_floor(
                crate::rigour_floor::OrdinaryFloorRequest {
                    hub_home: &self.options().hub_home,
                    repo_path: path,
                    repo_id: &entry.repo_id,
                    base_sha: &entry.base_sha,
                    requested: entry.rigour,
                },
            )
            .await?;
            crate::rigour_floor::check_snapshot(&snap, &bound, false)?;
        }
        if snap.delivery_blocker().is_some() || entry.base_sha != scope.base_sha {
            return Err(changed());
        }
        verify_repository(self.hub(), &snap, &entry).await.map(Some)
    }
}

pub(crate) async fn verify_repository(
    hub: &HubStore,
    snap: &RunSnapshot,
    entry: &HubRunEntry,
) -> Result<Target, EngineError> {
    let scope = snap.delivery_scope.as_ref().ok_or_else(changed)?;
    let repo = hub.get_repo(&snap.repo_id).await?.ok_or_else(changed)?;
    let path = Path::new(&repo.path);
    let head = snap.run_root_head.as_ref().ok_or_else(changed)?;
    let tree = snap.code_tree_oid.as_ref().ok_or_else(changed)?;
    if snap.state != RunState::Completed
        || entry.state != RunState::Completed
        || snap.run_id != entry.id
        || snap.repo_id != entry.repo_id
        || entry.rigour != snap.rigour
        || entry.base_sha != scope.base_sha
        || entry.base_sha == *head
        || compute_code_tree_oid(path, head.as_str()).await? != *tree
        || !crate::gitx::is_ancestor(path, &entry.base_sha, head).await?
    {
        return Err(changed());
    }
    // A complete coverage claim must also describe the actual diff, including
    // generated entries. Never trust just the reviewer's file count.
    let files = changed_files_between(path, entry.base_sha.as_str(), head.as_str()).await?;
    if let Some(design) = &snap.approved_design {
        design
            .check_changed_paths(&files)
            .map_err(|_err| changed())?;
    }
    let files = files.into_iter().collect::<BTreeSet<_>>();
    let round = snap.council.as_ref().ok_or_else(changed)?;
    for review in round.judge_coverage.values() {
        if review
            .reviewed_files
            .iter()
            .chain(&review.generated_files)
            .cloned()
            .collect::<BTreeSet<_>>()
            != files
        {
            return Err(changed());
        }
    }
    for ticket in snap
        .tickets
        .iter()
        .filter(|t| t.state == TicketState::Merged)
    {
        let merged = ticket.merged_sha.as_ref().ok_or_else(changed)?;
        if *merged == entry.base_sha || !crate::gitx::is_ancestor(path, merged, head).await? {
            return Err(changed());
        }
    }
    let mut paths = crate::merge::locked_spec_paths(snap);
    if let Some(tests) = snap.characterization() {
        paths.extend(tests.keys().cloned());
    }
    let blobs = hash_spec_files(path, head.as_str(), &paths).await?;
    if paths.iter().any(|p| {
        blobs.get(p).is_none_or(|oid| {
            snap.characterization()
                .and_then(|t| t.get(p))
                .or_else(|| snap.current_spec_file_hashes.get(p))
                .is_none_or(|expected| expected != oid.as_str())
        })
    }) {
        return Err(changed());
    }
    // A branch name is mutable. Require it before a new action but rely on
    // the tested object and target ancestry for historical proof, even after
    // an external PR merge has removed the ephemeral source branch.
    let tip = rev_parse(path, &format!("refs/heads/{}", entry.base_branch)).await?;
    if crate::gitx::is_ancestor(path, head, &tip).await? {
        return Ok(Target::Contains(tip));
    }
    if rev_parse(path, &format!("refs/heads/{}", entry.run_branch)).await? != *head {
        return Err(changed());
    }
    if tip == entry.base_sha {
        Ok(Target::AtBase(head.clone()))
    } else {
        Ok(Target::Moved)
    }
}
