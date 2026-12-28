//! Delivery decisions for approved designs. A negative or missing answer
//! for one part of a diff cannot be erased by a later coverage follow-up.

use serde::{Deserialize, Serialize};

mod status;
pub use status::{DeliveryState, DeliveryStatus};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Approved,
    Blocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    pub maintainability: Verdict,
    pub reuse: Verdict,
    pub regression: Verdict,
}

/// One entry per delivered batch, including omissions. Never infer individual
/// verdicts from the absence of findings. Keep the record across partial retries.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Assessments(Vec<Option<Review>>);

impl Assessments {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn record(&mut self, review: Option<Review>) {
        self.0.push(review);
    }
    pub fn approved(&self) -> bool {
        !self.is_empty()
            && self.0.iter().all(|reply| {
                reply.is_some_and(|r| {
                    [r.maintainability, r.reuse, r.regression]
                        .into_iter()
                        .all(|v| v == Verdict::Approved)
                })
            })
    }
}

use crate::{
    baseline::BaselineState,
    council::{CouncilRound, CouncilScopeDisposition, CouncilStatus},
    gates::{ProofKind, ProofRecord, evaluate_completion_gate},
    ports::CheckStatus,
    rigour_contract::valid_identifier,
    spec::SpecState,
    ticket::{Ticket, TicketState},
    types::Rigour,
};
use crate::{ids::CommitSha, scheduler::RunSnapshot};
use std::collections::{BTreeMap, BTreeSet};

/// The immutable owner-approved scope. Retained independently of the
/// coordinator's ticket IDs and worker-authored plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveryScope {
    pub base_sha: CommitSha,
    pub policy_version: String,
    pub design_revision: String,
    #[serde(deserialize_with = "crate::approved_design::unique_map")]
    pub issues: BTreeMap<String, Vec<String>>,
    pub verification: Verification,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Verification {
    /// Use the existing independent author, failing tests and lock mechanism.
    Feature,
    /// Independently supplied behavior tests, identical on the base and result.
    Extraction { tests: BTreeMap<String, String> },
    /// Existing independent provider decisions. These are not final diff reviews.
    Coach { council: BTreeMap<String, String> },
}

impl RunSnapshot {
    pub fn requires_independent_spec(&self) -> bool {
        self.rigour.requires_spec()
            || self
                .delivery_scope
                .as_ref()
                .is_some_and(|s| s.verification == Verification::Feature)
    }
}

// Execution v1 stores canonical, lowercase hyphenated issue keys. Ordinary
// launches must enforce the same shape even when no transport decoded them.
fn canonical_issue(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == b'-',
            _ => c.is_ascii_digit() || (b'a'..=b'f').contains(&c),
        })
}

impl DeliveryScope {
    pub fn matches(&self, observed: &BTreeMap<String, Vec<String>>) -> bool {
        observed.len() == self.issues.len()
            && self.issues.iter().all(|(issue, ids)| {
                observed.get(issue).is_some_and(|actual| {
                    actual.len() == ids.len()
                        && actual.iter().collect::<BTreeSet<_>>()
                            == ids.iter().collect::<BTreeSet<_>>()
                })
            })
    }
    pub fn valid(&self, rigour: Rigour) -> bool {
        let mut ids = BTreeSet::new();
        valid_identifier(&self.policy_version)
            && valid_identifier(&self.design_revision)
            && rigour.requires_blind_council()
            && !self.issues.is_empty()
            && self.issues.iter().all(|(issue, reqs)| {
                canonical_issue(issue)
                    && !reqs.is_empty()
                    && reqs.iter().all(|id| valid_identifier(id) && ids.insert(id))
            })
            && match &self.verification {
                Verification::Feature => true,
                Verification::Extraction { tests } => {
                    rigour == Rigour::Standard
                        && !tests.is_empty()
                        && tests.iter().all(|(path, hash)| {
                            crate::paths::normalize_repo_path(path).as_ref() == Some(path)
                                && matches!(hash.len(), 40 | 64)
                                && hash.bytes().all(|b| b.is_ascii_hexdigit())
                        })
                }
                Verification::Coach { council } => {
                    council
                        .keys()
                        .map(|key| key.to_ascii_lowercase())
                        .collect::<BTreeSet<_>>()
                        .len()
                        >= 3
                        && council.values().collect::<BTreeSet<_>>().len() == council.len()
                        && council.iter().all(|(provider, evidence)| {
                            valid_identifier(provider) && valid_identifier(evidence)
                        })
                }
            }
    }
}

