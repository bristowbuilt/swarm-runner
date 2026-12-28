mod inherited;

use crate::controls::DecisionChoice;
use crate::council::{
    AuditVerdict, CouncilFinding, CouncilOutcome, CouncilPlan, CouncilRound,
    CouncilScopeDisposition, CouncilStatus, JudgeFindingInput, RejectedRepair, RepairFailure,
    ReviewCoverage, UnresolvedDefectRef, confirmed_blocking_blind_summary,
};
use crate::council_repair::{failure_recorded, handle_repair_rejected};
use crate::error::CoreError;
use crate::gates::DecisionKind;
use crate::gates::ProofRecord;
use crate::ids::{CommitSha, MemberName, RunId};
use crate::ports::{Fault, RunRootState};
use crate::scheduler_controls::prepare_many_reruns;
use crate::scheduler_council_cards::{
    Escalation, bounce_without_environment_fault, confirmed_findings_note,
    incomplete_judge_drop_warning, open_single_family_card, open_surviving_findings_card,
};
use crate::scheduler_final::{apply_run_root_state, try_complete_run};
use crate::scheduler_messages::{SchedulerAction, StepRerun};
use crate::scheduler_pause::{check_environment_fault, open_pause_decision};
use crate::scheduler_types::{PauseReason, RunSnapshot, RunState};
use crate::types::{MAX_COUNCIL_FIX_ROUNDS_LIMIT, ModelFamily, RoleId, VerifierLens};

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
    if round.fix_round >= 1
        && let Some(prev) = snapshot.prev_council_head.as_ref()
        && prev != &head
    {
        round.scope_base_sha = Some(prev.clone());
    }
    // Apply any pre-council member or verifier-role model reassignments so expected_judges
    // and the dispatched StartBlindCouncil action agree with the router.
    let planned_members: Vec<MemberName> = round
        .expected_judges
        .iter()
        .map(|(m, _)| m.clone())
        .collect();
    for member in &planned_members {
        if let Some(reassignment) = snapshot.active_model_reassignment(
            member,
            RoleId::Verifier,
            Some(VerifierLens::BlindJudge),
        ) {
            round.set_judge_family(member, reassignment.family.clone())?;
        }
    }
    round.sync_degraded_single_family();
    // Their judges sat in an earlier round; only this round's trace audit settles them.
    round.findings = std::mem::take(&mut snapshot.carried_findings);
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
        Some(round) => Err(CoreError::invalid_transition(
            format!("{:?}", round.status),
            "council_event",
            format!("round '{round_id}' is not the active round '{}'", round.id),
        )),
        None => Err(CoreError::CorruptState(
            "no active council round".to_owned(),
        )),
    }
}

pub(crate) fn record_scope(
    snapshot: &mut RunSnapshot,
    round_id: &str,
    disposition: CouncilScopeDisposition,
    scope_base_sha: Option<CommitSha>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let round = active_round_mut(snapshot, round_id)?;
    let invalid = |reason| {
        CoreError::invalid_transition(
            format!("{:?}", round.status),
            "CouncilScopeRecorded",
            reason,
        )
    };
    let base = if disposition == CouncilScopeDisposition::Scoped {
        Some(
            scope_base_sha
                .or_else(|| round.scope_base_sha.clone())
                .ok_or_else(|| invalid("scoped review requires a base SHA"))?,
        )
    } else {
        None
    };
    if let Some(saved) = round.scope_disposition {
        if saved != disposition || round.scope_base_sha != base {
            return Err(invalid("council scope already recorded"));
        }
    } else {
        round.scope_base_sha = base;
        round.scope_disposition = Some(disposition);
    }
    Ok(Vec::new())
}

