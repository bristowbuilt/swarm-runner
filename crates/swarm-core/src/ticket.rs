use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::ids::{CommitSha, TicketId};
use crate::paths::{normalize_repo_path, paths_overlap};
use crate::types::Rigour;

/// Maximum active (not `Merged` / `Cancelled`) tickets allowed in a run's DAG at once.
pub const MAX_BATCH_TICKETS: usize = 16;

/// Maximum tickets (including finished ones) a run may accumulate across appends.
pub const MAX_TOTAL_TICKETS: usize = 64;

/// Maximum review/fix revision rounds before waking `@coordinator`.
pub const MAX_REVISION_ROUNDS: u32 = 3;

/// Maximum characters rendered for a direct dependency's `handoff_summary` or `wiring`.
pub const MAX_DEP_SUMMARY_CHARS: usize = 500;

/// Lifecycle phase of an individual ticket inside `WorkflowScheduler`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TicketState {
    WaitingDeps,
    SpecAuthoring,
    SpecReview,
    Building,
    DiffReview,
    MergeQueued,
    Merged,
    Cancelled,
}

impl TicketState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WaitingDeps => "waiting_deps",
            Self::SpecAuthoring => "spec_authoring",
            Self::SpecReview => "spec_review",
            Self::Building => "building",
            Self::DiffReview => "diff_review",
            Self::MergeQueued => "merge_queued",
            Self::Merged => "merged",
            Self::Cancelled => "cancelled",
        }
    }
}

/// A unit of work owned by one builder (and optional spec author / verifier).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ticket {
    pub id: TicketId,
    pub title: String,
    pub goal: String,
    pub state: TicketState,
    pub owned_paths: Vec<String>,
    pub depends_on: Vec<TicketId>,
    #[serde(default)]
    pub acceptance_scenarios: Vec<String>,
    #[serde(default)]
    pub covers_requirements: Vec<String>,
    #[serde(default)]
    pub must_haves: Vec<String>,
    #[serde(default)]
    pub reference_files: Vec<String>,
    #[serde(default)]
    pub wiring: Vec<String>,
    #[serde(default)]
    pub handoff_summary: Option<String>,
    pub base_sha: Option<CommitSha>,
    pub head_sha: Option<CommitSha>,
    pub merged_sha: Option<CommitSha>,
    pub revision_count: u32,
}

/// The tickets that supply a direct or transitive dependency, each visited once.
#[must_use]
pub fn upstream_tickets<'a>(tickets: &'a [Ticket], ticket_id: &TicketId) -> Vec<&'a Ticket> {
    let by_id: BTreeMap<&TicketId, &Ticket> = tickets.iter().map(|t| (&t.id, t)).collect();
    let mut visited = BTreeSet::new();
    let mut stack: Vec<&TicketId> = by_id
        .get(ticket_id)
        .map(|t| t.depends_on.iter().collect())
        .unwrap_or_default();
    let mut upstream = Vec::new();
    while let Some(dep_id) = stack.pop() {
        if !visited.insert(dep_id) {
            continue;
        }
        if let Some(dep) = by_id.get(dep_id) {
            upstream.push(*dep);
            stack.extend(dep.depends_on.iter());
        }
    }
    upstream
}

/// Validated acyclic ticket DAG enforcing disjoint `owned_paths` across parallel tickets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketDag {
    tickets: Vec<Ticket>,
}

