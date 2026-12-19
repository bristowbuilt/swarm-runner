//! Results of the merge train: a landed ticket, or one that bounced (a real conflict or a
//! failed check sends it back to its builder; a check that could not run keeps its place).

use crate::error::CoreError;
use crate::gates::ProofRecord;
use crate::ids::{CommitSha, TicketId};
use crate::ports::{Fault, RunRootState};
use crate::scheduler_final::{apply_run_root_state, enter_final_verification_if_done};
use crate::scheduler_messages::SchedulerAction;
use crate::scheduler_pause::check_environment_fault;
use crate::scheduler_tickets::{expect_ticket, find_ticket_mut, schedule_ready_tickets};
use crate::scheduler_types::{CoordinatorException, RunSnapshot};
use crate::ticket::{MAX_REVISION_ROUNDS, TicketState};

pub(crate) fn handle_merge_completed(
    snapshot: &mut RunSnapshot,
    ticket_id: &TicketId,
    merged_sha: CommitSha,
    run_root: RunRootState,
) -> Result<Vec<SchedulerAction>, CoreError> {
    expect_ticket(
        snapshot,
        ticket_id,
        TicketState::MergeQueued,
        "MergeCompleted",
    )?;
    let ticket = find_ticket_mut(&mut snapshot.tickets, ticket_id)?;
    ticket.state = TicketState::Merged;
    ticket.merged_sha = Some(merged_sha);
    apply_run_root_state(snapshot, run_root);
    let mut actions = Vec::new();
    schedule_ready_tickets(snapshot, &mut actions);
    enter_final_verification_if_done(snapshot, &mut actions);
    Ok(actions)
}

pub(crate) fn handle_merge_conflict(
    snapshot: &mut RunSnapshot,
    ticket_id: &TicketId,
    detail: String,
    check: Option<ProofRecord>,
) -> Result<Vec<SchedulerAction>, CoreError> {
    expect_ticket(
        snapshot,
        ticket_id,
        TicketState::MergeQueued,
        "MergeConflict",
    )?;
    if let Some(proof) = check {
        let env = proof.status.fault() == Some(Fault::Environment);
        let (summary, output, head) = (
            proof.summary.clone(),
            proof.output.clone(),
            snapshot.ticket(ticket_id)?.head_sha.clone(),
        );
        snapshot.proofs.push(proof);
        if let Some(head) = head {
            let rerun = SchedulerAction::EnqueueMerge {
                ticket_id: ticket_id.clone(),
                commit_sha: head,
            };
            snapshot.record_latest_proof_rerun(rerun.clone());
            if env {
                // The candidate never got a verdict: it keeps its place in the queue, its sign-off
                // and its revision count; approving lands it again.
                let check_id = format!("merge_check:{ticket_id}");
                return check_environment_fault(
                    snapshot,
                    &check_id,
                    &summary,
                    output.as_deref(),
                    rerun,
                );
            }
        }
    }
    let ticket = find_ticket_mut(&mut snapshot.tickets, ticket_id)?;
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
