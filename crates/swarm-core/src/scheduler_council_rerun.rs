//! Pure scheduler re-run preparation and round-level controls for blind-council steps
//! (`StartBlindCouncil`, `StartTraceAudit`, and `StartCouncilFixRound`).

use crate::controls::DroppedJudge;
use crate::council::{CouncilOutcome, CouncilRound, CouncilStatus};
use crate::error::CoreError;
use crate::ids::MemberName;
use crate::scheduler_messages::SchedulerAction;
use crate::scheduler_types::{RunSnapshot, RunState};
use crate::types::ModelFamily;

impl CouncilRound {
    /// Replace an unsubmitted seat only if its family still matches the dispatch.
    pub fn rotate_judge_family(
        &mut self,
        judge: &MemberName,
        from: &ModelFamily,
        to: ModelFamily,
    ) -> Result<(), CoreError> {
        let reject = |reason| {
            CoreError::invalid_transition(
                format!("{:?}", self.status),
                "CouncilJudgeFamilyRotated",
                reason,
            )
        };
        if self.status != CouncilStatus::Judging || self.submitted_judges.contains(judge) {
            return Err(reject("judge seat is no longer pending"));
        }
        if &self.require_expected_judge(judge, "CouncilJudgeFamilyRotated")? != from {
            return Err(reject("judge family has changed"));
        }
        if self.expected_judges.iter().any(|(_, family)| family == &to) {
            return Err(reject("target family already occupies a council seat"));
        }
        self.set_judge_family(judge, to)?;
        self.sync_degraded_single_family();
        Ok(())
    }

    /// Updates one expected judge's model family (used after runtime reassignment).
    pub fn set_judge_family(
        &mut self,
        judge: &MemberName,
        family: ModelFamily,
    ) -> Result<(), CoreError> {
        let Some((_, slot_family)) = self.expected_judges.iter_mut().find(|(m, _)| m == judge)
        else {
            return Err(CoreError::InvalidConfig(format!(
                "member '{judge}' is not an expected judge for round '{}'",
                self.id
            )));
        };
        *slot_family = family;
        Ok(())
    }

    /// Recomputes `degraded_single_family` from the current distinct families in `expected_judges`.
    pub(crate) fn sync_degraded_single_family(&mut self) {
        self.degraded_single_family = self
            .expected_judges
            .windows(2)
            .all(|pair| pair[0].1 == pair[1].1);
    }

    /// Whether a judge slot may be reset for re-run: allowed while `Judging`, `Auditing`, or
    /// `Escalated` due to `IncompleteCoverage`.
    pub(crate) fn can_reset_judge(&self) -> bool {
        matches!(
            self.status,
            CouncilStatus::Judging | CouncilStatus::Auditing
        ) || (self.status == CouncilStatus::Escalated
            && matches!(self.evaluate(), CouncilOutcome::IncompleteCoverage { .. }))
    }

    fn require_expected_judge(
        &self,
        judge: &MemberName,
        event: &str,
    ) -> Result<ModelFamily, CoreError> {
        if let Some((_, family)) = self.expected_judges.iter().find(|(m, _)| m == judge) {
            return Ok(family.clone());
        }
        let reason = if self.dropped_judges.iter().any(|d| &d.member == judge) {
            format!(
                "judge '{judge}' was removed from council round '{}'",
                self.id
            )
        } else {
            format!(
                "member '{judge}' is not an expected judge for round '{}'",
                self.id
            )
        };
        Err(CoreError::invalid_transition(
            format!("{:?}", self.status),
            event,
            reason,
        ))
    }

    /// Clears `judge`'s previous verdict and findings so its re-run replaces only its own
    /// verdict while every other judge's verdict and findings stay intact. When resetting from
    /// `Auditing`, clears stale audit verdicts on surviving findings so Stage 2 re-audits cleanly.
    pub fn reset_judge(&mut self, judge: &MemberName) -> Result<ModelFamily, CoreError> {
        if !self.can_reset_judge() {
            return Err(CoreError::invalid_transition(
                format!("{:?}", self.status),
                "reset_judge",
                format!(
                    "cannot re-run judge '{judge}' while council round '{}' is in {:?}; \
                     judges can only be re-run while Judging, Auditing, or escalated for \
                     incomplete coverage",
                    self.id, self.status
                ),
            ));
        }
        let prev_status = self.status;
        let family = self.require_expected_judge(judge, "reset_judge")?;
        self.submitted_judges.remove(judge);
        self.judge_coverage.remove(judge);
        self.findings.retain(|f| &f.judge_member != judge);
        if prev_status == CouncilStatus::Auditing {
            for finding in &mut self.findings {
                finding.auditor = None;
                finding.audit_verdict = None;
                finding.audit_note = None;
            }
        }
        self.status = CouncilStatus::Judging;
        Ok(family)
    }

