//! Evidence comes from committed proofs, never the check task's unaccepted output.
mod quality;
#[cfg(test)]
mod tests_quality;

use super::{CheckStatus, CommitSha, ProofKind, RunSnapshot};
use crate::execution::{
    ExecutionSnapshotReply, ExecutionState, Identifier, IssueEvidence, NamedStatus, Receipt, Uuid,
};
use std::collections::{BTreeMap, BTreeSet};
use swarm_core::rigour_contract::{BoundRigourMetadata, FormalProofSpec};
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
                    && r.landing_hold.is_none()
                    && r.approved
                    && r.unresolved_blockers.is_empty()
                    && r.quality
                        .as_ref()
                        .is_none_or(|q| quality::consistent(&self.run_id, r, q))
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
    build_with_binding(s, base, landed, requirements, None)
}

pub(crate) fn build_with_binding(
    s: &RunSnapshot,
    base: &CommitSha,
    landed: bool,
    requirements: &BTreeMap<Uuid, Vec<String>>,
    binding: Option<&BoundRigourMetadata>,
) -> Option<Receipt> {
    if binding.and_then(|b| b.delivery_scope.as_ref()) != s.delivery_scope.as_ref()
        || s.delivery_scope
            .as_ref()
            .is_some_and(|scope| &scope.base_sha != base)
    {
        return None;
    }
    if let Some(bound) = binding {
        bound.validate().ok()?;
        if bound.actual_rigour != s.rigour
            || s.minimum_rigour
                .is_some_and(|floor| floor != bound.minimum_rigour)
            || s.approval_ref.is_some() && s.approval_ref != bound.approval_ref
            || s.formal_proof.is_some() && s.formal_proof != bound.formal_proof
        {
            return None;
        }
    }
    let target = binding
        .and_then(|b| b.formal_proof.as_ref())
        .or(s.formal_proof.as_ref());
    let minimum_rigour = binding.map(|b| b.minimum_rigour).or(s.minimum_rigour);
    let head = s.run_root_head.as_ref()?;
    let tree = s.code_tree_oid.as_ref()?;
    if head == base || s.state == RunState::Cancelled {
        return None;
    }
    let checks = check_statuses(s, head, tree, target)?;
    let council = s
        .council
        .as_ref()
        .filter(|r| &r.head_sha == head && &r.code_tree_oid == tree);
    // Defects of earlier rounds or runs block too, until a review of the fixed code cleared them.
    let round_id = council.map(|r| r.id.as_str());
    let unresolved_blockers: Vec<_> = s
        .delivery_status()
        .blockers
        .iter()
        .map(|b| {
            if b.origin_run_id == s.run_id && Some(b.round_id.as_str()) == round_id {
                format!("{:?}:{}", b.severity, b.finding_id)
            } else {
                format!("{:?}:{}:{}", b.severity, b.round_id, b.finding_id)
            }
        })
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
    let quality = quality::build(s, requirements);
    let approved = approved && (s.delivery_scope.is_none() || quality.is_some());
    let status = if approved {
        "approved"
    } else if council.is_some() {
        "unapproved"
    } else {
        "missing"
    };
    let verdicts = if s.delivery_scope.is_some() {
        &quality::VERDICTS[..]
    } else {
        &quality::VERDICTS[..1]
    };
    Some(Receipt {
        landing_hold: None,
        quality: quality.map(Box::new),
        minimum_rigour,
        actual_rigour: minimum_rigour.map(|_| s.rigour),
        approval_ref: binding
            .and_then(|b| b.approval_ref.clone())
            .or_else(|| s.approval_ref.clone())
            .map(Into::into),
        base_sha: base.clone(),
        result_sha: head.clone(),
        unresolved_blockers,
        issue_evidence: requirements
            .iter()
            .map(|(issue, ids)| evidence(s, issue, ids, &checks))
            .collect(),
        checks,
        verdicts: verdicts
            .iter()
            .map(|name| NamedStatus {
                name: (*name).into(),
                status: status.into(),
            })
            .collect(),
        // No repository URL, token, or workspace path crosses this boundary.
        links: vec![format!("git:commit:{head}")],
        landed,
        approved,
    })
}

fn check_statuses(
    s: &RunSnapshot,
    head: &CommitSha,
    tree: &swarm_core::ids::TreeOid,
    target: Option<&FormalProofSpec>,
) -> Option<Vec<NamedStatus>> {
    let mut required = vec![(ProofKind::FullCheck, "full_check".to_owned())];
    if s.requires_regression_suite() {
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
                if p.status == CheckStatus::Passed
                    && p.passed
                    && !p.inherited_from_baseline
                    && (name != "project.formal"
                        || target.is_none_or(|spec| spec.matches_summary(&p.summary))) =>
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
    Some(checks)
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

#[cfg(test)]
mod tests {
    use super::*;
    use swarm_core::{
        gates::ProofRecord,
        ids::{MemberName, RepoId, RunId, TreeOid},
        rigour_contract::ApprovalRef,
        types::{BudgetConfig, Rigour},
    };

    #[test]
    fn bound_receipt_reports_mode_and_approval() -> Result<(), Box<dyn std::error::Error>> {
        let base = CommitSha::parse(&"a".repeat(40))?;
        let head = CommitSha::parse(&"b".repeat(40))?;
        let tree = TreeOid::parse(&"c".repeat(40))?;
        let mut snap = RunSnapshot::new(
            RepoId::parse("repo")?,
            RunId::parse("run")?,
            Rigour::Fast,
            head.clone(),
            tree.clone(),
            vec![],
            vec![],
            BudgetConfig::default(),
        )?;
        snap.proofs.push(ProofRecord {
            ticket_id: None,
            kind: ProofKind::FullCheck,
            commit_sha: head,
            code_tree_oid: tree,
            actor: MemberName::parse("checker")?,
            passed: true,
            status: CheckStatus::Passed,
            summary: "passed".into(),
            output: None,
            duration_ms: 1,
            env_keys: vec![],
            inherited_from_baseline: false,
            created_at_utc: "2026-12-01T00:00:00Z".into(),
        });
        let bound = BoundRigourMetadata {
            minimum_rigour: Rigour::Tweak,
            actual_rigour: Rigour::Fast,
            approval_ref: Some(ApprovalRef::try_from("apr-1".to_owned())?),
            design_revision: Some("r1".into()),
            formal_proof: None,
            delivery_scope: None,
            supersedes_approval_ref: None,
        };
        let receipt = build_with_binding(&snap, &base, true, &BTreeMap::new(), Some(&bound))
            .ok_or("missing receipt")?;
        assert_eq!(receipt.minimum_rigour, Some(Rigour::Tweak));
        assert_eq!(receipt.actual_rigour, Some(Rigour::Fast));
        assert_eq!(
            receipt
                .approval_ref
                .map(ApprovalRef::try_from)
                .transpose()?,
            bound.approval_ref
        );
        Ok(())
    }
}
