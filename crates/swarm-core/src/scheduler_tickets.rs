use std::collections::BTreeMap;

use crate::error::CoreError;
use crate::gates::{ProofKind, ProofRecord};
use crate::ids::{CommitSha, MemberName, SpecId, TicketId, TreeOid};
use crate::scheduler_types::{CoordinatorException, RunSnapshot, RunState, SchedulerAction};
use crate::spec::{RedTestEvidence, SpecRecord, SpecState, SpecVerdict};
use crate::ticket::{MAX_REVISION_ROUNDS, Ticket, TicketState, ready_ticket_ids};
use crate::types::{RoleId, VerifierLens};

pub(crate) struct FastCheckPayload {
    pub ticket_id: TicketId,
    pub commit_sha: CommitSha,
    pub code_tree_oid: TreeOid,
    pub actor: MemberName,
    pub passed: bool,
    pub summary: String,
    pub timestamp_utc: String,
}

pub(crate) struct DiffSignoffPayload {
    pub ticket_id: TicketId,
    pub reviewer: MemberName,
    pub builder: MemberName,
    pub commit_sha: CommitSha,
    pub code_tree_oid: TreeOid,
    pub approved: bool,
    pub summary: String,
    pub timestamp_utc: String,
}

pub(crate) fn schedule_ready_tickets(
    snapshot: &mut RunSnapshot,
    actions: &mut Vec<SchedulerAction>,
) {
    let ready = ready_ticket_ids(&snapshot.tickets);
    for ticket_id in ready {
        if let Some(ticket) = snapshot.tickets.iter_mut().find(|t| t.id == ticket_id) {
            if snapshot.rigour.requires_spec() {
                ticket.state = TicketState::SpecAuthoring;
                actions.push(SchedulerAction::DispatchSpecAuthor { ticket_id });
            } else {
                ticket.state = TicketState::Building;
                actions.push(SchedulerAction::DispatchBuilder { ticket_id });
            }
        }
    }
}

pub(crate) fn handle_spec_submitted(
    snapshot: &mut RunSnapshot,
    ticket_id: TicketId,
    spec_id: SpecId,
    author: MemberName,
    commit_sha: CommitSha,
    test_paths: Vec<String>,
    non_goals: Vec<String>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let ticket = find_ticket_mut(&mut snapshot.tickets, &ticket_id)?;
    if ticket.state != TicketState::SpecAuthoring {
        return Err(CoreError::InvalidTransition {
            from: ticket.state.as_str().to_owned(),
            event: "SpecSubmitted".to_owned(),
            reason: "ticket must be in SpecAuthoring".to_owned(),
        });
    }
    let next_version = snapshot
        .specs
        .iter()
        .filter(|s| s.ticket_id == ticket_id)
        .map(|s| s.version)
        .max()
        .unwrap_or(0)
        + 1;
    for existing in snapshot
        .specs
        .iter_mut()
        .filter(|s| s.ticket_id == ticket_id && s.state != SpecState::Superseded)
    {
        existing.supersede();
    }
    let spec = SpecRecord::new_draft(
        spec_id.clone(),
        ticket_id.clone(),
        next_version,
        author,
        commit_sha.clone(),
        &test_paths,
        non_goals,
    )?;
    snapshot.specs.push(spec);
    Ok(vec![SchedulerAction::RunRedTestCheck {
        ticket_id,
        spec_id,
        commit_sha,
        test_paths,
    }])
}

pub(crate) fn handle_red_test_evaluated(
    snapshot: &mut RunSnapshot,
    ticket_id: &TicketId,
    spec_id: &SpecId,
    evidence: RedTestEvidence,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let ticket = find_ticket_mut(&mut snapshot.tickets, ticket_id)?;
    if ticket.state != TicketState::SpecAuthoring {
        return Err(CoreError::InvalidTransition {
            from: ticket.state.as_str().to_owned(),
            event: "RedTestEvaluated".to_owned(),
            reason: "ticket must be in SpecAuthoring".to_owned(),
        });
    }
    let spec = snapshot
        .specs
        .iter_mut()
        .find(|s| &s.id == spec_id && &s.ticket_id == ticket_id)
        .ok_or_else(|| CoreError::UnknownTicket(format!("{ticket_id}/{spec_id}")))?;

    if spec.record_red_test(evidence).is_ok() {
        ticket.state = TicketState::SpecReview;
        return Ok(vec![SchedulerAction::DispatchVerifier {
            ticket_id: ticket_id.clone(),
            lens: VerifierLens::SpecReview,
            commit_sha: spec.commit_sha.clone(),
        }]);
    }

    ticket.revision_count += 1;
    if ticket.revision_count > MAX_REVISION_ROUNDS {
        return Ok(vec![SchedulerAction::WakeCoordinatorException(
            CoordinatorException::ReviewRoundsExceeded {
                ticket_id: ticket_id.clone(),
                stage: "red_test".to_owned(),
            },
        )]);
    }
    Ok(vec![SchedulerAction::DispatchSpecAuthor {
        ticket_id: ticket_id.clone(),
    }])
}