    /// Removes `judge` from this round by explicit owner decision. At least one judge must
    /// remain; never silently passes without recording the drop.
    pub fn drop_judge(
        &mut self,
        judge: &MemberName,
        reason: Option<String>,
    ) -> Result<CouncilOutcome, CoreError> {
        if !matches!(
            self.status,
            CouncilStatus::Judging | CouncilStatus::Escalated
        ) {
            return Err(CoreError::invalid_transition(
                format!("{:?}", self.status),
                "drop_judge",
                "judges can only be dropped while Judging or Escalated",
            ));
        }
        let Some(pos) = self.expected_judges.iter().position(|(m, _)| m == judge) else {
            return Err(CoreError::InvalidConfig(format!(
                "judge '{judge}' is not an expected judge in round '{}'",
                self.id
            )));
        };
        if self.expected_judges.len() <= 1 {
            return Err(CoreError::invalid_transition(
                format!("{:?}", self.status),
                "drop_judge",
                format!(
                    "cannot drop judge '{judge}': at least one judge must remain in council round '{}'",
                    self.id
                ),
            ));
        }
        let (member, family) = self.expected_judges.remove(pos);
        self.submitted_judges.remove(&member);
        self.judge_coverage.remove(&member);
        self.findings.retain(|f| f.judge_member != member);
        self.dropped_judges.push(DroppedJudge {
            member,
            family,
            reason,
        });
        self.sync_degraded_single_family();
        let outcome = self.evaluate();
        self.sync_status(&outcome);
        Ok(outcome)
    }

    /// Clears audit verdicts on `finding_ids` so a trace audit step can be re-run.
    pub fn reset_audit(&mut self, finding_ids: &[u64]) -> Result<Vec<u64>, CoreError> {
        if self.status != CouncilStatus::Auditing {
            return Err(CoreError::invalid_transition(
                format!("{:?}", self.status),
                "reset_audit",
                "trace audit can only be re-run while Auditing",
            ));
        }
        let mut reset = Vec::new();
        for f in &mut self.findings {
            if f.severity.is_blocking() && (finding_ids.is_empty() || finding_ids.contains(&f.id)) {
                f.auditor = None;
                f.audit_verdict = None;
                f.audit_note = None;
                reset.push(f.id);
            }
        }
        if reset.is_empty() {
            return Err(CoreError::invalid_transition(
                format!("{:?}", self.status),
                "reset_audit",
                format!(
                    "none of the findings {finding_ids:?} exist in council round '{}'",
                    self.id
                ),
            ));
        }
        self.status = CouncilStatus::Auditing;
        Ok(reset)
    }
}

fn active_round_mut<'a>(
    snapshot: &'a mut RunSnapshot,
    round_id: &str,
) -> Result<&'a mut CouncilRound, CoreError> {
    let stage = snapshot.stage();
    snapshot
        .council
        .as_mut()
        .filter(|r| r.id == round_id)
        .ok_or_else(|| {
            CoreError::invalid_transition(
                stage.as_str(),
                "StepRerun",
                format!("council round '{round_id}' is no longer active"),
            )
        })
}

