use crate::controls::EnvironmentFaultChoice;
use crate::council::{
    AuditVerdict, CouncilOutcome, CouncilPlan, CouncilRound, CouncilStatus, JudgeFindingInput,
    ReviewCoverage,
};
use crate::error::CoreError;
use crate::gates::DecisionKind;
use crate::gates::ProofRecord;
use crate::ids::{CommitSha, MemberName};
use crate::ports::{Fault, RunRootState};
use crate::scheduler_final::{apply_run_root_state, try_complete_run};
use crate::scheduler_messages::{SchedulerAction, StepRerun};
use crate::scheduler_pause::{check_environment_fault, open_pause_decision};
use crate::scheduler_rerun_guard::{
    check_rerun_authority, clear_superseded_held, inflight_conflict,
};
use crate::scheduler_types::{CoordinatorException, PauseReason, RunSnapshot, RunState};
use crate::types::{ModelFamily, RoleId};

/// Opens a fresh blind council round with round-scoped judge names bound to exact families.
pub(crate) fn start_blind_council(
    snapshot: &mut RunSnapshot,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let (Some(head), Some(tree)) = (
        snapshot.run_root_head.clone(),
        snapshot.code_tree_oid.clone(),
    ) else {
        return Err(CoreError::CorruptState(
            "run_root_head and code_tree_oid must exist before the blind council".to_owned(),
        ));
    };
    let plan = CouncilPlan::from_healthy_families(&snapshot.healthy_families)?;
    let seq = snapshot.next_council_seq;
    let families = plan.families();
    let mut judges = Vec::with_capacity(families.len());
    for (idx, family) in (1..).zip(families) {
        judges.push((MemberName::parse(&format!("judge-{seq}-{idx}"))?, family));
    }
    let max_fix_rounds = snapshot
        .budget
        .max_council_fix_rounds
        .unwrap_or_else(|| snapshot.rigour.max_council_fix_rounds());
    let round_id = format!("council-{seq}");
    let mut round = CouncilRound::new(
        round_id.clone(),
        head.clone(),
        tree.clone(),
        snapshot.completed_council_fix_rounds,
        max_fix_rounds,
        judges,
        plan.is_degraded_single_family(),
    )?;
    // Apply any pre-council member or verifier-role model reassignments so expected_judges
    // and the dispatched StartBlindCouncil action agree with the router.
    let planned_members: Vec<MemberName> = round
        .expected_judges
        .iter()
        .map(|(m, _)| m.clone())
        .collect();
    for member in &planned_members {
        if let Some(reassignment) = snapshot.active_model_reassignment(member, RoleId::Verifier) {
            round.set_judge_family(member, reassignment.family.clone())?;
        }
    }
    round.sync_degraded_single_family();
    let judges = round.expected_judges.clone();
    snapshot.next_council_seq += 1;
    snapshot.council = Some(round);
    snapshot.set_stage(RunState::BlindCouncil);
    Ok(vec![SchedulerAction::StartBlindCouncil {
        round_id,
        plan,
        judges,
        head_sha: head,
        code_tree_oid: tree,
        followup: None,
    }])
}

fn active_round_mut<'a>(
    snapshot: &'a mut RunSnapshot,
    round_id: &str,
) -> Result<&'a mut CouncilRound, CoreError> {
    match snapshot.council.as_mut() {
        Some(round) if round.id == round_id => Ok(round),
        Some(round) => Err(CoreError::InvalidTransition {
            from: format!("{:?}", round.status),
            event: "council_event".to_owned(),
            reason: format!("round '{round_id}' is not the active round '{}'", round.id),
        }),
        None => Err(CoreError::CorruptState(
            "no active council round".to_owned(),
        )),
    }
}

pub(crate) fn handle_council_judge(
    snapshot: &mut RunSnapshot,
    round_id: &str,
    judge: &MemberName,
    judge_family: &ModelFamily,
    findings: Vec<JudgeFindingInput>,
    coverage: Option<ReviewCoverage>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let round = active_round_mut(snapshot, round_id)?;
    let prev_status = round.status;
    let outcome = round.record_judge_submission(judge, judge_family, findings, coverage)?;
    apply_council_outcome(snapshot, prev_status, outcome)
}

