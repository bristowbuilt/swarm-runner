use crate::council::{AuditVerdict, CouncilOutcome, CouncilPlan, CouncilRound, FindingSeverity};
use crate::error::CoreError;
use crate::gates::{
    DecisionCard, DecisionKind, DecisionStatus, ProofKind, ProofRecord, evaluate_completion_gate,
};
use crate::ids::{CommitSha, DecisionCardId, MemberName, TicketId, TreeOid};
use crate::scheduler_tickets::find_ticket_mut;
use crate::scheduler_types::{
    CoordinatorException, PauseReason, RunSnapshot, RunState, SchedulerAction,
};
use crate::ticket::TicketState;
use crate::types::{BudgetStatus, ModelFamily, UsageMetrics};

const DEFAULT_MAX_COUNCIL_FIX_ROUNDS: u32 = 1;

pub(crate) struct FinalCheckPayload {
    pub kind: ProofKind,
    pub commit_sha: CommitSha,
    pub code_tree_oid: TreeOid,
    pub actor: MemberName,
    pub passed: bool,
    pub summary: String,
    pub timestamp_utc: String,
}

pub(crate) fn handle_final_check_completed(
    snapshot: &mut RunSnapshot,
    payload: FinalCheckPayload,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let check_id = match &payload.kind {
        ProofKind::FullCheck => "full_check".to_owned(),
        ProofKind::SpecTests => "spec_tests".to_owned(),
        ProofKind::ProjectCheck(id) => id.clone(),
        ProofKind::FastCheck | ProofKind::DiffSignoff => {
            return Err(CoreError::InvalidTransition {
                from: snapshot.state.as_str().to_owned(),
                event: "FinalCheckCompleted".to_owned(),
                reason: "only final checks are valid during FinalVerification".to_owned(),
            });
        }
    };
    snapshot.proofs.push(ProofRecord {
        ticket_id: None,
        kind: payload.kind,
        commit_sha: payload.commit_sha,
        code_tree_oid: payload.code_tree_oid,
        actor: payload.actor,
        passed: payload.passed,
        summary: payload.summary.clone(),
        created_at_utc: payload.timestamp_utc,
    });
    if !payload.passed {
        snapshot.state = RunState::Running;
        return Ok(vec![SchedulerAction::WakeCoordinatorException(
            CoordinatorException::FinalCheckFailed {
                check_id,
                detail: payload.summary,
            },
        )]);
    }
    if !final_checks_satisfied(snapshot) {
        return Ok(Vec::new());
    }
    if snapshot.rigour.requires_blind_council() {
        return start_blind_council(snapshot);
    }
    try_complete_run(snapshot)
}

fn final_checks_satisfied(snapshot: &RunSnapshot) -> bool {
    let Some(tree) = snapshot.code_tree_oid.as_ref() else {
        return false;
    };
    let Some(head) = snapshot.run_root_head.as_ref() else {
        return false;
    };
    let full_ok = snapshot
        .proofs
        .iter()
        .any(|p| p.passed && p.kind == ProofKind::FullCheck && p.code_tree_oid == *tree);
    let specs_ok = !snapshot.rigour.requires_spec()
        || snapshot
            .proofs
            .iter()
            .any(|p| p.passed && p.kind == ProofKind::SpecTests && p.code_tree_oid == *tree);
    let projects_ok = snapshot
        .all_required_project_checks()
        .into_iter()
        .all(|req| {
            snapshot.proofs.iter().any(|p| {
                p.passed
                    && p.commit_sha == *head
                    && matches!(&p.kind, ProofKind::ProjectCheck(id) if *id == req)
            })
        });
    full_ok && specs_ok && projects_ok
}

