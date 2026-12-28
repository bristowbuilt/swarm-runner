use core::fmt::Write as _;

use crate::baseline::{BaselineMatch, FailureSignature, compare_failure_to_baseline};
use crate::error::CoreError;
use crate::gates::{
    DecisionKind, OverridePolicy, ProofKind, ProofRecord, evaluate_completion_gate, gate_for,
    has_approved_gate_override,
};
use crate::ids::MemberName;
use crate::ports::{CheckStatus, Fault, RunRootState, check_failure_detail};
use crate::scheduler_budget::enforce_budget_caps;
use crate::scheduler_council::start_blind_council;
use crate::scheduler_messages::{FinalCheckResult, SchedulerAction};
use crate::scheduler_pause::{
    append_pending_env_card_note, check_environment_fault_step, open_pause_decision,
};
use crate::scheduler_types::{CoordinatorException, PauseReason, RunSnapshot, RunState};
use crate::ticket::TicketState;
use crate::types::UsageMetrics;

enum FinalOutcomeClass {
    Satisfied,
    EnvFault {
        step: String,
        check_id: String,
        payload: Box<FinalCheckResult>,
    },
    WorkFailure {
        check_id: String,
        detail: String,
    },
}

fn record_final_check(
    snapshot: &mut RunSnapshot,
    payload: FinalCheckResult,
) -> Result<FinalOutcomeClass, CoreError> {
    let invalid = |reason: String| CoreError::InvalidTransition {
        from: RunState::FinalVerification.as_str().to_owned(),
        event: "FinalChecksCompleted".to_owned(),
        reason,
    };
    let check_id = match &payload.kind {
        ProofKind::FullCheck => "full_check".to_owned(),
        ProofKind::SpecTests => "spec_tests".to_owned(),
        ProofKind::ProjectCheck(id) => id.clone(),
        ProofKind::FastCheck | ProofKind::DiffSignoff | ProofKind::RedTest => {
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
        && let Some(new_head) = payload.new_run_root_head.clone()
    {
        snapshot.run_root_head = Some(new_head);
    }
    let mut inherited_from_baseline = false;
    let mut summary = payload.summary.clone();
    let mut baseline_note: Option<String> = None;
    if status == CheckStatus::Failed && snapshot.baseline.is_proceeded() {
        let computed;
        let sig = if let Some(sig) = payload.failure_signature.as_ref() {
            sig
        } else {
            computed = FailureSignature::unparsed(payload.kind.clone());
            &computed
        };
        match compare_failure_to_baseline(snapshot.known_baseline_failures(), sig) {
            BaselineMatch::Inherited { detail } => {
                inherited_from_baseline = true;
                summary = format!("{summary} [{detail}]");
            }
            BaselineMatch::New { reason } => {
                baseline_note = Some(reason);
            }
        }
    }
    snapshot.proofs.push(ProofRecord {
        ticket_id: None,
        kind: payload.kind.clone(),
        commit_sha: payload.commit_sha.clone(),
        code_tree_oid: payload.code_tree_oid.clone(),
        actor: payload.actor.clone(),
        passed,
        status,
        summary,
        output: payload.output.clone(),
        duration_ms: payload.duration_ms,
        env_keys: payload.env_keys.clone(),
        inherited_from_baseline,
        created_at_utc: payload.timestamp_utc.clone(),
    });
    let rerun = SchedulerAction::RunFinalChecks {
        head_sha: snapshot
            .run_root_head
            .clone()
            .unwrap_or_else(|| payload.commit_sha.clone()),
        code_tree_oid: payload.code_tree_oid.clone(),
        required_project_checks: snapshot.all_required_project_checks(),
        force_kind: Some(payload.kind.clone()),
    };
    snapshot.record_latest_proof_rerun(rerun);
    let step = format!("proof-{}", snapshot.proofs.len());
    if status.fault() == Some(Fault::Environment) {
        Ok(FinalOutcomeClass::EnvFault {
            step,
            check_id,
            payload: Box::new(payload),
        })
    } else if !passed && !inherited_from_baseline {
        let head = match &baseline_note {
            Some(note) => format!("{:?}: {} ({note})", payload.status, payload.summary),
            None => format!("{:?}: {}", payload.status, payload.summary),
        };
        let detail = check_failure_detail(&head, payload.output.as_deref());
        Ok(FinalOutcomeClass::WorkFailure { check_id, detail })
    } else {
        Ok(FinalOutcomeClass::Satisfied)
    }
}

pub(crate) fn handle_final_checks_completed(
    snapshot: &mut RunSnapshot,
    results: Vec<FinalCheckResult>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let had_env_fault_before = has_unresolved_final_env_fault(snapshot);
    let mut env_faults: Vec<(String, String, FinalCheckResult)> = Vec::new();
    let mut work_failures: Vec<(String, String)> = Vec::new();

    for payload in results {
        match record_final_check(snapshot, payload)? {
            FinalOutcomeClass::Satisfied => {}
            FinalOutcomeClass::EnvFault {
                step,
                check_id,
                payload,
            } => env_faults.push((step, check_id, *payload)),
            FinalOutcomeClass::WorkFailure { check_id, detail } => {
                work_failures.push((check_id, detail));
            }
        }
    }

    let has_missing_tool = env_faults
        .iter()
        .any(|(_, _, p)| p.status == CheckStatus::MissingTool);
    if !work_failures.is_empty() && !env_faults.is_empty() && !has_missing_tool {
        return Ok(vec![combine_work_failures_with_env_notes(
            work_failures,
            &env_faults,
        )]);
    }

    if !env_faults.is_empty() {
        let mut actions = Vec::new();
        for (step, check_id, payload) in env_faults {
            let rerun = SchedulerAction::RunFinalChecks {
                head_sha: snapshot.run_root_head.clone().unwrap_or(payload.commit_sha),
                code_tree_oid: payload.code_tree_oid,
                required_project_checks: snapshot.all_required_project_checks(),
                force_kind: Some(payload.kind),
            };
            actions.extend(check_environment_fault_step(
                snapshot,
                &step,
                &check_id,
                &payload.summary,
                payload.output.as_deref(),
                rerun,
            )?);
        }
        if !work_failures.is_empty() {
            let mut lines = vec![
                "Work failures also occurred in this pass (waiving the environment-faulted \
                 check(s) above does NOT waive these; @coordinator will be woken to fix them):"
                    .to_owned(),
            ];
            for (check_id, detail) in &work_failures {
                lines.push(format!("### {check_id}\n{detail}"));
            }
            append_pending_env_card_note(snapshot, &lines.join("\n\n"));
        }
        return Ok(actions);
    }

    if !work_failures.is_empty() {
        if had_env_fault_before && !has_outstanding_final_check(snapshot) {
            for (id, detail) in unresolved_final_work_failures(snapshot) {
                if !work_failures.iter().any(|(seen, _)| seen == &id) {
                    work_failures.push((id, detail));
                }
            }
        }
        return Ok(vec![combine_work_failures(work_failures)]);
    }

    if !final_checks_satisfied(snapshot) {
        if had_env_fault_before && !has_outstanding_final_check(snapshot) {
            let prior_failures = unresolved_final_work_failures(snapshot);
            if !prior_failures.is_empty() {
                return Ok(vec![combine_work_failures(prior_failures)]);
            }
        }
        return Ok(Vec::new());
    }
    if snapshot.rigour.requires_blind_council() {
        return start_blind_council(snapshot);
    }
    try_complete_run(snapshot)
}

fn format_work_failures(mut work_failures: Vec<(String, String)>) -> (String, String) {
    if work_failures.len() == 1 {
        work_failures.remove(0)
    } else {
        let ids: Vec<&str> = work_failures.iter().map(|(id, _)| id.as_str()).collect();
        let combined: Vec<String> = work_failures
            .iter()
            .map(|(id, d)| format!("### {id}\n{d}"))
            .collect();
        (ids.join(","), combined.join("\n\n"))
    }
}

/// Packs one or more final-check work failures into a single `@coordinator` exception action.
pub(crate) fn combine_work_failures(work_failures: Vec<(String, String)>) -> SchedulerAction {
    let (check_id, detail) = format_work_failures(work_failures);
    SchedulerAction::WakeCoordinatorException(CoordinatorException::FinalCheckFailed {
        check_id,
        detail,
    })
}

/// Packs mixed final-check code failures and concurrent `EnvironmentFailure` notes so the code
/// failure routes prominently to `@coordinator` while noting the env failure(s).
fn combine_work_failures_with_env_notes(
    work_failures: Vec<(String, String)>,
    env_faults: &[(String, String, FinalCheckResult)],
) -> SchedulerAction {
    let (check_id, mut detail) = format_work_failures(work_failures);
    if !env_faults.is_empty() {
        detail.push_str(
            "\n\n### Concurrent environment failure(s) (will re-run automatically after code fix)\n",
        );
        for (step, env_check_id, payload) in env_faults {
            let _ = writeln!(detail, "- `{env_check_id}` ({step}): {}", payload.summary);
        }
    }
    SchedulerAction::WakeCoordinatorException(CoordinatorException::FinalCheckFailed {
        check_id,
        detail,
    })
}

fn required_final_check_kinds(snapshot: &RunSnapshot) -> Vec<(String, ProofKind)> {
    let mut kinds: Vec<(String, ProofKind)> = vec![("full_check".to_owned(), ProofKind::FullCheck)];
    if snapshot.requires_regression_suite() {
        kinds.push(("spec_tests".to_owned(), ProofKind::SpecTests));
    }
    for id in snapshot.all_required_project_checks() {
        kinds.push((id.clone(), ProofKind::ProjectCheck(id)));
    }
    kinds
}

pub(crate) fn is_final_check_waived(
    snapshot: &RunSnapshot,
    tree: &crate::ids::TreeOid,
    kind: &ProofKind,
) -> bool {
    gate_for(kind).is_some_and(|gate| {
        has_approved_gate_override(&snapshot.decisions, &snapshot.run_id, tree, &gate)
    })
}

fn latest_tree_proof<'a>(
    snapshot: &'a RunSnapshot,
    tree: &crate::ids::TreeOid,
    kind: &ProofKind,
) -> Option<&'a ProofRecord> {
    snapshot.proofs.iter().rev().find(|p| {
        p.kind == *kind
            && p.code_tree_oid == *tree
            && (snapshot.delivery_scope.is_none()
                || (p.ticket_id.is_none()
                    && Some(&p.commit_sha) == snapshot.run_root_head.as_ref()))
    })
}