/// Validates and prepares re-running a blind-council step (`StartBlindCouncil`,
/// `StartTraceAudit`, or `StartCouncilFixRound`). Caller has already run authority and
/// in-flight guards and will run stale-followup + superseded-held cleanup.
pub(crate) fn prepare_council_rerun(
    snapshot: &mut RunSnapshot,
    step_id: &str,
    action: SchedulerAction,
    force_check: bool,
) -> Result<SchedulerAction, CoreError> {
    let stage = snapshot.stage();
    let refuse =
        |reason: String| CoreError::invalid_transition(stage.as_str(), "StepRerun", reason);
    if stage != RunState::BlindCouncil {
        return Err(refuse(format!(
            "cannot re-run council step '{step_id}' while run is in '{}'",
            stage.as_str()
        )));
    }
    match action {
        SchedulerAction::StartBlindCouncil {
            round_id,
            plan,
            judges,
            head_sha,
            code_tree_oid,
            followup,
        } => {
            let round = active_round_mut(snapshot, &round_id)?;
            if round.code_tree_oid != code_tree_oid {
                return Err(refuse(format!(
                    "council round '{round_id}' tree has moved on"
                )));
            }
            if !round.can_reset_judge() {
                return Err(refuse(format!(
                    "cannot re-run judge step '{step_id}' while council round '{round_id}' is in \
                     {:?}; wait for the current phase to finish",
                    round.status
                )));
            }
            for (judge, _) in &judges {
                round.require_expected_judge(judge, "reset_judge")?;
            }
            let any_submitted = judges
                .iter()
                .any(|(j, _)| round.submitted_judges.contains(j));
            let mut refreshed = Vec::with_capacity(judges.len());
            for (judge, _) in judges {
                refreshed.push((judge.clone(), round.reset_judge(&judge)?));
            }
            Ok(SchedulerAction::StartBlindCouncil {
                round_id,
                plan,
                judges: refreshed,
                head_sha,
                code_tree_oid,
                followup: if force_check || any_submitted {
                    None
                } else {
                    followup
                },
            })
        }
        SchedulerAction::StartTraceAudit {
            round_id,
            finding_ids,
        } => {
            let finding_ids = active_round_mut(snapshot, &round_id)?.reset_audit(&finding_ids)?;
            Ok(SchedulerAction::StartTraceAudit {
                round_id,
                finding_ids,
            })
        }
        SchedulerAction::StartCouncilFixRound {
            round_id,
            confirmed_finding_ids,
            head,
            bounce_feedback,
        } => {
            let status = active_round_mut(snapshot, &round_id)?.status;
            if status != CouncilStatus::Fixing {
                return Err(refuse(format!(
                    "council round '{round_id}' is in {status:?}, not Fixing"
                )));
            }
            Ok(SchedulerAction::StartCouncilFixRound {
                round_id,
                confirmed_finding_ids,
                head,
                bounce_feedback,
            })
        }
        other => Err(refuse(format!(
            "step '{step_id}' action {other:?} is not re-runnable"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::council::{AuditVerdict, FindingSeverity, JudgeFindingInput, ReviewCoverage};
    use crate::ids::{CommitSha, TreeOid};

    fn make_round() -> Result<(CouncilRound, MemberName, MemberName), CoreError> {
        let j1 = MemberName::parse("judge-1-1")?;
        let j2 = MemberName::parse("judge-1-2")?;
        let round = CouncilRound::new(
            "council-1".to_owned(),
            CommitSha::parse(&"1".repeat(40))?,
            TreeOid::parse(&"2".repeat(40))?,
            0,
            2,
            vec![
                (j1.clone(), ModelFamily::Claude),
                (j2.clone(), ModelFamily::Gemini),
            ],
            false,
        )?;
        Ok((round, j1, j2))
    }

    fn p1(path: &str) -> JudgeFindingInput {
        JudgeFindingInput {
            severity: FindingSeverity::P1,
            file_path: path.to_owned(),
            summary: format!("issue in {path}"),
        }
    }

    fn complete_cov() -> ReviewCoverage {
        ReviewCoverage {
            assessments: crate::delivery::Assessments::default(),
            files_to_review: vec!["src/a.rs".to_owned()],
            reviewed_files: vec!["src/a.rs".to_owned()],
            generated_files: Vec::new(),
            ignored_unshown_claims: Vec::new(),
        }
    }

    #[test]
    fn reset_judge_from_auditing_clears_surviving_audit_fields() -> Result<(), CoreError> {
        let (mut round, j1, j2) = make_round()?;
        round.record_judge_submission(
            &j1,
            &ModelFamily::Claude,
            vec![p1("src/a.rs")],
            Some(complete_cov()),
        )?;
        round.record_judge_submission(
            &j2,
            &ModelFamily::Gemini,
            vec![p1("src/b.rs")],
            Some(complete_cov()),
        )?;
        assert_eq!(round.status, CouncilStatus::Auditing);

        let auditor = MemberName::parse("auditor-1")?;
        round.record_audit_verdict(
            1,
            &auditor,
            &[],
            AuditVerdict::FalsePositive,
            Some("duplicate_of: 2".to_owned()),
        )?;
        assert_eq!(round.status, CouncilStatus::Auditing);

        // Unknown judge fails without mutating audit fields or status.
        let unknown = MemberName::parse("judge-9-9")?;
        assert!(round.reset_judge(&unknown).is_err());
        assert_eq!(round.status, CouncilStatus::Auditing);
        assert_eq!(
            round.findings[0].audit_verdict,
            Some(AuditVerdict::FalsePositive)
        );

        let fam = round.reset_judge(&j2)?;
        assert_eq!(fam, ModelFamily::Gemini);
        assert_eq!(round.status, CouncilStatus::Judging);
        assert!(round.submitted_judges.contains(&j1) && !round.submitted_judges.contains(&j2));
        assert!(round.judge_coverage.contains_key(&j1) && !round.judge_coverage.contains_key(&j2));
        assert_eq!(round.findings.len(), 1);
        let surviving = &round.findings[0];
        assert_eq!(surviving.judge_member, j1);
        assert_eq!(surviving.auditor, None);
        assert_eq!(surviving.audit_verdict, None);
        assert_eq!(surviving.audit_note, None);
        Ok(())
    }

    #[test]
    fn reset_judge_from_judging_and_incomplete_coverage_keeps_other_judges_intact()
    -> Result<(), CoreError> {
        // Judging (3 judges, 2 submitted): resetting j1 clears only j1 while j2 stays intact.
        let j1 = MemberName::parse("judge-1-1")?;
        let j2 = MemberName::parse("judge-1-2")?;
        let j3 = MemberName::parse("judge-1-3")?;
        let mut judging = CouncilRound::new(
            "council-1".to_owned(),
            CommitSha::parse(&"1".repeat(40))?,
            TreeOid::parse(&"2".repeat(40))?,
            0,
            2,
            vec![
                (j1.clone(), ModelFamily::Claude),
                (j2.clone(), ModelFamily::Gemini),
                (j3, ModelFamily::OpenAi),
            ],
            false,
        )?;
        judging.record_judge_submission(
            &j1,
            &ModelFamily::Claude,
            vec![p1("src/a.rs")],
            Some(complete_cov()),
        )?;
        judging.record_judge_submission(
            &j2,
            &ModelFamily::Gemini,
            vec![p1("src/b.rs")],
            Some(complete_cov()),
        )?;
        assert_eq!(judging.status, CouncilStatus::Judging);
        judging.reset_judge(&j1)?;
        assert_eq!(judging.status, CouncilStatus::Judging);
        assert!(!judging.submitted_judges.contains(&j1) && judging.submitted_judges.contains(&j2));
        assert!(
            !judging.judge_coverage.contains_key(&j1) && judging.judge_coverage.contains_key(&j2)
        );
        assert_eq!(judging.findings.len(), 1);
        assert_eq!(judging.findings[0].judge_member, j2);

        // Escalated (IncompleteCoverage): j1 has an audited FalsePositive finding and full coverage,
        // j2 has missing coverage -> resetting j2 keeps j1's submission, coverage, finding, and verdict.
        let (mut esc, j1, j2) = make_round()?;
        esc.record_judge_submission(
            &j1,
            &ModelFamily::Claude,
            vec![p1("src/a.rs")],
            Some(complete_cov()),
        )?;
        esc.record_judge_submission(&j2, &ModelFamily::Gemini, Vec::new(), None)?;
        let auditor = MemberName::parse("auditor-1")?;
        let outcome = esc.record_audit_verdict(
            1,
            &auditor,
            &[],
            AuditVerdict::FalsePositive,
            Some("not a bug".to_owned()),
        )?;
        assert!(matches!(outcome, CouncilOutcome::IncompleteCoverage { .. }));
        assert_eq!(esc.status, CouncilStatus::Escalated);

        esc.reset_judge(&j2)?;
        assert_eq!(esc.status, CouncilStatus::Judging);
        assert!(esc.submitted_judges.contains(&j1) && !esc.submitted_judges.contains(&j2));
        assert!(esc.judge_coverage.contains_key(&j1) && !esc.judge_coverage.contains_key(&j2));
        assert_eq!(esc.findings.len(), 1);
        assert_eq!(esc.findings[0].auditor.as_ref(), Some(&auditor));
        assert_eq!(
            esc.findings[0].audit_verdict,
            Some(AuditVerdict::FalsePositive)
        );
        assert_eq!(esc.findings[0].audit_note.as_deref(), Some("not a bug"));
        Ok(())
    }
}
