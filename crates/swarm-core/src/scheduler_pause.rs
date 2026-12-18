//! Owner cards and the pause they hold. One rule covers all work during a pause (`settle`):
//! a result that arrives is applied, and the work it leads to waits in `RunSnapshot::held`
//! until the pause lifts. An environment fault records the step to re-run on its card.

use std::fmt::Write as _;

use crate::baseline::{BASELINE_PROCEED_CHOICE, BASELINE_RED_GATE_ID, BASELINE_RERUN_CHOICE};
use crate::error::CoreError;
use crate::gates::{DecisionCard, DecisionKind, DecisionStatus, ProofKind, gate_for};
use crate::ids::MemberName;
use crate::ports::{DETAIL_OUTPUT_BYTES, Fault, TurnStatus, check_failure_detail, tail};
use crate::scheduler_controls::environment_fault_options;
use crate::scheduler_messages::{SchedulerAction, StepRerun};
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
        reruns: Vec::new(),
    });
    let owner_paused = snapshot.state == RunState::Paused
        && snapshot.pause_reason == Some(PauseReason::OwnerRequested);
    if snapshot.state != RunState::Paused {
        snapshot.paused_from = Some(snapshot.state);
        snapshot.state = RunState::Paused;
    }
    if !owner_paused {
        snapshot.pause_reason = Some(pause_reason);
    }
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

/// The untouched base commit failed its full check before any agent turn ran (either a
/// script exited non-zero because a host tool is missing, or the repo is already red on base).
/// Opens one owner card quoting the real output: fix and re-run baseline, proceed with these
/// baseline failures recorded as known, or cancel.
pub(crate) fn open_baseline_red_card(
    snapshot: &mut RunSnapshot,
    step: &str,
    summary: &str,
    output: Option<&str>,
    rerun: SchedulerAction,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let title = format!("Baseline check `full_check` failed on the untouched base commit ({step})");
    let detail = check_failure_detail(summary, output);
    let body = format!(
        "The repository's full check failed on the untouched base commit before any agent turn \
         (step {step}). This is not a fault of any change: either a required host tool is missing \
         or the base commit is already red. Fix the cause and approve (`{BASELINE_RERUN_CHOICE}`) \
         to re-run the baseline, approve with choice `{BASELINE_PROCEED_CHOICE}` to record these \
         baseline failures as known and start the run, or cancel. The full record: `swarm-runner \
         steps <run> {step}`.\n\n--- output ---\n{detail}"
    );
    let actions = open_pause_decision(
        snapshot,
        DecisionKind::EnvironmentFault,
        PauseReason::EnvironmentFault,
        Some(BASELINE_RED_GATE_ID.to_owned()),
        title,
        body,
    )?;
    if let Some(card) = snapshot.decisions.last_mut() {
        card.options = vec![
            BASELINE_RERUN_CHOICE.to_owned(),
            BASELINE_PROCEED_CHOICE.to_owned(),
            "Cancel Run".to_owned(),
        ];
        card.reruns.push(StepRerun {
            step: step.to_owned(),
            action: rerun,
        });
    }
    Ok(actions)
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
    let what = match status {
        TurnStatus::QuotaExhausted => "hit its provider's usage quota".to_owned(),
        TurnStatus::TimedOut => "ran past its time limit".to_owned(),
        TurnStatus::Stalled => "went silent past its inactivity limit".to_owned(),
        _ => "stopped with an error (crash, broken connection or failed start)".to_owned(),
    };
    let title = format!("Agent @{member} on {model} {what} ({step})");
    let detail = tail(error.trim(), DETAIL_OUTPUT_BYTES).to_owned();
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
    snapshot.record_step_rerun(step.to_owned(), action.clone());
    let rerun = StepRerun {
        step: step.to_owned(),
        action,
    };
    if let Some(idx) = snapshot.decisions.iter().position(|c| {
        c.status == DecisionStatus::Pending && c.kind == DecisionKind::EnvironmentFault
    }) {
        if !snapshot.decisions[idx]
            .reruns
            .iter()
            .any(|r| r.action == rerun.action)
        {
            snapshot.decisions[idx].reruns.push(rerun);
        }
        let reruns = snapshot.decisions[idx].reruns.clone();
        let options = environment_fault_options(snapshot, &reruns);
        snapshot.decisions[idx].options = options;
        let _ = write!(
            snapshot.decisions[idx].body,
            "\n\nAlso failed: {title}\n--- error ---\n{detail}"
        );
        return Ok(Vec::new());
    }
    let body = format!(
        "The machine or provider failed step {step}, not the code. Fix the cause, then approve \
         to re-run every failed step (or choose another recovery option; cancel ends the run). \
         The full record: `swarm-runner steps <run> {step}`.\n\n--- error ---\n{detail}"
    );
    let actions = open_pause_decision(
        snapshot,
        DecisionKind::EnvironmentFault,
        PauseReason::EnvironmentFault,
        None,
        title,
        body,
    )?;
    let options = environment_fault_options(snapshot, std::slice::from_ref(&rerun));
    if let Some(card) = snapshot.decisions.last_mut() {
        card.reruns.push(rerun);
        card.options = options;
    }
    Ok(actions)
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