pub(crate) fn handle_council_audit(
    snapshot: &mut RunSnapshot,
    round_id: &str,
    finding_id: u64,
    auditor: &MemberName,
    verdict: AuditVerdict,
    note: Option<String>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let mut disallowed: Vec<MemberName> = snapshot.specs.iter().map(|s| s.author.clone()).collect();
    disallowed.extend(snapshot.ticket_builders.values().cloned());
    let round = active_round_mut(snapshot, round_id)?;
    let prev_status = round.status;
    let outcome = round.record_audit_verdict(finding_id, auditor, &disallowed, verdict, note)?;
    apply_council_outcome(snapshot, prev_status, outcome)
}

pub(crate) fn apply_council_outcome(
    snapshot: &mut RunSnapshot,
    prev_status: CouncilStatus,
    outcome: CouncilOutcome,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let Some(round) = snapshot.council.as_ref() else {
        return Err(CoreError::CorruptState("missing CouncilRound".to_owned()));
    };
    let round_id = round.id.clone();
    match outcome {
        CouncilOutcome::WaitingForJudges => Ok(Vec::new()),
        CouncilOutcome::NeedsTraceAudit if prev_status == CouncilStatus::Auditing => Ok(Vec::new()),
        CouncilOutcome::NeedsTraceAudit => {
            let finding_ids = round
                .findings
                .iter()
                .filter(|f| f.severity.is_blocking() && f.audit_verdict.is_none())
                .map(|f| f.id)
                .collect();
            Ok(vec![SchedulerAction::StartTraceAudit {
                round_id,
                finding_ids,
            }])
        }
        CouncilOutcome::TriggerFixRound {
            confirmed_finding_ids,
        } => Ok(vec![SchedulerAction::StartCouncilFixRound {
            round_id,
            confirmed_finding_ids,
            head: None,
        }]),
        CouncilOutcome::Passed { .. } => try_complete_run(snapshot),
        CouncilOutcome::EscalateToOwner {
            surviving_finding_ids,
        } => open_pause_decision(
            snapshot,
            DecisionKind::CouncilEscalation,
            PauseReason::CouncilEscalated,
            Some("blind_council_passed".to_owned()),
            "Blind council escalated surviving P0/P1 findings",
            format!(
                "Surviving confirmed P0/P1 council findings: {surviving_finding_ids:?}\n\n\
                 Approving (`Waive Blind Council`) waives the `blind_council_passed` gate on \
                 this tree; rejecting (`Cancel Run`) cancels the run."
            ),
        ),
        CouncilOutcome::IncompleteCoverage { .. } => open_incomplete_coverage_card(snapshot),
    }
}

fn open_incomplete_coverage_card(
    snapshot: &mut RunSnapshot,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let Some(round) = snapshot.council.as_ref() else {
        return Err(CoreError::CorruptState("missing CouncilRound".to_owned()));
    };
    let summary = round.coverage_summary();
    let expected_count = round.expected_judges.len();
    let round_id = round.id.clone();
    let head_sha = round.head_sha.clone();
    let code_tree_oid = round.code_tree_oid.clone();
    let incomplete: Vec<(MemberName, ModelFamily)> = round
        .expected_judges
        .iter()
        .filter(|(j, _)| {
            round
                .judge_coverage
                .get(j)
                .is_none_or(|cov| !cov.is_complete())
        })
        .cloned()
        .collect();
    let mut reruns = Vec::with_capacity(incomplete.len());
    for (judge, family) in &incomplete {
        let recorded = snapshot
            .step_reruns
            .iter()
            .filter_map(|(step, act)| match act {
                SchedulerAction::StartBlindCouncil {
                    round_id: rid,
                    plan,
                    judges,
                    ..
                } if rid == &round_id && judges.iter().any(|(m, _)| m == judge) => {
                    let seq = step
                        .strip_prefix("turn-")
                        .and_then(|n| n.parse::<u64>().ok())
                        .unwrap_or(0);
                    Some((seq, step.clone(), plan.clone()))
                }
                _ => None,
            })
            .max_by_key(|(seq, _, _)| *seq);
        let (step, plan) = match recorded {
            Some((_, step, plan)) => (step, plan),
            None => (
                format!("council-judge-{judge}"),
                CouncilPlan::from_healthy_families(&snapshot.healthy_families)
                    .unwrap_or_else(|_| CouncilPlan::SingleFamilyBlind(family.clone())),
            ),
        };
        reruns.push(StepRerun {
            step,
            action: SchedulerAction::StartBlindCouncil {
                round_id: round_id.clone(),
                plan,
                judges: vec![(judge.clone(), family.clone())],
                head_sha: head_sha.clone(),
                code_tree_oid: code_tree_oid.clone(),
                followup: None,
            },
        });
    }
    let can_drop = !incomplete.is_empty() && expected_count > incomplete.len();
    let mut options = vec![
        "Re-run Judge".to_owned(),
        EnvironmentFaultChoice::OPTION_REASSIGN.to_owned(),
    ];
    if can_drop {
        options.push(EnvironmentFaultChoice::OPTION_PROCEED_WITHOUT_JUDGE.to_owned());
    }
    options.push("Waive Blind Council".to_owned());
    options.push(EnvironmentFaultChoice::OPTION_CANCEL.to_owned());
    let actions = open_pause_decision(
        snapshot,
        DecisionKind::CouncilEscalation,
        PauseReason::CouncilEscalated,
        Some("blind_council_passed".to_owned()),
        "Blind council incomplete: unreviewed hand-written files remain",
        format!(
            "The blind council did not cover every non-generated changed file; it cannot pass \
             without full coverage.\n\n{summary}\n\n\
             Choose `Re-run Judge` or `Reassign & Re-run` to re-run the incomplete judge(s) fresh \
             without waiving the council, `Waive Blind Council` to waive the `blind_council_passed` \
             gate on this tree, or reject (`Cancel Run`) to cancel the run."
        ),
    )?;
    if let Some(card) = snapshot.decisions.last_mut() {
        card.options = options;
        card.reruns = reruns;
    }
    Ok(actions)
}

