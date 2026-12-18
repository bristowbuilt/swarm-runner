//! Pure scheduler handlers for runtime controls: council adjustments, runtime model
//! reassignment, explicit step re-runs, and environment-fault card resolution choices
//! (re-run, waive via gate override, reassign & re-run, proceed without judge).

use crate::baseline::{BASELINE_FAULT_GATE_ID, BASELINE_RED_GATE_ID, is_baseline_proceed_choice};
use crate::controls::{EnvironmentFaultChoice, ModelReassignment, ReducedCouncilRecord};
use crate::council::CouncilRound;
use crate::error::CoreError;
use crate::gates::{DecisionCard, DecisionKind, DecisionStatus};
use crate::ids::{DecisionCardId, MemberName};
use crate::scheduler_baseline::proceed_past_baseline;
use crate::scheduler_control_rules::{
    apply_model_reassignment, is_action_moot_for_card, is_owner_actor,
    require_agent_control_allowed,
};
use crate::scheduler_council::apply_council_outcome;
use crate::scheduler_final::{combine_work_failures, unresolved_final_work_failures};
use crate::scheduler_final_override::council_or_complete;
use crate::scheduler_messages::{SchedulerAction, StepRerun};
use crate::scheduler_rerun::{
    prepare_step_rerun, prepare_step_rerun_checked, waivable_gate_for_step,
};
use crate::scheduler_rerun_guard::clear_stale_followup;
use crate::scheduler_types::{RunSnapshot, RunState};

pub(crate) fn handle_step_rerun_requested(
    snapshot: &mut RunSnapshot,
    step_id: &str,
    actor: &str,
    inflight: &[SchedulerAction],
) -> Result<Vec<SchedulerAction>, CoreError> {
    if !is_owner_actor(actor) {
        require_agent_control_allowed(snapshot, &format!("re-run step '{step_id}'"))?;
    } else if let Some(card) = snapshot.pending_card() {
        return Err(CoreError::InvalidTransition {
            from: snapshot.state.as_str().to_owned(),
            event: "StepRerunRequested".to_owned(),
            reason: format!(
                "cannot re-run step '{step_id}' while decision card '{}' ({:?}) is open; \
                 resolve the card first",
                card.id, card.kind
            ),
        });
    }
    let action = prepare_step_rerun_checked(snapshot, step_id, true, actor, inflight)?;
    Ok(vec![action])
}

pub(crate) fn handle_model_reassigned(
    snapshot: &mut RunSnapshot,
    reassignment: ModelReassignment,
    inflight: &[SchedulerAction],
) -> Result<Vec<SchedulerAction>, CoreError> {
    apply_model_reassignment(snapshot, reassignment, inflight)
}

/// Resolves an approved `DecisionKind::EnvironmentFault` card across baseline cards and
/// standard fault choices (re-run, waive via `DecisionKind::GateOverride`, reassign & re-run,
/// or proceed without a blind judge).
#[expect(
    clippy::too_many_arguments,
    reason = "card resolution carries card metadata and optional choice payloads"
)]
pub(crate) fn resolve_environment_fault(
    snapshot: &mut RunSnapshot,
    card_id: &DecisionCardId,
    gate_id: Option<&str>,
    reruns: &[StepRerun],
    choice: Option<&str>,
    note: Option<&str>,
    reassignment: Option<ModelReassignment>,
    drop_judge: Option<MemberName>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let is_baseline_red = gate_id == Some(BASELINE_RED_GATE_ID);
    let is_baseline_card = is_baseline_red
        || gate_id == Some(BASELINE_FAULT_GATE_ID)
        || reruns
            .iter()
            .any(|r| matches!(r.action, SchedulerAction::RunBaselineCheck { .. }));
    if is_baseline_card {
        return resolve_baseline_card(
            snapshot,
            is_baseline_red,
            reruns,
            choice,
            reassignment.is_some(),
            drop_judge.is_some(),
        );
    }
    let kind = EnvironmentFaultChoice::parse(choice, reassignment.is_some(), drop_judge.is_some())?;
    match kind {
        EnvironmentFaultChoice::Rerun => prepare_many_reruns(snapshot, reruns, false),
        EnvironmentFaultChoice::Reassign => {
            if !reruns.iter().any(|r| r.step.starts_with("turn-")) {
                return Err(CoreError::InvalidTransition {
                    from: snapshot.stage().as_str().to_owned(),
                    event: "DecisionResolved".to_owned(),
                    reason: "reassign & re-run applies only to an environment-fault card with an agent turn".to_owned(),
                });
            }
            reassign_reruns(snapshot, reruns, reassignment, false)
        }
        EnvironmentFaultChoice::Waive => waive_faulted_checks(snapshot, card_id, reruns, note),
        EnvironmentFaultChoice::ProceedWithoutJudge => {
            proceed_without_judge(snapshot, reruns, drop_judge, note)
        }
    }
}

