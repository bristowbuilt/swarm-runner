use crate::error::CoreError;
use crate::gates::{
    DecisionCard, DecisionKind, DecisionStatus, OverridePolicy, ProofKind, ProofRecord,
    evaluate_completion_gate, has_approved_gate_override, latest_proof_passed,
};
use crate::ids::{DecisionCardId, MemberName};
use crate::ports::{CheckStatus, RunRootState, validate_cost_cap};
use crate::scheduler::require_state;
use crate::scheduler_council::start_blind_council;
use crate::scheduler_types::{
    CoordinatorException, FinalCheckPayload, PauseReason, RunSnapshot, RunState, SchedulerAction,
};
use crate::ticket::TicketState;
use crate::types::{BudgetStatus, UsageMetrics};

pub(crate) fn handle_final_check_completed(
    snapshot: &mut RunSnapshot,
    payload: FinalCheckPayload,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let invalid = |reason: String| CoreError::InvalidTransition {
        from: RunState::FinalVerification.as_str().to_owned(),
        event: "FinalCheckCompleted".to_owned(),
        reason,
    };
    let check_id = match &payload.kind {
        ProofKind::FullCheck => "full_check".to_owned(),
        ProofKind::SpecTests => "spec_tests".to_owned(),
        ProofKind::ProjectCheck(id) => id.clone(),
        ProofKind::FastCheck | ProofKind::DiffSignoff => {
            return Err(invalid("only final checks are valid here".to_owned()));
        }
    };
    if snapshot.code_tree_oid.as_ref() != Some(&payload.code_tree_oid) {
        return Err(invalid(format!(
            "stale code_tree_oid '{}' is not the current run-root tree",
            payload.code_tree_oid
        )));
    }
    let passed = payload.status == CheckStatus::Passed;
    // Only an explicit artifact commit moves the head, so a concurrent check that ran on an
    // older commit can never rewind `run_root_head`.
    if passed
        && matches!(payload.kind, ProofKind::ProjectCheck(_))
        && let Some(new_head) = payload.new_run_root_head
    {
        snapshot.run_root_head = Some(new_head);
    }
    snapshot.proofs.push(ProofRecord {
        ticket_id: None,
        kind: payload.kind,
        commit_sha: payload.commit_sha,
        code_tree_oid: payload.code_tree_oid,
        actor: payload.actor,
        passed,
        summary: payload.summary.clone(),
        created_at_utc: payload.timestamp_utc,
    });
    if !passed {
        return Ok(vec![SchedulerAction::WakeCoordinatorException(
            CoordinatorException::FinalCheckFailed {
                check_id,
                detail: format!("{:?}: {}", payload.status, payload.summary),
            },
        )]);
    }
    if !final_checks_satisfied(snapshot) {
        return Ok(Vec::new());
    }
    if snapshot.rigour.requires_blind_council() {
        return start_blind_council(snapshot);
    }
    try_complete_run(snapshot)
}

fn final_checks_satisfied(snapshot: &RunSnapshot) -> bool {
    let Some(tree) = snapshot.code_tree_oid.as_ref() else {
        return false;
    };
    let ok = |kind: &ProofKind, gate: &str| {
        latest_proof_passed(&snapshot.proofs, |p| {
            p.kind == *kind && p.code_tree_oid == *tree
        }) || has_approved_gate_override(&snapshot.decisions, &snapshot.run_id, tree, gate)
    };
    ok(&ProofKind::FullCheck, "full_check_on_head")
        && (!snapshot.rigour.requires_spec() || ok(&ProofKind::SpecTests, "locked_spec_tests"))
        && snapshot
            .all_required_project_checks()
            .into_iter()
            .all(|id| ok(&ProofKind::ProjectCheck(id), "required_project_checks"))
}