fn start_blind_council(snapshot: &mut RunSnapshot) -> Result<Vec<SchedulerAction>, CoreError> {
    let (Some(head), Some(tree)) = (
        snapshot.run_root_head.clone(),
        snapshot.code_tree_oid.clone(),
    ) else {
        return Err(CoreError::InvalidTransition {
            from: snapshot.state.as_str().to_owned(),
            event: "StartBlindCouncil".to_owned(),
            reason: "run_root_head and code_tree_oid must exist".to_owned(),
        });
    };
    let plan = CouncilPlan::from_healthy_families(&snapshot.healthy_families)?;
    let seq = snapshot.next_council_seq;
    snapshot.next_council_seq += 1;
    let round_id = format!("council-{seq}");
    let judges = if plan.is_degraded_single_family() {
        vec![MemberName::parse("judge-1")?]
    } else {
        vec![MemberName::parse("judge-1")?, MemberName::parse("judge-2")?]
    };
    let fix_round = snapshot.council.as_ref().map_or(0, |c| c.fix_round);
    let round = CouncilRound::new(
        round_id.clone(),
        head.clone(),
        tree.clone(),
        fix_round,
        DEFAULT_MAX_COUNCIL_FIX_ROUNDS,
        judges,
        plan.is_degraded_single_family(),
    )?;
    snapshot.council = Some(round);
    snapshot.state = RunState::BlindCouncil;
    Ok(vec![SchedulerAction::StartBlindCouncil {
        round_id,
        plan,
        head_sha: head,
        code_tree_oid: tree,
    }])
}

pub(crate) fn handle_council_judge(
    snapshot: &mut RunSnapshot,
    judge: &MemberName,
    judge_family: &ModelFamily,
    findings: Vec<(FindingSeverity, String, String)>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let outcome = {
        let round = snapshot
            .council
            .as_mut()
            .ok_or_else(|| CoreError::CorruptState("missing active CouncilRound".to_owned()))?;
        round.record_judge_submission(judge, judge_family, findings)?
    };
    apply_council_outcome(snapshot, outcome)
}

pub(crate) fn handle_council_audit(
    snapshot: &mut RunSnapshot,
    finding_id: u64,
    auditor: &MemberName,
    verdict: AuditVerdict,
    note: Option<String>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let outcome = {
        let round = snapshot
            .council
            .as_mut()
            .ok_or_else(|| CoreError::CorruptState("missing active CouncilRound".to_owned()))?;
        round.record_audit_verdict(finding_id, auditor, verdict, note)?
    };
    apply_council_outcome(snapshot, outcome)
}

fn apply_council_outcome(
    snapshot: &mut RunSnapshot,
    outcome: CouncilOutcome,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let round = snapshot
        .council
        .as_ref()
        .ok_or_else(|| CoreError::CorruptState("missing CouncilRound".to_owned()))?;
    let round_id = round.id.clone();

    match outcome {
        CouncilOutcome::WaitingForJudges => Ok(Vec::new()),
        CouncilOutcome::NeedsTraceAudit => {
            let ids: Vec<u64> = round
                .findings
                .iter()
                .filter(|f| f.severity.is_blocking() && f.audit_verdict.is_none())
                .map(|f| f.id)
                .collect();
            Ok(vec![SchedulerAction::StartTraceAudit {
                round_id,
                finding_ids: ids,
            }])
        }
        CouncilOutcome::TriggerFixRound {
            confirmed_finding_ids,
        } => {
            if let Some(r) = snapshot.council.as_mut() {
                r.fix_round += 1;
            }
            Ok(vec![SchedulerAction::StartCouncilFixRound {
                round_id,
                confirmed_finding_ids,
            }])
        }
        CouncilOutcome::Passed { .. } => try_complete_run(snapshot),
        CouncilOutcome::EscalateToOwner {
            surviving_finding_ids,
        } => {
            let body =
                format!("Surviving confirmed P0/P1 council findings: {surviving_finding_ids:?}");
            open_pause_decision(
                snapshot,
                DecisionKind::CouncilEscalation,
                PauseReason::CouncilEscalated,
                None,
                "Blind council escalated surviving P0/P1 findings",
                body,
            )
        }
    }
}