impl TicketDag {
    pub fn new(mut tickets: Vec<Ticket>) -> Result<Self, CoreError> {
        let active = tickets.iter().filter(|t| !is_finished(t)).count();
        if tickets.is_empty() || active > MAX_BATCH_TICKETS || tickets.len() > MAX_TOTAL_TICKETS {
            return Err(CoreError::InvalidConfig(format!(
                "ticket DAG must hold 1..={MAX_TOTAL_TICKETS} tickets with at most \
                 {MAX_BATCH_TICKETS} active (got {} total, {active} active)",
                tickets.len()
            )));
        }

        let mut index_by_id: BTreeMap<TicketId, usize> = BTreeMap::new();
        for (idx, ticket) in tickets.iter_mut().enumerate() {
            if ticket.title.trim().is_empty() {
                return Err(CoreError::InvalidConfig(format!(
                    "ticket '{}' title must not be empty",
                    ticket.id
                )));
            }
            if index_by_id.insert(ticket.id.clone(), idx).is_some() {
                return Err(CoreError::InvalidConfig(format!(
                    "duplicate ticket id '{}'",
                    ticket.id
                )));
            }
            normalize_ticket_owned_paths(ticket)?;
            ticket.acceptance_scenarios = clean_lines(&ticket.acceptance_scenarios);
            ticket.covers_requirements = clean_lines(&ticket.covers_requirements);
            ticket.must_haves = clean_lines(&ticket.must_haves);
            ticket.reference_files = clean_lines(&ticket.reference_files);
            ticket.wiring = clean_lines(&ticket.wiring);
            ticket.handoff_summary = ticket
                .handoff_summary
                .take()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
        }

        for ticket in tickets.iter().filter(|t| t.state != TicketState::Cancelled) {
            if let Some(dep) = ticket.depends_on.iter().find(|d| {
                index_by_id
                    .get(*d)
                    .is_some_and(|&i| tickets[i].state == TicketState::Cancelled)
            }) {
                return Err(CoreError::InvalidConfig(format!(
                    "ticket '{}' depends on cancelled ticket '{dep}'",
                    ticket.id
                )));
            }
        }

        let topo_order = topological_order(&tickets, &index_by_id)?;
        check_parallel_owned_paths(&tickets, &index_by_id, &topo_order)?;

        Ok(Self { tickets })
    }

    pub fn tickets(&self) -> &[Ticket] {
        &self.tickets
    }

    pub fn into_tickets(self) -> Vec<Ticket> {
        self.tickets
    }

    pub fn ready_ticket_ids(&self) -> Vec<TicketId> {
        ready_ticket_ids(&self.tickets)
    }
}

/// Returns IDs of `WaitingDeps` tickets whose dependencies are all `Merged`.
pub fn ready_ticket_ids(tickets: &[Ticket]) -> Vec<TicketId> {
    let merged: BTreeSet<&TicketId> = tickets
        .iter()
        .filter(|t| t.state == TicketState::Merged)
        .map(|t| &t.id)
        .collect();

    tickets
        .iter()
        .filter(|t| t.state == TicketState::WaitingDeps)
        .filter(|t| t.depends_on.iter().all(|dep| merged.contains(dep)))
        .map(|t| t.id.clone())
        .collect()
}

/// Returns `true` when `ticket_id` requires per-ticket `DiffReview` / `DiffSignoff` under
/// `rigour` (`Fast`/`Formal` always, `Standard` for non-leaf tickets, `Tweak` never).
pub fn ticket_requires_diff_review(
    rigour: Rigour,
    ticket_id: &TicketId,
    tickets: &[Ticket],
) -> bool {
    rigour.requires_ticket_review()
        || (rigour == Rigour::Standard
            && tickets
                .iter()
                .any(|t| t.state != TicketState::Cancelled && t.depends_on.contains(ticket_id)))
}

/// Builds a strictly ticket-scoped prompt containing only this ticket's details
/// plus 1-line summaries of direct dependencies (never unrelated sibling tickets).
pub fn compose_ticket_prompt(ticket: &Ticket, all_tickets: &[Ticket]) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# Ticket `{}`: {}", ticket.id, ticket.title);
    let _ = writeln!(out, "\n## Goal\n{}", ticket.goal.trim());
    let _ = writeln!(out, "\n## Owned Paths");
    for path in &ticket.owned_paths {
        let _ = writeln!(out, "- `{path}`");
    }
    if !ticket.acceptance_scenarios.is_empty() {
        let _ = writeln!(out, "\n## Acceptance Scenarios");
        for scenario in &ticket.acceptance_scenarios {
            let _ = writeln!(out, "- {}", scenario.trim());
        }
    }
    if !ticket.must_haves.is_empty() {
        let _ = writeln!(out, "\n## Must-Haves & Prohibitions");
        for item in &ticket.must_haves {
            let _ = writeln!(out, "- {}", item.trim());
        }
    }
    if !ticket.reference_files.is_empty() {
        let _ = writeln!(out, "\n## Reference Files (Read First)");
        for file in &ticket.reference_files {
            let _ = writeln!(out, "- `{}`", file.trim());
        }
    }
    if !ticket.wiring.is_empty() {
        let _ = writeln!(out, "\n## Wiring Contracts");
        for contract in &ticket.wiring {
            let _ = writeln!(out, "- {}", contract.trim());
        }
    }
    if !ticket.depends_on.is_empty() {
        let _ = writeln!(out, "\n## Direct Dependencies");
        for dep_id in &ticket.depends_on {
            if let Some(dep) = all_tickets.iter().find(|t| &t.id == dep_id) {
                let _ = writeln!(
                    out,
                    "- `{}`: {} [{}]",
                    dep.id,
                    dep.title.trim(),
                    dep.state.as_str()
                );
                if let Some(summary) = dep
                    .handoff_summary
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let _ = writeln!(
                        out,
                        "  - Handoff: {}",
                        truncate_chars(summary, MAX_DEP_SUMMARY_CHARS)
                    );
                }
                let dep_wiring = clean_lines(&dep.wiring);
                if !dep_wiring.is_empty() {
                    let _ = writeln!(
                        out,
                        "  - Wiring: {}",
                        truncate_chars(&dep_wiring.join("; "), MAX_DEP_SUMMARY_CHARS)
                    );
                }
            }
        }
    }
    out
}

