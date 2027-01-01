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

    /// Edges to already merged tickets can be stripped on append. Recover the contract
    /// from the bound graph even when the scheduler no longer needs an execution edge.
    #[must_use]
    pub fn upstream_requirements<'a>(&'a self, ticket: &Ticket) -> BTreeSet<&'a str> {
        let Some(graph) = &self.operation_dependencies else {
            return BTreeSet::new();
        };
        let assigned = self.ticket_steps(ticket);
        let owners = upstream(graph, assigned.iter().map(|s| s.owner.as_str()));
        self.building_steps()
            .filter(|s| owners.contains(s.owner.as_str()))
            .flat_map(|s| s.requires.iter().map(String::as_str))
            .filter(|id| !ticket.covers_requirements.iter().any(|own| own == id))
            .collect()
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
        let mut holders = BTreeMap::new();
        for owner in graph.keys() {
            let steps: Vec<_> = self
                .building_steps()
                .filter(|s| s.owner == *owner)
                .collect();
            let whole: Vec<_> = live
                .iter()
                .copied()
                .filter(|t| {
                    steps.iter().all(|s| {
                        s.paths.iter().all(|p| t.owned_paths.contains(p))
                            && s.requires
                                .iter()
                                .all(|id| t.covers_requirements.contains(id))
                    })
                })
                .collect();
            if whole.is_empty() {
                errors.push(format!(
                    "one ticket must hold all paths and requirements for '{owner}'"
                ));
            }
            holders.insert(owner.as_str(), whole);
        }

        let mut participants: BTreeMap<&str, Vec<_>> = BTreeMap::new();
        let mut predecessors = BTreeMap::new();
        for t in live {
            let prior: BTreeSet<_> = upstream_tickets(tickets, &t.id)
                .into_iter()
                .map(|p| &p.id)
                .collect();
            let owners: BTreeSet<_> = self
                .ticket_steps(t)
                .into_iter()
                .map(|s| s.owner.as_str())
                .collect();
            for owner in owners {
                participants.entry(owner).or_default().push(*t);
                let Some(needs) = graph.get(owner) else {
                    errors.push(format!("unknown operation '{owner}'"));
                    continue;
                };
                for required in needs {
                    if !holders
                        .get(required.as_str())
                        .into_iter()
                        .flatten()
                        .any(|p| {
                            p.id == t.id || p.state == TicketState::Merged || prior.contains(&p.id)
                        })
                    {
                        errors.push(format!(
                            "ticket '{}' for '{owner}' must follow the owner of '{required}'",
                            t.id
                        ));
                    }
                }
            }
            predecessors.insert(&t.id, prior);
        }

        // Distinct paths can still change the same operation. Even partial repairs must
        // be ordered with respect to one another, including after the main owner lands.
        for (owner, group) in participants {
            for (i, a) in group.iter().enumerate() {
                for b in &group[..i] {
                    if a.state != TicketState::Merged
                        && b.state != TicketState::Merged
                        && !predecessors[&a.id].contains(&b.id)
                        && !predecessors[&b.id].contains(&a.id)
                    {
                        errors.push(format!(
                            "tickets '{}' and '{}' work on '{owner}' in parallel",
                            a.id, b.id
                        ));
                    }
                }
            }
        }
    }
}