fn unwaived_final_checks(
    snapshot: &RunSnapshot,
) -> Option<Vec<(String, ProofKind, Option<&ProofRecord>)>> {
    let tree = snapshot.code_tree_oid.as_ref()?;
    Some(
        required_final_check_kinds(snapshot)
            .into_iter()
            .filter(|(_, kind)| !is_final_check_waived(snapshot, tree, kind))
            .map(|(id, kind)| {
                let latest = latest_tree_proof(snapshot, tree, &kind);
                (id, kind, latest)
            })
            .collect(),
    )
}

/// Whether any required final check on the current tree has an unwaived environment fault as
/// its latest proof.
fn has_unresolved_final_env_fault(snapshot: &RunSnapshot) -> bool {
    unwaived_final_checks(snapshot).is_some_and(|checks| {
        checks
            .into_iter()
            .any(|(_, _, p)| p.is_some_and(|p| p.status.fault() == Some(Fault::Environment)))
    })
}

/// Whether any required final check on the current tree is still unrun or has an unwaived
/// environment fault as its latest proof.
fn has_outstanding_final_check(snapshot: &RunSnapshot) -> bool {
    unwaived_final_checks(snapshot).is_none_or(|checks| {
        checks
            .into_iter()
            .any(|(_, _, p)| p.is_none_or(|p| p.status.fault() == Some(Fault::Environment)))
    })
}