pub(crate) fn handle_spec_verdict(
    snapshot: &mut RunSnapshot,
    ticket_id: &TicketId,
    spec_id: &SpecId,
    verdict: SpecVerdict,
    file_hashes: BTreeMap<String, String>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let ticket = find_ticket_mut(&mut snapshot.tickets, ticket_id)?;
    if ticket.state != TicketState::SpecReview {
        return Err(CoreError::InvalidTransition {
            from: ticket.state.as_str().to_owned(),
            event: "SpecVerdictSubmitted".to_owned(),
            reason: "ticket must be in SpecReview".to_owned(),
        });
    }
    let spec = snapshot
        .specs
        .iter_mut()
        .find(|s| &s.id == spec_id && &s.ticket_id == ticket_id)
        .ok_or_else(|| CoreError::UnknownTicket(format!("{ticket_id}/{spec_id}")))?;

    let approved = verdict.all_pass();
    spec.record_verdict(verdict, &[])?;
    if approved {
        spec.lock(file_hashes)?;
        ticket.state = TicketState::Building;
        return Ok(vec![
            SchedulerAction::LockSpec {
                ticket_id: ticket_id.clone(),
                spec_id: spec_id.clone(),
            },
            SchedulerAction::DispatchBuilder {
                ticket_id: ticket_id.clone(),
            },
        ]);
    }

    ticket.revision_count += 1;
    ticket.state = TicketState::SpecAuthoring;
    if ticket.revision_count > MAX_REVISION_ROUNDS {
        return Ok(vec![SchedulerAction::WakeCoordinatorException(
            CoordinatorException::ReviewRoundsExceeded {
                ticket_id: ticket_id.clone(),
                stage: "spec_review".to_owned(),
            },
        )]);
    }
    Ok(vec![SchedulerAction::DispatchSpecAuthor {
        ticket_id: ticket_id.clone(),
    }])
}

pub(crate) fn handle_builder_committed(
    snapshot: &mut RunSnapshot,
    ticket_id: &TicketId,
    commit_sha: CommitSha,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let ticket = find_ticket_mut(&mut snapshot.tickets, ticket_id)?;
    if ticket.state != TicketState::Building {
        return Err(CoreError::InvalidTransition {
            from: ticket.state.as_str().to_owned(),
            event: "BuilderCommitted".to_owned(),
            reason: "ticket must be in Building".to_owned(),
        });
    }
    ticket.head_sha = Some(commit_sha.clone());
    Ok(vec![SchedulerAction::RunFastCheck {
        ticket_id: ticket_id.clone(),
        commit_sha,
    }])
}

pub(crate) fn handle_fast_check_completed(
    snapshot: &mut RunSnapshot,
    payload: FastCheckPayload,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let requires_review = snapshot.rigour.requires_ticket_review();
    let ticket = find_ticket_mut(&mut snapshot.tickets, &payload.ticket_id)?;
    if ticket.state != TicketState::Building {
        return Err(CoreError::InvalidTransition {
            from: ticket.state.as_str().to_owned(),
            event: "FastCheckCompleted".to_owned(),
            reason: "ticket must be in Building".to_owned(),
        });
    }
    snapshot.proofs.push(ProofRecord {
        ticket_id: Some(payload.ticket_id.clone()),
        kind: ProofKind::FastCheck,
        commit_sha: payload.commit_sha.clone(),
        code_tree_oid: payload.code_tree_oid,
        actor: payload.actor,
        passed: payload.passed,
        summary: payload.summary,
        created_at_utc: payload.timestamp_utc,
    });

    if !payload.passed {
        ticket.revision_count += 1;
        if ticket.revision_count > MAX_REVISION_ROUNDS {
            return Ok(vec![SchedulerAction::WakeCoordinatorException(
                CoordinatorException::ReviewRoundsExceeded {
                    ticket_id: payload.ticket_id,
                    stage: "fast_check".to_owned(),
                },
            )]);
        }
        return Ok(vec![SchedulerAction::DispatchBuilder {
            ticket_id: payload.ticket_id,
        }]);
    }

    if requires_review {
        ticket.state = TicketState::DiffReview;
        Ok(vec![SchedulerAction::DispatchVerifier {
            ticket_id: payload.ticket_id,
            lens: VerifierLens::DiffReview,
            commit_sha: payload.commit_sha,
        }])
    } else {
        ticket.state = TicketState::MergeQueued;
        Ok(vec![SchedulerAction::EnqueueMerge {
            ticket_id: payload.ticket_id,
            commit_sha: payload.commit_sha,
        }])
    }
}

