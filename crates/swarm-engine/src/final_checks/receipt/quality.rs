//! Produce a public proof index from accepted, revision-bound run records.
//! No model prose, shell commands, credentials or local paths cross this boundary.
use super::{BTreeMap, BTreeSet, Identifier, ProofKind, RunSnapshot, Uuid};
use crate::execution::{
    AdmitRunRequest, ExecutionSnapshotReply, QualityEvidence, Receipt, Reviewer, TestEvidence,
    VerificationMethod,
};
use swarm_core::{
    delivery::Verification, ids::RunId, spec::SpecState, ticket::TicketState, types::Rigour,
};

pub(super) const VERDICTS: [&str; 4] = ["blind_council", "maintainability", "reuse", "regression"];

pub(super) fn build(
    s: &RunSnapshot,
    requirements: &BTreeMap<Uuid, Vec<String>>,
) -> Option<QualityEvidence> {
    let scope = s.delivery_scope.as_ref()?;
    let round = s.council.as_ref()?;
    if s.delivery_blocker().is_some()
        || !scope.matches(
            &requirements
                .iter()
                .map(|(id, ids)| (id.as_str().to_owned(), ids.clone()))
                .collect(),
        )
    {
        return None;
    }
    let mut proofs = BTreeMap::new();
    let mut record = |name: String, kind: ProofKind| {
        let (index, _) = s.exact_final_proof(&kind)?;
        proofs.insert(name, format!("proof-{}", index + 1));
        Some(())
    };
    record("full_check".into(), ProofKind::FullCheck)?;
    if s.requires_regression_suite() {
        record("spec_tests".into(), ProofKind::SpecTests)?;
    }
    for id in s.all_required_project_checks() {
        record(format!("project.{id}"), ProofKind::ProjectCheck(id))?;
    }
    let mut independent_tests = Vec::new();
    let verification = if s.requires_independent_spec() {
        for t in s.tickets.iter().filter(|t| t.state == TicketState::Merged) {
            let spec = s
                .specs
                .iter()
                .find(|spec| spec.ticket_id == t.id && spec.state == SpecState::Locked)?;
            let proof = s.proofs.iter().rposition(|p| {
                p.kind == ProofKind::RedTest
                    && p.commit_sha == spec.commit_sha
                    && p.ticket_id.as_ref() == Some(&t.id)
            })?;
            independent_tests.push(TestEvidence {
                ticket_id: t.id.clone(),
                proof: format!("proof-{}", proof + 1),
                commit: spec.commit_sha.clone(),
                author: spec.author.clone(),
                reviewer: spec.verdict.as_ref()?.reviewer.clone(),
                builder: s.ticket_builders.get(&t.id)?.clone(),
            });
        }
        VerificationMethod::IndependentRed
    } else if matches!(scope.verification, Verification::Extraction { .. }) {
        VerificationMethod::Equivalent
    } else {
        VerificationMethod::CoachReview
    };
    Some(QualityEvidence {
        run_id: s.run_id.clone(),
        policy_version: Identifier::try_from(scope.policy_version.clone()).ok()?,
        design_revision: Identifier::try_from(scope.design_revision.clone()).ok()?,
        tested_head: round.head_sha.clone(),
        tested_tree: round.code_tree_oid.clone(),
        expected: requirements.clone(),
        review_round: Identifier::try_from(round.id.clone()).ok()?,
        reviewers: round
            .expected_judges
            .iter()
            .map(|(member, family)| Reviewer {
                member: member.clone(),
                family: family.clone(),
            })
            .collect(),
        proofs,
        verification,
        independent_tests,
    })
}

fn unique<T: Ord>(it: impl Iterator<Item = T>) -> bool {
    let mut seen = BTreeSet::new();
    it.into_iter().all(|x| seen.insert(x))
}

fn proof_id(id: &str) -> bool {
    id.strip_prefix("proof-")
        .is_some_and(|n| !n.starts_with('0') && n.parse::<usize>().is_ok_and(|v| v > 0))
}

