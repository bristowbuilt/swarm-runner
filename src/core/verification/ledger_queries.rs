//! Query and standing-proof helpers over [`VerificationLedger`].

use crate::core::benchmark::BenchmarkRun;
use crate::core::check_mode::CheckMode;
use crate::core::formal::FormalCheckRun;
use crate::core::types::{MemberName, RoleId};
use crate::core::verify_pack::VerificationPackRun;

use super::{BuilderTip, ProofDetail, ProofKind, ProofRecord, SafetyProof, VerificationLedger};

impl VerificationLedger {
    /// Keeps `findings` beside sign-off `record`; nothing is stored for none.
    pub fn attach_findings(&mut self, record: &ProofRecord, findings: Vec<super::ReviewFinding>) {
        if !findings.is_empty() {
            self.signoff_findings.push(super::SignOffFindings {
                runner: record.runner.clone(),
                recorded_at_utc: record.recorded_at_utc.clone(),
                findings,
            });
        }
    }

    /// Every sign-off as a [`super::QaSignOff`], each with the findings recorded with it.
    pub fn qa_signoffs(&self) -> Vec<super::QaSignOff> {
        self.sign_offs()
            .filter_map(|r| {
                let mut signoff = r.to_qa_signoff(Vec::new())?;
                signoff.findings = self
                    .signoff_findings
                    .iter()
                    .find(|f| f.runner == r.runner && f.recorded_at_utc == r.recorded_at_utc)
                    .map(|f| f.findings.clone())
                    .unwrap_or_default();
                Some(signoff)
            })
            .collect()
    }

    /// Appends a proof record while keeping bulky check/pack/formal records bounded.
    pub fn record(&mut self, record: ProofRecord) {
        let kind = record.kind;
        let cap = match kind {
            ProofKind::FullCheck => 64,
            ProofKind::VerificationPack | ProofKind::FormalModel | ProofKind::Benchmark => 32,
            ProofKind::SpecTests
            | ProofKind::BlastRadius
            | ProofKind::VisualQa
            | ProofKind::MutationCheck
            | ProofKind::ReviewSignOff => 256,
        };
        self.proofs.push(record);
        let count = self.proofs.iter().filter(|r| r.kind == kind).count();
        if count > cap {
            let mut drop = count - cap;
            self.proofs.retain(|r| {
                if r.kind == kind && drop > 0 {
                    drop -= 1;
                    false
                } else {
                    true
                }
            });
        }
    }

    /// Commits whose latest `FullCheck` status is a clean `full` pass.
    pub fn passed_full_check_commits(&self) -> Vec<String> {
        let mut out = Vec::new();
        for rec in &self.proofs {
            if rec.kind != ProofKind::FullCheck {
                continue;
            }
            let Some(sha) = rec.commit_sha.as_deref() else {
                continue;
            };
            if !out.iter().any(|existing| existing == sha) && self.commit_has_clean_full_pass(sha) {
                out.push(sha.to_owned());
            }
        }
        out
    }

    fn commit_has_clean_full_pass(&self, sha: &str) -> bool {
        for rec in self.proofs.iter().rev() {
            if rec.kind != ProofKind::FullCheck || rec.commit_sha.as_deref() != Some(sha) {
                continue;
            }
            if !rec.passed {
                return false;
            }
            if matches!(
                rec.detail,
                ProofDetail::FullCheck {
                    mode: CheckMode::Full,
                    clean_commit: true,
                    ..
                }
            ) {
                return true;
            }
        }
        false
    }

    /// Iterator over all [`ProofKind::ReviewSignOff`] records in chronological order.
    pub fn sign_offs(&self) -> impl Iterator<Item = &ProofRecord> {
        self.proofs
            .iter()
            .filter(|r| r.kind == ProofKind::ReviewSignOff)
    }

    /// Returns true if the latest visual QA record passed with at least one screenshot.
    pub fn latest_visual_qa_passed(&self) -> bool {
        self.proofs
            .iter()
            .rev()
            .find(|r| r.kind == ProofKind::VisualQa)
            .is_some_and(|r| r.passed && !r.visual_screenshots().is_empty())
    }

