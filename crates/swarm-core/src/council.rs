use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::ids::{CommitSha, MemberName, TreeOid};
use crate::types::ModelFamily;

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
    FalsePositive,
    OutOfScope,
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
    pub audit_verdict: Option<AuditVerdict>,
    pub audit_note: Option<String>,
}

/// Judge topology derived from currently healthy provider model families.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CouncilPlan {
    TwoJudgeCrossFamily(ModelFamily, ModelFamily),
    SingleFamilyBlind(ModelFamily),
}

impl CouncilPlan {
    /// Builds a 2-judge cross-family plan when `>= 2` distinct families are healthy,
    /// or degrades cleanly to a single fresh blinded judge when only 1 family is healthy.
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
            [first, second, ..] => Ok(Self::TwoJudgeCrossFamily(first.clone(), second.clone())),
        }
    }

    pub const fn is_degraded_single_family(&self) -> bool {
        matches!(self, Self::SingleFamilyBlind(_))
    }

    pub const fn judge_count(&self) -> usize {
        match self {
            Self::TwoJudgeCrossFamily(_, _) => 2,
            Self::SingleFamilyBlind(_) => 1,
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
    TriggerFixRound { confirmed_finding_ids: Vec<u64> },
    Passed { degraded_single_family: bool },
    EscalateToOwner { surviving_finding_ids: Vec<u64> },
}

/// State machine for one blind council evaluation + Stage-2 trace audit round.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CouncilRound {
    pub id: String,
    pub head_sha: CommitSha,
    pub code_tree_oid: TreeOid,
    pub fix_round: u32,
    pub max_fix_rounds: u32,
    pub expected_judges: Vec<MemberName>,
    pub submitted_judges: BTreeSet<MemberName>,
    pub degraded_single_family: bool,
    pub status: CouncilStatus,
    pub findings: Vec<CouncilFinding>,
}

impl CouncilRound {
    pub fn new(
        id: String,
        head_sha: CommitSha,
        code_tree_oid: TreeOid,
        fix_round: u32,
        max_fix_rounds: u32,
        expected_judges: Vec<MemberName>,
        degraded_single_family: bool,
    ) -> Result<Self, CoreError> {
        if id.trim().is_empty() || expected_judges.is_empty() {
            return Err(CoreError::InvalidConfig(
                "council round requires a non-empty id and at least one judge".to_owned(),
            ));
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
        })
    }

    pub fn record_judge_submission(
        &mut self,
        judge: &MemberName,
        judge_family: &ModelFamily,
        findings: Vec<(FindingSeverity, String, String)>,
    ) -> Result<CouncilOutcome, CoreError> {
        if !self.expected_judges.contains(judge) {
            return Err(CoreError::InvalidTransition {
                from: format!("{:?}", self.status),
                event: "record_judge_submission".to_owned(),
                reason: format!(
                    "member '{judge}' is not an expected judge for '{}'",
                    self.id
                ),
            });
        }
        if !self.submitted_judges.insert(judge.clone()) {
            return Err(CoreError::InvalidTransition {
                from: format!("{:?}", self.status),
                event: "record_judge_submission".to_owned(),
                reason: format!("judge '{judge}' already submitted for round '{}'", self.id),
            });
        }

        let start_id = self.findings.iter().map(|f| f.id).max().unwrap_or(0) + 1;
        for (id, (severity, file_path, summary)) in (start_id..).zip(findings) {
            self.findings.push(CouncilFinding {
                id,
                judge_member: judge.clone(),
                judge_family: judge_family.clone(),
                severity,
                file_path,
                summary,
                audit_verdict: None,
                audit_note: None,
            });
        }

        let outcome = self.evaluate();
        self.sync_status(&outcome);
        Ok(outcome)
    }

    pub fn record_audit_verdict(
        &mut self,
        finding_id: u64,
        auditor: &MemberName,
        verdict: AuditVerdict,
        note: Option<String>,
    ) -> Result<CouncilOutcome, CoreError> {
        if self.expected_judges.contains(auditor) {
            return Err(CoreError::RoleConflict {
                member: auditor.as_str().to_owned(),
                existing: "blind_judge".to_owned(),
                attempted: "trace_audit".to_owned(),
            });
        }
        let Some(finding) = self.findings.iter_mut().find(|f| f.id == finding_id) else {
            return Err(CoreError::InvalidConfig(format!(
                "unknown council finding id {finding_id} in round '{}'",
                self.id
            )));
        };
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

        let confirmed_ids: Vec<u64> = self
            .findings
            .iter()
            .filter(|f| {
                f.severity.is_blocking() && f.audit_verdict == Some(AuditVerdict::Confirmed)
            })
            .map(|f| f.id)
            .collect();

        if confirmed_ids.is_empty() {
            return CouncilOutcome::Passed {
                degraded_single_family: self.degraded_single_family,
            };
        }

        if self.fix_round < self.max_fix_rounds {
            CouncilOutcome::TriggerFixRound {
                confirmed_finding_ids: confirmed_ids,
            }
        } else {
            CouncilOutcome::EscalateToOwner {
                surviving_finding_ids: confirmed_ids,
            }
        }
    }

    fn sync_status(&mut self, outcome: &CouncilOutcome) {
        self.status = match outcome {
            CouncilOutcome::WaitingForJudges => CouncilStatus::Judging,
            CouncilOutcome::NeedsTraceAudit => CouncilStatus::Auditing,
            CouncilOutcome::TriggerFixRound { .. } => CouncilStatus::Fixing,
            CouncilOutcome::Passed { .. } => CouncilStatus::Passed,
            CouncilOutcome::EscalateToOwner { .. } => CouncilStatus::Escalated,
        };
    }
}
