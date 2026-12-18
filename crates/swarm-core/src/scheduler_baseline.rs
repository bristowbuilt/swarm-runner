//! Mandatory baseline check handling before any agent turn runs.

use crate::baseline::{
    BaselineFailure, BaselineState, FailureSignature, extract_failure_signature,
};
use crate::error::CoreError;
use crate::gates::{ProofKind, ProofRecord};
use crate::ids::{CommitSha, MemberName, TreeOid};
use crate::ports::{CheckStatus, Fault};
use crate::scheduler::require_state;
use crate::scheduler_messages::SchedulerAction;
use crate::scheduler_pause::{
    append_pending_env_card_note, check_environment_fault, format_declared_env_note,
    open_baseline_red_card,
};
use crate::scheduler_ticket_ops::handle_plan_submitted;
use crate::scheduler_types::{RunSnapshot, RunState};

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