/// Completes the run when the gate passes. Any unwaivable blocker hands the run back to
/// `@coordinator` in `FinalVerification` (its fix changes the tree, so asking the owner to
/// waive a gate first would be wasted); otherwise opens an owner card for the first blocker.
pub(crate) fn try_complete_run(
    snapshot: &mut RunSnapshot,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let gate = evaluate_completion_gate(&snapshot.gate_input());
    if gate.passed {
        let mut waived_gates = gate.cli_waived_gates;
        waived_gates.extend(gate.approved_overrides.into_iter().map(|(code, _)| code));
        snapshot.state = RunState::Completed;
        snapshot.pause_reason = None;
        snapshot.paused_from = None;
        return Ok(vec![SchedulerAction::CompleteRun { waived_gates }]);
    }
    if gate
        .blockers
        .iter()
        .any(|b| b.override_policy == OverridePolicy::None)
    {
        let mut actions = Vec::new();
        if snapshot.state == RunState::Paused {
            actions.push(SchedulerAction::ResumeRun);
        }
        snapshot.state = RunState::FinalVerification;
        snapshot.pause_reason = None;
        snapshot.paused_from = None;
        actions.extend(gate.blockers.into_iter().map(|b| {
            SchedulerAction::WakeCoordinatorException(CoordinatorException::FinalCheckFailed {
                check_id: b.code,
                detail: b.detail,
            })
        }));
        return Ok(actions);
    }
    let Some(blocker) = gate.blockers.first() else {
        return Err(CoreError::CorruptState(
            "failed completion gate reported no blockers".to_owned(),
        ));
    };
    open_pause_decision(
        snapshot,
        DecisionKind::GateOverride,
        PauseReason::GateOverridePending,
        Some(blocker.code.clone()),
        format!("Gate blocked completion: {}", blocker.title),
        blocker.detail.clone(),
    )
}

pub(crate) fn open_pause_decision(
    snapshot: &mut RunSnapshot,
    kind: DecisionKind,
    pause_reason: PauseReason,
    gate_id: Option<String>,
    title: impl Into<String>,
    body: impl Into<String>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let card_id = snapshot.alloc_decision_id()?;
    snapshot.decisions.push(DecisionCard {
        id: card_id.clone(),
        run_id: snapshot.run_id.clone(),
        kind,
        gate_id,
        code_tree_oid: snapshot.code_tree_oid.clone(),
        title: title.into(),
        body: body.into(),
        options: vec!["Approve & Resume".to_owned(), "Cancel Run".to_owned()],
        status: DecisionStatus::Pending,
        resolution_choice: None,
        resolution_note: None,
    });
    if snapshot.state != RunState::Paused {
        snapshot.paused_from = Some(snapshot.state);
        snapshot.state = RunState::Paused;
    }
    snapshot.pause_reason = Some(pause_reason);
    Ok(vec![
        SchedulerAction::OpenDecisionCard { card_id },
        SchedulerAction::PauseRun {
            reason: pause_reason,
        },
    ])
}

pub(crate) fn handle_turn_usage(
    snapshot: &mut RunSnapshot,
    member: &MemberName,
    usage: &UsageMetrics,
    member_turns: u32,
) -> Result<Vec<SchedulerAction>, CoreError> {
    snapshot.usage.accumulate(usage);
    if snapshot.state == RunState::Paused {
        return Ok(Vec::new());
    }
    let spent = snapshot.usage.cost_usd.unwrap_or(0.0);
    match snapshot.budget.check(member, member_turns, spent) {
        BudgetStatus::Ok => Ok(Vec::new()),
        BudgetStatus::TurnLimitReached {
            member,
            turns,
            limit,
        } => open_pause_decision(
            snapshot,
            DecisionKind::BudgetPause,
            PauseReason::BudgetExceeded,
            None,
            format!("Worker '@{member}' reached turn limit ({turns}/{limit})"),
            "Raise turn limit or approve resuming this worker.",
        ),
        BudgetStatus::CostLimitReached {
            spent_usd,
            limit_usd,
        } => open_pause_decision(
            snapshot,
            DecisionKind::BudgetPause,
            PauseReason::BudgetExceeded,
            None,
            format!("Run spend reached budget cap (${spent_usd:.2} / ${limit_usd:.2})"),
            "Raise --max-cost-usd cap to continue or cancel run.",
        ),
    }
}