pub(crate) fn handle_council_judge_rotated(
    snapshot: &mut RunSnapshot,
    round_id: &str,
    judge: &MemberName,
    from: &ModelFamily,
    to: ModelFamily,
) -> Result<Vec<SchedulerAction>, CoreError> {
    active_round_mut(snapshot, round_id)?.rotate_judge_family(judge, from, to)?;
    crate::scheduler_rerun_guard::visit_recorded_actions(snapshot, |stored| {
        if let SchedulerAction::StartBlindCouncil {
            round_id: id,
            judges,
            followup,
            ..
        } = stored
            && id == round_id
            && judges.iter().any(|(name, _)| name == judge)
        {
            *followup = None;
        }
    });
    Ok(Vec::new())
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
    let outcome = inherited::queue(snapshot, outcome)?;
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

fn is_same_defect(defect: &UnresolvedDefectRef, finding: &CouncilFinding) -> bool {
    defect.severity == finding.severity
        && defect.file_path == finding.file_path
        && defect.summary == finding.summary
}

/// Lists every confirmed P0/P1 of `round` once. One already listed keeps its origin and is now
/// known on this round's tree.
pub(crate) fn add_confirmed(
    round: &CouncilRound,
    run_id: &RunId,
    defects: &mut Vec<UnresolvedDefectRef>,
) {
    for f in round.confirmed_blocking() {
        let tree = Some(round.code_tree_oid.clone());
        let mut listed = false;
        for known in defects.iter_mut().filter(|d| is_same_defect(d, f)) {
            let this_round = known.origin_run_id == *run_id && known.round_id == round.id;
            if !this_round || known.finding_id == f.id {
                known.code_tree_oid.clone_from(&tree);
                listed = true;
            }
        }
        if !listed {
            defects.push(UnresolvedDefectRef {
                origin_run_id: run_id.clone(),
                round_id: round.id.clone(),
                finding_id: f.id,
                severity: f.severity,
                file_path: f.file_path.clone(),
                summary: f.summary.clone(),
                code_tree_oid: tree,
            });
        }
    }
}

/// A duplicate points to another report. By itself it can never overturn
/// the only confirmed blocker, even if both summaries are identical.
fn review_clears(round: &CouncilRound, defect: &UnresolvedDefectRef, clean: bool) -> bool {
    let mut reports = round
        .findings
        .iter()
        .filter(|f| is_same_defect(defect, f))
        .peekable();
    if reports.peek().is_none() {
        return clean && defect.code_tree_oid.as_ref() != Some(&round.code_tree_oid);
    }
    let mut dismissed = false;
    for finding in reports {
        match finding.audit_verdict {
            Some(AuditVerdict::FalsePositive) => dismissed = true,
            Some(AuditVerdict::Duplicate) => {}
            Some(AuditVerdict::Confirmed | AuditVerdict::OutOfScope) | None => return false,
        }
    }
    dismissed
}

fn independently_reviewed(round: &CouncilRound, file: &str) -> bool {
    round.scope_disposition != Some(CouncilScopeDisposition::Scoped)
        && !round.expected_judges.is_empty()
        && round.expected_judges.iter().all(|(id, _)| {
            round
                .judge_coverage
                .get(id)
                .is_some_and(|c| c.reviewed_files.iter().any(|reviewed| reviewed == file))
        })
}

/// Require a passed review of different code or an explicit re-audit. A
/// replacement additionally needs full independent coverage of the old file,
/// or a reasoned, independent dismissal outside the full replacement diff.
fn record_defects(round: &CouncilRound, run_id: &RunId, defects: &mut Vec<UnresolvedDefectRef>) {
    add_confirmed(round, run_id, defects);
    let clean = round.status == CouncilStatus::Passed
        && !round.is_reduced()
        && !round.degraded_single_family
        && round.confirmed_blocking().next().is_none();
    defects.retain(|d| {
        if d.origin_run_id != *run_id
            && (!clean
                || (!independently_reviewed(round, &d.file_path) && !inherited::retired(round, d)))
        {
            return true;
        }
        !review_clears(round, d, clean)
    });
}

/// `findings` as the next round receives them: open again until its auditor rules on them.
fn unaudited<'a>(findings: impl Iterator<Item = &'a CouncilFinding>) -> Vec<CouncilFinding> {
    findings
        .cloned()
        .map(|f| CouncilFinding {
            auditor: None,
            audit_verdict: None,
            audit_note: None,
            ..f
        })
        .collect()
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
    if !matches!(
        outcome,
        CouncilOutcome::WaitingForJudges | CouncilOutcome::NeedsTraceAudit
    ) {
        record_defects(round, &snapshot.run_id, &mut snapshot.unresolved_defects);
    }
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
        } => Ok(start_fix(round_id, confirmed_finding_ids)),
        CouncilOutcome::Passed {
            degraded_single_family: true,
            ..
        } => open_single_family_card(snapshot),
        CouncilOutcome::Passed { .. } => try_complete_run(snapshot),
        CouncilOutcome::EscalateToOwner {
            surviving_finding_ids,
        } => open_surviving_findings_card(snapshot, &surviving_finding_ids, Escalation::Exhausted),
        CouncilOutcome::IncompleteCoverage { .. } => open_incomplete_coverage_card(snapshot),
    }
}