fn resolve_baseline_card(
    snapshot: &mut RunSnapshot,
    is_baseline_red: bool,
    reruns: &[StepRerun],
    choice: Option<&str>,
    has_reassignment: bool,
    has_drop_judge: bool,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let refuse = |reason: String| CoreError::InvalidTransition {
        from: snapshot.stage().as_str().to_owned(),
        event: "DecisionResolved".to_owned(),
        reason,
    };
    if is_baseline_proceed_choice(choice) {
        if !is_baseline_red {
            return Err(refuse(
                "cannot proceed with known failures when the baseline check could not run; \
                 fix the machine and approve to re-run, or cancel"
                    .to_owned(),
            ));
        }
        if has_reassignment || has_drop_judge {
            return Err(refuse(
                "baseline card does not accept model reassignment or drop_judge".to_owned(),
            ));
        }
        return proceed_past_baseline(snapshot);
    }
    let parsed = EnvironmentFaultChoice::parse(choice, has_reassignment, has_drop_judge)?;
    match parsed {
        EnvironmentFaultChoice::Rerun => prepare_many_reruns(snapshot, reruns, false),
        EnvironmentFaultChoice::Waive => Err(refuse(
            "cannot waive a baseline check: 'baseline_red' is not a completion gate; \
             choose 'Fix & Re-run Baseline', 'Proceed with Known Failures', or cancel"
                .to_owned(),
        )),
        EnvironmentFaultChoice::Reassign => Err(refuse(
            "cannot reassign a model on a baseline check card: no agent turn has run yet; \
             re-run the baseline or cancel"
                .to_owned(),
        )),
        EnvironmentFaultChoice::ProceedWithoutJudge => Err(refuse(
            "cannot proceed without a judge on a baseline check card: no blind council is running"
                .to_owned(),
        )),
    }
}

pub(crate) fn reassign_reruns(
    snapshot: &mut RunSnapshot,
    reruns: &[StepRerun],
    reassignment: Option<ModelReassignment>,
    force_check: bool,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let Some(reassignment) = reassignment else {
        return Err(CoreError::InvalidConfig(
            "choice 'reassign' requires a model reassignment".to_owned(),
        ));
    };
    handle_model_reassigned(snapshot, reassignment, &[])?;
    let mut actions = prepare_many_reruns(snapshot, reruns, force_check)?;
    for action in &mut actions {
        match action {
            SchedulerAction::StartBlindCouncil { followup, .. } => *followup = None,
            SchedulerAction::DispatchVerifier { followup, .. } => *followup = None,
            _ => {}
        }
        clear_stale_followup(snapshot, action);
    }
    Ok(actions)
}

pub(crate) fn prepare_many_reruns(
    snapshot: &mut RunSnapshot,
    reruns: &[StepRerun],
    force_check: bool,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let mut actions = Vec::with_capacity(reruns.len());
    for item in reruns {
        if is_action_moot_for_card(snapshot, &item.action) {
            continue;
        }
        let action = prepare_step_rerun(snapshot, &item.step, force_check)?;
        if !actions.contains(&action) {
            actions.push(action);
        }
    }
    Ok(actions)
}

