//! Pure scheduler re-run preparation and round-level controls for blind-council steps
//! (`StartBlindCouncil`, `StartTraceAudit`, and `StartCouncilFixRound`).

use crate::controls::{Actor, DroppedJudge};
use crate::council::{CouncilOutcome, CouncilRound, CouncilStatus};
use crate::error::CoreError;
use crate::ids::MemberName;
use crate::scheduler_messages::SchedulerAction;
use crate::scheduler_rerun_guard::{
    check_rerun_authority, clear_stale_followup, clear_superseded_held, inflight_conflict,
};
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
    /// `Escalated` due to `IncompleteCoverage` (never while `Fixing`, `Passed`, or escalated
    /// with surviving confirmed P0/P1 findings).
    pub(crate) fn can_reset_judge(&self) -> bool {
        matches!(
            self.status,
            CouncilStatus::Judging | CouncilStatus::Auditing
        ) || (self.status == CouncilStatus::Escalated
            && matches!(self.evaluate(), CouncilOutcome::IncompleteCoverage { .. }))
    }

    /// Clears `judge`'s previous verdict and findings so its re-run replaces only its own
    /// verdict while every other judge's verdict and findings stay intact.
    pub fn reset_judge(&mut self, judge: &MemberName) -> Result<ModelFamily, CoreError> {
        if !self.can_reset_judge() {
            return Err(CoreError::InvalidTransition {
                from: format!("{:?}", self.status),
                event: "reset_judge".to_owned(),
                reason: format!(
                    "cannot re-run judge '{judge}' while council round '{}' is in {:?}; \
                     judges can only be re-run while Judging, Auditing, or escalated for \
                     incomplete coverage",
                    self.id, self.status
                ),
            });
        }
        let Some((_, family)) = self.expected_judges.iter().find(|(m, _)| m == judge) else {
            let dropped = self.dropped_judges.iter().any(|d| &d.member == judge);
            let reason = if dropped {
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
            return Err(CoreError::InvalidTransition {
                from: format!("{:?}", self.status),
                event: "reset_judge".to_owned(),
                reason,
            });
        };
        let family = family.clone();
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
            return Err(CoreError::InvalidTransition {
                from: format!("{:?}", self.status),
                event: "drop_judge".to_owned(),
                reason: "judges can only be dropped while Judging or Escalated".to_owned(),
            });
        }
        let Some(pos) = self.expected_judges.iter().position(|(m, _)| m == judge) else {
            return Err(CoreError::InvalidConfig(format!(
                "judge '{judge}' is not an expected judge in round '{}'",
                self.id
            )));
        };
        if self.expected_judges.len() <= 1 {
            return Err(CoreError::InvalidTransition {
                from: format!("{:?}", self.status),
                event: "drop_judge".to_owned(),
                reason: format!(
                    "cannot drop judge '{judge}': at least one judge must remain in council round '{}'",
                    self.id
                ),
            });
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
            return Err(CoreError::InvalidTransition {
                from: format!("{:?}", self.status),
                event: "reset_audit".to_owned(),
                reason: "trace audit can only be re-run while Auditing".to_owned(),
            });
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
            return Err(CoreError::InvalidTransition {
                from: format!("{:?}", self.status),
                event: "reset_audit".to_owned(),
                reason: format!(
                    "none of the findings {finding_ids:?} exist in council round '{}'",
                    self.id
                ),
            });
        }
        self.status = CouncilStatus::Auditing;
        Ok(reset)
    }
}

/// Validates and prepares re-running a blind-council step (`StartBlindCouncil`,
/// `StartTraceAudit`, or `StartCouncilFixRound`).
pub(crate) fn prepare_council_rerun(
    snapshot: &mut RunSnapshot,
    step_id: &str,
    action: SchedulerAction,
    force_check: bool,
    actor: Actor,
    inflight: &[SchedulerAction],
) -> Result<SchedulerAction, CoreError> {
    let stage = snapshot.stage();
    let refuse = |reason: String| CoreError::InvalidTransition {
        from: stage.as_str().to_owned(),
        event: "StepRerun".to_owned(),
        reason,
    };
    if stage != RunState::BlindCouncil {
        return Err(refuse(format!(
            "cannot re-run council step '{step_id}' while run is in '{}'",
            stage.as_str()
        )));
    }
    check_rerun_authority(snapshot, step_id, &action, actor)?;
    if let Some(reason) = inflight_conflict(snapshot, step_id, &action, inflight) {
        return Err(refuse(reason));
    }
    let prepared = match action {
        action @ SchedulerAction::StartBlindCouncil { .. } => {
            prepare_judge_rerun(snapshot, step_id, action, force_check)?
        }
        SchedulerAction::StartTraceAudit {
            round_id,
            finding_ids,
        } => {
            let Some(round) = snapshot.council.as_mut().filter(|r| r.id == round_id) else {
                return Err(refuse(format!(
                    "council round '{round_id}' is no longer active"
                )));
            };
            let reset_ids = round.reset_audit(&finding_ids)?;
            SchedulerAction::StartTraceAudit {
                round_id,
                finding_ids: reset_ids,
            }
        }
        SchedulerAction::StartCouncilFixRound {
            round_id,
            confirmed_finding_ids,
            head,
        } => {
            let Some(round) = snapshot.council.as_ref().filter(|r| r.id == round_id) else {
                return Err(refuse(format!(
                    "council round '{round_id}' is no longer active"
                )));
            };
            if round.status != CouncilStatus::Fixing {
                return Err(refuse(format!(
                    "council round '{round_id}' is in {:?}, not Fixing",
                    round.status
                )));
            }
            SchedulerAction::StartCouncilFixRound {
                round_id,
                confirmed_finding_ids,
                head,
            }
        }
        other => {
            return Err(refuse(format!(
                "step '{step_id}' action {other:?} is not re-runnable"
            )));
        }
    };
    clear_stale_followup(snapshot, &prepared);
    clear_superseded_held(&mut snapshot.held, &prepared);
    Ok(prepared)
}

fn prepare_judge_rerun(
    snapshot: &mut RunSnapshot,
    step_id: &str,
    action: SchedulerAction,
    force_check: bool,
) -> Result<SchedulerAction, CoreError> {
    let stage = snapshot.stage();
    let refuse = |reason: String| CoreError::InvalidTransition {
        from: stage.as_str().to_owned(),
        event: "StepRerun".to_owned(),
        reason,
    };
    let SchedulerAction::StartBlindCouncil {
        round_id,
        plan,
        judges,
        head_sha,
        code_tree_oid,
        followup,
    } = action
    else {
        return Err(refuse(format!(
            "step '{step_id}' is not a blind-council judge turn"
        )));
    };
    let Some(round) = snapshot.council.as_mut().filter(|r| r.id == round_id) else {
        return Err(refuse(format!(
            "council round '{round_id}' is no longer active"
        )));
    };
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
        if !round.expected_judges.iter().any(|(m, _)| m == judge) {
            let dropped = round.dropped_judges.iter().any(|d| &d.member == judge);
            let reason = if dropped {
                format!("judge '{judge}' was removed from council round '{round_id}'")
            } else {
                format!("member '{judge}' is not an expected judge for round '{round_id}'")
            };
            return Err(refuse(reason));
        }
    }
    let any_submitted = judges
        .iter()
        .any(|(j, _)| round.submitted_judges.contains(j));
    let mut refreshed = Vec::with_capacity(judges.len());
    for (judge, _) in judges {
        let family = round.reset_judge(&judge)?;
        refreshed.push((judge, family));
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
