use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::controls::{DroppedJudge, ReducedCouncilRecord};
use crate::error::CoreError;
use crate::ids::{CommitSha, MemberName, TreeOid};
use crate::types::{MAX_COUNCIL_FIX_ROUNDS_LIMIT, ModelFamily};

pub use crate::council_coverage::{
    MAX_PRIOR_COUNCIL_FINDINGS, PriorCouncilFinding, ReviewCoverage,
    confirmed_blocking_blind_summary,
};

pub use crate::council_repair::{RejectedRepair, RepairAttempt, RepairFailure, group_findings};

/// Severity of a finding raised by a blind council judge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum FindingSeverity {
    P0,
    P1,
    P2,
}

impl FindingSeverity {
    pub const fn is_blocking(self) -> bool {
        matches!(self, Self::P0 | Self::P1)
    }
}

/// Stage-2 forensic trace audit disposition for a blind judge finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditVerdict {
    Confirmed,
    Duplicate,
    FalsePositive,
    OutOfScope,
}

/// Input finding submitted by a blind judge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JudgeFindingInput {
    pub severity: FindingSeverity,
    pub file_path: String,
    pub summary: String,
}

impl JudgeFindingInput {
    /// Reject ambiguous identities when receiving new reports. Old saved reports must
    /// remain readable, including ones with a line number in the path.
    pub fn validate_path(&self) -> Result<(), CoreError> {
        let path = self.file_path.as_str();
        if !crate::paths::is_concrete_path(path) {
            return Err(CoreError::InvalidConfig(
                "file_path must be a single normalized repository path. Put line numbers in the summary.".into(),
            ));
        }
        Ok(())
    }

    /// Only the trusted diff manifest can distinguish a literal bracketed
    /// filename from a character-class pattern. Never use a judge's claims.
    pub fn validate_in_manifest(
        &self,
        files: &[String],
        generated: &[String],
    ) -> Result<(), CoreError> {
        self.validate_path()?;
        if self.file_path.contains(['[', ']'])
            && !files.contains(&self.file_path)
            && !generated.contains(&self.file_path)
        {
            return Err(CoreError::InvalidConfig(
                "Use the exact bracketed file_path from the review manifest.".into(),
            ));
        }
        Ok(())
    }
}

/// A single defect or observation recorded during a blind council round.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CouncilFinding {
    pub id: u64,
    pub judge_member: MemberName,
    pub judge_family: ModelFamily,
    pub severity: FindingSeverity,
    pub file_path: String,
    pub summary: String,
    pub auditor: Option<MemberName>,
    pub audit_verdict: Option<AuditVerdict>,
    pub audit_note: Option<String>,
}

impl CouncilFinding {
    /// Reserved provenance for a predecessor's report. It never supplies a judge vote,
    /// family quorum or file coverage for the current round.
    pub fn is_inherited_check(&self) -> bool {
        self.judge_member.as_str() == "inherited-report"
    }

    pub fn needs_audit_note(&self, verdict: AuditVerdict, note: Option<&str>) -> bool {
        self.is_inherited_check()
            && verdict == AuditVerdict::FalsePositive
            && note.is_none_or(|reason| reason.trim().is_empty())
    }
}

/// Judge topology derived from currently healthy provider model families.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CouncilPlan {
    ThreeJudgeCrossFamily(ModelFamily, ModelFamily, ModelFamily),
    TwoJudgeCrossFamily(ModelFamily, ModelFamily),
    SingleFamilyBlind(ModelFamily),
}

