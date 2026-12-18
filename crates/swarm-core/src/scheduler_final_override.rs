use crate::controls::ModelReassignment;
use crate::error::CoreError;
use crate::gates::{
    DecisionKind, DecisionStatus, ProofKind, evaluate_completion_gate, gate_for,
    has_approved_gate_override, latest_proof_satisfied,
};
use crate::ids::{DecisionCardId, MemberName};
use crate::ports::validate_cost_cap;
use crate::scheduler::require_paused;
use crate::scheduler_budget::{apply_budget_raise, check_budget_raise};
use crate::scheduler_control_rules::{
    check_decision_resolution_authority, is_owner_actor, require_agent_control_allowed,
};
use crate::scheduler_controls::{
    proceed_without_judge, reassign_reruns, resolve_environment_fault,
};
use crate::scheduler_council::{
    grant_council_fix_round, rerun_escalated_council, start_blind_council,
};
use crate::scheduler_final::try_complete_run;
use crate::scheduler_messages::SchedulerAction;
use crate::scheduler_types::{PauseReason, RunSnapshot, RunState};

pub(crate) fn handle_owner_paused(
    snapshot: &mut RunSnapshot,
    actor: &str,
) -> Result<Vec<SchedulerAction>, CoreError> {
    if !is_owner_actor(actor) {
        require_agent_control_allowed(snapshot, "pause the run")?;
        if snapshot.state == RunState::Paused {
            if snapshot.pause_reason == Some(PauseReason::AgentRequested) {
                return Ok(Vec::new());
            }
            return Err(CoreError::InvalidTransition {
                from: RunState::Paused.as_str().to_owned(),
                event: "OwnerPaused".to_owned(),
                reason: format!(
                    "run '{}' is already paused ({:?}): an agent may only pause an unpaused run",
                    snapshot.run_id, snapshot.pause_reason
                ),
            });
        }
        snapshot.paused_from = Some(snapshot.state);
        snapshot.state = RunState::Paused;
        snapshot.pause_reason = Some(PauseReason::AgentRequested);
        return Ok(vec![SchedulerAction::PauseRun {
            reason: PauseReason::AgentRequested,
        }]);
    }
    if snapshot.state == RunState::Paused {
        if snapshot.pause_reason == Some(PauseReason::OwnerRequested) {
            return Ok(Vec::new());
        }
        snapshot.pause_reason = Some(PauseReason::OwnerRequested);
        return Ok(vec![SchedulerAction::PauseRun {
            reason: PauseReason::OwnerRequested,
        }]);
    }
    snapshot.paused_from = Some(snapshot.state);
    snapshot.state = RunState::Paused;
    snapshot.pause_reason = Some(PauseReason::OwnerRequested);
    Ok(vec![SchedulerAction::PauseRun {
        reason: PauseReason::OwnerRequested,
    }])
}

