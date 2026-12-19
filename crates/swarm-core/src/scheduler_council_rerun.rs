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
        let mut unique = Vec::new();
        for (_, fam) in &self.expected_judges {
            if !unique.contains(fam) {
                unique.push(fam.clone());
            }
        }
        if unique.len() <= 1 {
            self.degraded_single_family = true;
        }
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

    fn require_expected_judge(&self, judge: &MemberName) -> Result<ModelFamily, CoreError> {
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
            "reset_judge",
            reason,
        ))
    }

    /// Clears `judge`'s previous verdict and findings so its re-run replaces only its own
    /// verdict while every other judge's verdict and findings stay intact.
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
        let family = self.require_expected_judge(judge)?;
        self.submitted_judges.remove(judge);
        self.judge_coverage.remove(judge);
        self.findings.retain(|f| &f.judge_member != judge);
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
                round.require_expected_judge(judge)?;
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
