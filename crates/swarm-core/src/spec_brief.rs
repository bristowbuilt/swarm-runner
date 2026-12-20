//! Pure `RunSpecBrief` domain types and validators grounding ticket decomposition
//! in the run goal, repository invariants, and existing codebase patterns.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::config::PlanningConfig;
use crate::error::CoreError;
use crate::ids::TicketId;
use crate::paths::{normalize_repo_path, paths_overlap};
use crate::ticket::{Ticket, TicketState};

/// Maximum serialized JSON byte length allowed for a [`RunSpecBrief`].
pub const MAX_SPEC_BRIEF_BYTES: usize = 16_384;

/// Minimum non-blank `acceptance_scenarios` required per active ticket when checked against a brief.
pub const MIN_ACCEPTANCE_SCENARIOS: usize = 3;

/// Minimum non-blank `must_haves` required per active ticket when checked against a brief.
pub const MIN_MUST_HAVES: usize = 2;

/// One requirement extracted from the run goal / brief that a ticket must cover.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecRequirement {
    pub id: String,
    pub summary: String,
    pub source: String,
}

/// One architectural or rule invariant that tickets must uphold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecInvariant {
    pub id: String,
    pub rule: String,
    pub source: String,
}

/// One existing repository pattern or convention anchored to a repo-relative file path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecPattern {
    pub existing_path: String,
    pub pattern: String,
}

/// Structured planning brief produced before ticket decomposition.
///
/// NOTE: Keep [`spec_brief_json_len`] in sync whenever fields are added or renamed here.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSpecBrief {
    #[serde(default)]
    pub requirements: Vec<SpecRequirement>,
    #[serde(default)]
    pub invariants: Vec<SpecInvariant>,
    #[serde(default)]
    pub existing_patterns: Vec<SpecPattern>,
    #[serde(default)]
    pub non_goals: Vec<String>,
}

/// Exact compact JSON byte length matching `serde_json::to_vec(brief).len()` without
/// adding `serde_json` as a dependency of pure `swarm-core`.
#[must_use]
pub fn spec_brief_json_len(brief: &RunSpecBrief) -> usize {
    let mut len = 1usize; // '{'
    len += "\"requirements\":[".len();
    len += list_json_len(&brief.requirements, |req| {
        "{\"id\":".len()
            + json_str_len(&req.id)
            + ",\"summary\":".len()
            + json_str_len(&req.summary)
            + ",\"source\":".len()
            + json_str_len(&req.source)
            + 1
    });
    len += "],\"invariants\":[".len();
    len += list_json_len(&brief.invariants, |inv| {
        "{\"id\":".len()
            + json_str_len(&inv.id)
            + ",\"rule\":".len()
            + json_str_len(&inv.rule)
            + ",\"source\":".len()
            + json_str_len(&inv.source)
            + 1
    });
    len += "],\"existing_patterns\":[".len();
    len += list_json_len(&brief.existing_patterns, |pat| {
        "{\"existing_path\":".len()
            + json_str_len(&pat.existing_path)
            + ",\"pattern\":".len()
            + json_str_len(&pat.pattern)
            + 1
    });
    len += "],\"non_goals\":[".len();
    len += list_json_len(&brief.non_goals, |ng| json_str_len(ng));
    len += 2; // ']}'
    len
}

fn list_json_len<T>(items: &[T], item_len: impl Fn(&T) -> usize) -> usize {
    let content: usize = items.iter().map(item_len).sum();
    content + items.len().saturating_sub(1)
}

fn json_str_len(s: &str) -> usize {
    let inner: usize = s
        .chars()
        .map(|ch| match ch {
            '"' | '\\' | '\x08' | '\x0c' | '\n' | '\r' | '\t' => 2,
            c if (c as u32) < 0x20 => 6,
            c => c.len_utf8(),
        })
        .sum();
    inner + 2
}

