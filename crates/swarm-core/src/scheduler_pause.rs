//! Owner cards and the pause they hold. One rule covers all work during a pause (`settle`):
//! a result that arrives is applied, and the work it leads to waits in `RunSnapshot::held`
//! until the pause lifts. An environment fault records the step to re-run on its card.

use std::fmt::Write as _;

use crate::baseline::BASELINE_FAULT_GATE_ID;
use crate::controls::DecisionChoice;
use crate::error::CoreError;
use crate::gates::{
    DecisionCard, DecisionKind, DecisionStatus, ProofKind, RUN_HALTED_GATE_ID, gate_for,
};
use crate::ids::MemberName;
use crate::ports::{DETAIL_OUTPUT_BYTES, Fault, TurnStatus, check_failure_detail, tail};
use crate::scheduler_budget::enforce_budget_caps;
use crate::scheduler_messages::{SchedulerAction, StepRerun};
use crate::scheduler_pause_classify::{
    REPEAT_STALL_NOTE_MARKER, STALL_TITLE_MARKER, StallKey, action_lens, has_prior_stall,
    is_billing_or_quota_turn_fault, rerun_code_tree_oid, should_prefer_reassign,
};
use crate::scheduler_rerun::waivable_gate_for_step;
use crate::scheduler_types::{PauseReason, RunSnapshot, RunState};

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
        body.push_str(&crate::spec_exceptions::approval_note(snapshot, gate));
        body.push_str(&failed_check_evidence(snapshot, gate));
    }
    let default_approve = match kind {
        DecisionKind::GateOverride => "Waive Gate & Resume",
        DecisionKind::BudgetPause => "Raise Limit & Resume",
        DecisionKind::CouncilEscalation => "Waive Blind Council",
        DecisionKind::EnvironmentFault => "Approve & Resume",
        DecisionKind::PlanReview => "Approve & Proceed",
    };
    snapshot.decisions.push(DecisionCard {
        id: card_id.clone(),
        run_id: snapshot.run_id.clone(),
        kind,
        gate_id,
        code_tree_oid: snapshot.code_tree_oid.clone(),
        title: title.into(),
        body,
        options: vec![default_approve.to_owned(), "Cancel Run".to_owned()],
        status: DecisionStatus::Pending,
        resolution_choice: None,
        resolution_note: None,
        reruns: Vec::new(),
    });
    let owner_paused = snapshot.state == RunState::Paused
        && snapshot.pause_reason == Some(PauseReason::OwnerRequested);
    if snapshot.state != RunState::Paused {
        snapshot.paused_from = Some(snapshot.state);
        snapshot.state = RunState::Paused;
    }
    let effective_reason = if owner_paused {
        PauseReason::OwnerRequested
    } else {
        snapshot.pause_reason = Some(pause_reason);
        pause_reason
    };
    Ok(vec![
        SchedulerAction::OpenDecisionCard { card_id },
        SchedulerAction::PauseRun {
            reason: effective_reason,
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
        if p.code_tree_oid != *tree
            || gate_for(&p.kind).as_deref() != Some(gate)
            || seen.contains(&&p.kind)
        {
            continue;
        }
        seen.push(&p.kind);
        if !p.passed && !p.inherited_from_baseline {
            let head = format!("\n\nFailed check {:?}: {}", p.kind, p.summary);
            out.push_str(&check_failure_detail(&head, p.output.as_deref()));
        }
    }
    out
}

/// A check that could not run on this machine (its proof is the latest one): the step joins
/// the environment-fault card, and approving re-runs `rerun`. No fix ticket, no round spent.
pub(crate) fn check_environment_fault(
    snapshot: &mut RunSnapshot,
    check_id: &str,
    summary: &str,
    output: Option<&str>,
    rerun: SchedulerAction,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let step = format!("proof-{}", snapshot.proofs.len());
    check_environment_fault_step(snapshot, &step, check_id, summary, output, rerun)
}

/// Same as [`check_environment_fault`] for an explicit proof step id (used when a batch
/// records multiple proofs before routing faults).
pub(crate) fn check_environment_fault_step(
    snapshot: &mut RunSnapshot,
    step: &str,
    check_id: &str,
    summary: &str,
    output: Option<&str>,
    rerun: SchedulerAction,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let title = format!("Check `{check_id}` could not run on this machine ({step})");
    let detail = check_failure_detail(summary, output);
    environment_fault(snapshot, title, step, &detail, rerun)
}

/// A turn that ended without a reply: its step joins the environment-fault card, and
/// approving re-runs `rerun`, the action the turn belonged to with its inputs.
pub(crate) fn handle_turn_failed(
    snapshot: &mut RunSnapshot,
    member: &MemberName,
    step: &str,
    model: &str,
    status: &TurnStatus,
    error: &str,
    rerun: SchedulerAction,
) -> Result<Vec<SchedulerAction>, CoreError> {
    if status.fault() != Some(Fault::Environment) {
        return Err(CoreError::InvalidConfig(format!(
            "TurnFailed needs an unfinished turn status, got {status:?}"
        )));
    }
    let is_quota = is_billing_or_quota_turn_fault(status, error);
    let is_repeat_stall = !is_quota
        && matches!(status, TurnStatus::Stalled)
        && has_prior_stall(
            snapshot,
            &StallKey {
                member: member.as_str(),
                lens: action_lens(&rerun),
                code_tree_oid: rerun_code_tree_oid(&rerun, snapshot.code_tree_oid.as_ref()),
            },
            step,
        );
    let what = if is_quota {
        "hit its provider's billing/quota limit"
    } else {
        match status {
            TurnStatus::Failed(reason) if crate::ports::is_refused_tool_error(reason) => {
                "returned no output after a tool request was denied"
            }
            TurnStatus::Failed(reason) if reason == crate::ports::EMPTY_RESPONSE_ERROR => {
                "returned no text or MCP submission"
            }
            TurnStatus::TimedOut => "ran past its time limit",
            TurnStatus::Stalled => STALL_TITLE_MARKER,
            _ => "stopped with an error (crash, broken connection or failed start)",
        }
    };
    let title = format!("Agent @{member} on {model} {what} ({step})");
    let raw_error = match (error.trim(), status) {
        ("", TurnStatus::Failed(msg)) => msg.trim(),
        (trimmed, _) => trimmed,
    };
    let base_detail = tail(raw_error, DETAIL_OUTPUT_BYTES);
    let detail = if is_repeat_stall {
        let note = format!(
            "{REPEAT_STALL_NOTE_MARKER} @{member} stalled again on this same task/code tree. \
             Consider choosing `{}` to switch models.",
            DecisionChoice::OPTION_REASSIGN,
        );
        if base_detail.is_empty() {
            note
        } else {
            format!("{note}\n{base_detail}")
        }
    } else {
        base_detail.to_owned()
    };
    environment_fault(snapshot, title, step, &detail, rerun)
}

/// Records an environment fault in `step`. The first opens the card and pauses the run; one
/// more while that card is open joins it (its step re-runs on the same approval), so a
/// single cause such as a missing tool costs the owner one card. `detail` is already bounded.
fn environment_fault(
    snapshot: &mut RunSnapshot,
    title: String,
    step: &str,
    detail: &str,
    action: SchedulerAction,
) -> Result<Vec<SchedulerAction>, CoreError> {
    if !step.trim().is_empty()
        && let Some(prev) = snapshot.decisions.iter().find(|c| {
            c.status != DecisionStatus::Pending && c.reruns.iter().any(|r| r.step == step)
        })
    {
        return Err(CoreError::invalid_transition(
            snapshot.stage().as_str(),
            "TurnFailed",
            format!(
                "stale fault for step '{step}': already resolved on decision card '{}'",
                prev.id
            ),
        ));
    }
    // `card.reruns` owns the faulted step's re-run action (avoid duplicating it in `step_reruns`).
    snapshot.step_reruns.remove(step);
    let is_baseline = matches!(action, SchedulerAction::RunBaselineCheck { .. });
    let rerun = StepRerun::with_fault(step.to_owned(), action, title.clone(), detail.to_owned());
    if !is_baseline
        && let Some(idx) = snapshot.decisions.iter().position(|c| {
            c.status == DecisionStatus::Pending
                && c.kind == DecisionKind::EnvironmentFault
                && c.gate_id.is_none()
                && !c.reruns.is_empty()
        })
    {
        if let Some(existing) = snapshot.decisions[idx]
            .reruns
            .iter_mut()
            .find(|r| r.step == rerun.step || r.action == rerun.action)
        {
            *existing = rerun;
        } else {
            snapshot.decisions[idx].reruns.push(rerun);
        }
        let reruns = snapshot.decisions[idx].reruns.clone();
        let options = environment_fault_options(snapshot, &reruns);
        snapshot.decisions[idx].options = options;
        rebuild_env_fault_card(&mut snapshot.decisions[idx]);
        return Ok(Vec::new());
    }
    let gate_id = is_baseline.then(|| BASELINE_FAULT_GATE_ID.to_owned());
    let actions = open_pause_decision(
        snapshot,
        DecisionKind::EnvironmentFault,
        PauseReason::EnvironmentFault,
        gate_id,
        title,
        String::new(),
    )?;
    if let Some(card) = snapshot.decisions.last_mut() {
        card.reruns.push(rerun);
        rebuild_env_fault_card(card);
    }
    let options = snapshot
        .decisions
        .last()
        .map(|card| environment_fault_options(snapshot, &card.reruns))
        .unwrap_or_default();
    if let Some(card) = snapshot.decisions.last_mut() {
        card.options = options;
    }
    Ok(actions)
}

/// Rebuilds a step environment-fault card's `title` and `body` from its live `reruns` list
/// so pruned steps never linger in the card prose.
pub(crate) fn rebuild_env_fault_card(card: &mut DecisionCard) {
    fn step_detail(r: &StepRerun) -> &str {
        r.detail.as_deref().unwrap_or("(no detail recorded)")
    }
    let Some(first) = card.reruns.first() else {
        return;
    };
    let step_title = |r: &StepRerun| {
        r.title
            .clone()
            .unwrap_or_else(|| format!("Step {} failed", r.step))
    };
    card.title = step_title(first);
    let step_ref = if first.step.trim().is_empty() {
        String::new()
    } else {
        format!(
            " The full record: `swarm-runner steps <run> {}`.",
            first.step
        )
    };
    let mut body = format!(
        "The machine or provider failed step {}, not the code. Fix the cause, then approve \
         to re-run every failed step (or choose another recovery option; reject cancels the run).\
         {step_ref}\n\n--- error ---\n{}",
        first.step,
        step_detail(first),
    );
    for extra in &card.reruns[1..] {
        let _ = write!(
            body,
            "\n\nAlso failed: {}\n--- error ---\n{}",
            step_title(extra),
            step_detail(extra),
        );
    }
    card.body = body;
}

/// Advertised resolution options for an environment-fault card based on the steps it covers.
pub(crate) fn environment_fault_options(
    snapshot: &RunSnapshot,
    reruns: &[StepRerun],
) -> Vec<String> {
    let primary = if reruns.is_empty() {
        DecisionChoice::OPTION_RESUME
    } else {
        DecisionChoice::OPTION_RERUN
    };
    let has_waivable_check = reruns
        .iter()
        .any(|r| waivable_gate_for_step(snapshot, r).is_some());
    let has_turn = reruns.iter().any(|r| r.step.starts_with("turn-"));
    let prefer_reassign = has_turn && should_prefer_reassign(snapshot, reruns);
    let mut opts = if prefer_reassign {
        vec![
            DecisionChoice::OPTION_REASSIGN.to_owned(),
            primary.to_owned(),
        ]
    } else {
        vec![primary.to_owned()]
    };
    let mut faulted_judges: Vec<&MemberName> = Vec::new();
    for r in reruns {
        if let SchedulerAction::StartBlindCouncil { judges, .. } = &r.action {
            for (m, _) in judges {
                if !faulted_judges.contains(&m) {
                    faulted_judges.push(m);
                }
            }
        }
    }
    let has_droppable_judge = !faulted_judges.is_empty()
        && snapshot
            .council
            .as_ref()
            .is_some_and(|c| c.expected_judges.len() > faulted_judges.len());
    if has_waivable_check {
        opts.push(DecisionChoice::OPTION_WAIVE.to_owned());
    }
    if has_turn && !prefer_reassign {
        opts.push(DecisionChoice::OPTION_REASSIGN.to_owned());
    }
    if has_droppable_judge {
        opts.push(DecisionChoice::OPTION_PROCEED_WITHOUT_JUDGE.to_owned());
    }
    opts.push(DecisionChoice::OPTION_CANCEL.to_owned());
    opts
}

/// Appends additional diagnostic detail (e.g. concurrent work failures in a mixed final-check
/// batch) to the currently pending step/baseline-fault `EnvironmentFault` card.
pub(crate) fn append_pending_env_card_note(snapshot: &mut RunSnapshot, note: &str) {
    if let Some(card) = snapshot.decisions.iter_mut().find(|c| {
        c.status == DecisionStatus::Pending
            && c.kind == DecisionKind::EnvironmentFault
            && (c.gate_id.as_deref() == Some(BASELINE_FAULT_GATE_ID)
                || (c.gate_id.is_none() && !c.reruns.is_empty()))
    }) {
        let _ = write!(card.body, "\n\n{note}");
    }
}

/// A runtime halt (coordinator escalation, repeated invalid plan, unexpected task failure, or
/// stall): opens a typed halt card (`DecisionKind::EnvironmentFault`, `gate_id = Some("run_halted")`)
/// kept separate from step-fault cards so ticket pruning can never auto-resolve a halted run.
pub(crate) fn handle_run_halted(
    snapshot: &mut RunSnapshot,
    reason: &str,
) -> Result<Vec<SchedulerAction>, CoreError> {
    if snapshot.state.is_terminal() {
        return Ok(Vec::new());
    }
    let detail = tail(reason.trim(), DETAIL_OUTPUT_BYTES).to_owned();
    if let Some(card) = snapshot.decisions.iter_mut().find(|c| {
        c.status == DecisionStatus::Pending
            && c.kind == DecisionKind::EnvironmentFault
            && c.gate_id.as_deref() == Some(RUN_HALTED_GATE_ID)
    }) {
        let _ = write!(card.body, "\n\nAlso halted:\n{detail}");
        return Ok(Vec::new());
    }
    let headline = detail.lines().next().unwrap_or("run halted").trim();
    let short: String = headline.chars().take(96).collect();
    let title = if short.is_empty() {
        "Run halted and requires owner attention".to_owned()
    } else {
        format!("Run halted: {short}")
    };
    let body = format!(
        "The run halted and could not continue automatically. Review what happened below, \
         resolve the underlying cause (or steer/retry/cancel tickets as needed), then approve \
         (`Approve & Resume`) to resume and re-drive pending work from the snapshot, or reject \
         (`Cancel Run`) to cancel the run.\n\n--- reason ---\n{detail}"
    );
    open_pause_decision(
        snapshot,
        DecisionKind::EnvironmentFault,
        PauseReason::EnvironmentFault,
        Some(RUN_HALTED_GATE_ID.to_owned()),
        title,
        body,
    )
}

/// The one rule for work during a pause, applied after every event. While paused, the work
/// an event leads to is held (durably, in the snapshot), never dropped; when the pause lifts
/// the held work is released after `ResumeRun`; a pending card always holds the run.
pub(crate) fn settle(
    snapshot: &mut RunSnapshot,
    was_paused: bool,
    actions: Vec<SchedulerAction>,
) -> Vec<SchedulerAction> {
    if snapshot.state.is_terminal() {
        return actions;
    }
    let mut out = Vec::new();
    if snapshot.state != RunState::Paused
        && snapshot.pending_card().is_none()
        && let Ok(budget_actions) = enforce_budget_caps(snapshot, None)
    {
        out.extend(budget_actions);
    }
    if snapshot.state != RunState::Paused
        && let Some(card) = snapshot.pending_card()
    {
        let reason = PauseReason::for_card(card.kind);
        snapshot.paused_from = Some(snapshot.state);
        snapshot.state = RunState::Paused;
        snapshot.pause_reason = Some(reason);
        out.push(SchedulerAction::PauseRun { reason });
    }
    if snapshot.state == RunState::Paused {
        for action in actions {
            match action {
                SchedulerAction::OpenDecisionCard { .. } | SchedulerAction::PauseRun { .. } => {
                    out.push(action);
                }
                SchedulerAction::ResumeRun => {}
                task => {
                    if !snapshot.held.contains(&task) {
                        snapshot.held.push(task);
                    }
                }
            }
        }
        return out;
    }
    if was_paused {
        out.push(SchedulerAction::ResumeRun);
        out.append(&mut snapshot.held);
    }
    out.extend(actions);
    out
}
