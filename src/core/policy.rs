use crate::core::board::MemberRecord;
use crate::core::checks::normalize_rel_path;
use crate::core::error::CoreError;
use crate::core::types::{MemberName, MemberState, RoleId, WorkflowMode};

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