/// Validates a [`RunSpecBrief`] against completeness, uniqueness, path safety, and size rules.
pub fn validate_spec_brief(brief: &RunSpecBrief) -> Result<(), CoreError> {
    if brief.requirements.is_empty() {
        return Err(CoreError::InvalidConfig(
            "spec brief must include at least one requirement".to_owned(),
        ));
    }

    let mut req_ids = BTreeSet::new();
    for (idx, req) in brief.requirements.iter().enumerate() {
        let id = req.id.trim();
        if id.is_empty() {
            return Err(CoreError::InvalidConfig(format!(
                "spec brief requirement[{idx}] id must not be empty"
            )));
        }
        if !req_ids.insert(id) {
            return Err(CoreError::InvalidConfig(format!(
                "duplicate spec brief requirement id '{id}'"
            )));
        }
        if req.summary.trim().is_empty() {
            return Err(CoreError::InvalidConfig(format!(
                "spec brief requirement '{id}' summary must not be blank"
            )));
        }
        if req.source.trim().is_empty() {
            return Err(CoreError::InvalidConfig(format!(
                "spec brief requirement '{id}' source must not be blank"
            )));
        }
    }

    let mut inv_ids = BTreeSet::new();
    for (idx, inv) in brief.invariants.iter().enumerate() {
        let id = inv.id.trim();
        if id.is_empty() {
            return Err(CoreError::InvalidConfig(format!(
                "spec brief invariant[{idx}] id must not be empty"
            )));
        }
        if !inv_ids.insert(id) {
            return Err(CoreError::InvalidConfig(format!(
                "duplicate spec brief invariant id '{id}'"
            )));
        }
        if inv.rule.trim().is_empty() {
            return Err(CoreError::InvalidConfig(format!(
                "spec brief invariant '{id}' rule must not be blank"
            )));
        }
        if inv.source.trim().is_empty() {
            return Err(CoreError::InvalidConfig(format!(
                "spec brief invariant '{id}' source must not be blank"
            )));
        }
    }

    for (idx, pat) in brief.existing_patterns.iter().enumerate() {
        if normalize_repo_path(&pat.existing_path).is_none() {
            return Err(CoreError::OwnedPathViolation {
                path: pat.existing_path.clone(),
                reason: format!(
                    "spec brief existing_patterns[{idx}].existing_path must be a normalized repo-relative path"
                ),
            });
        }
        if pat.pattern.trim().is_empty() {
            return Err(CoreError::InvalidConfig(format!(
                "spec brief existing_patterns[{idx}].pattern must not be blank"
            )));
        }
    }

    for (idx, non_goal) in brief.non_goals.iter().enumerate() {
        if non_goal.trim().is_empty() {
            return Err(CoreError::InvalidConfig(format!(
                "spec brief non_goals[{idx}] must not be blank"
            )));
        }
    }

    let byte_len = spec_brief_json_len(brief);
    if byte_len > MAX_SPEC_BRIEF_BYTES {
        return Err(CoreError::InvalidConfig(format!(
            "spec brief JSON payload is {byte_len} bytes, exceeding limit of {MAX_SPEC_BRIEF_BYTES} bytes"
        )));
    }

    Ok(())
}

/// Validates and normalizes a [`RunSpecBrief`] (trimming text fields and normalizing
/// `existing_path` entries via `normalize_repo_path`).
pub fn normalize_spec_brief(brief: RunSpecBrief) -> Result<RunSpecBrief, CoreError> {
    validate_spec_brief(&brief)?;
    let requirements = brief
        .requirements
        .into_iter()
        .map(|req| SpecRequirement {
            id: req.id.trim().to_owned(),
            summary: req.summary.trim().to_owned(),
            source: req.source.trim().to_owned(),
        })
        .collect();
    let invariants = brief
        .invariants
        .into_iter()
        .map(|inv| SpecInvariant {
            id: inv.id.trim().to_owned(),
            rule: inv.rule.trim().to_owned(),
            source: inv.source.trim().to_owned(),
        })
        .collect();
    let existing_patterns = brief
        .existing_patterns
        .into_iter()
        .map(|pat| {
            let existing_path = normalize_repo_path(&pat.existing_path).ok_or_else(|| {
                CoreError::OwnedPathViolation {
                    path: pat.existing_path.clone(),
                    reason: "existing_path must be a valid repo-relative path".to_owned(),
                }
            })?;
            Ok(SpecPattern {
                existing_path,
                pattern: pat.pattern.trim().to_owned(),
            })
        })
        .collect::<Result<Vec<_>, CoreError>>()?;
    let non_goals = brief
        .non_goals
        .into_iter()
        .map(|ng| ng.trim().to_owned())
        .collect();
    let normalized = RunSpecBrief {
        requirements,
        invariants,
        existing_patterns,
        non_goals,
    };
    validate_spec_brief(&normalized)?;
    Ok(normalized)
}