fn passed(p: &ProofRecord) -> bool {
    p.passed && p.status == CheckStatus::Passed && !p.inherited_from_baseline
}

impl RunSnapshot {
    pub fn characterization(&self) -> Option<&BTreeMap<String, String>> {
        match &self.delivery_scope.as_ref()?.verification {
            Verification::Extraction { tests } => Some(tests),
            _ => None,
        }
    }

    pub fn requires_regression_suite(&self) -> bool {
        self.requires_independent_spec() || self.characterization().is_some()
    }

    /// Legacy Python proofs can report more failed subtests than methods.
    /// Only the original passing Hub proof can authorize a fresh measurement.
    pub fn legacy_unittest_proof(&self, spec: &crate::spec::SpecRecord) -> Option<&ProofRecord> {
        let old = spec.red_test.as_ref()?;
        if self.state != crate::scheduler::RunState::FinalVerification
            || self.delivery_scope.is_none()
            || !self.requires_independent_spec()
            || !old.is_valid_red_test()
            || old.failed_tests <= old.total_tests
            || spec.state != SpecState::Locked
            || spec.test_paths.is_empty()
            || spec.test_paths.len() != spec.locked_hashes.len()
            || !spec.test_paths.iter().all(|p| {
                std::path::Path::new(p)
                    .extension()
                    .is_some_and(|ext| ext == "py")
                    && spec.locked_hashes.contains_key(p)
            })
            || spec
                .verify_locked_hashes(&self.current_spec_file_hashes)
                .is_err()
            || !self
                .tickets
                .iter()
                .any(|t| t.id == spec.ticket_id && t.state == TicketState::Merged)
        {
            return None;
        }
        let proof = self.proofs.iter().rev().find(|p| {
            p.kind == ProofKind::RedTest
                && p.ticket_id.as_ref() == Some(&spec.ticket_id)
                && p.commit_sha == spec.commit_sha
        })?;
        (passed(proof)
            && proof.actor.as_str() == "hub"
            && proof.summary
                == format!(
                    "red test failed (exit 1) ({} tests, {} failed, compiled: true)",
                    old.total_tests, old.failed_tests
                ))
        .then_some(proof)
    }

    fn independent_red(&self, ticket: &Ticket) -> bool {
        let Some(builder) = self.ticket_builders.get(&ticket.id) else {
            return false;
        };
        let mut active = self
            .specs
            .iter()
            .filter(|spec| spec.ticket_id == ticket.id && spec.state != SpecState::Superseded);
        let Some(spec) = active.next() else {
            return false;
        };
        let red = self.proofs.iter().rposition(|p| {
            p.ticket_id.as_ref() == Some(&ticket.id)
                && p.kind == ProofKind::RedTest
                && p.commit_sha == spec.commit_sha
        });
        active.next().is_none()
            && spec.state == SpecState::Locked
            && !spec.test_paths.is_empty()
            && spec.test_paths.len() == spec.locked_hashes.len()
            && spec
                .test_paths
                .iter()
                .all(|path| spec.locked_hashes.get(path).is_some_and(|v| !v.is_empty()))
            && spec
                .verify_locked_hashes(&self.current_spec_file_hashes)
                .is_ok()
            && spec.validate_builder_assignment(builder).is_ok()
            && spec
                .verdict
                .as_ref()
                .is_some_and(|v| v.all_pass() && v.reviewer != spec.author)
            && spec
                .red_test
                .as_ref()
                .is_some_and(|r| r.is_valid_red_test() && r.failed_tests <= r.total_tests)
            && red.is_some_and(|index| {
                passed(&self.proofs[index])
                    && self
                        .proofs
                        .iter()
                        .enumerate()
                        .rev()
                        .find(|(_, p)| {
                            p.ticket_id.as_ref() == Some(&ticket.id)
                                && p.kind == ProofKind::FastCheck
                                && ticket.head_sha.as_ref() == Some(&p.commit_sha)
                        })
                        .is_some_and(|(i, p)| i > index && passed(p))
            })
    }