fn start_fix(round_id: String, confirmed_finding_ids: Vec<u64>) -> Vec<SchedulerAction> {
    vec![SchedulerAction::StartCouncilFixRound {
        round_id,
        confirmed_finding_ids,
        head: None,
        bounce_feedback: None,
    }]
}

/// Owner approval bypasses the oscillation check for this attempt only.
pub(crate) fn grant_council_fix_round(
    snapshot: &mut RunSnapshot,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let Some(round) = snapshot.council.as_mut() else {
        return Err(CoreError::invalid_transition(
            snapshot.stage().as_str(),
            "DecisionResolved",
            "no active blind council round to grant a fix round for",
        ));
    };
    let (
        CouncilStatus::Escalated,
        CouncilOutcome::EscalateToOwner {
            surviving_finding_ids,
        }
        // Escalated with rounds left: the repair only repeated its failure.
        | CouncilOutcome::TriggerFixRound {
            confirmed_finding_ids: surviving_finding_ids,
        },
    ) = (round.status, round.evaluate())
    else {
        return Err(CoreError::invalid_transition(
            format!("{:?}", round.status),
            "DecisionResolved",
            "granting one more fix round applies only to a blind council escalated with \
                     surviving confirmed findings",
        ));
    };
    if round.fix_round >= MAX_COUNCIL_FIX_ROUNDS_LIMIT {
        return Err(CoreError::invalid_transition(
            format!("{:?}", round.status),
            "DecisionResolved",
            format!(
                "council fix-round limit has already reached the maximum of \
                 {MAX_COUNCIL_FIX_ROUNDS_LIMIT}; choose 'Re-run Judges', 'Waive Blind Council', \
                 or reject to cancel"
            ),
        ));
    }
    if round.fix_round >= round.max_fix_rounds {
        round.max_fix_rounds = round.fix_round + 1;
        snapshot.budget.max_council_fix_rounds = Some(round.max_fix_rounds);
    }
    round.status = CouncilStatus::Fixing;
    Ok(start_fix(round.id.clone(), surviving_finding_ids))
}

/// Re-runs either the incomplete judge(s) listed on an incomplete-coverage escalation card, or
/// starts a fresh blind council round when the owner chooses `Re-run Judges` on a
/// surviving-findings escalation card (keeping the escalated round's history intact). The
/// judges start blind; the confirmed findings go to the new round's trace audit, so only an
/// independent second look can clear them on unchanged code.
pub(crate) fn rerun_escalated_council(
    snapshot: &mut RunSnapshot,
    reruns: &[StepRerun],
) -> Result<Vec<SchedulerAction>, CoreError> {
    if !reruns.is_empty() {
        return prepare_many_reruns(snapshot, reruns, true);
    }
    // evaluate preserves early escalations even when automatic fix attempts remain.
    let can_rejudge = snapshot.council.as_ref().is_some_and(|round| {
        round.status == CouncilStatus::Escalated
            && matches!(
                round.evaluate(),
                CouncilOutcome::EscalateToOwner { .. }
                    | CouncilOutcome::TriggerFixRound { .. }
                    | CouncilOutcome::Passed { .. }
            )
    });
    if !can_rejudge {
        return Err(CoreError::invalid_transition(
            snapshot.stage().as_str(),
            "DecisionResolved",
            "no escalated blind council round available to re-run judges",
        ));
    }
    if let Some(round) = &snapshot.council {
        snapshot.carried_findings = unaudited(round.confirmed_blocking());
    }
    start_blind_council(snapshot)
}

