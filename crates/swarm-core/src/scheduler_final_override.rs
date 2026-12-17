use crate::error::CoreError;
use crate::gates::{
    DecisionKind, DecisionStatus, ProofKind, evaluate_completion_gate, has_approved_gate_override,
    latest_proof_passed,
};
use crate::ids::DecisionCardId;
use crate::ports::validate_cost_cap;
use crate::scheduler::require_state;
use crate::scheduler_council::start_blind_council;
use crate::scheduler_final::try_complete_run;
use crate::scheduler_types::{PauseReason, RunSnapshot, RunState, SchedulerAction};

pub(crate) fn handle_owner_paused(snapshot: &mut RunSnapshot) -> Vec<SchedulerAction> {
    if snapshot.state == RunState::Paused {
        return Vec::new();
    }
    snapshot.paused_from = Some(snapshot.state);
    snapshot.state = RunState::Paused;
    snapshot.pause_reason = Some(PauseReason::OwnerRequested);
    vec![SchedulerAction::PauseRun {
        reason: PauseReason::OwnerRequested,
    }]
}

pub(crate) fn handle_owner_resumed(
    snapshot: &mut RunSnapshot,
) -> Result<Vec<SchedulerAction>, CoreError> {
    require_state(snapshot, RunState::Paused, "OwnerResumed")?;
    if snapshot.pause_reason != Some(PauseReason::OwnerRequested) {
        return Err(CoreError::InvalidTransition {
            from: RunState::Paused.as_str().to_owned(),
            event: "OwnerResumed".to_owned(),
            reason: format!(
                "pause reason {:?} must be resolved through its decision card",
                snapshot.pause_reason
            ),
        });
    }
    resume_from_pause(snapshot)
}

fn resume_from_pause(snapshot: &mut RunSnapshot) -> Result<Vec<SchedulerAction>, CoreError> {
    let Some(previous) = snapshot.paused_from.take() else {
        return Err(CoreError::CorruptState(
            "paused run has no paused_from state".to_owned(),
        ));
    };
    snapshot.state = previous;
    snapshot.pause_reason = None;
    Ok(vec![SchedulerAction::ResumeRun])
}

pub(crate) fn handle_decision_resolved(
    snapshot: &mut RunSnapshot,
    card_id: &DecisionCardId,
    status: DecisionStatus,
    choice: Option<String>,
    note: Option<String>,
    new_max_cost_usd: Option<f64>,
    new_max_turns_per_worker: Option<u32>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    require_state(snapshot, RunState::Paused, "DecisionResolved")?;
    let has_paused_from = snapshot.paused_from.is_some();
    let raised = check_budget_raise(snapshot, new_max_cost_usd, new_max_turns_per_worker);
    let card = snapshot
        .decisions
        .iter_mut()
        .find(|c| &c.id == card_id)
        .ok_or_else(|| CoreError::InvalidConfig(format!("unknown decision card '{card_id}'")))?;
    if card.run_id != snapshot.run_id {
        return Err(CoreError::CorruptState(format!(
            "decision card '{card_id}' belongs to run '{}'",
            card.run_id
        )));
    }
    if card.status != DecisionStatus::Pending || status == DecisionStatus::Pending {
        return Err(CoreError::InvalidTransition {
            from: format!("{:?}", card.status),
            event: "DecisionResolved".to_owned(),
            reason: "only a Pending card can be resolved, to Approved or Rejected".to_owned(),
        });
    }
    let kind = card.kind;
    if status == DecisionStatus::Approved && kind == DecisionKind::BudgetPause {
        validate_cost_cap(new_max_cost_usd)?;
        if new_max_turns_per_worker == Some(0) {
            return Err(CoreError::InvalidConfig(
                "new_max_turns_per_worker must be > 0".to_owned(),
            ));
        }
        if !has_paused_from {
            return Err(CoreError::CorruptState(
                "paused run has no paused_from state".to_owned(),
            ));
        }
        raised?;
    }
    card.status = status;
    card.resolution_choice = choice;
    card.resolution_note = note;

    match (status, kind) {
        (DecisionStatus::Approved, DecisionKind::BudgetPause) => {
            if new_max_cost_usd.is_some() {
                snapshot.budget.max_cost_usd = new_max_cost_usd;
            }
            if let Some(turns) = new_max_turns_per_worker {
                snapshot.budget.max_turns_per_worker = turns;
            }
            resume_from_pause(snapshot)
        }
        (DecisionStatus::Approved, DecisionKind::GateOverride) => council_or_complete(snapshot),
        // The owner fixed the machine: resuming re-derives and re-runs the failed step.
        (DecisionStatus::Approved, DecisionKind::EnvironmentFault) => resume_from_pause(snapshot),
        (DecisionStatus::Approved, _) => try_complete_run(snapshot),
        _ => {
            snapshot.state = RunState::Cancelled;
            snapshot.pause_reason = None;
            snapshot.paused_from = None;
            Ok(vec![SchedulerAction::CancelRun])
        }
    }
}