    fn has_full_review(&self, round: &CouncilRound) -> bool {
        let judges = round
            .expected_judges
            .iter()
            .map(|(j, _)| j.clone())
            .collect::<BTreeSet<_>>();
        let Some((first, family)) = round.expected_judges.first() else {
            return false;
        };
        let Some(manifest) = round.judge_coverage.get(first) else {
            return false;
        };
        Some(&round.head_sha) == self.run_root_head.as_ref()
            && Some(&round.code_tree_oid) == self.code_tree_oid.as_ref()
            && round.scope_disposition == Some(CouncilScopeDisposition::InitialFull)
            && round.scope_base_sha.is_none()
            && round.status == CouncilStatus::Passed
            && !round.degraded_single_family
            && !round.is_reduced()
            && round.open_findings().is_empty()
            && round.summary().pending_audits == 0
            && round.expected_judges.iter().any(|(_, f)| f != family)
            && round
                .expected_judges
                .iter()
                .map(|(_, f)| f)
                .collect::<BTreeSet<_>>()
                .len()
                == judges.len()
            && !self
                .reduced_councils
                .iter()
                .any(|reduced| reduced.round_id == round.id)
            && !self
                .model_reassignments
                .iter()
                .any(|model| model.family_rule_override.is_some())
            && judges.len() == round.expected_judges.len()
            && round.submitted_judges == judges
            && round.judge_coverage.len() == judges.len()
            && !manifest.files_to_review.is_empty()
            && judges.iter().all(|j| {
                !self.ticket_builders.values().any(|builder| builder == j)
                    && round.judge_coverage.get(j).is_some_and(|c| {
                        c.files_to_review == manifest.files_to_review
                            && c.reviewed_files == manifest.files_to_review
                            && c.assessments.approved()
                    })
            })
    }

    pub fn exact_final_proof(&self, kind: &ProofKind) -> Option<(usize, &ProofRecord)> {
        self.proofs
            .iter()
            .enumerate()
            .rev()
            .find(|(_, p)| {
                p.ticket_id.is_none()
                    && &p.kind == kind
                    && Some(&p.commit_sha) == self.run_root_head.as_ref()
                    && Some(&p.code_tree_oid) == self.code_tree_oid.as_ref()
            })
            .filter(|(_, p)| passed(p))
    }

    fn preserves_design(&self) -> bool {
        self.approved_design.as_ref().is_none_or(|design| {
            self.delivery_scope
                .as_deref()
                .is_some_and(|s| design.matches_delivery(s))
                && self.approval_ref.as_ref() == Some(&design.approval_ref)
                && self.minimum_rigour.is_some_and(|r| r >= design.design.mode)
                && design.check_snapshot(self).is_ok()
        })
    }

