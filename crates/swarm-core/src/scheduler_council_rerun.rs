//! Pure scheduler re-run preparation for blind-council steps (`StartBlindCouncil`,
//! `StartTraceAudit`, and `StartCouncilFixRound`).

use crate::council::CouncilStatus;
use crate::error::CoreError;
use crate::scheduler_messages::SchedulerAction;
use crate::scheduler_rerun_guard::{
    check_rerun_authority, clear_superseded_held, inflight_conflict,
};
use crate::scheduler_types::{RunSnapshot, RunState};

/// Validates and prepares re-running a blind-council step (`StartBlindCouncil`,
/// `StartTraceAudit`, or `StartCouncilFixRound`).
pub(crate) fn prepare_council_rerun(
    snapshot: &mut RunSnapshot,
    step_id: &str,
    action: SchedulerAction,
    force_check: bool,
    actor: &str,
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
    if let Some(reason) = inflight_conflict(step_id, &action, inflight) {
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
