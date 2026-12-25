//! Evidence comes from committed proofs, never the check task's unaccepted output.
use super::{CheckStatus, CommitSha, ProofKind, RunSnapshot};
use crate::execution::{
    ExecutionSnapshotReply, ExecutionState, Identifier, IssueEvidence, NamedStatus, Receipt, Uuid,
};
use std::collections::{BTreeMap, BTreeSet};
use swarm_core::{council::CouncilStatus, scheduler::RunState, ticket::TicketState};

impl ExecutionSnapshotReply {
    /// Consumers must also bind the reply to the requested execution context.
    #[must_use]
    pub fn verified_delivery(&self, base: &CommitSha, head: &CommitSha) -> bool {
        self.state == ExecutionState::Completed
            && self.decisions.is_empty()
            && self.receipt.as_ref().is_some_and(|r| {
                r.base_sha == *base
                    && r.result_sha == *head
                    && base != head
                    && r.landed
                    && r.approved
                    && r.unresolved_blockers.is_empty()
                    && r.issue_evidence.iter().all(|e| e.covered)
                    && !r.checks.is_empty()
                    && !r.verdicts.is_empty()
                    && r.checks
                        .iter()
                        .all(|v| !v.name.is_empty() && v.status == "passed")
                    && r.verdicts
                        .iter()
                        .all(|v| !v.name.is_empty() && v.status == "approved")
            })
    }
}

pub(crate) fn build(
    s: &RunSnapshot,
    base: &CommitSha,
    landed: bool,
    requirements: &BTreeMap<Uuid, Vec<String>>,
) -> Option<Receipt> {
    let head = s.run_root_head.as_ref()?;
    let tree = s.code_tree_oid.as_ref()?;
    if head == base || s.state == RunState::Cancelled {
        return None;
    }
    let mut required = vec![(ProofKind::FullCheck, "full_check".to_owned())];
    if s.rigour.requires_spec() {
        required.push((ProofKind::SpecTests, "spec_tests".into()));
    }
    for id in s.all_required_project_checks() {
        Identifier::try_from(id.clone()).ok()?;
        required.push((ProofKind::ProjectCheck(id.clone()), format!("project.{id}")));
    }
    let mut checks = Vec::new();
    for (kind, name) in required {
        let proof = s.proofs.iter().rev().find(|p| {
            p.ticket_id.is_none()
                && p.kind == kind
                && &p.commit_sha == head
                && &p.code_tree_oid == tree
        });
        let status = match proof {
            None => "skipped",
            Some(p)
                if p.status == CheckStatus::Passed && p.passed && !p.inherited_from_baseline =>
            {
                "passed"
            }
            Some(_) => "failed",
        };
        checks.push(NamedStatus {
            name,
            status: status.into(),
        });
    }
    if checks.iter().all(|c| c.status == "skipped") {
        return None;
    }
    let council = s
        .council
        .as_ref()
        .filter(|r| &r.head_sha == head && &r.code_tree_oid == tree);
    let unresolved_blockers: Vec<_> = council
        .into_iter()
        .flat_map(|r| r.open_findings())
        .map(|f| format!("{:?}:{}", f.severity, f.id))
        .collect();
    let approved = council.is_some_and(|r| {
        r.status == CouncilStatus::Passed
            && unresolved_blockers.is_empty()
            && !r.degraded_single_family
            && !r.is_reduced()
            && !r.expected_judges.is_empty()
            && r.expected_judges
                .iter()
                .all(|(j, _)| r.submitted_judges.contains(j))
    });
    let status = if approved {
        "approved"
    } else if council.is_some() {
        "unapproved"
    } else {
        "missing"
    };
    Some(Receipt {
        base_sha: base.clone(),
        result_sha: head.clone(),
        unresolved_blockers,
        issue_evidence: requirements
            .iter()
            .map(|(issue, ids)| evidence(s, issue, ids, &checks))
            .collect(),
        checks,
        verdicts: vec![NamedStatus {
            name: "blind_council".into(),
            status: status.into(),
        }],
        // No repository URL, token, or workspace path crosses this boundary.
        links: vec![format!("git:commit:{head}")],
        landed,
        approved,
    })
}

fn evidence(
    s: &RunSnapshot,
    issue: &Uuid,
    ids: &[String],
    checks: &[NamedStatus],
) -> IssueEvidence {
    let required: BTreeSet<_> = ids
        .iter()
        .map(|id| id.trim())
        .filter(|id| !id.is_empty())
        .collect();
    let mut matched = BTreeSet::new();
    let mut ticket_ids = Vec::new();
    let mut merged_shas = Vec::new();
    for ticket in &s.tickets {
        let Some(sha) = &ticket.merged_sha else {
            continue;
        };
        if ticket.state != TicketState::Merged {
            continue;
        }
        let mut contributes = false;
        for id in &ticket.covers_requirements {
            if required.contains(id.trim()) {
                matched.insert(id.trim());
                contributes = true;
            }
        }
        if contributes {
            ticket_ids.push(ticket.id.clone());
            merged_shas.push(sha.clone());
        }
    }
    IssueEvidence {
        issue_uuid: issue.clone(),
        covered: !required.is_empty() && matched.len() == required.len(),
        requirement_ids: required.into_iter().map(str::to_owned).collect(),
        ticket_ids,
        merged_shas,
        checks: checks.to_vec(),
    }
}