/// Final checks on the current tree whose latest proof is an unwaived work failure
/// (`CheckStatus::Failed`, not inherited from baseline). Used after waiving or re-running an
/// environment-faulted check from a mixed batch so real work failures are always routed to
/// `@coordinator`.
pub(crate) fn unresolved_final_work_failures(snapshot: &RunSnapshot) -> Vec<(String, String)> {
    unwaived_final_checks(snapshot)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(check_id, _, latest)| {
            let p = latest?;
            (p.status == CheckStatus::Failed && !p.passed && !p.inherited_from_baseline).then(
                || {
                    let head = format!("{:?}: {}", p.status, p.summary);
                    (check_id, check_failure_detail(&head, p.output.as_deref()))
                },
            )
        })
        .collect()
}

fn final_checks_satisfied(snapshot: &RunSnapshot) -> bool {
    unwaived_final_checks(snapshot).is_some_and(|checks| {
        checks.into_iter().all(|(_, kind, latest)| {
            latest.is_some_and(|p| {
                p.passed
                    || (kind == ProofKind::FullCheck
                        && snapshot.baseline.is_proceeded()
                        && p.inherited_from_baseline)
            })
        })
    })
}

/// Completes the run when the gate passes. Any unwaivable blocker hands the run back to
/// `@coordinator` in `FinalVerification` (its fix changes the tree, so asking the owner to
/// waive a gate first would be wasted); otherwise opens an owner card for the first blocker.
pub(crate) fn try_complete_run(
    snapshot: &mut RunSnapshot,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let gate = evaluate_completion_gate(&snapshot.gate_input());
    if gate.passed {
        if let Some(detail) = snapshot.delivery_blocker() {
            snapshot.set_stage(RunState::FinalVerification);
            return Ok(vec![SchedulerAction::WakeCoordinatorException(
                CoordinatorException::FinalCheckFailed {
                    check_id: "approved_delivery".into(),
                    detail: detail.into(),
                },
            )]);
        }
        let mut waived_gates = gate.cli_waived_gates;
        waived_gates.extend(gate.approved_overrides.into_iter().map(|(code, _)| code));
        snapshot.set_stage(RunState::Completed);
        return Ok(vec![SchedulerAction::CompleteRun { waived_gates }]);
    }
    if gate
        .blockers
        .iter()
        .any(|b| b.override_policy == OverridePolicy::None)
    {
        if snapshot.has_unmerged_tickets() {
            // Never force FinalVerification while active tickets are unmerged.
            if snapshot.stage() == RunState::Running {
                return Ok(Vec::new());
            }
        } else {
            snapshot.set_stage(RunState::FinalVerification);
        }
        return Ok(gate
            .blockers
            .into_iter()
            .map(|b| {
                SchedulerAction::WakeCoordinatorException(CoordinatorException::FinalCheckFailed {
                    check_id: b.code,
                    detail: b.detail,
                })
            })
            .collect());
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

pub(crate) fn handle_turn_usage(
    snapshot: &mut RunSnapshot,
    member: &MemberName,
    usage: &UsageMetrics,
    member_turns: u32,
) -> Result<Vec<SchedulerAction>, CoreError> {
    snapshot.usage.accumulate(usage);
    if !usage.cost_usd.is_some_and(|c| c.is_finite() && c >= 0.0) {
        snapshot.unreported_cost_turns = snapshot.unreported_cost_turns.saturating_add(1);
    }
    snapshot.peak_member_turns = snapshot.peak_member_turns.max(member_turns);
    enforce_budget_caps(snapshot, Some((member, member_turns)))
}

/// Adds diff-triggered project checks (deduplicated) to the run's required set.
pub(crate) fn handle_required_checks(
    snapshot: &mut RunSnapshot,
    check_ids: Vec<String>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    if !matches!(
        snapshot.stage(),
        RunState::Running | RunState::FinalVerification
    ) {
        return Err(CoreError::invalid_transition(
            snapshot.stage().as_str(),
            "RequiredChecksUpdated",
            "required checks change only while Running or FinalVerification",
        ));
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
        snapshot.set_stage(RunState::FinalVerification);
        actions.push(SchedulerAction::RunFinalChecks {
            head_sha: head,
            code_tree_oid: tree,
            required_project_checks: snapshot.all_required_project_checks(),
            force_kind: None,
        });
    }
}