pub(crate) fn handle_owner_resumed(
    snapshot: &mut RunSnapshot,
    actor: &str,
) -> Result<Vec<SchedulerAction>, CoreError> {
    require_paused(snapshot, "OwnerResumed")?;
    if !is_owner_actor(actor) {
        require_agent_control_allowed(snapshot, "resume the run")?;
        if snapshot.pause_reason != Some(PauseReason::AgentRequested) {
            return Err(CoreError::InvalidTransition {
                from: RunState::Paused.as_str().to_owned(),
                event: "OwnerResumed".to_owned(),
                reason: format!(
                    "resuming a run paused for {:?} is owner-only; resolve its decision card or \
                     wait for the owner in the Hub UI or local CLI",
                    snapshot.pause_reason
                ),
            });
        }
        return resume_from_pause(snapshot);
    }
    if !matches!(
        snapshot.pause_reason,
        Some(PauseReason::OwnerRequested | PauseReason::AgentRequested)
    ) {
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

/// Lifts the pause; `settle` then releases the held work (and re-pauses if another card is
/// still open).
fn resume_from_pause(snapshot: &mut RunSnapshot) -> Result<Vec<SchedulerAction>, CoreError> {
    let Some(previous) = snapshot.paused_from.take() else {
        return Err(CoreError::CorruptState(
            "paused run has no paused_from state".to_owned(),
        ));
    };
    snapshot.state = previous;
    snapshot.pause_reason = None;
    Ok(Vec::new())
}

#[expect(
    clippy::too_many_arguments,
    reason = "decision resolution carries optional budget, reassignment, and judge-drop payloads"
)]
pub(crate) fn handle_decision_resolved(
    snapshot: &mut RunSnapshot,
    card_id: &DecisionCardId,
    status: DecisionStatus,
    choice: Option<&str>,
    note: Option<&str>,
    new_max_cost_usd: Option<f64>,
    new_max_turns_per_worker: Option<u32>,
    reassignment: Option<ModelReassignment>,
    drop_judge: Option<MemberName>,
    actor: &str,
) -> Result<Vec<SchedulerAction>, CoreError> {
    require_paused(snapshot, "DecisionResolved")?;
    if snapshot.paused_from.is_none() {
        return Err(CoreError::CorruptState(
            "paused run has no paused_from state".to_owned(),
        ));
    }
    let idx = snapshot
        .decisions
        .iter()
        .position(|c| &c.id == card_id)
        .ok_or_else(|| CoreError::InvalidConfig(format!("unknown decision card '{card_id}'")))?;
    check_decision_resolution_authority(
        snapshot,
        &snapshot.decisions[idx],
        status,
        choice,
        new_max_cost_usd,
        new_max_turns_per_worker,
        reassignment
            .as_ref()
            .is_some_and(|r| r.family_rule_override.is_some()),
        reassignment.is_some(),
        drop_judge.as_ref(),
        actor,
    )?;
    let raised = check_budget_raise(
        snapshot,
        snapshot.decisions[idx].gate_id.as_deref(),
        new_max_cost_usd,
        new_max_turns_per_worker,
    );
    let card = &mut snapshot.decisions[idx];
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
    let reruns = card.reruns.clone();
    let gate_id = card.gate_id.clone();
    let mut council_choice = None;
    if status == DecisionStatus::Approved {
        council_choice = validate_card_approval(
            card,
            choice,
            new_max_cost_usd,
            new_max_turns_per_worker,
            raised,
            reassignment.is_some(),
            drop_judge.is_some(),
        )?;
    }
    card.status = status;
    card.resolution_choice = choice.map(str::to_owned);
    card.resolution_note = note.map(str::to_owned);
    if status != DecisionStatus::Approved {
        snapshot.set_stage(RunState::Cancelled);
        return Ok(vec![SchedulerAction::CancelRun]);
    }
    // Preserve an explicit owner pause until the owner explicitly resumes.
    if snapshot.pause_reason != Some(PauseReason::OwnerRequested) {
        resume_from_pause(snapshot)?;
    }
    match kind {
        DecisionKind::BudgetPause => {
            apply_budget_raise(snapshot, new_max_cost_usd, new_max_turns_per_worker);
            Ok(Vec::new())
        }
        DecisionKind::GateOverride => council_or_complete(snapshot),
        DecisionKind::EnvironmentFault => resolve_environment_fault(
            snapshot,
            card_id,
            gate_id.as_deref(),
            &reruns,
            choice,
            note,
            reassignment,
            drop_judge,
        ),
        DecisionKind::CouncilEscalation => resolve_council_escalation(
            snapshot,
            council_choice.unwrap_or(CouncilEscalationChoice::Waive),
            &reruns,
            note,
            reassignment,
            drop_judge,
        ),
    }
}