impl CouncilPlan {
    /// Builds a 3-judge cross-family plan when `>= 3` distinct families are healthy,
    /// a 2-judge cross-family plan when `2` are healthy, or degrades cleanly to a single
    /// fresh blinded judge when only `1` family is healthy.
    pub fn from_healthy_families(families: &[ModelFamily]) -> Result<Self, CoreError> {
        let mut unique = Vec::new();
        for family in families {
            if !unique.contains(family) {
                unique.push(family.clone());
            }
        }
        match unique.as_slice() {
            [] => Err(CoreError::InvalidConfig(
                "cannot plan blind council with zero healthy model families".to_owned(),
            )),
            [only] => Ok(Self::SingleFamilyBlind(only.clone())),
            [first, second] => Ok(Self::TwoJudgeCrossFamily(first.clone(), second.clone())),
            [first, second, third, ..] => Ok(Self::ThreeJudgeCrossFamily(
                first.clone(),
                second.clone(),
                third.clone(),
            )),
        }
    }

    pub const fn is_degraded_single_family(&self) -> bool {
        matches!(self, Self::SingleFamilyBlind(_))
    }

    pub const fn judge_count(&self) -> usize {
        match self {
            Self::ThreeJudgeCrossFamily(_, _, _) => 3,
            Self::TwoJudgeCrossFamily(_, _) => 2,
            Self::SingleFamilyBlind(_) => 1,
        }
    }

    pub fn families(&self) -> Vec<ModelFamily> {
        match self {
            Self::ThreeJudgeCrossFamily(a, b, c) => vec![a.clone(), b.clone(), c.clone()],
            Self::TwoJudgeCrossFamily(a, b) => vec![a.clone(), b.clone()],
            Self::SingleFamilyBlind(a) => vec![a.clone()],
        }
    }
}

/// Lifecycle state of one blind council round.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CouncilStatus {
    Judging,
    Auditing,
    Fixing,
    Passed,
    Escalated,
}

/// Deterministic evaluation outcome for a `CouncilRound`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CouncilOutcome {
    WaitingForJudges,
    NeedsTraceAudit,
    TriggerFixRound {
        confirmed_finding_ids: Vec<u64>,
    },
    Passed {
        degraded_single_family: bool,
        #[serde(default)]
        reduced_council: bool,
    },
    EscalateToOwner {
        surviving_finding_ids: Vec<u64>,
    },
    IncompleteCoverage {
        unreviewed_by_judge: BTreeMap<MemberName, Vec<String>>,
    },
}

/// The diff selected before dispatching the first judge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CouncilScopeDisposition {
    InitialFull,
    Scoped,
    FallbackMissingPreviousHead,
    FallbackIdenticalHead,
    FallbackNonAncestor,
    FallbackAncestryCheckFailed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnresolvedDefectRef {
    pub origin_run_id: crate::ids::RunId,
    pub round_id: String,
    pub finding_id: u64,
    pub severity: FindingSeverity,
    pub file_path: String,
    pub summary: String,
    /// Latest code tree the defect was confirmed on. A review of that same tree cannot show
    /// it resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_tree_oid: Option<TreeOid>,
}

/// Report totals and mutually exclusive finding counts, independent of round status.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CouncilRoundSummary {
    pub raw_reports: usize,
    pub confirmed_blockers: usize,
    pub confirmed_p0: usize,
    pub confirmed_p1: usize,
    pub duplicates: usize,
    pub false_positives: usize,
    pub out_of_scope: usize,
    pub advisories: usize,
    pub pending_audits: usize,
}

/// State machine for one blind council evaluation + Stage-2 trace audit round.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CouncilRound {
    pub id: String,
    pub head_sha: CommitSha,
    pub code_tree_oid: TreeOid,
    pub fix_round: u32,
    pub max_fix_rounds: u32,
    pub expected_judges: Vec<(MemberName, ModelFamily)>,
    pub submitted_judges: BTreeSet<MemberName>,
    pub degraded_single_family: bool,
    pub status: CouncilStatus,
    pub findings: Vec<CouncilFinding>,
    /// Judges explicitly removed from this round by the owner ("proceed without this judge").
    #[serde(default)]
    pub dropped_judges: Vec<DroppedJudge>,
    /// Per-judge file review coverage for this round.
    #[serde(default)]
    pub judge_coverage: BTreeMap<MemberName, ReviewCoverage>,
    /// Previous council head commit when this round (`fix_round >= 1`) is a scoped
    /// re-verification after a council fix (`None` on `council-1` or full-diff rounds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_base_sha: Option<CommitSha>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_disposition: Option<CouncilScopeDisposition>,
}

