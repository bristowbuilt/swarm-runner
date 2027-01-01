//! Optional owner-supplied ordering of the building steps in an approved design.
//! The proposal stays on its original schema. A missing graph preserves its old semantics.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserializer;

use super::{ApprovedDesign, ApprovedStep, CoreError, Ticket, TicketState, invalid, unique_map};
use crate::ticket::upstream_tickets;

/// Exact building owner -> owners whose results it must consume.
pub type OperationDependencies = BTreeMap<String, Vec<String>>;

/// Absent means a pre-graph approval. Reject an explicit null or duplicate key.
pub fn read_dependencies<'de, D: Deserializer<'de>>(
    input: D,
) -> Result<Option<OperationDependencies>, D::Error> {
    unique_map(input).map(Some)
}

fn upstream<'a>(
    graph: &'a OperationDependencies,
    owners: impl Iterator<Item = &'a str>,
) -> BTreeSet<&'a str> {
    let mut names = BTreeSet::new();
    let mut stack: Vec<_> = owners.collect();
    while let Some(name) = stack.pop() {
        if let Some(needs) = graph.get(name) {
            stack.extend(
                needs
                    .iter()
                    .map(String::as_str)
                    .filter(|n| names.insert(*n)),
            );
        }
    }
    names
}

impl ApprovedDesign {
    pub(super) fn validate_operations(&self) -> Result<(), CoreError> {
        let Some(graph) = &self.operation_dependencies else {
            return Ok(());
        };
        let mut paths = BTreeMap::new();
        let mut owners = BTreeSet::new();
        for step in self.building_steps() {
            if step.owner.trim() != step.owner {
                return Err(invalid("padded operation owner"));
            }
            owners.insert(&step.owner);
            for path in &step.paths {
                if let Some(other) = paths.insert(path, &step.owner)
                    && other != &step.owner
                {
                    return Err(invalid(format_args!(
                        "'{path}' has two building owners '{other}' and '{}'",
                        step.owner
                    )));
                }
            }
        }
        if graph.keys().ne(owners) {
            return Err(invalid(
                "operation_dependencies must name exactly the building owners",
            ));
        }
        for (owner, needs) in graph {
            let mut seen = BTreeSet::new();
            for dep in needs {
                if !graph.contains_key(dep) || !seen.insert(dep) {
                    return Err(invalid(format_args!(
                        "owner '{owner}' has unknown or repeated dependency '{dep}'"
                    )));
                }
            }
            if upstream(graph, std::iter::once(owner.as_str())).contains(owner.as_str()) {
                return Err(invalid(format_args!("cycle in dependencies of '{owner}'")));
            }
        }
        Ok(())
    }

    /// Steps touching this ticket, including only actual builds.
    pub fn ticket_steps<'a>(&'a self, ticket: &Ticket) -> Vec<&'a ApprovedStep> {
        self.building_steps()
            .filter(|s| s.paths.iter().any(|p| ticket.owned_paths.contains(p)))
            .collect()
    }

    fn ticket_owners(&self, ticket: &Ticket) -> BTreeSet<&str> {
        self.ticket_steps(ticket)
            .into_iter()
            .map(|s| s.owner.as_str())
            .collect()
    }

    /// Append strips edges to merged tickets. Keep all producer obligations, including
    /// shared IDs, and give a partial repair the rest of its own operation's contract.
    #[must_use]
    pub fn upstream_requirements<'a>(&'a self, ticket: &Ticket) -> BTreeSet<&'a str> {
        let Some(graph) = &self.operation_dependencies else {
            return BTreeSet::new();
        };
        let assigned = self.ticket_owners(ticket);
        let producers = upstream(graph, assigned.iter().copied());
        let mut requirements = BTreeSet::new();
        for step in self.building_steps() {
            let producer = producers.contains(step.owner.as_str());
            if producer || assigned.contains(step.owner.as_str()) {
                for id in &step.requires {
                    if producer || !ticket.covers_requirements.contains(id) {
                        requirements.insert(id.as_str());
                    }
                }
            }
        }
        requirements
    }

    pub(super) fn check_operations(
        &self,
        tickets: &[Ticket],
        live: &[&Ticket],
        errors: &mut Vec<String>,
    ) {
        let Some(graph) = &self.operation_dependencies else {
            return;
        };
        // Merged work still fulfils an assignment. Only outstanding work needs ordering.
        for owner in graph.keys() {
            let steps: Vec<_> = self
                .building_steps()
                .filter(|s| s.owner == *owner)
                .collect();
            if !live.iter().any(|t| {
                steps.iter().all(|s| {
                    s.paths.iter().all(|p| t.owned_paths.contains(p))
                        && s.requires
                            .iter()
                            .all(|id| t.covers_requirements.contains(id))
                })
            }) {
                errors.push(format!(
                    "one ticket must hold all paths and requirements for '{owner}'"
                ));
            }
        }

        let mut participants: BTreeMap<&str, Vec<_>> = BTreeMap::new();
        let mut predecessors = BTreeMap::new();
        for t in live.iter().filter(|t| t.state != TicketState::Merged) {
            let prior: BTreeSet<_> = upstream_tickets(tickets, &t.id)
                .into_iter()
                .map(|p| &p.id)
                .collect();
            predecessors.insert(&t.id, prior);
            for owner in self.ticket_owners(t) {
                participants.entry(owner).or_default().push(&t.id);
            }
        }

        for (&owner, group) in &participants {
            // A merged intermediary can still have an upstream repair in progress.
            let required = upstream(graph, std::iter::once(owner));
            for (i, &id) in group.iter().enumerate() {
                let prior = &predecessors[id];
                for &other in &group[..i] {
                    if !prior.contains(other) && !predecessors[other].contains(id) {
                        errors.push(format!(
                            "tickets '{id}' and '{other}' work on '{owner}' in parallel"
                        ));
                    }
                }
                for &producer in &required {
                    if let Some(work) = participants.get(producer) {
                        for &other in work {
                            if id != other && !prior.contains(other) {
                                errors.push(format!(
                                    "ticket '{id}' for '{owner}' must follow '{other}' for '{producer}'"
                                ));
                            }
                        }
                    }
                }
            }
        }
    }
}