pub(crate) fn normalize_handoff_summary(raw: Option<String>) -> Option<String> {
    let trimmed = raw?.trim().to_owned();
    if trimmed.is_empty() {
        return None;
    }
    Some(truncate_chars(&trimmed, MAX_DEP_SUMMARY_CHARS))
}

fn clean_lines(items: &[String]) -> Vec<String> {
    items
        .iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    let keep = max_chars.saturating_sub(3);
    let end = trimmed
        .char_indices()
        .nth(keep)
        .map_or(trimmed.len(), |(idx, _)| idx);
    let mut out = trimmed[..end].to_owned();
    if max_chars >= 3 {
        out.push_str("...");
    }
    out
}

const fn is_finished(ticket: &Ticket) -> bool {
    matches!(ticket.state, TicketState::Merged | TicketState::Cancelled)
}

fn normalize_ticket_owned_paths(ticket: &mut Ticket) -> Result<(), CoreError> {
    if ticket.owned_paths.is_empty() {
        return Err(CoreError::InvalidConfig(format!(
            "ticket '{}' must declare at least one owned_path",
            ticket.id
        )));
    }
    let mut normalized = Vec::with_capacity(ticket.owned_paths.len());
    for raw in &ticket.owned_paths {
        let Some(norm) = normalize_repo_path(raw) else {
            return Err(CoreError::OwnedPathViolation {
                path: raw.clone(),
                reason: format!("invalid owned_path on ticket '{}'", ticket.id),
            });
        };
        if !normalized.contains(&norm) {
            normalized.push(norm);
        }
    }
    ticket.owned_paths = normalized;
    Ok(())
}

fn topological_order(
    tickets: &[Ticket],
    index_by_id: &BTreeMap<TicketId, usize>,
) -> Result<Vec<usize>, CoreError> {
    let n = tickets.len();
    let mut in_degree = vec![0usize; n];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];

    for (idx, ticket) in tickets.iter().enumerate() {
        let mut seen_deps = BTreeSet::new();
        for dep in &ticket.depends_on {
            let Some(&dep_idx) = index_by_id.get(dep) else {
                return Err(CoreError::UnknownTicket(dep.as_str().to_owned()));
            };
            if dep_idx == idx {
                return Err(CoreError::CyclicDependency {
                    tickets: vec![ticket.id.as_str().to_owned()],
                });
            }
            if seen_deps.insert(dep_idx) {
                dependents[dep_idx].push(idx);
                in_degree[idx] += 1;
            }
        }
    }

    let mut queue: VecDeque<usize> = in_degree
        .iter()
        .enumerate()
        .filter_map(|(i, &deg)| (deg == 0).then_some(i))
        .collect();
    let mut order = Vec::with_capacity(n);

    while let Some(node) = queue.pop_front() {
        order.push(node);
        for &next in &dependents[node] {
            in_degree[next] -= 1;
            if in_degree[next] == 0 {
                queue.push_back(next);
            }
        }
    }

    if order.len() != n {
        let cycle_members: Vec<String> = in_degree
            .iter()
            .enumerate()
            .filter(|&(_, &deg)| deg > 0)
            .map(|(i, _)| tickets[i].id.as_str().to_owned())
            .collect();
        return Err(CoreError::CyclicDependency {
            tickets: cycle_members,
        });
    }

    Ok(order)
}