impl CouncilRound {
    pub fn new(
        id: String,
        head_sha: CommitSha,
        code_tree_oid: TreeOid,
        fix_round: u32,
        max_fix_rounds: u32,
        expected_judges: Vec<(MemberName, ModelFamily)>,
        degraded_single_family: bool,
    ) -> Result<Self, CoreError> {
        if id.trim().is_empty() || expected_judges.is_empty() {
            return Err(CoreError::InvalidConfig(
                "council round requires a non-empty id and at least one judge".to_owned(),
            ));
        }
        let mut names = BTreeSet::new();
        let mut families = Vec::new();
        for (member, family) in &expected_judges {
            if !names.insert(member.clone()) {
                return Err(CoreError::InvalidConfig(format!(
                    "duplicate council judge '{member}' in round '{id}'"
                )));
            }
            if !families.contains(family) {
                families.push(family.clone());
            }
        }
        if degraded_single_family && expected_judges.len() != 1 {
            return Err(CoreError::InvalidConfig(format!(
                "degraded single-family round '{id}' must have exactly 1 judge"
            )));
        }
        if !degraded_single_family
            && (expected_judges.len() < 2 || families.len() != expected_judges.len())
        {
            return Err(CoreError::InvalidConfig(format!(
                "non-degraded council round '{id}' requires >= 2 judges each from a distinct model family"
            )));
        }
        Ok(Self {
            id,
            head_sha,
            code_tree_oid,
            fix_round,
            max_fix_rounds,
            expected_judges,
            submitted_judges: BTreeSet::new(),
            degraded_single_family,
            status: CouncilStatus::Judging,
            findings: Vec::new(),
            dropped_judges: Vec::new(),
            judge_coverage: BTreeMap::new(),
            scope_base_sha: None,
            scope_disposition: None,
        })
    }

    pub fn summary(&self) -> CouncilRoundSummary {
        let mut counts = CouncilRoundSummary {
            raw_reports: self.findings.len(),
            ..CouncilRoundSummary::default()
        };
        for finding in &self.findings {
            match (finding.severity, finding.audit_verdict) {
                (FindingSeverity::P2, _) => counts.advisories += 1,
                (FindingSeverity::P0, Some(AuditVerdict::Confirmed)) => counts.confirmed_p0 += 1,
                (FindingSeverity::P1, Some(AuditVerdict::Confirmed)) => counts.confirmed_p1 += 1,
                (_, Some(AuditVerdict::Duplicate)) => counts.duplicates += 1,
                (_, Some(AuditVerdict::FalsePositive)) => counts.false_positives += 1,
                (_, Some(AuditVerdict::OutOfScope)) => counts.out_of_scope += 1,
                (_, None) => counts.pending_audits += 1,
            }
        }
        counts.confirmed_blockers = counts.confirmed_p0 + counts.confirmed_p1;
        counts
    }

    /// Number of judges this round started with before any owner drop.
    pub fn configured_judge_count(&self) -> usize {
        self.expected_judges.len() + self.dropped_judges.len()
    }

    /// `true` when the owner explicitly proceeded without one or more configured judges.
    pub fn is_reduced(&self) -> bool {
        !self.dropped_judges.is_empty()
    }

    /// Summary of a reduced round (`None` when all configured judges remain).
    pub fn reduced_record(&self) -> Option<ReducedCouncilRecord> {
        self.is_reduced().then(|| ReducedCouncilRecord {
            round_id: self.id.clone(),
            configured_judges: self.configured_judge_count(),
            active_judges: self.expected_judges.len(),
            dropped_judges: self.dropped_judges.clone(),
            degraded_single_family: self.degraded_single_family,
        })
    }

