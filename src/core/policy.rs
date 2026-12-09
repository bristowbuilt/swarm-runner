use crate::core::board::MemberRecord;
use crate::core::checks::normalize_rel_path;
use crate::core::error::CoreError;
use crate::core::types::{MemberName, MemberState, RoleId, WorkflowMode, WorkspaceMode};

/// Enforces Antigravity's minimal RBAC physics:
/// - Coordinator can `title`, `kill` any worker, and `model`-switch any member.
/// - Coordinator can add any role the run's workflow mode allows; workers can add only helpers,
///   and only where the mode allows helpers.
/// - Workers can `kill` ONLY helpers they added, and `model`-switch ONLY themselves or helpers
///   they added.
/// - Killed members are permanent and cannot be revived or model-switched.
pub fn authorize_set_title(actor: &MemberName) -> Result<(), CoreError> {
    if actor.is_coordinator() {
        Ok(())
    } else {
        Err(CoreError::PermissionDenied {
            actor: actor.to_string(),
            action: "swarm.title",
            reason: "only coordinator may set swarm title".to_owned(),
        })
    }
}

pub fn authorize_set_plan(actor: &MemberName) -> Result<(), CoreError> {
    if actor.is_coordinator() {
        Ok(())
    } else {
        Err(CoreError::PermissionDenied {
            actor: actor.to_string(),
            action: "swarm.plan",
            reason: "only coordinator may update swarm plan".to_owned(),
        })
    }
}

pub fn authorize_kill(actor: &MemberName, target: &MemberRecord) -> Result<(), CoreError> {
    if target.name.is_coordinator() {
        return Err(CoreError::PermissionDenied {
            actor: actor.to_string(),
            action: "swarm.kill",
            reason: "coordinator cannot be killed".to_owned(),
        });
    }
    if !(actor.is_coordinator() || target.parent.as_ref() == Some(actor)) {
        return Err(CoreError::PermissionDenied {
            actor: actor.to_string(),
            action: "swarm.kill",
            reason: format!("only coordinator or parent may kill '@{}'", target.name),
        });
    }
    if target.state == MemberState::Killed {
        return Err(CoreError::MemberKilled {
            name: target.name.clone(),
        });
    }
    Ok(())
}

pub fn authorize_model_switch(actor: &MemberName, target: &MemberRecord) -> Result<(), CoreError> {
    if !(actor.is_coordinator() || actor == &target.name || target.parent.as_ref() == Some(actor)) {
        return Err(CoreError::PermissionDenied {
            actor: actor.to_string(),
            action: "swarm.model",
            reason: format!(
                "only coordinator, self, or parent may switch model for '@{}'",
                target.name
            ),
        });
    }
    if target.state == MemberState::Killed {
        return Err(CoreError::MemberKilled {
            name: target.name.clone(),
        });
    }
    if target.state == MemberState::Working && actor != &target.name {
        return Err(CoreError::MemberBusy {
            name: target.name.clone(),
        });
    }
    Ok(())
}

pub fn authorize_add_worker(
    actor: &MemberName,
    role: RoleId,
    mode: WorkflowMode,
) -> Result<(), CoreError> {
    if !mode.allowed_roles().contains(&role) {
        return Err(CoreError::PermissionDenied {
            actor: actor.to_string(),
            action: "swarm.add",
            reason: format!(
                "workflow mode '{}' does not allow role '{}'; allowed roles: {}",
                mode.as_str(),
                role.as_str(),
                mode.allowed_roles_list()
            ),
        });
    }
    if !actor.is_coordinator() && role != RoleId::Helper {
        return Err(CoreError::PermissionDenied {
            actor: actor.to_string(),
            action: "swarm.add",
            reason: format!(
                "only the coordinator may add a '{}'; workers may add only 'helper'",
                role.as_str()
            ),
        });
    }
    Ok(())
}

/// Only the coordinator may widen a worker's `owned_paths`, and only while the worker is alive:
/// a worker widening its own fence would defeat the fence.
pub fn authorize_add_owned_paths(
    actor: &MemberName,
    target: &MemberRecord,
) -> Result<(), CoreError> {
    if !actor.is_coordinator() {
        return Err(CoreError::PermissionDenied {
            actor: actor.to_string(),
            action: "swarm.own",
            reason: "only coordinator may change a member's owned_paths".to_owned(),
        });
    }
    if target.state == MemberState::Killed {
        return Err(CoreError::MemberKilled {
            name: target.name.clone(),
        });
    }
    Ok(())
}

/// `owned_paths` are globs relative to the repository; one that is absolute or climbs out with
/// `..` would fence files outside it, and one that is empty once the fence has normalised it
/// would be dropped there without a word. Shared by `swarm.add` and `swarm.own`.
pub fn validate_owned_paths(paths: &[String]) -> Result<(), CoreError> {
    for raw in paths {
        let p = normalize_rel_path(raw);
        let has_drive = matches!(p.as_bytes(), [d, b':', ..] if d.is_ascii_alphabetic());
        if p.is_empty() || p.starts_with('/') || has_drive || p.split('/').any(|part| part == "..")
        {
            return Err(CoreError::InvalidConfig(format!(
                "owned_paths entry '{raw}' must be a path inside the repository, without '..'"
            )));
        }
    }
    Ok(())
}

/// Returns `true` iff `role` edits repository files and must run in an isolated git worktree
/// unless the owner explicitly consents to `workspace: "inherit"`.
pub const fn role_requires_worktree(role: RoleId) -> bool {
    matches!(role, RoleId::Builder | RoleId::Tester)
}

