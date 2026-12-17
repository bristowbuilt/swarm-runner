use crate::error::CoreError;
use crate::gates::{
    DecisionCard, DecisionKind, DecisionStatus, OverridePolicy, ProofKind, ProofRecord,
    evaluate_completion_gate, gate_for, has_approved_gate_override, latest_proof_passed,
};
use crate::ids::MemberName;
use crate::ports::{CheckStatus, Fault, RunRootState, TurnStatus, check_failure_detail, tail};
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
    let status = payload.status;
    let passed = status == CheckStatus::Passed;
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
        status,
        summary: payload.summary.clone(),
        output: payload.output.clone(),
        duration_ms: payload.duration_ms,
        created_at_utc: payload.timestamp_utc,
    });
    if status.fault() == Some(Fault::Environment) {
        return check_environment_fault(
            snapshot,
            &check_id,
            &payload.summary,
            payload.output.as_deref(),
        );
    }
    if !passed {
        return Ok(vec![SchedulerAction::WakeCoordinatorException(
            CoordinatorException::FinalCheckFailed {
                check_id,
                detail: check_failure_detail(
                    &format!("{:?}: {}", payload.status, payload.summary),
                    payload.output.as_deref(),
                ),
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
    let mut body = body.into();
    if kind == DecisionKind::GateOverride
        && let Some(gate) = gate_id.as_deref()
    {
        body.push_str(&failed_check_evidence(snapshot, gate));
    }
    snapshot.decisions.push(DecisionCard {
        id: card_id.clone(),
        run_id: snapshot.run_id.clone(),
        kind,
        gate_id,
        code_tree_oid: snapshot.code_tree_oid.clone(),
        title: title.into(),
        body,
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

/// What the owner must see before waiving `gate`: each check behind it whose latest run on
/// the current tree failed, with the tail of its output.
fn failed_check_evidence(snapshot: &RunSnapshot, gate: &str) -> String {
    let Some(tree) = snapshot.code_tree_oid.as_ref() else {
        return String::new();
    };
    let mut seen: Vec<&ProofKind> = Vec::new();
    let mut out = String::new();
    for p in snapshot.proofs.iter().rev() {
        if p.code_tree_oid != *tree || gate_for(&p.kind) != Some(gate) || seen.contains(&&p.kind) {
            continue;
        }
        seen.push(&p.kind);
        if !p.passed {
            let head = format!("\n\nFailed check {:?}: {}", p.kind, p.summary);
            out.push_str(&check_failure_detail(&head, p.output.as_deref()));
        }
    }
    out
}

/// A check that could not run on this machine: one owner card naming the step (the latest
/// proof) with the real error; approving re-runs the check. No fix ticket, no round spent.
pub(crate) fn check_environment_fault(
    snapshot: &mut RunSnapshot,
    check_id: &str,
    summary: &str,
    output: Option<&str>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let step = format!("proof-{}", snapshot.proofs.len());
    let error = check_failure_detail(summary, output);
    let title = format!("Check `{check_id}` could not run on this machine ({step})");
    open_environment_fault(snapshot, title, &step, &error)
}

/// A turn that ended without a reply. While the run is already paused nothing opens: the
/// turn is re-dispatched with the rest of the pending work on resume.
pub(crate) fn handle_turn_failed(
    snapshot: &mut RunSnapshot,
    member: &MemberName,
    step: &str,
    model: &str,
    status: &TurnStatus,
    error: &str,
) -> Result<Vec<SchedulerAction>, CoreError> {
    if status.fault() != Some(Fault::Environment) {
        return Err(CoreError::InvalidConfig(format!(
            "TurnFailed needs an unfinished turn status, got {status:?}"
        )));
    }
    if snapshot.state == RunState::Paused {
        return Ok(Vec::new());
    }
    let what = match status {
        TurnStatus::QuotaExhausted => "hit its provider's usage quota".to_owned(),
        TurnStatus::TimedOut => "ran past its time limit".to_owned(),
        TurnStatus::Stalled => "went silent past its inactivity limit".to_owned(),
        _ => "stopped with an error (crash, broken connection or failed start)".to_owned(),
    };
    let title = format!("Agent @{member} on {model} {what} ({step})");
    open_environment_fault(snapshot, title, step, error)
}

/// Pauses on the environment fault in `step` with one card quoting `error`.
fn open_environment_fault(
    snapshot: &mut RunSnapshot,
    title: String,
    step: &str,
    error: &str,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let error = tail(error.trim(), crate::ports::DETAIL_OUTPUT_BYTES);
    let body = format!(
        "The machine or provider failed step {step}, not the code. Fix the cause, then approve \
         to re-run the step (cancel ends the run). The full record: `swarm-runner steps <run> \
         {step}`.\n\n--- error ---\n{error}"
    );
    open_pause_decision(
        snapshot,
        DecisionKind::EnvironmentFault,
        PauseReason::EnvironmentFault,
        None,
        title,
        body,
    )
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