    /// Returns captured screenshot paths from the most recent visual QA record carrying screenshots.
    pub fn latest_visual_qa_screenshots(&self) -> Vec<String> {
        self.proofs
            .iter()
            .rev()
            .find(|r| r.kind == ProofKind::VisualQa && !r.visual_screenshots().is_empty())
            .map(|r| r.visual_screenshots().to_vec())
            .unwrap_or_default()
    }

    /// All persisted verification pack runs in chronological order.
    pub fn verification_pack_runs(&self) -> Vec<VerificationPackRun> {
        self.proofs
            .iter()
            .filter_map(ProofRecord::verification_pack)
            .cloned()
            .collect()
    }

    /// All persisted formal model-check runs in chronological order.
    pub fn formal_check_runs(&self) -> Vec<FormalCheckRun> {
        self.proofs
            .iter()
            .filter_map(ProofRecord::formal_check)
            .cloned()
            .collect()
    }

    /// All persisted benchmark runs in chronological order.
    pub fn benchmark_runs(&self) -> Vec<BenchmarkRun> {
        self.proofs
            .iter()
            .filter_map(ProofRecord::benchmark_run)
            .cloned()
            .collect()
    }

    /// All persisted blast-radius safety proofs paired with their owning [`ProofRecord`].
    pub fn all_safety_proofs(&self) -> Vec<(&ProofRecord, &SafetyProof)> {
        self.proofs
            .iter()
            .filter(|r| r.kind == ProofKind::BlastRadius)
            .flat_map(|r| r.safety_proofs().iter().map(move |p| (r, p)))
            .collect()
    }
}

/// Returns true if `role` is one of the 4 independent verifier roles.
pub const fn is_independent_qa_role(role: RoleId) -> bool {
    matches!(
        role,
        RoleId::Reviewer | RoleId::Qa | RoleId::VisualCritic | RoleId::FormalVerifier
    )
}

pub(super) fn is_builder_member(builders: &[BuilderTip], member: &MemberName) -> bool {
    builders.iter().any(|b| &b.name == member)
}

pub(super) fn matches_head(record_sha: Option<&str>, current_head_sha: Option<&str>) -> bool {
    current_head_sha.is_none_or(|head| record_sha == Some(head))
}

/// The latest independent sign-off on `builder` (`None`: the whole run) at `commit`.
/// A later rejection of the same commit withdraws an approval. A builder's own record is ignored.
pub fn latest_word<'a>(
    ledger: &'a VerificationLedger,
    builders: &[BuilderTip],
    builder: Option<&MemberName>,
    commit: Option<&str>,
) -> Option<&'a ProofRecord> {
    ledger.proofs.iter().rev().find(|r| {
        r.kind == ProofKind::ReviewSignOff
            && is_independent_qa_role(r.runner_role)
            && !is_builder_member(builders, &r.runner)
            && r.signoff_builder() == builder
            && r.commit_sha.as_deref() == commit
    })
}

/// Every commit whose latest sign-off (on a builder, killed or not, or on the whole run) is an
/// approval.
pub fn approved_commits(ledger: &VerificationLedger, builders: &[BuilderTip]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for r in ledger.sign_offs() {
        let Some(commit) = r.commit_sha.as_deref() else {
            continue;
        };
        if !out.iter().any(|c| c == commit)
            && latest_word(ledger, builders, r.signoff_builder(), Some(commit))
                .is_some_and(|w| w.passed)
        {
            out.push(commit.to_owned());
        }
    }
    out
}

/// Collects all standing `SafetyProof`s from independent non-builder `BlastRadius` records on
/// `commit` recorded since the latest whole-run rejection on `commit`.
pub fn standing_whole_run_safety_proofs<'a>(
    ledger: &'a VerificationLedger,
    builders: &[BuilderTip],
    commit: Option<&str>,
) -> Vec<&'a SafetyProof> {
    let mut proofs = Vec::new();
    for r in ledger.proofs.iter().rev() {
        if !is_independent_qa_role(r.runner_role)
            || is_builder_member(builders, &r.runner)
            || !matches_head(r.commit_sha.as_deref(), commit)
        {
            continue;
        }
        if r.kind == ProofKind::ReviewSignOff && r.signoff_builder().is_none() && !r.passed {
            break;
        }
        if r.kind == ProofKind::BlastRadius {
            if !r.passed {
                break;
            }
            proofs.extend(r.safety_proofs().iter());
        }
    }
    proofs
}