pub(crate) fn handle_diff_signoff(
    snapshot: &mut RunSnapshot,
    payload: DiffSignoffPayload,
) -> Result<Vec<SchedulerAction>, CoreError> {
    if payload.reviewer == payload.builder {
        return Err(CoreError::RoleConflict {
            member: payload.reviewer.as_str().to_owned(),
            existing: RoleId::Builder.as_str().to_owned(),
            attempted: RoleId::Verifier.as_str().to_owned(),
        });
    }
    if let Some(locked_spec) = snapshot
        .specs
        .iter()
        .find(|s| s.ticket_id == payload.ticket_id && s.state == SpecState::Locked)
    {
        locked_spec.validate_builder_assignment(&payload.builder)?;
        if payload.reviewer == locked_spec.author {
            return Err(CoreError::RoleConflict {
                member: payload.reviewer.as_str().to_owned(),
                existing: RoleId::SpecAuthor.as_str().to_owned(),
                attempted: RoleId::Verifier.as_str().to_owned(),
            });
        }
    }

    let ticket = find_ticket_mut(&mut snapshot.tickets, &payload.ticket_id)?;
    if ticket.state != TicketState::DiffReview {
        return Err(CoreError::InvalidTransition {
            from: ticket.state.as_str().to_owned(),
            event: "DiffSignoffSubmitted".to_owned(),
            reason: "ticket must be in DiffReview".to_owned(),
        });
    }

    snapshot.proofs.push(ProofRecord {
        ticket_id: Some(payload.ticket_id.clone()),
        kind: ProofKind::DiffSignoff,
        commit_sha: payload.commit_sha.clone(),
        code_tree_oid: payload.code_tree_oid,
        actor: payload.reviewer,
        passed: payload.approved,
        summary: payload.summary,
        created_at_utc: payload.timestamp_utc,
    });

    if payload.approved {
        ticket.state = TicketState::MergeQueued;
        return Ok(vec![SchedulerAction::EnqueueMerge {
            ticket_id: payload.ticket_id,
            commit_sha: payload.commit_sha,
        }]);
    }

    ticket.revision_count += 1;
    ticket.state = TicketState::Building;
    if ticket.revision_count > MAX_REVISION_ROUNDS {
        return Ok(vec![SchedulerAction::WakeCoordinatorException(
            CoordinatorException::ReviewRoundsExceeded {
                ticket_id: payload.ticket_id,
                stage: "diff_review".to_owned(),
            },
        )]);
    }
    Ok(vec![SchedulerAction::DispatchBuilder {
        ticket_id: payload.ticket_id,
    }])
}

pub(crate) fn handle_merge_completed(
    snapshot: &mut RunSnapshot,
    ticket_id: &TicketId,
    merged_sha: CommitSha,
    new_run_root_head: CommitSha,
    new_code_tree_oid: TreeOid,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let ticket = find_ticket_mut(&mut snapshot.tickets, ticket_id)?;
    if ticket.state != TicketState::MergeQueued {
        return Err(CoreError::InvalidTransition {
            from: ticket.state.as_str().to_owned(),
            event: "MergeCompleted".to_owned(),
            reason: "ticket must be in MergeQueued".to_owned(),
        });
    }
    ticket.state = TicketState::Merged;
    ticket.merged_sha = Some(merged_sha);
    snapshot.run_root_head = Some(new_run_root_head.clone());
    snapshot.code_tree_oid = Some(new_code_tree_oid.clone());

    let mut actions = Vec::new();
    schedule_ready_tickets(snapshot, &mut actions);

    let all_done = snapshot
        .tickets
        .iter()
        .filter(|t| t.state != TicketState::Cancelled)
        .all(|t| t.state == TicketState::Merged);
    if all_done {
        snapshot.state = RunState::FinalVerification;
        actions.push(SchedulerAction::RunFinalChecks {
            head_sha: new_run_root_head,
            code_tree_oid: new_code_tree_oid,
            required_project_checks: snapshot.all_required_project_checks(),
        });
    }
    Ok(actions)
}

pub(crate) fn handle_merge_conflict(
    snapshot: &mut RunSnapshot,
    ticket_id: &TicketId,
    detail: String,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let ticket = find_ticket_mut(&mut snapshot.tickets, ticket_id)?;
    if ticket.state != TicketState::MergeQueued {
        return Err(CoreError::InvalidTransition {
            from: ticket.state.as_str().to_owned(),
            event: "MergeConflict".to_owned(),
            reason: "ticket must be in MergeQueued".to_owned(),
        });
    }
    ticket.state = TicketState::Building;
    ticket.revision_count += 1;
    if ticket.revision_count > MAX_REVISION_ROUNDS {
        return Ok(vec![SchedulerAction::WakeCoordinatorException(
            CoordinatorException::MergeConflictEscalated {
                ticket_id: ticket_id.clone(),
                detail,
            },
        )]);
    }
    Ok(vec![SchedulerAction::DispatchBuilder {
        ticket_id: ticket_id.clone(),
    }])
}

pub(crate) fn find_ticket_mut<'a>(
    tickets: &'a mut [Ticket],
    ticket_id: &TicketId,
) -> Result<&'a mut Ticket, CoreError> {
    tickets
        .iter_mut()
        .find(|t| &t.id == ticket_id)
        .ok_or_else(|| CoreError::UnknownTicket(ticket_id.as_str().to_owned()))
}