fn open_incomplete_coverage_card(
    snapshot: &mut RunSnapshot,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let Some(round) = snapshot.council.as_ref() else {
        return Err(CoreError::CorruptState("missing CouncilRound".to_owned()));
    };
    let summary = round.coverage_summary() + &confirmed_findings_note(round);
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
        DecisionChoice::OPTION_REASSIGN.to_owned(),
    ];
    if can_drop {
        options.push(DecisionChoice::OPTION_PROCEED_WITHOUT_JUDGE.to_owned());
    }
    options.push("Waive Blind Council".to_owned());
    options.push(DecisionChoice::OPTION_CANCEL.to_owned());
    let drop_warning = incomplete_judge_drop_warning(can_drop);
    let actions = open_pause_decision(
        snapshot,
        DecisionKind::CouncilEscalation,
        PauseReason::CouncilEscalated,
        Some("blind_council_passed".to_owned()),
        "Blind council incomplete: unreviewed hand-written files remain",
        format!(
            "The blind council did not cover every non-generated changed file; it cannot pass \
             without full coverage.\n\n{summary}{drop_warning}\n\n\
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
    repaired: &[u64],
) -> Result<Vec<SchedulerAction>, CoreError> {
    let round = active_round_mut(snapshot, round_id)?;
    if round.status != CouncilStatus::Fixing {
        return Err(CoreError::invalid_transition(
            format!("{:?}", round.status),
            "CouncilFixMerged",
            "council fixes are only accepted while Fixing",
        ));
    }
    let prev_head = round.head_sha.clone();
    let fix_rounds_used = round.fix_round + 1;
    let prev_findings = confirmed_blocking_blind_summary(round);
    let carried = if repaired.is_empty() {
        Vec::new()
    } else {
        unaudited(
            round
                .confirmed_blocking()
                .filter(|f| !repaired.contains(&f.id)),
        )
    };
    let head_sha = run_root.run_root_head.clone();
    let code_tree_oid = run_root.code_tree_oid.clone();
    apply_run_root_state(snapshot, run_root);
    snapshot.prev_council_head = Some(prev_head);
    snapshot.prev_council_findings = prev_findings;
    snapshot.carried_findings = carried;
    snapshot.completed_council_fix_rounds = fix_rounds_used;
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
/// fault (approving lands the same fix commit again, and no fix round is spent); any other
/// bounce retries with feedback while fix rounds remain, then ships leftover P1s or escalates
/// to the owner. The engine saves each rejected repair first (`CouncilRepairRejected`); one it
/// did not save is saved here.
pub(crate) fn handle_council_fix_bounced(
    snapshot: &mut RunSnapshot,
    round_id: &str,
    detail: String,
    head: Option<CommitSha>,
    check: Option<ProofRecord>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let round = active_round_mut(snapshot, round_id)?;
    if round.status != CouncilStatus::Fixing {
        return Err(CoreError::invalid_transition(
            format!("{:?}", round.status),
            "CouncilFixBounced",
            "council fixes are only accepted while Fixing",
        ));
    }
    let confirmed = match round.evaluate() {
        CouncilOutcome::TriggerFixRound {
            confirmed_finding_ids,
        }
        | CouncilOutcome::EscalateToOwner {
            surviving_finding_ids: confirmed_finding_ids,
        } => confirmed_finding_ids,
        _ => Vec::new(),
    };
    let already_failed = failure_recorded(snapshot);
    let rejected = |failure, head| RejectedRepair {
        finding_ids: confirmed.clone(),
        failure,
        reason: detail.clone(),
        head,
        recovery_ref: None,
    };
    let mut failure = RepairFailure::Validation;
    if let Some(proof) = check {
        let env_fault = proof.status.fault() == Some(Fault::Environment);
        let (summary, output) = (proof.summary.clone(), proof.output.clone());
        if !proof.passed {
            failure = RepairFailure::Defect;
        }
        snapshot.proofs.push(proof);
        if env_fault {
            let unchecked = |s: &RunSnapshot| {
                s.interrupted_repair(round_id)
                    .filter(|a| a.head == head)
                    .map(|a| a.finding_ids.clone())
            };
            if unchecked(snapshot).is_none() {
                let infra = rejected(RepairFailure::Infrastructure, head.clone());
                handle_repair_rejected(snapshot, round_id, infra)?;
            }
            // Landing the same commit again repairs only what that commit addressed.
            let finding_ids = unchecked(snapshot).unwrap_or_else(|| confirmed.clone());
            let rerun = SchedulerAction::StartCouncilFixRound {
                round_id: round_id.to_owned(),
                confirmed_finding_ids: finding_ids,
                head,
                bounce_feedback: None,
            };
            snapshot.record_latest_proof_rerun(rerun.clone());
            return check_environment_fault(
                snapshot,
                "council_fix",
                &summary,
                output.as_deref(),
                rerun,
            );
        }
    }
    if !already_failed {
        handle_repair_rejected(snapshot, round_id, rejected(failure, head))?;
    }
    bounce_without_environment_fault(snapshot, &confirmed, detail)
}
