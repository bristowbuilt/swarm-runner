//! Bounded, justified fence expansion (`TicketFenceExpanded`) enforced purely in the scheduler.

use std::collections::BTreeSet;

use crate::error::CoreError;
use crate::ids::TicketId;
use crate::paths::{
    is_protected_swarm_config, matches_owned_path, normalize_repo_path, paths_overlap,
};
use crate::scheduler::require_state;
use crate::scheduler_control_rules::prune_moot_card_reruns;
use crate::scheduler_messages::SchedulerAction;
use crate::scheduler_tickets::find_ticket_mut;
use crate::scheduler_types::{RunSnapshot, RunState};
use crate::spec::SpecState;
use crate::ticket::{TicketDag, TicketState};

/// Maximum new paths that may be added in a single `expand_ticket_fence` action.
pub const MAX_FENCE_EXPANSION_PATHS_PER_CALL: usize = 5;
/// Hard upper bound on a ticket's total `owned_paths` count after any fence expansion.
pub const MAX_TICKET_OWNED_PATHS: usize = 32;

fn reject(msg: impl Into<String>) -> CoreError {
    CoreError::InvalidConfig(msg.into())
}

fn normalized_pairs(paths: &[String]) -> Vec<(String, String)> {
    paths
        .iter()
        .filter_map(|p| normalize_repo_path(p))
        .map(|n| {
            let lower = n.to_ascii_lowercase();
            (n, lower)
        })
        .collect()
}

fn is_root_wildcard(norm: &str) -> bool {
    matches!(norm.split('/').next(), Some("*" | "**"))
}

fn can_match_gitattributes(norm_lower: &str) -> bool {
    if norm_lower.split('/').any(|seg| seg == ".gitattributes") {
        return true;
    }
    norm_lower.contains('*')
        && norm_lower
            .rsplit('/')
            .next()
            .is_some_and(|last| matches_owned_path(".gitattributes", last))
}

fn is_protected_config_or_gitattributes(norm: &str, norm_lower: &str) -> bool {
    is_protected_swarm_config(norm)
        || paths_overlap(norm_lower, ".swarm/**")
        || paths_overlap(norm_lower, ".swarm.toml")
        || can_match_gitattributes(norm_lower)
}

fn overlaps_any(norm: &str, norm_lower: &str, guarded: &[(String, String)]) -> Option<String> {
    guarded
        .iter()
        .find(|(g_norm, g_lower)| paths_overlap(norm, g_norm) || paths_overlap(norm_lower, g_lower))
        .map(|(g_norm, _)| g_norm.clone())
}

struct FenceGuards {
    existing_owned: BTreeSet<String>,
    frozen: Vec<(String, String)>,
    protected_checks: Vec<(String, String)>,
    locked_specs: Vec<(String, String)>,
    other_active: Vec<(TicketId, Vec<(String, String)>)>,
}

fn validate_single_path(
    raw: &str,
    ticket_id: &TicketId,
    seen_new: &BTreeSet<String>,
    guards: &FenceGuards,
) -> Result<String, CoreError> {
    let norm = normalize_repo_path(raw)
        .ok_or_else(|| reject(format!("invalid fence expansion path '{raw}'")))?;
    if is_root_wildcard(&norm) {
        return Err(reject(format!(
            "fence expansion rejects repo-wide or root wildcard path '{norm}'"
        )));
    }
    let norm_lower = norm.to_ascii_lowercase();
    if is_protected_config_or_gitattributes(&norm, &norm_lower) {
        return Err(reject(format!(
            "fence expansion cannot grant protected config or .gitattributes path '{norm}'"
        )));
    }
    if let Some(hit) = overlaps_any(&norm, &norm_lower, &guards.frozen) {
        return Err(reject(format!(
            "fence expansion path '{norm}' overlaps [planning].frozen_paths entry '{hit}'"
        )));
    }
    if let Some(hit) = overlaps_any(&norm, &norm_lower, &guards.protected_checks) {
        return Err(reject(format!(
            "fence expansion path '{norm}' overlaps protected [checks] path '{hit}'"
        )));
    }
    if let Some(hit) = overlaps_any(&norm, &norm_lower, &guards.locked_specs) {
        return Err(reject(format!(
            "fence expansion path '{norm}' overlaps locked spec test path '{hit}'"
        )));
    }
    if guards.existing_owned.contains(&norm_lower) || seen_new.contains(&norm_lower) {
        return Err(reject(format!(
            "duplicate fence expansion path '{norm}' for ticket '{ticket_id}'"
        )));
    }
    for (other_id, other_paths) in &guards.other_active {
        if let Some(other_pat) = overlaps_any(&norm, &norm_lower, other_paths) {
            return Err(reject(format!(
                "fence expansion path '{norm}' overlaps active ticket '{other_id}' owned path '{other_pat}'"
            )));
        }
    }
    Ok(norm)
}