fn resolve_council_escalation(
    snapshot: &mut RunSnapshot,
    choice: CouncilEscalationChoice,
    reruns: &[crate::scheduler_messages::StepRerun],
    note: Option<&str>,
    reassignment: Option<ModelReassignment>,
    drop_judge: Option<MemberName>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    match choice {
        CouncilEscalationChoice::Waive => try_complete_run(snapshot),
        CouncilEscalationChoice::FixRound => grant_council_fix_round(snapshot),
        CouncilEscalationChoice::Rerun => rerun_escalated_council(snapshot, reruns),
        CouncilEscalationChoice::Reassign => reassign_reruns(snapshot, reruns, reassignment, true),
        CouncilEscalationChoice::ProceedWithoutJudge => {
            proceed_without_judge(snapshot, reruns, drop_judge, note)
        }
    }
}

fn validate_card_approval(
    card: &mut crate::gates::DecisionCard,
    choice: Option<&str>,
    new_max_cost_usd: Option<f64>,
    new_max_turns_per_worker: Option<u32>,
    raised: Result<(), CoreError>,
    has_reassignment: bool,
    has_drop_judge: bool,
) -> Result<Option<CouncilEscalationChoice>, CoreError> {
    if is_cancel_choice(choice) {
        return Err(CoreError::InvalidConfig(
            "choice 'Cancel Run' cannot be approved; reject the decision card to cancel the run"
                .to_owned(),
        ));
    }
    let approve_choices: Vec<&str> = card
        .options
        .iter()
        .map(String::as_str)
        .filter(|opt| !is_cancel_choice(Some(opt)))
        .collect();
    if choice.is_none_or(|s| s.trim().is_empty()) && approve_choices.len() > 1 {
        let listed = approve_choices
            .iter()
            .map(|opt| format!("'{opt}'"))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(CoreError::InvalidConfig(format!(
            "decision card '{}' offers multiple approval choices; specify a choice (one of: \
             {listed})",
            card.id
        )));
    }
    match card.kind {
        DecisionKind::BudgetPause => {
            if has_reassignment || has_drop_judge {
                return Err(CoreError::InvalidConfig(
                    "budget decision card does not accept model reassignment or drop_judge"
                        .to_owned(),
                ));
            }
            validate_cost_cap(new_max_cost_usd)?;
            if new_max_turns_per_worker == Some(0) {
                return Err(CoreError::InvalidConfig(
                    "new_max_turns_per_worker must be > 0".to_owned(),
                ));
            }
            raised?;
            Ok(None)
        }
        DecisionKind::GateOverride | DecisionKind::EnvironmentFault => Ok(None),
        DecisionKind::CouncilEscalation => {
            let parsed = parse_council_escalation_choice(
                choice,
                !card.reruns.is_empty(),
                has_reassignment,
                has_drop_judge,
            )?;
            if parsed != CouncilEscalationChoice::Waive {
                // Only waiving leaves `blind_council_passed` on the approved card.
                card.gate_id = None;
            }
            Ok(Some(parsed))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CouncilEscalationChoice {
    Waive,
    FixRound,
    Rerun,
    Reassign,
    ProceedWithoutJudge,
}

fn is_cancel_choice(choice: Option<&str>) -> bool {
    choice.map(str::trim).is_some_and(|raw| {
        matches!(
            raw.to_ascii_lowercase().as_str(),
            "cancel" | "cancel run" | "cancel_run"
        )
    })
}

fn parse_council_escalation_choice(
    choice: Option<&str>,
    has_reruns: bool,
    has_reassignment: bool,
    has_drop_judge: bool,
) -> Result<CouncilEscalationChoice, CoreError> {
    let parsed = match choice.map(str::trim).filter(|s| !s.is_empty()) {
        None if has_reassignment => CouncilEscalationChoice::Reassign,
        None if has_drop_judge => CouncilEscalationChoice::ProceedWithoutJudge,
        None => CouncilEscalationChoice::Waive,
        Some(raw) => match raw.to_ascii_lowercase().as_str() {
            "waive" | "waive blind council" | "waive_council" | "approve" | "approve & resume" => {
                CouncilEscalationChoice::Waive
            }
            "fix"
            | "fix_round"
            | "fix round"
            | "one_more_fix_round"
            | "another_fix_round"
            | "grant fix round"
            | "grant one more fix round" => CouncilEscalationChoice::FixRound,
            "rerun"
            | "re-run"
            | "re-run judge"
            | "re-run judges"
            | "re-run incomplete judge"
            | "rejudge"
            | "re-judge" => CouncilEscalationChoice::Rerun,
            "reassign" | "reassign_and_rerun" | "reassign & re-run" | "reassign and rerun" => {
                CouncilEscalationChoice::Reassign
            }
            "proceed_without_judge" | "proceed without judge" | "drop_judge" | "drop judge" => {
                CouncilEscalationChoice::ProceedWithoutJudge
            }
            other => {
                return Err(CoreError::InvalidConfig(format!(
                    "unknown council-escalation resolution choice '{other}'"
                )));
            }
        },
    };
    if parsed == CouncilEscalationChoice::FixRound {
        if has_reruns {
            return Err(CoreError::InvalidConfig(
                "granting another fix round applies only to surviving findings, not an \
                 incomplete-coverage escalation; choose 'Re-run Judge', 'Reassign & Re-run', \
                 'Proceed Without Judge', or 'Waive Blind Council'"
                    .to_owned(),
            ));
        }
        if has_reassignment || has_drop_judge {
            return Err(CoreError::InvalidConfig(
                "granting another fix round does not accept model reassignment or drop_judge"
                    .to_owned(),
            ));
        }
    }
    if matches!(
        parsed,
        CouncilEscalationChoice::Reassign | CouncilEscalationChoice::ProceedWithoutJudge
    ) && !has_reruns
    {
        return Err(CoreError::InvalidConfig(
            "this council escalation card has no incomplete judge to reassign or drop; \
             choose 'Grant One More Fix Round', 'Re-run Judges', 'Waive Blind Council', or \
             reject to cancel"
                .to_owned(),
        ));
    }
    if parsed == CouncilEscalationChoice::Rerun
        && !has_reruns
        && (has_reassignment || has_drop_judge)
    {
        return Err(CoreError::InvalidConfig(
            "re-running all judges on a surviving-findings card does not accept reassignment or \
             drop_judge; reassign role:verifier first if you want a different model"
                .to_owned(),
        ));
    }
    Ok(parsed)
}

/// After any gate override: whenever `full_check_on_head` is passed or waived on the current
/// tree and unexecuted final checks (`spec_tests` / `required_project_checks`) remain on that
/// tree, run them first; otherwise if only the blind council (plus any unreviewed council-fix
/// commits it covers) remains, start the council instead of asking to waive it.
pub(crate) fn council_or_complete(
    snapshot: &mut RunSnapshot,
) -> Result<Vec<SchedulerAction>, CoreError> {
    if snapshot.has_unmerged_tickets() {
        return try_complete_run(snapshot);
    }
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
        let waived = |kind: &ProofKind| {
            gate_for(kind).is_some_and(|gate| {
                has_approved_gate_override(&snapshot.decisions, &snapshot.run_id, &tree, &gate)
            })
        };
        let full_check_ready = latest_proof_satisfied(&snapshot.proofs, |p| {
            p.kind == ProofKind::FullCheck && p.code_tree_oid == tree
        }) || waived(&ProofKind::FullCheck);
        let spec_unrun = snapshot.rigour.requires_spec()
            && !has_proof(&ProofKind::SpecTests)
            && !waived(&ProofKind::SpecTests);
        let project_unrun = snapshot
            .all_required_project_checks()
            .into_iter()
            .any(|id| {
                let kind = ProofKind::ProjectCheck(id);
                !has_proof(&kind) && !waived(&kind)
            });
        if full_check_ready && (spec_unrun || project_unrun) {
            snapshot.set_stage(RunState::FinalVerification);
            return Ok(vec![SchedulerAction::RunFinalChecks {
                head_sha: head,
                code_tree_oid: tree,
                required_project_checks: snapshot.all_required_project_checks(),
                force_kind: None,
            }]);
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
            return start_blind_council(snapshot);
        }
    }
    try_complete_run(snapshot)
}