/// Validates a proposed ticket plan against its [`RunSpecBrief`], `[planning]` guidance,
/// and base-commit protected check paths.
pub fn validate_plan_against_brief(
    brief: &RunSpecBrief,
    tickets: &[Ticket],
    planning: &PlanningConfig,
    protected_check_paths: &[String],
) -> Result<(), CoreError> {
    validate_spec_brief(brief)?;
    let active: Vec<&Ticket> = tickets
        .iter()
        .filter(|t| t.state != TicketState::Cancelled)
        .collect();
    if active.is_empty() {
        return Err(CoreError::InvalidConfig(
            "plan must contain at least one active ticket".to_owned(),
        ));
    }

    let req_ids: BTreeSet<&str> = brief.requirements.iter().map(|r| r.id.trim()).collect();
    let mut covered: BTreeSet<&str> = BTreeSet::new();

    for ticket in &active {
        for raw_id in &ticket.covers_requirements {
            let id = raw_id.trim();
            if !req_ids.contains(id) {
                return Err(CoreError::InvalidConfig(format!(
                    "ticket '{}' covers unknown requirement id '{id}'",
                    ticket.id
                )));
            }
            covered.insert(id);
        }
        let scenario_count = ticket
            .acceptance_scenarios
            .iter()
            .filter(|s| !s.trim().is_empty())
            .count();
        if scenario_count < MIN_ACCEPTANCE_SCENARIOS {
            return Err(CoreError::InvalidConfig(format!(
                "ticket '{}' must declare at least {MIN_ACCEPTANCE_SCENARIOS} non-blank \
                 acceptance_scenarios (got {scenario_count})",
                ticket.id
            )));
        }
        let must_have_count = ticket
            .must_haves
            .iter()
            .filter(|s| !s.trim().is_empty())
            .count();
        if must_have_count < MIN_MUST_HAVES {
            return Err(CoreError::InvalidConfig(format!(
                "ticket '{}' must declare at least {MIN_MUST_HAVES} non-blank \
                 must_haves (got {must_have_count})",
                ticket.id
            )));
        }
    }

    let dropped: Vec<&str> = req_ids.difference(&covered).copied().collect();
    if !dropped.is_empty() {
        return Err(CoreError::InvalidConfig(format!(
            "plan dropped spec requirement id(s): {}",
            dropped.join(", ")
        )));
    }

    check_integration_paths(&active, &planning.integration_paths)?;
    check_forbidden_overlaps(
        &active,
        &planning.frozen_paths,
        "[planning].frozen_paths entry",
    )?;
    check_forbidden_overlaps(&active, protected_check_paths, "protected [checks] path")?;
    Ok(())
}

fn check_integration_paths(
    active: &[&Ticket],
    integration_paths: &[String],
) -> Result<(), CoreError> {
    if integration_paths.is_empty() {
        return Ok(());
    }
    let owners: Vec<(usize, &str, &str)> = active
        .iter()
        .enumerate()
        .filter_map(|(idx, ticket)| {
            for owned in &ticket.owned_paths {
                for ip in integration_paths {
                    if paths_overlap(owned, ip) {
                        return Some((idx, owned.as_str(), ip.as_str()));
                    }
                }
            }
            None
        })
        .collect();

    if owners.is_empty() {
        return Ok(());
    }

    for &(idx, owned, ip) in &owners {
        let ticket = active[idx];
        if let Some(dependent) = active.iter().find(|t| t.depends_on.contains(&ticket.id)) {
            return Err(CoreError::InvalidConfig(format!(
                "[planning].integration_paths entry '{ip}' overlaps owned_path '{owned}' on \
                 non-leaf ticket '{}' (depended on by '{}')",
                ticket.id, dependent.id
            )));
        }
    }

    if owners.len() > 1 {
        let ancestors = collect_ancestors(active);
        for i in 0..owners.len() {
            for j in (i + 1)..owners.len() {
                let (idx_a, _, ip_a) = owners[i];
                let (idx_b, _, ip_b) = owners[j];
                let ordered =
                    ancestors[idx_a].contains(&idx_b) || ancestors[idx_b].contains(&idx_a);
                if !ordered {
                    return Err(CoreError::InvalidConfig(format!(
                        "[planning].integration_paths split across parallel tickets '{}' ('{ip_a}') \
                         and '{}' ('{ip_b}')",
                        active[idx_a].id, active[idx_b].id
                    )));
                }
            }
        }
    }
    Ok(())
}

fn collect_ancestors(active: &[&Ticket]) -> Vec<BTreeSet<usize>> {
    let idx_by_id: BTreeMap<&TicketId, usize> =
        active.iter().enumerate().map(|(i, t)| (&t.id, i)).collect();
    let mut ancestors = Vec::with_capacity(active.len());
    for ticket in active {
        let mut seen = BTreeSet::new();
        let mut stack: Vec<usize> = ticket
            .depends_on
            .iter()
            .filter_map(|dep| idx_by_id.get(dep).copied())
            .collect();
        while let Some(cur) = stack.pop() {
            if seen.insert(cur) {
                for dep in &active[cur].depends_on {
                    if let Some(&next) = idx_by_id.get(dep)
                        && !seen.contains(&next)
                    {
                        stack.push(next);
                    }
                }
            }
        }
        ancestors.push(seen);
    }
    ancestors
}

fn check_forbidden_overlaps(
    active: &[&Ticket],
    forbidden: &[String],
    label: &str,
) -> Result<(), CoreError> {
    if forbidden.is_empty() {
        return Ok(());
    }
    for ticket in active {
        for owned in &ticket.owned_paths {
            let owned_lower = owned.to_ascii_lowercase();
            for blocked in forbidden {
                if paths_overlap(&owned_lower, &blocked.to_ascii_lowercase()) {
                    return Err(CoreError::OwnedPathViolation {
                        path: owned.clone(),
                        reason: format!(
                            "ticket '{}' owned_path overlaps {label} '{blocked}'",
                            ticket.id
                        ),
                    });
                }
            }
        }
    }
    Ok(())
}