pub(crate) fn handle_council_fix_merged(
    snapshot: &mut RunSnapshot,
    new_run_root_head: CommitSha,
    new_code_tree_oid: TreeOid,
) -> Vec<SchedulerAction> {
    snapshot.run_root_head = Some(new_run_root_head.clone());
    snapshot.code_tree_oid = Some(new_code_tree_oid.clone());
    snapshot.state = RunState::FinalVerification;
    vec![SchedulerAction::RunFinalChecks {
        head_sha: new_run_root_head,
        code_tree_oid: new_code_tree_oid,
        required_project_checks: snapshot.all_required_project_checks(),
    }]
}

fn try_complete_run(snapshot: &mut RunSnapshot) -> Result<Vec<SchedulerAction>, CoreError> {
    let gate = evaluate_completion_gate(&snapshot.gate_input());
    if gate.passed {
        snapshot.state = RunState::Completed;
        snapshot.pause_reason = None;
        return Ok(vec![SchedulerAction::CompleteRun]);
    }
    let first = &gate.blockers[0];
    open_pause_decision(
        snapshot,
        DecisionKind::GateOverride,
        PauseReason::GateOverridePending,
        Some(first.code.clone()),
        format!("Gate blocked completion: {}", first.title),
        first.detail.clone(),
    )
}

fn open_pause_decision(
    snapshot: &mut RunSnapshot,
    kind: DecisionKind,
    pause_reason: PauseReason,
    gate_id: Option<String>,
    title: impl Into<String>,
    body: impl Into<String>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let card_id = snapshot.alloc_decision_id()?;
    snapshot.decisions.push(DecisionCard {
        id: card_id.clone(),
        run_id: snapshot.run_id.clone(),
        kind,
        gate_id,
        title: title.into(),
        body: body.into(),
        options: vec!["Approve & Resume".to_owned(), "Cancel Run".to_owned()],
        status: DecisionStatus::Pending,
        resolution_choice: None,
        resolution_note: None,
    });
    snapshot.state = RunState::Paused;
    snapshot.pause_reason = Some(pause_reason);
    Ok(vec![
        SchedulerAction::OpenDecisionCard { card_id },
        SchedulerAction::PauseRun {
            reason: pause_reason,
        },
    ])
}

pub(crate) fn handle_turn_usage(
    snapshot: &mut RunSnapshot,
    member: &MemberName,
    usage: &UsageMetrics,
    member_turns: u32,
) -> Result<Vec<SchedulerAction>, CoreError> {
    snapshot.usage.accumulate(usage);
    if snapshot.state == RunState::Paused {
        return Ok(Vec::new());
    }
    let spent = snapshot.usage.cost_usd.unwrap_or(0.0);
    match snapshot.budget.check(member, member_turns, spent) {
        BudgetStatus::Ok => Ok(Vec::new()),
        BudgetStatus::TurnLimitReached {
            member,
            turns,
            limit,
        } => open_pause_decision(
            snapshot,
            DecisionKind::BudgetPause,
            PauseReason::BudgetExceeded,
            None,
            format!("Worker '@{member}' reached turn limit ({turns}/{limit})"),
            "Raise turn limit or approve resuming this worker.",
        ),
        BudgetStatus::CostLimitReached {
            spent_usd,
            limit_usd,
        } => open_pause_decision(
            snapshot,
            DecisionKind::BudgetPause,
            PauseReason::BudgetExceeded,
            None,
            format!("Run spend reached budget cap (${spent_usd:.2} / ${limit_usd:.2})"),
            "Raise --max-cost-usd cap to continue or cancel run.",
        ),
    }
}

