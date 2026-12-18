//! Mandatory baseline check handling before any agent turn runs.

use crate::baseline::{
    BASELINE_PROCEED_CHOICE, BASELINE_RED_GATE_ID, BASELINE_RERUN_CHOICE, BaselineFailure,
    BaselineState, FailureSignature, extract_failure_signature,
};
use crate::error::CoreError;
use crate::gates::{DecisionKind, ProofKind, ProofRecord};
use crate::ids::{CommitSha, MemberName, TreeOid};
use crate::ports::{CheckStatus, Fault, check_failure_detail};
use crate::scheduler::require_state;
use crate::scheduler_messages::{SchedulerAction, StepRerun};
use crate::scheduler_pause::{
    append_pending_env_card_note, check_environment_fault, open_pause_decision,
};
use crate::scheduler_ticket_ops::handle_plan_submitted;
use crate::scheduler_types::{PauseReason, RunSnapshot, RunState};

#[derive(Debug)]
pub(crate) struct BaselineCheckPayload {
    pub commit_sha: CommitSha,
    pub code_tree_oid: TreeOid,
    pub actor: MemberName,
    pub status: CheckStatus,
    pub summary: String,
    pub output: Option<String>,
    pub duration_ms: u64,
    pub env_keys: Vec<String>,
    pub failure_signature: Option<FailureSignature>,
    pub timestamp_utc: String,
}

pub(crate) fn baseline_action(snapshot: &RunSnapshot) -> Result<SchedulerAction, CoreError> {
    let head_sha = snapshot.run_root_head.clone().ok_or_else(|| {
        CoreError::CorruptState("run has no base head for baseline check".to_owned())
    })?;
    let code_tree_oid = snapshot.code_tree_oid.clone().ok_or_else(|| {
        CoreError::CorruptState("run has no base code_tree_oid for baseline check".to_owned())
    })?;
    Ok(SchedulerAction::RunBaselineCheck {
        head_sha,
        code_tree_oid,
        uncached: false,
    })
}

pub(crate) fn start_after_baseline(
    snapshot: &mut RunSnapshot,
) -> Result<Vec<SchedulerAction>, CoreError> {
    if let Some(tickets) = snapshot.pre_split_tickets.take() {
        return handle_plan_submitted(snapshot, tickets);
    }
    Ok(vec![SchedulerAction::kickoff()])
}

pub(crate) fn handle_baseline_checked(
    snapshot: &mut RunSnapshot,
    payload: BaselineCheckPayload,
) -> Result<Vec<SchedulerAction>, CoreError> {
    require_state(snapshot, RunState::Planning, "BaselineChecked")?;
    if snapshot.code_tree_oid.as_ref() != Some(&payload.code_tree_oid) {
        return Err(CoreError::InvalidTransition {
            from: RunState::Planning.as_str().to_owned(),
            event: "BaselineChecked".to_owned(),
            reason: format!(
                "stale code_tree_oid '{}' does not match base tree",
                payload.code_tree_oid
            ),
        });
    }
    let passed = payload.status == CheckStatus::Passed;
    let env_keys = payload.env_keys;
    snapshot.proofs.push(ProofRecord {
        ticket_id: None,
        kind: ProofKind::FullCheck,
        commit_sha: payload.commit_sha.clone(),
        code_tree_oid: payload.code_tree_oid.clone(),
        actor: payload.actor,
        passed,
        status: payload.status,
        summary: payload.summary.clone(),
        output: payload.output.clone(),
        duration_ms: payload.duration_ms,
        env_keys: env_keys.clone(),
        inherited_from_baseline: false,
        created_at_utc: payload.timestamp_utc,
    });
    let rerun = SchedulerAction::RunBaselineCheck {
        head_sha: payload.commit_sha,
        code_tree_oid: payload.code_tree_oid,
        uncached: false,
    };
    snapshot.record_latest_proof_rerun(rerun.clone());
    if passed {
        snapshot.baseline = BaselineState::Passed;
        return start_after_baseline(snapshot);
    }
    if payload.status.fault() == Some(Fault::Environment) {
        let actions = check_environment_fault(
            snapshot,
            "full_check",
            &payload.summary,
            payload.output.as_deref(),
            rerun,
        )?;
        append_pending_env_card_note(snapshot, &format_declared_env_note(&env_keys));
        return Ok(actions);
    }
    let step = format!("proof-{}", snapshot.proofs.len());
    let signature = payload.failure_signature.unwrap_or_else(|| {
        extract_failure_signature(
            &ProofKind::FullCheck,
            &payload.summary,
            payload.output.as_deref(),
        )
    });
    let failure = BaselineFailure {
        step: step.clone(),
        signature: signature.clone(),
        summary: payload.summary.clone(),
        output_excerpt: payload.output.clone(),
    };
    snapshot.baseline = BaselineState::Failed { failure };
    open_baseline_red_card(
        snapshot,
        &step,
        &payload.summary,
        payload.output.as_deref(),
        &signature,
        &env_keys,
        rerun,
    )
}

/// Owner explicitly chose to proceed past a red baseline: record the observed failure(s) as
/// known facts and start the run.
pub(crate) fn proceed_past_baseline(
    snapshot: &mut RunSnapshot,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let failures = match std::mem::take(&mut snapshot.baseline) {
        BaselineState::Failed { failure } => vec![failure],
        BaselineState::Proceeded { failures } => failures,
        other => {
            snapshot.baseline = other;
            return Err(CoreError::InvalidTransition {
                from: snapshot.stage().as_str().to_owned(),
                event: "DecisionResolved".to_owned(),
                reason: "cannot proceed with baseline failures when baseline did not fail"
                    .to_owned(),
            });
        }
    };
    snapshot.baseline = BaselineState::Proceeded { failures };
    start_after_baseline(snapshot)
}

/// Explains the declared check environment (`env_keys`, names only) and how to pass extra
/// variables or tool directories through owner global config.
fn format_declared_env_note(env_keys: &[String]) -> String {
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
    if sig.unparsed {
        parts.push(
            "failure output could not be parsed cleanly (later comparison will fail closed as \
             new rather than confirming inherited)"
                .to_owned(),
        );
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
fn open_baseline_red_card(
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
    let proceed_note = if signature.unparsed || signature.truncated {
        format!(
            "Note: because this baseline failure could not be parsed cleanly or was truncated, \
             choosing `{BASELINE_PROCEED_CHOICE}` will start the run, but later final-check \
             comparison will NOT match it as inherited and will treat failures as new."
        )
    } else {
        format!(
            "Approve with choice `{BASELINE_PROCEED_CHOICE}` only if the base commit itself is \
             genuinely red and you want to record these failures as known."
        )
    };
    let body = format!(
        "The repository's full check failed on the untouched base commit before any agent turn \
         (step {step}). This is not a fault of any change: either a required host tool or \
         environment variable is missing, or the base commit is already red.\n\n\
         {env_note}{sig_note}\n\n\
         Fix the cause and approve (`{BASELINE_RERUN_CHOICE}`) to re-run the baseline, \
         {proceed_note} Or reject to cancel. The full record: \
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