fn check_parallel_owned_paths(
    tickets: &[Ticket],
    index_by_id: &BTreeMap<TicketId, usize>,
    topo_order: &[usize],
) -> Result<(), CoreError> {
    let n = tickets.len();
    let mut ancestors: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); n];

    for &idx in topo_order {
        let mut set = BTreeSet::new();
        for dep in &tickets[idx].depends_on {
            if let Some(&dep_idx) = index_by_id.get(dep) {
                set.insert(dep_idx);
                let inherited: Vec<usize> = ancestors[dep_idx].iter().copied().collect();
                set.extend(inherited);
            }
        }
        ancestors[idx] = set;
    }

    for i in 0..n {
        for j in (i + 1)..n {
            let ordered = ancestors[i].contains(&j) || ancestors[j].contains(&i);
            if ordered || is_finished(&tickets[i]) || is_finished(&tickets[j]) {
                continue;
            }
            for path_a in &tickets[i].owned_paths {
                for path_b in &tickets[j].owned_paths {
                    if paths_overlap(path_a, path_b) {
                        return Err(CoreError::PathOverlap {
                            left: tickets[i].id.as_str().to_owned(),
                            right: tickets[j].id.as_str().to_owned(),
                            path_a: path_a.clone(),
                            path_b: path_b.clone(),
                        });
                    }
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::{MemberName, RepoId, RunId, TreeOid};
    use crate::scheduler::{RunSnapshot, RunState, SchedulerEvent, WorkflowScheduler};
    use crate::types::{BudgetConfig, ModelFamily};

    type R<T = ()> = Result<T, Box<dyn std::error::Error>>;
    fn h(c: char) -> String {
        c.to_string().repeat(40)
    }
    fn snap(state: &str, summary: Option<&str>) -> R<RunSnapshot> {
        let mut s = RunSnapshot::new(
            RepoId::parse("r")?,
            RunId::parse("u")?,
            Rigour::Fast,
            CommitSha::parse(&h('0'))?,
            TreeOid::parse(&h('0'))?,
            vec![ModelFamily::Claude, ModelFamily::Gemini],
            vec![],
            BudgetConfig::default(),
        )?;
        s.state = RunState::Running;
        s.tickets.push(serde_json::from_value(serde_json::json!({
            "id": "t1", "title": "T", "goal": "G", "state": state,
            "owned_paths": ["a.rs"], "depends_on": [], "handoff_summary": summary,
            "base_sha": h('0'), "head_sha": null, "merged_sha": null, "revision_count": 0
        }))?);
        Ok(s)
    }
    fn ev(handoff_summary: Option<String>) -> R<SchedulerEvent> {
        Ok(SchedulerEvent::BuilderCommitted {
            ticket_id: TicketId::parse("t1")?,
            builder: MemberName::parse("b1")?,
            commit_sha: CommitSha::parse(&h('a'))?,
            handoff_summary,
        })
    }

    #[test]
    fn builder_committed_trims_normalizes_blank_and_truncates_utf8() -> R {
        let mut s = snap("building", None)?;
        let e = ev(Some("  Added POST /x with X-Command-Id  ".into()))?;
        WorkflowScheduler::advance(&mut s, e)?;
        let got = s.tickets[0].handoff_summary.as_deref();
        assert_eq!(got, Some("Added POST /x with X-Command-Id"));
        for blank in [None, Some(String::new()), Some("   \t\n  ".into())] {
            WorkflowScheduler::advance(&mut s, ev(blank)?)?;
            assert_eq!(s.tickets[0].handoff_summary, None);
        }
        let exact = "漢".repeat(MAX_DEP_SUMMARY_CHARS);
        let padded = Some(format!("  {exact}  "));
        assert_eq!(normalize_handoff_summary(padded), Some(exact));
        for raw in ["漢".repeat(600), "🚀".repeat(600), "a🚀漢".repeat(220)] {
            WorkflowScheduler::advance(&mut s, ev(Some(raw))?)?;
            let st = s.tickets[0].handoff_summary.as_deref().ok_or("missing")?;
            assert!(st.chars().count() <= MAX_DEP_SUMMARY_CHARS && st.ends_with("..."));
        }
        Ok(())
    }

    #[test]
    fn legacy_builder_committed_defaults_none_and_rejected_event_preserves_summary() -> R {
        let sha_a = h('a');
        let j = serde_json::json!({
            "type": "builder_committed", "ticket_id": "t1", "builder": "b1", "commit_sha": sha_a
        });
        let dec: SchedulerEvent = serde_json::from_value(j)?;
        assert!(matches!(
            dec,
            SchedulerEvent::BuilderCommitted {
                handoff_summary: None,
                ..
            }
        ));
        let mut s = snap("diff_review", Some("prev"))?;
        let res = WorkflowScheduler::advance(&mut s, dec);
        assert!(matches!(res, Err(CoreError::InvalidTransition { .. })));
        assert_eq!(s.tickets[0].handoff_summary.as_deref(), Some("prev"));
        Ok(())
    }
}