pub(crate) fn handle_owner_paused(snapshot: &mut RunSnapshot) -> Vec<SchedulerAction> {
    if snapshot.state == RunState::Paused {
        return Vec::new();
    }
    snapshot.state = RunState::Paused;
    snapshot.pause_reason = Some(PauseReason::OwnerRequested);
    vec![SchedulerAction::PauseRun {
        reason: PauseReason::OwnerRequested,
    }]
}

pub(crate) fn handle_owner_resumed(snapshot: &mut RunSnapshot) -> Vec<SchedulerAction> {
    snapshot.pause_reason = None;
    snapshot.state = derive_active_state(snapshot);
    vec![SchedulerAction::ResumeRun]
}

fn derive_active_state(snapshot: &RunSnapshot) -> RunState {
    if snapshot.tickets.is_empty() {
        return RunState::Planning;
    }
    let all_merged = snapshot
        .tickets
        .iter()
        .filter(|t| t.state != TicketState::Cancelled)
        .all(|t| t.state == TicketState::Merged);
    if !all_merged {
        return RunState::Running;
    }
    if snapshot.council.is_some() && snapshot.rigour.requires_blind_council() {
        RunState::BlindCouncil
    } else {
        RunState::FinalVerification
    }
}

pub(crate) fn handle_decision_resolved(
    snapshot: &mut RunSnapshot,
    card_id: &DecisionCardId,
    status: DecisionStatus,
    choice: Option<String>,
    note: Option<String>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let kind = {
        let card = snapshot
            .decisions
            .iter_mut()
            .find(|c| &c.id == card_id)
            .ok_or_else(|| {
                CoreError::InvalidConfig(format!("unknown decision card '{card_id}'"))
            })?;
        card.status = status;
        card.resolution_choice = choice;
        card.resolution_note = note;
        card.kind
    };
    if status == DecisionStatus::Approved && snapshot.state == RunState::Paused {
        if kind == DecisionKind::GateOverride {
            let gate = evaluate_completion_gate(&snapshot.gate_input());
            if gate.passed {
                snapshot.state = RunState::Completed;
                snapshot.pause_reason = None;
                return Ok(vec![SchedulerAction::CompleteRun]);
            }
        }
        snapshot.pause_reason = None;
        snapshot.state = derive_active_state(snapshot);
        return Ok(vec![SchedulerAction::ResumeRun]);
    }
    Ok(Vec::new())
}

pub(crate) fn handle_ticket_retried(
    snapshot: &mut RunSnapshot,
    ticket_id: &TicketId,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let requires_spec = snapshot.rigour.requires_spec();
    let ticket = find_ticket_mut(&mut snapshot.tickets, ticket_id)?;
    ticket.revision_count = 0;
    if requires_spec {
        ticket.state = TicketState::SpecAuthoring;
        Ok(vec![SchedulerAction::DispatchSpecAuthor {
            ticket_id: ticket_id.clone(),
        }])
    } else {
        ticket.state = TicketState::Building;
        Ok(vec![SchedulerAction::DispatchBuilder {
            ticket_id: ticket_id.clone(),
        }])
    }
}

pub(crate) fn handle_ticket_cancelled(
    snapshot: &mut RunSnapshot,
    ticket_id: &TicketId,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let ticket = find_ticket_mut(&mut snapshot.tickets, ticket_id)?;
    ticket.state = TicketState::Cancelled;
    let mut actions = Vec::new();
    let all_done = snapshot
        .tickets
        .iter()
        .filter(|t| t.state != TicketState::Cancelled)
        .all(|t| t.state == TicketState::Merged);
    if all_done
        && let (Some(head), Some(tree)) = (
            snapshot.run_root_head.clone(),
            snapshot.code_tree_oid.clone(),
        )
    {
        snapshot.state = RunState::FinalVerification;
        actions.push(SchedulerAction::RunFinalChecks {
            head_sha: head,
            code_tree_oid: tree,
            required_project_checks: snapshot.all_required_project_checks(),
        });
    }
    Ok(actions)
}