    pub fn record_judge_submission(
        &mut self,
        judge: &MemberName,
        judge_family: &ModelFamily,
        findings: Vec<JudgeFindingInput>,
        coverage: Option<ReviewCoverage>,
    ) -> Result<CouncilOutcome, CoreError> {
        if self.status != CouncilStatus::Judging {
            return Err(CoreError::invalid_transition(
                format!("{:?}", self.status),
                "record_judge_submission",
                "judge submissions are only accepted while Judging",
            ));
        }
        let Some((_, expected_family)) = self.expected_judges.iter().find(|(m, _)| m == judge)
        else {
            return Err(CoreError::invalid_transition(
                format!("{:?}", self.status),
                "record_judge_submission",
                format!(
                    "member '{judge}' is not an expected judge for '{}'",
                    self.id
                ),
            ));
        };
        if expected_family != judge_family {
            return Err(CoreError::RoleConflict {
                member: judge.as_str().to_owned(),
                existing: format!("{expected_family:?}"),
                attempted: format!("{judge_family:?}"),
            });
        }
        let (files, generated) = coverage.as_ref().map_or((&[][..], &[][..]), |c| {
            (c.files_to_review.as_slice(), c.generated_files.as_slice())
        });
        for finding in &findings {
            finding.validate_in_manifest(files, generated)?;
        }
        if !self.submitted_judges.insert(judge.clone()) {
            return Err(CoreError::invalid_transition(
                format!("{:?}", self.status),
                "record_judge_submission",
                format!("judge '{judge}' already submitted for round '{}'", self.id),
            ));
        }

        let start_id = self.findings.iter().map(|f| f.id).max().unwrap_or(0) + 1;
        for (id, item) in (start_id..).zip(findings) {
            self.findings.push(CouncilFinding {
                id,
                judge_member: judge.clone(),
                judge_family: judge_family.clone(),
                severity: item.severity,
                file_path: item.file_path,
                summary: item.summary,
                auditor: None,
                audit_verdict: None,
                audit_note: None,
            });
        }

        if let Some(cov) = coverage {
            self.judge_coverage.insert(judge.clone(), cov);
        }

        let outcome = self.evaluate();
        self.sync_status(&outcome);
        Ok(outcome)
    }

    pub fn record_audit_verdict(
        &mut self,
        finding_id: u64,
        auditor: &MemberName,
        disallowed_auditors: &[MemberName],
        verdict: AuditVerdict,
        note: Option<String>,
    ) -> Result<CouncilOutcome, CoreError> {
        if self.status != CouncilStatus::Auditing {
            return Err(CoreError::invalid_transition(
                format!("{:?}", self.status),
                "record_audit_verdict",
                "audit verdicts are only accepted while Auditing",
            ));
        }
        if self.expected_judges.iter().any(|(m, _)| m == auditor) {
            return Err(CoreError::RoleConflict {
                member: auditor.as_str().to_owned(),
                existing: "blind_judge".to_owned(),
                attempted: "trace_audit".to_owned(),
            });
        }
        if auditor.is_coordinator() || disallowed_auditors.contains(auditor) {
            return Err(CoreError::RoleConflict {
                member: auditor.as_str().to_owned(),
                existing: "author_or_builder_or_coordinator".to_owned(),
                attempted: "trace_audit".to_owned(),
            });
        }
        let Some(finding) = self.findings.iter_mut().find(|f| f.id == finding_id) else {
            return Err(CoreError::InvalidConfig(format!(
                "unknown council finding id {finding_id} in round '{}'",
                self.id
            )));
        };
        if finding.audit_verdict.is_some() {
            return Err(CoreError::invalid_transition(
                format!("{:?}", self.status),
                "record_audit_verdict",
                format!("finding {finding_id} already has an audit verdict"),
            ));
        }
        if finding.needs_audit_note(verdict, note.as_deref()) {
            return Err(CoreError::InvalidConfig(
                "explain why the inherited defect no longer applies to this tree".into(),
            ));
        }
        finding.auditor = Some(auditor.clone());
        finding.audit_verdict = Some(verdict);
        finding.audit_note = note;

        let outcome = self.evaluate();
        self.sync_status(&outcome);
        Ok(outcome)
    }