/// Enforces that builder/tester roles never silently fall back to `WorkspaceMode::Inherit` in a
/// git repository without explicit owner consent.
pub fn authorize_workspace_mode(
    actor: &MemberName,
    role: RoleId,
    workspace: WorkspaceMode,
    is_git_repo: bool,
    inherit_consented: bool,
) -> Result<(), CoreError> {
    if is_git_repo
        && workspace == WorkspaceMode::Inherit
        && role_requires_worktree(role)
        && !inherit_consented
    {
        return Err(CoreError::PermissionDenied {
            actor: actor.to_string(),
            action: "swarm.add",
            reason: format!(
                "role '{}' requires an isolated git worktree and cannot fall back to workspace 'inherit' without explicit owner consent; an owner Decision Card has been raised — wait for owner approval instead of retrying",
                role.as_str()
            ),
        });
    }
    Ok(())
}

/// Pure inputs describing the checkout state at run completion when evaluating whether
/// consented-fallback PR-per-swarm may safely branch from `HEAD` and push to `origin`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FallbackPrContext {
    pub inherit_consented: bool,
    pub run_start_sha: Option<String>,
    pub current_head_sha: Option<String>,
    pub start_is_ancestor_of_head: bool,
    pub working_tree_dirty: bool,
    pub current_branch: Option<String>,
    pub run_base_branch: Option<String>,
    pub commits_since_start: Vec<String>,
    pub non_run_commits: Vec<String>,
}

/// Machine-checkable reason why consented-fallback PR-per-swarm refused to auto-push `HEAD`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FallbackPrUnsafeReason {
    MissingRunStartSha,
    MissingHeadSha,
    DirtyWorkingTree,
    BranchChangedOrDetached,
    HeadDivergedFromStart,
    NoCommitsSinceStart,
    NonRunCommitsPresent,
}

/// Pure decision returned by [`evaluate_fallback_pr_safety`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FallbackPrDecision {
    NotConsented,
    SafeToBranchAndPush {
        head_sha: String,
        commit_count: usize,
    },
    Unsafe {
        reason: FallbackPrUnsafeReason,
        detail: String,
    },
}

/// Evaluates whether a consented-inherit run can safely create `swarm/<run>-<slug>` from `HEAD`
/// and push it, or must refuse to push and fail loudly with a Decision Card.
pub fn evaluate_fallback_pr_safety(ctx: &FallbackPrContext) -> FallbackPrDecision {
    if !ctx.inherit_consented {
        return FallbackPrDecision::NotConsented;
    }
    let Some(start_sha) = ctx
        .run_start_sha
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    else {
        return FallbackPrDecision::Unsafe {
            reason: FallbackPrUnsafeReason::MissingRunStartSha,
            detail: "Run starting commit (base_sha) is missing; cannot isolate the run's commits safely.".to_owned(),
        };
    };
    let Some(head_sha) = ctx
        .current_head_sha
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    else {
        return FallbackPrDecision::Unsafe {
            reason: FallbackPrUnsafeReason::MissingHeadSha,
            detail: "Current repository HEAD commit could not be resolved.".to_owned(),
        };
    };
    if ctx.working_tree_dirty {
        return FallbackPrDecision::Unsafe {
            reason: FallbackPrUnsafeReason::DirtyWorkingTree,
            detail: "Working tree has uncommitted tracked changes; refusing to branch and push automatically.".to_owned(),
        };
    }
    if ctx.current_branch.is_none()
        || (ctx.run_base_branch.is_some() && ctx.current_branch != ctx.run_base_branch)
    {
        return FallbackPrDecision::Unsafe {
            reason: FallbackPrUnsafeReason::BranchChangedOrDetached,
            detail: match (&ctx.current_branch, &ctx.run_base_branch) {
                (None, _) => {
                    "Repository HEAD is detached; refusing to auto-branch and push.".to_owned()
                }
                (Some(cur), Some(base)) => format!(
                    "Repository switched from '{base}' to '{cur}' during the run; refusing to auto-branch and push."
                ),
                (Some(_), None) => {
                    "Repository branch state changed; refusing to auto-branch and push.".to_owned()
                }
            },
        };
    }
    if !ctx.start_is_ancestor_of_head {
        return FallbackPrDecision::Unsafe {
            reason: FallbackPrUnsafeReason::HeadDivergedFromStart,
            detail: "Current HEAD does not contain the run's starting commit (history diverged or was rewritten).".to_owned(),
        };
    }
    if head_sha == start_sha || ctx.commits_since_start.is_empty() {
        return FallbackPrDecision::Unsafe {
            reason: FallbackPrUnsafeReason::NoCommitsSinceStart,
            detail: "No new commits were found on HEAD since the run started.".to_owned(),
        };
    }
    if !ctx.non_run_commits.is_empty() {
        return FallbackPrDecision::Unsafe {
            reason: FallbackPrUnsafeReason::NonRunCommitsPresent,
            detail: format!(
                "HEAD contains {} commit(s) outside the run's approved commits; refusing to push unrelated commits automatically.",
                ctx.non_run_commits.len()
            ),
        };
    }
    FallbackPrDecision::SafeToBranchAndPush {
        head_sha: head_sha.to_owned(),
        commit_count: ctx.commits_since_start.len(),
    }
}

/// Formats the PR body advisory note recommending a merge commit (not squash) when the owner's
/// local `base_branch` already holds the run's commits.
pub fn format_local_base_merge_advice(base_branch: &str) -> String {
    let base = base_branch.trim();
    let base = if base.is_empty() { "main" } else { base };
    format!(
        "> **Merge advice:** Local `{base}` already holds these commits from consented checkout fallback. Prefer a **merge commit** (avoid squash) when merging this PR so local `{base}` stays aligned with `origin/{base}`."
    )
}