pub(crate) fn handle_council_fix_merged(
    snapshot: &mut RunSnapshot,
    round_id: &str,
    run_root: RunRootState,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let round = active_round_mut(snapshot, round_id)?;
    if round.status != CouncilStatus::Fixing {
        return Err(CoreError::InvalidTransition {
            from: format!("{:?}", round.status),
            event: "CouncilFixMerged".to_owned(),
            reason: "council fixes are only accepted while Fixing".to_owned(),
        });
    }
    let head_sha = run_root.run_root_head.clone();
    let code_tree_oid = run_root.code_tree_oid.clone();
    apply_run_root_state(snapshot, run_root);
    snapshot.completed_council_fix_rounds += 1;
    snapshot.council = None;
    snapshot.set_stage(RunState::FinalVerification);
    Ok(vec![SchedulerAction::RunFinalChecks {
        head_sha,
        code_tree_oid,
        required_project_checks: snapshot.all_required_project_checks(),
        force_kind: None,
    }])
}

/// The council fix did not land. A speculative check that could not run is an environment
/// fault (approving lands the same fix commit again); any other bounce goes to
/// `@coordinator`.
pub(crate) fn handle_council_fix_bounced(
    snapshot: &mut RunSnapshot,
    round_id: &str,
    detail: String,
    head: Option<CommitSha>,
    check: Option<ProofRecord>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let round = active_round_mut(snapshot, round_id)?;
    if round.status != CouncilStatus::Fixing {
        return Err(CoreError::InvalidTransition {
            from: format!("{:?}", round.status),
            event: "CouncilFixBounced".to_owned(),
            reason: "council fixes are only accepted while Fixing".to_owned(),
        });
    }
    let confirmed = match round.evaluate() {
        CouncilOutcome::TriggerFixRound {
            confirmed_finding_ids,
        } => confirmed_finding_ids,
        _ => Vec::new(),
    };
    if let Some(proof) = check {
        let env = proof.status.fault() == Some(Fault::Environment);
        let (summary, output) = (proof.summary.clone(), proof.output.clone());
        let rerun = SchedulerAction::StartCouncilFixRound {
            round_id: round_id.to_owned(),
            confirmed_finding_ids: confirmed,
            head,
        };
        snapshot.proofs.push(proof);
        snapshot.record_latest_proof_rerun(rerun.clone());
        if env {
            return check_environment_fault(
                snapshot,
                "council_fix",
                &summary,
                output.as_deref(),
                rerun,
            );
        }
    }
    Ok(vec![SchedulerAction::WakeCoordinatorException(
        CoordinatorException::FinalCheckFailed {
            check_id: "council_fix".to_owned(),
            detail,
        },
    )])
}

