use std::collections::BTreeMap;

use crate::error::CoreError;
use crate::gates::{ProofKind, ProofRecord};
use crate::ids::{CommitSha, MemberName, SpecId, TicketId};
use crate::ports::{CheckStatus, Fault};
use crate::scheduler_messages::{DiffSignoffPayload, FastCheckPayload, SchedulerAction};
use crate::scheduler_pause::check_environment_fault;
use crate::scheduler_types::{CoordinatorException, RunSnapshot};
use crate::spec::{RedTestEvidence, SpecRecord, SpecState, SpecVerdict};
use crate::ticket::{
    MAX_REVISION_ROUNDS, Ticket, TicketState, normalize_handoff_summary, ready_ticket_ids,
    ticket_requires_diff_review,
};
use crate::types::{RoleId, VerifierLens};

pub(crate) fn schedule_ready_tickets(
    snapshot: &mut RunSnapshot,
    actions: &mut Vec<SchedulerAction>,
) {
    let requires_spec = snapshot.requires_independent_spec();
    for ticket_id in ready_ticket_ids(&snapshot.tickets) {
        if let Some(ticket) = snapshot.tickets.iter_mut().find(|t| t.id == ticket_id) {
            ticket.base_sha.clone_from(&snapshot.run_root_head);
            if requires_spec {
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
    test_paths: &[String],
    non_goals: Vec<String>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    expect_ticket(
        snapshot,
        &ticket_id,
        TicketState::SpecAuthoring,
        "SpecSubmitted",
    )?;
    if snapshot.specs.iter().any(|s| s.id == spec_id) {
        return Err(CoreError::InvalidConfig(format!(
            "spec id '{spec_id}' already exists in this run"
        )));
    }
    let next_version = snapshot
        .specs
        .iter()
        .filter(|s| s.ticket_id == ticket_id)
        .map(|s| s.version)
        .max()
        .unwrap_or(0)
        + 1;
    let spec = SpecRecord::new_draft(
        spec_id.clone(),
        ticket_id.clone(),
        next_version,
        author,
        commit_sha.clone(),
        test_paths,
        non_goals,
    )?;
    for existing in snapshot
        .specs
        .iter_mut()
        .filter(|s| s.ticket_id == ticket_id && s.state != SpecState::Superseded)
    {
        existing.supersede();
    }
    let test_paths = spec.test_paths.clone();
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
    check: Option<ProofRecord>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    expect_ticket(
        snapshot,
        ticket_id,
        TicketState::SpecAuthoring,
        "RedTestEvaluated",
    )?;
    let spec = find_spec_mut(&mut snapshot.specs, ticket_id, spec_id)?;
    if spec.state != SpecState::Draft {
        return Err(CoreError::invalid_transition(
            format!("{:?}", spec.state),
            "RedTestEvaluated",
            format!("spec '{spec_id}' is not the active Draft"),
        ));
    }
    if let Some(proof) = check {
        let rerun = SchedulerAction::RunRedTestCheck {
            ticket_id: ticket_id.clone(),
            spec_id: spec_id.clone(),
            commit_sha: spec.commit_sha.clone(),
            test_paths: spec.test_paths.clone(),
        };
        let env = proof.status.fault() == Some(Fault::Environment);
        let (summary, output) = (proof.summary.clone(), proof.output.clone());
        snapshot.proofs.push(proof);
        snapshot.record_latest_proof_rerun(rerun.clone());
        if env {
            // The spec stays the active Draft and no revision is spent: approving re-runs it.
            let check_id = format!("red_test:{ticket_id}");
            return check_environment_fault(
                snapshot,
                &check_id,
                &summary,
                output.as_deref(),
                rerun,
            );
        }
    }
    let spec = find_spec_mut(&mut snapshot.specs, ticket_id, spec_id)?;
    let valid = evidence.is_valid_red_test();
    let spec_commit = spec.commit_sha.clone();
    if valid {
        spec.record_red_test(evidence)?;
    } else {
        // A failed red test ends this draft: only a pending red test leaves a `Draft` behind.
        spec.supersede();
    }
    let ticket = find_ticket_mut(&mut snapshot.tickets, ticket_id)?;
    if valid {
        ticket.state = TicketState::SpecReview;
        return Ok(vec![SchedulerAction::DispatchVerifier {
            ticket_id: ticket_id.clone(),
            lens: VerifierLens::SpecReview,
            commit_sha: spec_commit,
            followup: None,
        }]);
    }
    Ok(bounce(ticket, "red_test", TicketState::SpecAuthoring))
}

pub(crate) fn handle_spec_verdict(
    snapshot: &mut RunSnapshot,
    ticket_id: &TicketId,
    spec_id: &SpecId,
    verdict: SpecVerdict,
    file_hashes: &BTreeMap<String, String>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    expect_ticket(
        snapshot,
        ticket_id,
        TicketState::SpecReview,
        "SpecVerdictSubmitted",
    )?;
    let builders: Vec<MemberName> = snapshot
        .ticket_builders
        .get(ticket_id)
        .cloned()
        .into_iter()
        .collect();
    let spec = find_spec_mut(&mut snapshot.specs, ticket_id, spec_id)?;
    let approved = verdict.all_pass();
    let mut updated = spec.clone();
    updated.record_verdict(verdict, &builders)?;
    if approved {
        updated.lock(file_hashes)?;
    }
    *spec = updated;

    let ticket = find_ticket_mut(&mut snapshot.tickets, ticket_id)?;
    if approved {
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
    Ok(bounce(ticket, "spec_review", TicketState::SpecAuthoring))
}

pub(crate) fn handle_builder_committed(
    snapshot: &mut RunSnapshot,
    ticket_id: &TicketId,
    builder: MemberName,
    commit_sha: CommitSha,
    handoff_summary: Option<String>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    expect_ticket(
        snapshot,
        ticket_id,
        TicketState::Building,
        "BuilderCommitted",
    )?;
    if let Some(spec) = locked_spec(snapshot, ticket_id) {
        spec.validate_builder_assignment(&builder)?;
    }
    snapshot.ticket_builders.insert(ticket_id.clone(), builder);
    let ticket = find_ticket_mut(&mut snapshot.tickets, ticket_id)?;
    ticket.head_sha = Some(commit_sha.clone());
    ticket.handoff_summary = normalize_handoff_summary(handoff_summary);
    Ok(vec![SchedulerAction::RunFastCheck {
        ticket_id: ticket_id.clone(),
        commit_sha,
        uncached: false,
    }])
}

pub(crate) fn handle_fast_check_completed(
    snapshot: &mut RunSnapshot,
    payload: FastCheckPayload,
) -> Result<Vec<SchedulerAction>, CoreError> {
    expect_ticket(
        snapshot,
        &payload.ticket_id,
        TicketState::Building,
        "FastCheckCompleted",
    )?;
    expect_ticket_head(
        snapshot,
        &payload.ticket_id,
        &payload.commit_sha,
        "FastCheckCompleted",
    )?;
    let requires_review =
        ticket_requires_diff_review(snapshot.rigour, &payload.ticket_id, &snapshot.tickets);
    snapshot.proofs.push(ProofRecord {
        ticket_id: Some(payload.ticket_id.clone()),
        kind: ProofKind::FastCheck,
        commit_sha: payload.commit_sha.clone(),
        code_tree_oid: payload.code_tree_oid,
        actor: payload.actor,
        passed: payload.status == CheckStatus::Passed,
        status: payload.status,
        summary: payload.summary.clone(),
        output: payload.output.clone(),
        duration_ms: payload.duration_ms,
        env_keys: payload.env_keys,
        inherited_from_baseline: false,
        created_at_utc: payload.timestamp_utc,
    });
    let rerun = SchedulerAction::RunFastCheck {
        ticket_id: payload.ticket_id.clone(),
        commit_sha: payload.commit_sha.clone(),
        uncached: false,
    };
    snapshot.record_latest_proof_rerun(rerun.clone());
    let ticket = find_ticket_mut(&mut snapshot.tickets, &payload.ticket_id)?;
    match payload.status {
        CheckStatus::Passed if requires_review => {
            ticket.state = TicketState::DiffReview;
            Ok(vec![SchedulerAction::DispatchVerifier {
                ticket_id: payload.ticket_id,
                lens: VerifierLens::DiffReview,
                commit_sha: payload.commit_sha,
                followup: None,
            }])
        }
        CheckStatus::Passed => {
            ticket.state = TicketState::MergeQueued;
            Ok(vec![SchedulerAction::EnqueueMerge {
                ticket_id: payload.ticket_id,
                commit_sha: payload.commit_sha,
            }])
        }
        CheckStatus::Failed => Ok(bounce(ticket, "fast_check", TicketState::Building)),
        CheckStatus::MissingTool | CheckStatus::EnvironmentFailure => {
            let check_id = format!("fast_check:{}", payload.ticket_id);
            check_environment_fault(
                snapshot,
                &check_id,
                &payload.summary,
                payload.output.as_deref(),
                rerun,
            )
        }
    }
}

pub(crate) fn handle_diff_signoff(
    snapshot: &mut RunSnapshot,
    payload: DiffSignoffPayload,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let event = "DiffSignoffSubmitted";
    expect_ticket(snapshot, &payload.ticket_id, TicketState::DiffReview, event)?;
    expect_ticket_head(snapshot, &payload.ticket_id, &payload.commit_sha, event)?;
    if snapshot
        .ticket_builders
        .get(&payload.ticket_id)
        .is_some_and(|recorded| *recorded != payload.builder)
    {
        return Err(CoreError::invalid_transition(
            TicketState::DiffReview.as_str(),
            event,
            format!("'{}' is not the recorded builder", payload.builder),
        ));
    }
    if payload.reviewer == payload.builder {
        return Err(role_conflict(&payload.reviewer, RoleId::Builder));
    }
    if let Some(spec) = locked_spec(snapshot, &payload.ticket_id) {
        spec.validate_builder_assignment(&payload.builder)?;
        if payload.reviewer == spec.author {
            return Err(role_conflict(&payload.reviewer, RoleId::SpecAuthor));
        }
    }

    snapshot.proofs.push(ProofRecord {
        ticket_id: Some(payload.ticket_id.clone()),
        kind: ProofKind::DiffSignoff,
        commit_sha: payload.commit_sha.clone(),
        code_tree_oid: payload.code_tree_oid,
        actor: payload.reviewer,
        passed: payload.approved,
        status: if payload.approved {
            CheckStatus::Passed
        } else {
            CheckStatus::Failed
        },
        summary: payload.summary,
        output: None,
        duration_ms: 0,
        env_keys: Vec::new(),
        inherited_from_baseline: false,
        created_at_utc: payload.timestamp_utc,
    });
    snapshot.record_latest_proof_rerun(SchedulerAction::DispatchVerifier {
        ticket_id: payload.ticket_id.clone(),
        lens: VerifierLens::DiffReview,
        commit_sha: payload.commit_sha.clone(),
        followup: None,
    });
    let ticket = find_ticket_mut(&mut snapshot.tickets, &payload.ticket_id)?;
    if payload.approved {
        ticket.state = TicketState::MergeQueued;
        return Ok(vec![SchedulerAction::EnqueueMerge {
            ticket_id: payload.ticket_id,
            commit_sha: payload.commit_sha,
        }]);
    }
    Ok(bounce(ticket, "diff_review", TicketState::Building))
}

/// Bounces a ticket back for another revision, waking `@coordinator` past the cap.
fn bounce(ticket: &mut Ticket, stage: &str, back_to: TicketState) -> Vec<SchedulerAction> {
    ticket.revision_count += 1;
    ticket.state = back_to;
    let ticket_id = ticket.id.clone();
    if ticket.revision_count > MAX_REVISION_ROUNDS {
        return vec![SchedulerAction::WakeCoordinatorException(
            CoordinatorException::ReviewRoundsExceeded {
                ticket_id,
                stage: stage.to_owned(),
            },
        )];
    }
    if back_to == TicketState::SpecAuthoring {
        vec![SchedulerAction::DispatchSpecAuthor { ticket_id }]
    } else {
        vec![SchedulerAction::DispatchBuilder { ticket_id }]
    }
}

fn role_conflict(member: &MemberName, existing: RoleId) -> CoreError {
    CoreError::RoleConflict {
        member: member.as_str().to_owned(),
        existing: existing.as_str().to_owned(),
        attempted: RoleId::Verifier.as_str().to_owned(),
    }
}

pub(crate) fn locked_spec<'a>(
    snapshot: &'a RunSnapshot,
    ticket_id: &TicketId,
) -> Option<&'a SpecRecord> {
    snapshot
        .specs
        .iter()
        .rev()
        .find(|s| &s.ticket_id == ticket_id && s.state == SpecState::Locked)
}

fn find_spec_mut<'a>(
    specs: &'a mut [SpecRecord],
    ticket_id: &TicketId,
    spec_id: &SpecId,
) -> Result<&'a mut SpecRecord, CoreError> {
    specs
        .iter_mut()
        .find(|s| &s.id == spec_id && &s.ticket_id == ticket_id)
        .ok_or_else(|| CoreError::UnknownTicket(format!("{ticket_id}/{spec_id}")))
}

pub(crate) fn expect_ticket(
    snapshot: &RunSnapshot,
    ticket_id: &TicketId,
    expected: TicketState,
    event: &str,
) -> Result<(), CoreError> {
    let state = snapshot.ticket(ticket_id)?.state;
    if state != expected {
        return Err(CoreError::invalid_transition(
            state.as_str(),
            event,
            format!("ticket must be in {}", expected.as_str()),
        ));
    }
    Ok(())
}

fn expect_ticket_head(
    snapshot: &RunSnapshot,
    ticket_id: &TicketId,
    commit_sha: &CommitSha,
    event: &str,
) -> Result<(), CoreError> {
    let ticket = snapshot.ticket(ticket_id)?;
    if ticket.head_sha.as_ref() != Some(commit_sha) {
        return Err(CoreError::invalid_transition(
            ticket.state.as_str(),
            event,
            format!("stale commit '{commit_sha}' is not the ticket head"),
        ));
    }
    Ok(())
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