/// Validates and applies a bounded `owned_paths` expansion for an active `Building` or
/// `SpecAuthoring` ticket without discarding its worktree.
pub(crate) fn handle_ticket_fence_expanded(
    snapshot: &mut RunSnapshot,
    ticket_id: &TicketId,
    add_paths: &[String],
    reason: &str,
    frozen_paths: &[String],
    protected_check_paths: &[String],
) -> Result<Vec<SchedulerAction>, CoreError> {
    require_state(snapshot, RunState::Running, "TicketFenceExpanded")?;
    let (state, current_owned) = {
        let ticket = snapshot.ticket(ticket_id)?;
        (ticket.state, ticket.owned_paths.clone())
    };
    if !matches!(state, TicketState::Building | TicketState::SpecAuthoring) {
        return Err(CoreError::invalid_transition(
            state.as_str(),
            "TicketFenceExpanded",
            "only building or spec_authoring tickets can expand owned_paths",
        ));
    }
    if reason.trim().is_empty() {
        return Err(reject("TicketFenceExpanded needs a non-empty reason"));
    }
    if add_paths.is_empty() || add_paths.len() > MAX_FENCE_EXPANSION_PATHS_PER_CALL {
        return Err(reject(format!(
            "TicketFenceExpanded requires 1..={MAX_FENCE_EXPANSION_PATHS_PER_CALL} paths per call (got {})",
            add_paths.len()
        )));
    }

    let guards = FenceGuards {
        existing_owned: current_owned
            .iter()
            .filter_map(|p| normalize_repo_path(p))
            .map(|p| p.to_ascii_lowercase())
            .collect(),
        frozen: normalized_pairs(frozen_paths),
        protected_checks: normalized_pairs(protected_check_paths),
        locked_specs: snapshot
            .specs
            .iter()
            .filter(|s| s.state == SpecState::Locked)
            .flat_map(|s| normalized_pairs(&s.test_paths))
            .collect(),
        other_active: snapshot
            .tickets
            .iter()
            .filter(|t| {
                &t.id != ticket_id
                    && !matches!(t.state, TicketState::Merged | TicketState::Cancelled)
            })
            .map(|t| (t.id.clone(), normalized_pairs(&t.owned_paths)))
            .collect(),
    };

    let mut seen_new = BTreeSet::new();
    let mut normalized_new = Vec::with_capacity(add_paths.len());
    for raw in add_paths {
        let norm = validate_single_path(raw, ticket_id, &seen_new, &guards)?;
        seen_new.insert(norm.to_ascii_lowercase());
        normalized_new.push(norm);
    }

    let new_total = current_owned.len().saturating_add(normalized_new.len());
    if new_total > MAX_TICKET_OWNED_PATHS {
        return Err(reject(format!(
            "ticket '{ticket_id}' owned_paths would exceed cap of {MAX_TICKET_OWNED_PATHS} (got {new_total})"
        )));
    }

    let mut candidate = snapshot.tickets.clone();
    find_ticket_mut(&mut candidate, ticket_id)?
        .owned_paths
        .extend(normalized_new.iter().cloned());
    TicketDag::new(candidate)?;

    let ticket = find_ticket_mut(&mut snapshot.tickets, ticket_id)?;
    ticket.owned_paths.extend(normalized_new);
    ticket.head_sha = None;
    ticket.revision_count = 0;

    let action = match state {
        TicketState::Building => SchedulerAction::DispatchBuilder {
            ticket_id: ticket_id.clone(),
        },
        TicketState::SpecAuthoring => SchedulerAction::DispatchSpecAuthor {
            ticket_id: ticket_id.clone(),
        },
        _ => {
            return Err(CoreError::invalid_transition(
                state.as_str(),
                "TicketFenceExpanded",
                "only building or spec_authoring tickets can expand owned_paths",
            ));
        }
    };
    prune_moot_card_reruns(snapshot, std::slice::from_ref(ticket_id));
    Ok(vec![action])
}