    /// Recomputed on the current snapshot for completion, application and projection.
    /// Earlier unbound runs keep their original completion rules.
    pub fn delivery_blocker(&self) -> Option<&'static str> {
        if !self.preserves_design() {
            return Some("delivery must preserve the approved planning and verification scope");
        }
        let scope = self.delivery_scope.as_ref()?;
        if !scope.valid(self.rigour)
            || self.minimum_rigour.is_none_or(|min| min > self.rigour)
            || self.approval_ref.is_none()
            || self
                .run_root_head
                .as_ref()
                .is_none_or(|h| *h == scope.base_sha)
            || self.code_tree_oid.is_none()
            || self.pending_card().is_some()
            || !self.unresolved_defects.is_empty()
        {
            return Some("missing approval, changed rigour, pending decision or unresolved defect");
        }
        let gate = evaluate_completion_gate(&self.gate_input());
        if !gate.passed || !gate.cli_waived_gates.is_empty() || !gate.approved_overrides.is_empty()
        {
            return Some("unsatisfied or waived verification gate");
        }
        let required = scope.issues.values().flatten().collect::<BTreeSet<_>>();
        let mut covered = BTreeSet::new();
        for t in self
            .tickets
            .iter()
            .filter(|t| t.state != TicketState::Cancelled)
        {
            if t.state != TicketState::Merged
                || t.merged_sha.is_none()
                || t.head_sha.is_none()
                || t.covers_requirements.is_empty()
                || t.covers_requirements.iter().any(|r| !required.contains(r))
            {
                return Some("unmerged or unapproved work");
            }
            covered.extend(t.covers_requirements.iter());
            if self.requires_independent_spec() && !self.independent_red(t) {
                return Some(
                    "missing independent red test, protected test or subsequent green check",
                );
            }
        }
        if required != covered {
            return Some("missing approved requirements");
        }
        if self.exact_final_proof(&ProofKind::FullCheck).is_none()
            || self.all_required_project_checks().into_iter().any(|id| {
                self.exact_final_proof(&ProofKind::ProjectCheck(id))
                    .is_none()
            })
            || self.requires_independent_spec()
                && self.exact_final_proof(&ProofKind::SpecTests).is_none()
        {
            return Some("missing proof on tested head and tree");
        }
        if self.rigour == Rigour::Formal
            && !self.formal_proof.as_ref().is_some_and(|target| {
                self.exact_final_proof(&ProofKind::ProjectCheck("formal".into()))
                    .is_some_and(|(_, p)| target.matches_summary(&p.summary))
            })
        {
            return Some("missing relevant formal proof");
        }
        if let Verification::Extraction { .. } = &scope.verification {
            let before = self
                .proofs
                .iter()
                .rev()
                .find(|p| {
                    p.ticket_id.is_none()
                        && p.kind == ProofKind::FullCheck
                        && p.commit_sha == scope.base_sha
                        && passed(p)
                })
                .and_then(|p| p.summary.rsplit_once(EQUIVALENCE).map(|(_, result)| result));
            let after = self
                .exact_final_proof(&ProofKind::SpecTests)
                .map(|(_, p)| p.summary.as_str());
            if self.baseline != BaselineState::Passed
                || before.is_none_or(str::is_empty)
                || before != after
            {
                return Some("independent characterization differs between base and result");
            }
        }
        if !self
            .council
            .as_ref()
            .is_some_and(|r| self.has_full_review(r))
        {
            return Some(
                "full independent maintainability, reuse and regression verdicts required on this revision",
            );
        }
        None
    }
}

/// Separates the locally executed suite from the regular baseline summary.
pub const EQUIVALENCE: &str = "\nIndependent characterization: ";

#[cfg(test)]
mod tests {
    use super::*;

    fn yes() -> Review {
        Review {
            maintainability: Verdict::Approved,
            reuse: Verdict::Approved,
            regression: Verdict::Approved,
        }
    }

    #[test]
    fn a_clean_followup_cannot_hide_a_missing_or_negative_review() {
        let mut negative = yes();
        negative.reuse = Verdict::Blocked;
        for reply in [Some(negative), None] {
            let mut all = Assessments::default();
            assert!(!all.approved());
            all.record(Some(yes()));
            assert!(all.approved());
            all.record(reply);
            all.record(Some(yes()));
            assert!(!all.approved());
        }
    }
}