fn waive_faulted_checks(
    snapshot: &mut RunSnapshot,
    source_card: &DecisionCardId,
    reruns: &[StepRerun],
    note: Option<&str>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    if snapshot.has_unmerged_tickets()
        || !matches!(
            snapshot.stage(),
            RunState::FinalVerification | RunState::BlindCouncil
        )
    {
        return Err(CoreError::InvalidTransition {
            from: snapshot.stage().as_str().to_owned(),
            event: "DecisionResolved".to_owned(),
            reason: "cannot waive a final verification check while unmerged tickets remain or \
                     outside final_verification; approve to resume ticket work instead"
                .to_owned(),
        });
    }
    let mut gates: Vec<String> = Vec::new();
    let mut remaining: Vec<StepRerun> = Vec::new();
    for item in reruns {
        if let Some(gate) = waivable_gate_for_step(snapshot, item) {
            if !gates.iter().any(|g| g == &gate) {
                gates.push(gate);
            }
        } else {
            remaining.push(item.clone());
        }
    }
    if gates.is_empty() {
        return Err(CoreError::InvalidTransition {
            from: snapshot.stage().as_str().to_owned(),
            event: "DecisionResolved".to_owned(),
            reason: "waive is only available for final verification checks (full_check, \
                     spec_tests, project checks) that map to a waivable completion gate"
                .to_owned(),
        });
    }
    let tree = snapshot.code_tree_oid.clone().ok_or_else(|| {
        CoreError::CorruptState("cannot waive a check without a current code_tree_oid".to_owned())
    })?;
    let waiver_note = match note.map(str::trim).filter(|n| !n.is_empty()) {
        Some(n) => format!("waived from environment-fault card {source_card}: {n}"),
        None => format!("waived from environment-fault card {source_card}"),
    };
    for gate in gates {
        let override_id = snapshot.alloc_decision_id()?;
        snapshot.decisions.push(DecisionCard {
            id: override_id,
            run_id: snapshot.run_id.clone(),
            kind: DecisionKind::GateOverride,
            gate_id: Some(gate.clone()),
            code_tree_oid: Some(tree.clone()),
            title: format!("Owner waived gate '{gate}' from environment fault ({source_card})"),
            body: waiver_note.clone(),
            options: vec!["Waive Gate & Resume".to_owned(), "Cancel Run".to_owned()],
            status: DecisionStatus::Approved,
            resolution_choice: Some("waive".to_owned()),
            resolution_note: Some(waiver_note.clone()),
            reruns: Vec::new(),
        });
    }
    let mut actions = prepare_many_reruns(snapshot, &remaining, false)?;
    if remaining.is_empty() {
        let work_failures = unresolved_final_work_failures(snapshot);
        if !work_failures.is_empty() {
            actions.push(combine_work_failures(work_failures));
            return Ok(actions);
        }
    }
    actions.extend(council_or_complete(snapshot)?);
    Ok(actions)
}

pub(crate) fn proceed_without_judge(
    snapshot: &mut RunSnapshot,
    reruns: &[StepRerun],
    explicit_judge: Option<MemberName>,
    note: Option<&str>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let mut targets: Vec<MemberName> = Vec::new();
    if let Some(j) = explicit_judge {
        targets.push(j);
    } else {
        for item in reruns {
            if let SchedulerAction::StartBlindCouncil { judges, .. } = &item.action {
                for (member, _) in judges {
                    if !targets.contains(member) {
                        targets.push(member.clone());
                    }
                }
            }
        }
    }
    if targets.is_empty() {
        return Err(CoreError::InvalidTransition {
            from: snapshot.stage().as_str().to_owned(),
            event: "DecisionResolved".to_owned(),
            reason: "proceed_without_judge applies only to a blind council judge fault".to_owned(),
        });
    }
    let Some(round) = snapshot.council.as_mut() else {
        return Err(CoreError::InvalidTransition {
            from: snapshot.stage().as_str().to_owned(),
            event: "DecisionResolved".to_owned(),
            reason: "no active blind council round".to_owned(),
        });
    };
    let prev_status = round.status;
    let mut last_outcome = None;
    for judge in &targets {
        last_outcome = Some(round.drop_judge(judge, note.map(str::to_owned))?);
    }
    let reduced = round.reduced_record();
    if let Some(record) = reduced {
        record_reduced_council(&mut snapshot.reduced_councils, record);
    }
    let remaining: Vec<StepRerun> = reruns
        .iter()
        .filter(|item| match &item.action {
            SchedulerAction::StartBlindCouncil { judges, .. } => {
                !judges.iter().all(|(m, _)| targets.contains(m))
            }
            _ => true,
        })
        .cloned()
        .collect();
    let mut actions = prepare_many_reruns(snapshot, &remaining, false)?;
    // Re-evaluate after preparing any remaining judge reruns so resetting a sibling judge
    // produces `WaitingForJudges` instead of re-opening a stale `IncompleteCoverage` card.
    let outcome = if actions.is_empty() {
        last_outcome
    } else {
        snapshot.council.as_ref().map(CouncilRound::evaluate)
    };
    if let Some(outcome) = outcome {
        actions.extend(apply_council_outcome(snapshot, prev_status, outcome)?);
    }
    Ok(actions)
}

fn record_reduced_council(records: &mut Vec<ReducedCouncilRecord>, record: ReducedCouncilRecord) {
    if let Some(existing) = records.iter_mut().find(|r| r.round_id == record.round_id) {
        *existing = record;
    } else {
        records.push(record);
    }
}