pub(super) fn consistent(run: &RunId, r: &Receipt, q: &QualityEvidence) -> bool {
    let Some((floor, mode)) = r.minimum_rigour.zip(r.actual_rigour) else {
        return false;
    };
    let Some(first) = q.reviewers.first() else {
        return false;
    };
    if q.run_id != *run
        || q.tested_head != r.result_sha
        || r.approval_ref.is_none()
        || floor > mode
        || mode < Rigour::Standard
        || q.expected.is_empty()
        || !q.reviewers.iter().any(|j| j.family != first.family)
        || !unique(q.reviewers.iter().map(|j| &j.member))
        || !unique(q.reviewers.iter().map(|j| &j.family))
        || !unique(q.expected.values().flatten())
        || q.expected.len() != r.issue_evidence.len()
        || !unique(r.issue_evidence.iter().map(|e| &e.issue_uuid))
        || r.verdicts.len() != VERDICTS.len()
        || !VERDICTS
            .iter()
            .all(|name| r.verdicts.iter().any(|v| v.name == *name))
        || r.checks.len() != q.proofs.len()
        || !unique(r.checks.iter().map(|c| &c.name))
        || r.checks.iter().any(|c| !q.proofs.contains_key(&c.name))
        || !q.proofs.contains_key("full_check")
        || mode == Rigour::Formal
            && (!q.proofs.contains_key("project.formal")
                || q.verification != VerificationMethod::IndependentRed)
        || q.verification != VerificationMethod::CoachReview && !q.proofs.contains_key("spec_tests")
        || !unique(
            q.proofs
                .values()
                .chain(q.independent_tests.iter().map(|t| &t.proof)),
        )
        || !q.proofs.values().all(|id| proof_id(id))
    {
        return false;
    }
    let mut tickets = BTreeMap::new();
    for e in &r.issue_evidence {
        let Some(expected) = q.expected.get(&e.issue_uuid) else {
            return false;
        };
        if !e.covered
            || e.ticket_ids.is_empty()
            || e.ticket_ids.len() != e.merged_shas.len()
            || !unique(e.ticket_ids.iter())
            || e.checks != r.checks
            || expected.is_empty()
            || e.requirement_ids.len() != expected.len()
            || !expected
                .iter()
                .all(|id| !id.trim().is_empty() && e.requirement_ids.contains(id))
        {
            return false;
        }
        for (ticket, sha) in e.ticket_ids.iter().zip(&e.merged_shas) {
            if sha == &r.base_sha || tickets.insert(ticket, sha).is_some_and(|seen| seen != sha) {
                return false;
            }
        }
    }
    if q.verification != VerificationMethod::IndependentRed {
        return q.independent_tests.is_empty();
    }
    tickets.len() == q.independent_tests.len()
        && unique(q.independent_tests.iter().map(|t| &t.ticket_id))
        && q.independent_tests.iter().all(|t| {
            tickets.contains_key(&t.ticket_id)
                && proof_id(&t.proof)
                && t.author != t.reviewer
                && t.author != t.builder
                && t.reviewer != t.builder
                && q.reviewers.iter().all(|j| j.member != t.builder)
        })
}

impl ExecutionSnapshotReply {
    /// Use this at scoped boundaries where the caller has the original request.
    pub fn verified_for(
        &self,
        request: &AdmitRunRequest,
        run: &RunId,
        head: &swarm_core::ids::CommitSha,
    ) -> bool {
        self.run_id == *run
            && self.verified_delivery(&request.context.base_sha, head)
            && self.receipt.as_ref().is_some_and(|r| {
                r.approval_ref == request.approval_ref
                    && r.actual_rigour == request.rigour
                    && r.quality.as_ref().is_some_and(|q| {
                        Some(&q.design_revision) == request.design_revision.as_ref()
                            && q.policy_version == request.context.policy_version
                            && q.design_revision == request.context.brief_revision
                            && q.expected.contains_key(&request.context.issue_uuid)
                            && q.expected.len() == request.issue_requirements.len()
                            && q.expected.iter().all(|(issue, ids)| {
                                request
                                    .issue_requirements
                                    .get(issue)
                                    .is_some_and(|expected| {
                                        expected.len() == ids.len()
                                            && ids.iter().all(|id| expected.contains(id))
                                    })
                            })
                    })
            })
    }
}
