use crate::council::{
    AuditVerdict, CouncilOutcome, CouncilPlan, CouncilRound, CouncilStatus, JudgeFindingInput,
};
use crate::error::CoreError;
use crate::gates::DecisionKind;
use crate::ids::MemberName;
use crate::ports::RunRootState;
use crate::scheduler_final::{apply_run_root_state, open_pause_decision, try_complete_run};
use crate::scheduler_types::{PauseReason, RunSnapshot, RunState, SchedulerAction};
use crate::types::ModelFamily;

const DEFAULT_MAX_COUNCIL_FIX_ROUNDS: u32 = 1;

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
    let families = match &plan {
        CouncilPlan::TwoJudgeCrossFamily(a, b) => vec![a.clone(), b.clone()],
        CouncilPlan::SingleFamilyBlind(a) => vec![a.clone()],
    };
    let mut judges = Vec::with_capacity(families.len());
    for (idx, family) in (1..).zip(families) {
        judges.push((MemberName::parse(&format!("judge-{seq}-{idx}"))?, family));
    }
    let round_id = format!("council-{seq}");
    let round = CouncilRound::new(
        round_id.clone(),
        head.clone(),
        tree.clone(),
        snapshot.completed_council_fix_rounds,
        DEFAULT_MAX_COUNCIL_FIX_ROUNDS,
        judges.clone(),
        plan.is_degraded_single_family(),
    )?;
    snapshot.next_council_seq += 1;
    snapshot.council = Some(round);
    snapshot.state = RunState::BlindCouncil;
    Ok(vec![SchedulerAction::StartBlindCouncil {
        round_id,
        plan,
        judges,
        head_sha: head,
        code_tree_oid: tree,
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
) -> Result<Vec<SchedulerAction>, CoreError> {
    let round = active_round_mut(snapshot, round_id)?;
    let prev_status = round.status;
    let outcome = round.record_judge_submission(judge, judge_family, findings)?;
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

fn apply_council_outcome(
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
            format!("Surviving confirmed P0/P1 council findings: {surviving_finding_ids:?}"),
        ),
    }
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
    snapshot.state = RunState::FinalVerification;
    Ok(vec![SchedulerAction::RunFinalChecks {
        head_sha,
        code_tree_oid,
        required_project_checks: snapshot.all_required_project_checks(),
    }])
}