/// Adds diff-triggered project checks (deduplicated) to the run's required set.
pub(crate) fn handle_required_checks(
    snapshot: &mut RunSnapshot,
    check_ids: Vec<String>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    if !matches!(
        snapshot.state,
        RunState::Running | RunState::FinalVerification
    ) {
        return Err(CoreError::InvalidTransition {
            from: snapshot.state.as_str().to_owned(),
            event: "RequiredChecksUpdated".to_owned(),
            reason: "required checks change only while Running or FinalVerification".to_owned(),
        });
    }
    for id in check_ids {
        if !snapshot.required_project_checks.contains(&id) {
            snapshot.required_project_checks.push(id);
        }
    }
    Ok(Vec::new())
}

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
    let gate_id = card.gate_id.clone();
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
        (DecisionStatus::Approved, DecisionKind::GateOverride) => {
            council_or_complete(snapshot, gate_id.as_deref())
        }
        (DecisionStatus::Approved, _) => try_complete_run(snapshot),
        _ => {
            snapshot.state = RunState::Cancelled;
            snapshot.pause_reason = None;
            snapshot.paused_from = None;
            Ok(vec![SchedulerAction::CancelRun])
        }
    }
}

/// After a gate override: if waiving `full_check_on_head` leaves unexecuted final checks on
/// the current tree, run them first; otherwise if only the blind council (plus any unreviewed
/// council-fix commits it covers) remains, start the council instead of asking to waive it.
fn council_or_complete(
    snapshot: &mut RunSnapshot,
    approved_gate_id: Option<&str>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    if approved_gate_id == Some("full_check_on_head")
        && let (Some(head), Some(tree)) = (
            snapshot.run_root_head.clone(),
            snapshot.code_tree_oid.clone(),
        )
    {
        let has_proof = |kind: &ProofKind| {
            snapshot
                .proofs
                .iter()
                .any(|p| p.kind == *kind && p.code_tree_oid == tree)
        };
        let waived = |gate: &str| {
            has_approved_gate_override(&snapshot.decisions, &snapshot.run_id, &tree, gate)
        };
        let spec_unrun = snapshot.rigour.requires_spec()
            && !has_proof(&ProofKind::SpecTests)
            && !waived("locked_spec_tests");
        let project_unrun = !waived("required_project_checks")
            && snapshot
                .all_required_project_checks()
                .into_iter()
                .any(|id| !has_proof(&ProofKind::ProjectCheck(id)));
        if spec_unrun || project_unrun {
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

pub(crate) fn apply_run_root_state(snapshot: &mut RunSnapshot, run_root: RunRootState) {
    snapshot.run_root_head = Some(run_root.run_root_head);
    snapshot.code_tree_oid = Some(run_root.code_tree_oid);
    snapshot.unreviewed_commits = run_root.unreviewed_commits;
    snapshot.changed_file_count = run_root.changed_file_count;
    snapshot.current_spec_file_hashes = run_root
        .spec_file_hashes
        .into_iter()
        .map(|(path, oid)| (path, String::from(oid)))
        .collect();
}

/// Moves to `FinalVerification` once every non-cancelled ticket is merged.
pub(crate) fn enter_final_verification_if_done(
    snapshot: &mut RunSnapshot,
    actions: &mut Vec<SchedulerAction>,
) {
    let all_merged = snapshot
        .tickets
        .iter()
        .filter(|t| t.state != TicketState::Cancelled)
        .all(|t| t.state == TicketState::Merged);
    if let (true, Some(head), Some(tree)) = (
        all_merged,
        snapshot.run_root_head.clone(),
        snapshot.code_tree_oid.clone(),
    ) {
        snapshot.state = RunState::FinalVerification;
        actions.push(SchedulerAction::RunFinalChecks {
            head_sha: head,
            code_tree_oid: tree,
            required_project_checks: snapshot.all_required_project_checks(),
        });
    }
}
