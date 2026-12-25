//! Evidence comes from committed proofs, never the check task's unaccepted output.
use super::{CheckStatus, CommitSha, ProofKind, RunSnapshot};
use crate::execution::{ExecutionSnapshotReply, ExecutionState, Identifier, NamedStatus, Receipt};
use swarm_core::{council::CouncilStatus, scheduler::RunState};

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

pub(crate) fn build(s: &RunSnapshot, base: &CommitSha, landed: bool) -> Option<Receipt> {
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
    let approved = council.is_some_and(|r| {
        r.status == CouncilStatus::Passed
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