/// Validates and prepares re-running a blind-council step (`StartBlindCouncil`,
/// `StartTraceAudit`, or `StartCouncilFixRound`).
pub(crate) fn prepare_council_rerun(
    snapshot: &mut RunSnapshot,
    step_id: &str,
    action: SchedulerAction,
    force_check: bool,
    actor: &str,
    inflight: &[SchedulerAction],
) -> Result<SchedulerAction, CoreError> {
    let stage = snapshot.stage();
    let refuse = |reason: String| CoreError::InvalidTransition {
        from: stage.as_str().to_owned(),
        event: "StepRerun".to_owned(),
        reason,
    };
    if stage != RunState::BlindCouncil {
        return Err(refuse(format!(
            "cannot re-run council step '{step_id}' while run is in '{}'",
            stage.as_str()
        )));
    }
    check_rerun_authority(snapshot, step_id, &action, actor)?;
    if let Some(reason) = inflight_conflict(step_id, &action, inflight) {
        return Err(refuse(reason));
    }
    let prepared = match action {
        action @ SchedulerAction::StartBlindCouncil { .. } => {
            prepare_judge_rerun(snapshot, step_id, action, force_check)?
        }
        SchedulerAction::StartTraceAudit {
            round_id,
            finding_ids,
        } => {
            let Some(round) = snapshot.council.as_mut().filter(|r| r.id == round_id) else {
                return Err(refuse(format!(
                    "council round '{round_id}' is no longer active"
                )));
            };
            let reset_ids = round.reset_audit(&finding_ids)?;
            SchedulerAction::StartTraceAudit {
                round_id,
                finding_ids: reset_ids,
            }
        }
        SchedulerAction::StartCouncilFixRound {
            round_id,
            confirmed_finding_ids,
            head,
        } => {
            let Some(round) = snapshot.council.as_ref().filter(|r| r.id == round_id) else {
                return Err(refuse(format!(
                    "council round '{round_id}' is no longer active"
                )));
            };
            if round.status != CouncilStatus::Fixing {
                return Err(refuse(format!(
                    "council round '{round_id}' is in {:?}, not Fixing",
                    round.status
                )));
            }
            SchedulerAction::StartCouncilFixRound {
                round_id,
                confirmed_finding_ids,
                head,
            }
        }
        other => {
            return Err(refuse(format!(
                "step '{step_id}' action {other:?} is not re-runnable"
            )));
        }
    };
    clear_superseded_held(&mut snapshot.held, &prepared);
    Ok(prepared)
}

fn prepare_judge_rerun(
    snapshot: &mut RunSnapshot,
    step_id: &str,
    action: SchedulerAction,
    force_check: bool,
) -> Result<SchedulerAction, CoreError> {
    let stage = snapshot.stage();
    let refuse = |reason: String| CoreError::InvalidTransition {
        from: stage.as_str().to_owned(),
        event: "StepRerun".to_owned(),
        reason,
    };
    let SchedulerAction::StartBlindCouncil {
        round_id,
        plan,
        judges,
        head_sha,
        code_tree_oid,
        followup,
    } = action
    else {
        return Err(refuse(format!(
            "step '{step_id}' is not a blind-council judge turn"
        )));
    };
    let Some(round) = snapshot.council.as_mut().filter(|r| r.id == round_id) else {
        return Err(refuse(format!(
            "council round '{round_id}' is no longer active"
        )));
    };
    if round.code_tree_oid != code_tree_oid {
        return Err(refuse(format!(
            "council round '{round_id}' tree has moved on"
        )));
    }
    if !matches!(
        round.status,
        CouncilStatus::Judging | CouncilStatus::Auditing
    ) {
        return Err(refuse(format!(
            "cannot re-run judge step '{step_id}' while council round '{round_id}' is in \
             {:?}; wait for the current phase to finish",
            round.status
        )));
    }
    for (judge, _) in &judges {
        if !round.expected_judges.iter().any(|(m, _)| m == judge) {
            let dropped = round.dropped_judges.iter().any(|d| &d.member == judge);
            let reason = if dropped {
                format!("judge '{judge}' was removed from council round '{round_id}'")
            } else {
                format!("member '{judge}' is not an expected judge for round '{round_id}'")
            };
            return Err(refuse(reason));
        }
    }
    let any_submitted = judges
        .iter()
        .any(|(j, _)| round.submitted_judges.contains(j));
    let mut refreshed = Vec::with_capacity(judges.len());
    for (judge, _) in judges {
        let family = round.reset_judge(&judge)?;
        refreshed.push((judge, family));
    }
    Ok(SchedulerAction::StartBlindCouncil {
        round_id,
        plan,
        judges: refreshed,
        head_sha,
        code_tree_oid,
        followup: if force_check || any_submitted {
            None
        } else {
            followup
        },
    })
}