    pub fn evaluate(&self) -> CouncilOutcome {
        if self.submitted_judges.len() < self.expected_judges.len() {
            return CouncilOutcome::WaitingForJudges;
        }

        let has_unaudited_blocking = self
            .findings
            .iter()
            .any(|f| f.severity.is_blocking() && f.audit_verdict.is_none());
        if has_unaudited_blocking {
            return CouncilOutcome::NeedsTraceAudit;
        }

        let confirmed = || self.confirmed_blocking();
        let confirmed_ids: Vec<u64> = confirmed().map(|f| f.id).collect();
        let ships_as_followups = self.fix_round >= MAX_COUNCIL_FIX_ROUNDS_LIMIT
            && confirmed().all(|f| f.severity != FindingSeverity::P0);

        if confirmed_ids.is_empty() || ships_as_followups {
            let unreviewed_by_judge: BTreeMap<MemberName, Vec<String>> = self
                .expected_judges
                .iter()
                .filter_map(|(judge, _)| match self.judge_coverage.get(judge) {
                    Some(cov) => {
                        let missing = cov.unreviewed_files();
                        (!missing.is_empty()).then(|| (judge.clone(), missing))
                    }
                    None => Some((
                        judge.clone(),
                        vec!["(no review coverage recorded)".to_owned()],
                    )),
                })
                .collect();
            if !unreviewed_by_judge.is_empty() {
                return CouncilOutcome::IncompleteCoverage {
                    unreviewed_by_judge,
                };
            }
            return CouncilOutcome::Passed {
                degraded_single_family: self.degraded_single_family,
                reduced_council: self.is_reduced(),
            };
        }

        if self.has_fix_round_left() {
            CouncilOutcome::TriggerFixRound {
                confirmed_finding_ids: confirmed_ids,
            }
        } else {
            CouncilOutcome::EscalateToOwner {
                surviving_finding_ids: confirmed_ids,
            }
        }
    }

    /// P0/P1 findings the trace audit confirmed.
    pub fn confirmed_blocking(&self) -> impl Iterator<Item = &CouncilFinding> {
        self.findings.iter().filter(|f| {
            f.severity.is_blocking() && f.audit_verdict == Some(AuditVerdict::Confirmed)
        })
    }

    /// Whether another fix may run. The hard cap also binds rounds saved under a higher one.
    pub(crate) fn has_fix_round_left(&self) -> bool {
        self.fix_round < self.max_fix_rounds.min(MAX_COUNCIL_FIX_ROUNDS_LIMIT)
    }

    /// Confirmed P0/P1 findings no fix round will address: shipped as follow-ups on a passed
    /// round, or left on an escalated one the owner waived.
    pub fn open_findings(&self) -> Vec<&CouncilFinding> {
        match self.status {
            CouncilStatus::Passed | CouncilStatus::Escalated => self.confirmed_blocking().collect(),
            CouncilStatus::Judging | CouncilStatus::Auditing | CouncilStatus::Fixing => Vec::new(),
        }
    }

    /// Plain-words per-judge coverage summary for cards and reports.
    pub fn coverage_summary(&self) -> String {
        crate::council_coverage::format_coverage_summary(self)
    }

    pub(crate) fn sync_status(&mut self, outcome: &CouncilOutcome) {
        self.status = match outcome {
            CouncilOutcome::WaitingForJudges => CouncilStatus::Judging,
            CouncilOutcome::NeedsTraceAudit => CouncilStatus::Auditing,
            CouncilOutcome::TriggerFixRound { .. } => CouncilStatus::Fixing,
            CouncilOutcome::Passed {
                degraded_single_family: true,
                ..
            }
            | CouncilOutcome::EscalateToOwner { .. }
            | CouncilOutcome::IncompleteCoverage { .. } => CouncilStatus::Escalated,
            CouncilOutcome::Passed { .. } => CouncilStatus::Passed,
        };
    }
}
