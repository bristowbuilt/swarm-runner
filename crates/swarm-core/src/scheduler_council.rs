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
use crate::scheduler_controls::prepare_many_reruns;
use crate::scheduler_final::{apply_run_root_state, try_complete_run};
use crate::scheduler_messages::{SchedulerAction, StepRerun};
use crate::scheduler_pause::{check_environment_fault, open_pause_decision};
use crate::scheduler_types::{CoordinatorException, PauseReason, RunSnapshot, RunState};
use crate::types::{MAX_COUNCIL_FIX_ROUNDS_LIMIT, ModelFamily, RoleId};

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
        } => open_surviving_findings_card(snapshot, &surviving_finding_ids),
        CouncilOutcome::IncompleteCoverage { .. } => open_incomplete_coverage_card(snapshot),
    }
}

fn open_surviving_findings_card(
    snapshot: &mut RunSnapshot,
    surviving_finding_ids: &[u64],
) -> Result<Vec<SchedulerAction>, CoreError> {
    let can_grant_fix = snapshot
        .council
        .as_ref()
        .is_some_and(|r| r.fix_round.max(r.max_fix_rounds) < MAX_COUNCIL_FIX_ROUNDS_LIMIT);
    let body = if can_grant_fix {
        format!(
            "Surviving confirmed P0/P1 council findings: {surviving_finding_ids:?}\n\n\
             Choose `Grant One More Fix Round` to raise the council fix-round limit by 1 \
             (up to the owner cap of {MAX_COUNCIL_FIX_ROUNDS_LIMIT}) and run another fix round, \
             `Re-run Judges` to run a fresh blind council on this tree, `Waive Blind Council` to \
             waive the `blind_council_passed` gate on this tree, or reject (`Cancel Run`) to \
             cancel the run."
        )
    } else {
        format!(
            "Surviving confirmed P0/P1 council findings: {surviving_finding_ids:?}\n\n\
             The council fix-round limit has reached the maximum of \
             {MAX_COUNCIL_FIX_ROUNDS_LIMIT}. Choose `Re-run Judges` to run a fresh blind council \
             on this tree, `Waive Blind Council` to waive the `blind_council_passed` gate on this \
             tree, or reject (`Cancel Run`) to cancel the run."
        )
    };
    let actions = open_pause_decision(
        snapshot,
        DecisionKind::CouncilEscalation,
        PauseReason::CouncilEscalated,
        Some("blind_council_passed".to_owned()),
        "Blind council escalated surviving P0/P1 findings",
        body,
    )?;
    if let Some(card) = snapshot.decisions.last_mut() {
        let mut options = Vec::new();
        if can_grant_fix {
            options.push("Grant One More Fix Round".to_owned());
        }
        options.push("Re-run Judges".to_owned());
        options.push("Waive Blind Council".to_owned());
        options.push(EnvironmentFaultChoice::OPTION_CANCEL.to_owned());
        card.options = options;
    }
    Ok(actions)
}

/// Grants one additional council fix round on an escalated surviving-findings round (raising
/// `max_council_fix_rounds` for this run within `MAX_COUNCIL_FIX_ROUNDS_LIMIT` and triggering
/// the existing `StartCouncilFixRound` flow).
pub(crate) fn grant_council_fix_round(
    snapshot: &mut RunSnapshot,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let Some(round) = snapshot.council.as_mut() else {
        return Err(CoreError::InvalidTransition {
            from: snapshot.stage().as_str().to_owned(),
            event: "DecisionResolved".to_owned(),
            reason: "no active blind council round to grant a fix round for".to_owned(),
        });
    };
    if round.status != CouncilStatus::Escalated
        || !matches!(round.evaluate(), CouncilOutcome::EscalateToOwner { .. })
    {
        return Err(CoreError::InvalidTransition {
            from: format!("{:?}", round.status),
            event: "DecisionResolved".to_owned(),
            reason: "granting one more fix round applies only to a blind council escalated with \
                     surviving confirmed findings"
                .to_owned(),
        });
    }
    let prev_status = round.status;
    let next_max = round
        .fix_round
        .saturating_add(1)
        .max(round.max_fix_rounds.saturating_add(1));
    if next_max > MAX_COUNCIL_FIX_ROUNDS_LIMIT {
        return Err(CoreError::InvalidTransition {
            from: format!("{:?}", round.status),
            event: "DecisionResolved".to_owned(),
            reason: format!(
                "council fix-round limit has already reached the maximum of \
                 {MAX_COUNCIL_FIX_ROUNDS_LIMIT}; choose 'Re-run Judges', 'Waive Blind Council', \
                 or reject to cancel"
            ),
        });
    }
    round.max_fix_rounds = next_max;
    snapshot.budget.max_council_fix_rounds = Some(next_max);
    let outcome = round.evaluate();
    round.sync_status(&outcome);
    apply_council_outcome(snapshot, prev_status, outcome)
}

/// Re-runs either the incomplete judge(s) listed on an incomplete-coverage escalation card, or
/// starts a fresh blind council round when the owner chooses `Re-run Judges` on a
/// surviving-findings escalation card (keeping the escalated round's history intact).
pub(crate) fn rerun_escalated_council(
    snapshot: &mut RunSnapshot,
    reruns: &[StepRerun],
) -> Result<Vec<SchedulerAction>, CoreError> {
    if !reruns.is_empty() {
        return prepare_many_reruns(snapshot, reruns, true);
    }
    let is_surviving_escalation = snapshot.council.as_ref().is_some_and(|round| {
        round.status == CouncilStatus::Escalated
            && matches!(round.evaluate(), CouncilOutcome::EscalateToOwner { .. })
    });
    if !is_surviving_escalation {
        return Err(CoreError::InvalidTransition {
            from: snapshot.stage().as_str().to_owned(),
            event: "DecisionResolved".to_owned(),
            reason: "no escalated blind council round available to re-run judges".to_owned(),
        });
    }
    start_blind_council(snapshot)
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
        reruns.push(StepRerun::new(
            step,
            SchedulerAction::StartBlindCouncil {
                round_id: round_id.clone(),
                plan,
                judges: vec![(judge.clone(), family.clone())],
                head_sha: head_sha.clone(),
                code_tree_oid: code_tree_oid.clone(),
                followup: None,
            },
        ));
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