/// After any gate override: whenever `full_check_on_head` is passed or waived on the current
/// tree and unexecuted final checks (`spec_tests` / `required_project_checks`) remain on that
/// tree, run them first; otherwise if only the blind council (plus any unreviewed council-fix
/// commits it covers) remains, start the council instead of asking to waive it.
fn council_or_complete(snapshot: &mut RunSnapshot) -> Result<Vec<SchedulerAction>, CoreError> {
    if let (Some(head), Some(tree)) = (
        snapshot.run_root_head.clone(),
        snapshot.code_tree_oid.clone(),
    ) {
        let has_proof = |kind: &ProofKind| {
            snapshot
                .proofs
                .iter()
                .any(|p| p.kind == *kind && p.code_tree_oid == tree)
        };
        let waived = |gate: &str| {
            has_approved_gate_override(&snapshot.decisions, &snapshot.run_id, &tree, gate)
        };
        let full_check_ready = latest_proof_passed(&snapshot.proofs, |p| {
            p.kind == ProofKind::FullCheck && p.code_tree_oid == tree
        }) || waived("full_check_on_head");
        let spec_unrun = snapshot.rigour.requires_spec()
            && !has_proof(&ProofKind::SpecTests)
            && !waived("locked_spec_tests");
        let project_unrun = !waived("required_project_checks")
            && snapshot
                .all_required_project_checks()
                .into_iter()
                .any(|id| !has_proof(&ProofKind::ProjectCheck(id)));
        if full_check_ready && (spec_unrun || project_unrun) {
            snapshot.state = RunState::FinalVerification;
            snapshot.pause_reason = None;
            snapshot.paused_from = None;
            return Ok(vec![
                SchedulerAction::ResumeRun,
                SchedulerAction::RunFinalChecks {
                    head_sha: head,
                    code_tree_oid: tree,
                    required_project_checks: snapshot.all_required_project_checks(),
                },
            ]);
        }
    }
    let council_seen = snapshot
        .council
        .as_ref()
        .is_some_and(|c| snapshot.code_tree_oid.as_ref() == Some(&c.code_tree_oid));
    if snapshot.rigour.requires_blind_council() && !council_seen {
        let gate = evaluate_completion_gate(&snapshot.gate_input());
        let only_council_left = gate
            .blockers
            .iter()
            .any(|b| b.code == "blind_council_passed")
            && gate.blockers.iter().all(|b| {
                matches!(
                    b.code.as_str(),
                    "blind_council_passed" | "no_unreviewed_commits"
                )
            });
        if only_council_left {
            snapshot.pause_reason = None;
            snapshot.paused_from = None;
            // Replays task events deferred while the card was open.
            let mut actions = vec![SchedulerAction::ResumeRun];
            actions.extend(start_blind_council(snapshot)?);
            return Ok(actions);
        }
    }
    try_complete_run(snapshot)
}

/// A budget approval must lift the cap that tripped: a cost cap above the spend so far, else
/// a turn cap above the current one. An empty approval would only re-trip it at once.
fn check_budget_raise(
    snapshot: &RunSnapshot,
    new_max_cost_usd: Option<f64>,
    new_max_turns_per_worker: Option<u32>,
) -> Result<(), CoreError> {
    let spent = snapshot.usage.cost_usd.unwrap_or(0.0);
    let cost_tripped = snapshot
        .budget
        .max_cost_usd
        .is_some_and(|cap| !spent.is_finite() || spent >= cap);
    let (raised, need) = if cost_tripped {
        (
            new_max_cost_usd.is_some_and(|cap| cap > spent),
            format!("new_max_cost_usd above the ${spent:.2} spent"),
        )
    } else {
        let turns = snapshot.budget.max_turns_per_worker;
        (
            new_max_turns_per_worker.is_some_and(|t| t > turns),
            format!("new_max_turns_per_worker above the current {turns}"),
        )
    };
    if raised {
        return Ok(());
    }
    Err(CoreError::InvalidTransition {
        from: RunState::Paused.as_str().to_owned(),
        event: "DecisionResolved".to_owned(),
        reason: format!("approving a budget pause needs {need}"),
    })
}
