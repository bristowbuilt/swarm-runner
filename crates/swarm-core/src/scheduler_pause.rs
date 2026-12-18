//! Owner cards and the pause they hold. One rule covers all work during a pause (`settle`):
//! a result that arrives is applied, and the work it leads to waits in `RunSnapshot::held`
//! until the pause lifts. An environment fault records the step to re-run on its card.

use std::fmt::Write as _;

use crate::baseline::{
    BASELINE_FAULT_GATE_ID, BASELINE_PROCEED_CHOICE, BASELINE_RED_GATE_ID, BASELINE_RERUN_CHOICE,
    FailureSignature,
};
use crate::controls::EnvironmentFaultChoice;
use crate::error::CoreError;
use crate::gates::{
    DecisionCard, DecisionKind, DecisionStatus, ProofKind, RUN_HALTED_GATE_ID, gate_for,
};
use crate::ids::MemberName;
use crate::ports::{DETAIL_OUTPUT_BYTES, Fault, TurnStatus, check_failure_detail, tail};
use crate::scheduler_messages::{SchedulerAction, StepRerun};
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
        body.push_str(&failed_check_evidence(snapshot, gate));
    }
    let default_approve = match kind {
        DecisionKind::GateOverride => "Waive Gate & Resume",
        DecisionKind::BudgetPause => "Raise Limit & Resume",
        DecisionKind::CouncilEscalation => "Waive Blind Council",
        DecisionKind::EnvironmentFault => "Approve & Resume",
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

/// Explains the declared check environment (`env_keys`, names only) and how to pass extra
/// variables or tool directories through owner global config.
pub(crate) fn format_declared_env_note(env_keys: &[String]) -> String {
    if env_keys.is_empty() {
        "Checks run in a declared environment (unlisted launcher variables are cleared). \
         No environment variable names were recorded for this check; to pass a variable or tool \
         directory, add it to `[env].passthrough` or `[env].path` in your global `config.toml`."
            .to_owned()
    } else {
        format!(
            "Checks run in a declared environment (unlisted launcher variables are cleared). \
             Environment variables passed to this check: {}. If this failure is due to an \
             unlisted variable or tool path, add it to `[env].passthrough` or `[env].path` in \
             your global `config.toml` and re-run.",
            env_keys.join(", ")
        )
    }
}

fn format_baseline_signature_note(sig: &FailureSignature) -> String {
    let mut parts = Vec::new();
    if !sig.failed_stages.is_empty() {
        parts.push(format!("stages: {}", sig.failed_stages.join(", ")));
    }
    if !sig.failed_tests.is_empty() {
        parts.push(format!("failing tests: {}", sig.failed_tests.join(", ")));
    }
    if !sig.failed_commands.is_empty() {
        parts.push(format!("commands: {}", sig.failed_commands.join(", ")));
    }
    if sig.truncated {
        parts.push("output truncated (will fail closed as new on final check)".to_owned());
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("\n\nRecorded baseline fingerprint: {}.", parts.join("; "))
    }
}

/// The untouched base commit failed its full check before any agent turn ran (either a
/// script exited non-zero because a host tool or declared env var is missing, or the repo is
/// already red on base). Opens one owner card quoting the real output and declared env keys.
pub(crate) fn open_baseline_red_card(
    snapshot: &mut RunSnapshot,
    step: &str,
    summary: &str,
    output: Option<&str>,
    signature: &FailureSignature,
    env_keys: &[String],
    rerun: SchedulerAction,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let title = format!("Baseline check `full_check` failed on the untouched base commit ({step})");
    let detail = check_failure_detail(summary, output);
    let env_note = format_declared_env_note(env_keys);
    let sig_note = format_baseline_signature_note(signature);
    let body = format!(
        "The repository's full check failed on the untouched base commit before any agent turn \
         (step {step}). This is not a fault of any change: either a required host tool or \
         environment variable is missing, or the base commit is already red.\n\n\
         {env_note}{sig_note}\n\n\
         Fix the cause and approve (`{BASELINE_RERUN_CHOICE}`) to re-run the baseline, approve \
         with choice `{BASELINE_PROCEED_CHOICE}` only if the base commit itself is genuinely red \
         and you want to record these failures as known, or reject to cancel. The full record: \
         `swarm-runner steps <run> {step}`.\n\n--- output ---\n{detail}"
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
        card.reruns.push(StepRerun::new(step.to_owned(), rerun));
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
    if !step.trim().is_empty()
        && let Some(prev) = snapshot.decisions.iter().find(|c| {
            c.status != DecisionStatus::Pending && c.reruns.iter().any(|r| r.step == step)
        })
    {
        return Err(CoreError::InvalidTransition {
            from: snapshot.stage().as_str().to_owned(),
            event: "TurnFailed".to_owned(),
            reason: format!(
                "stale fault for step '{step}': already resolved on decision card '{}'",
                prev.id
            ),
        });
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
        EnvironmentFaultChoice::OPTION_RESUME
    } else {
        EnvironmentFaultChoice::OPTION_RERUN
    };
    let mut opts = vec![primary.to_owned()];
    let has_waivable_check = reruns
        .iter()
        .any(|r| waivable_gate_for_step(snapshot, r).is_some());
    let has_turn = reruns.iter().any(|r| r.step.starts_with("turn-"));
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
        opts.push(EnvironmentFaultChoice::OPTION_WAIVE.to_owned());
    }
    if has_turn {
        opts.push(EnvironmentFaultChoice::OPTION_REASSIGN.to_owned());
    }
    if has_droppable_judge {
        opts.push(EnvironmentFaultChoice::OPTION_PROCEED_WITHOUT_JUDGE.to_owned());
    }
    opts.push(EnvironmentFaultChoice::OPTION_CANCEL.to_owned());
    opts
}

/// Appends additional diagnostic detail (e.g. concurrent work failures in a mixed final-check
/// batch) to the currently pending step/baseline-fault `EnvironmentFault` card.
pub(crate) fn append_pending_env_card_note(snapshot: &mut RunSnapshot, note: &str) {
    if let Some(card) = snapshot.decisions.iter_mut().find(|c| {
        c.status == DecisionStatus::Pending
            && c.kind == DecisionKind::EnvironmentFault
            && (c.gate_id.is_none() || c.gate_id.as_deref() == Some(BASELINE_FAULT_GATE_ID))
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
