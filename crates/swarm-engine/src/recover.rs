//! Pending work derived purely from a snapshot: used on resume and on Hub restart, so a
//! parked or interrupted step is re-dispatched (warm, via the member's persisted session).

use swarm_core::council::{AuditVerdict, CouncilPlan, CouncilStatus};
use swarm_core::gates::ProofKind;
use swarm_core::ports::Fault;
use swarm_core::scheduler::{CoordinatorException, RunSnapshot, RunState, SchedulerAction};
use swarm_core::spec::SpecState;
use swarm_core::ticket::{MAX_REVISION_ROUNDS, Ticket, TicketState};
use swarm_core::types::{Rigour, VerifierLens};

/// The actions that would make progress from `snapshot` right now.
pub(crate) fn pending_actions(snapshot: &RunSnapshot) -> Vec<SchedulerAction> {
    match snapshot.state {
        // Restarted while the baseline check was still running: re-issue it before any kickoff.
        RunState::Planning if !snapshot.baseline.is_settled() => {
            match (
                snapshot.run_root_head.clone(),
                snapshot.code_tree_oid.clone(),
            ) {
                (Some(head_sha), Some(code_tree_oid)) => vec![SchedulerAction::RunBaselineCheck {
                    head_sha,
                    code_tree_oid,
                    uncached: false,
                }],
                _ => Vec::new(),
            }
        }
        // A Tweak run never plans: the run loop relaunches its pre-split ticket instead.
        RunState::Planning if snapshot.tickets.is_empty() && snapshot.rigour != Rigour::Tweak => {
            vec![SchedulerAction::kickoff()]
        }
        RunState::Running => snapshot
            .tickets
            .iter()
            .filter_map(|t| ticket_action(snapshot, t))
            .collect(),
        RunState::FinalVerification => final_action(snapshot).into_iter().collect(),
        RunState::BlindCouncil => council_action(snapshot).into_iter().collect(),
        RunState::Planning | RunState::Paused | RunState::Completed | RunState::Cancelled => {
            Vec::new()
        }
    }
}

fn ticket_action(snapshot: &RunSnapshot, ticket: &Ticket) -> Option<SchedulerAction> {
    let ticket_id = ticket.id.clone();
    // Past the revision cap the ticket needs @coordinator (re-woken: the first wake may have
    // been lost to a restart).
    let settled = matches!(
        ticket.state,
        TicketState::WaitingDeps | TicketState::Merged | TicketState::Cancelled
    );
    if ticket.revision_count > MAX_REVISION_ROUNDS && !settled {
        return Some(SchedulerAction::WakeCoordinatorException(
            CoordinatorException::ReviewRoundsExceeded {
                ticket_id,
                stage: ticket.state.as_str().to_owned(),
            },
        ));
    }
    let spec_in = |state: SpecState| {
        snapshot
            .specs
            .iter()
            .rev()
            .find(|s| s.ticket_id == ticket.id && s.state == state)
    };
    match ticket.state {
        // A draft spec is waiting for its mechanical red test.
        TicketState::SpecAuthoring => Some(match spec_in(SpecState::Draft) {
            Some(spec) => SchedulerAction::RunRedTestCheck {
                ticket_id,
                spec_id: spec.id.clone(),
                commit_sha: spec.commit_sha.clone(),
                test_paths: spec.test_paths.clone(),
            },
            None => SchedulerAction::DispatchSpecAuthor { ticket_id },
        }),
        TicketState::SpecReview => {
            spec_in(SpecState::Reviewing).map(|spec| SchedulerAction::DispatchVerifier {
                ticket_id,
                lens: VerifierLens::SpecReview,
                commit_sha: spec.commit_sha.clone(),
                followup: None,
            })
        }
        TicketState::Building => {
            // A fast check that could not run (environment fault) did not check the head.
            let unchecked_head = ticket.head_sha.as_ref().filter(|head| {
                !snapshot.proofs.iter().any(|p| {
                    p.kind == ProofKind::FastCheck
                        && p.ticket_id.as_ref() == Some(&ticket.id)
                        && &p.commit_sha == *head
                        && p.status.fault() != Some(Fault::Environment)
                })
            });
            Some(match unchecked_head {
                Some(head) => SchedulerAction::RunFastCheck {
                    ticket_id,
                    commit_sha: head.clone(),
                    uncached: false,
                },
                None => SchedulerAction::DispatchBuilder { ticket_id },
            })
        }
        TicketState::DiffReview => {
            ticket
                .head_sha
                .clone()
                .map(|commit_sha| SchedulerAction::DispatchVerifier {
                    ticket_id,
                    lens: VerifierLens::DiffReview,
                    commit_sha,
                    followup: None,
                })
        }
        TicketState::MergeQueued => {
            ticket
                .head_sha
                .clone()
                .map(|commit_sha| SchedulerAction::EnqueueMerge {
                    ticket_id,
                    commit_sha,
                })
        }
        TicketState::WaitingDeps | TicketState::Merged | TicketState::Cancelled => None,
    }
}

fn final_action(snapshot: &RunSnapshot) -> Option<SchedulerAction> {
    let mut required = snapshot.required_project_checks.clone();
    if snapshot.rigour.requires_formal_check() && !required.iter().any(|c| c == "formal") {
        required.push("formal".to_owned());
    }
    Some(SchedulerAction::RunFinalChecks {
        head_sha: snapshot.run_root_head.clone()?,
        code_tree_oid: snapshot.code_tree_oid.clone()?,
        required_project_checks: required,
        force_kind: None,
    })
}

fn council_action(snapshot: &RunSnapshot) -> Option<SchedulerAction> {
    let round = snapshot.council.as_ref()?;
    let round_id = round.id.clone();
    match round.status {
        CouncilStatus::Judging => {
            let mut families = Vec::new();
            for (_, family) in &round.expected_judges {
                if !families.contains(family) {
                    families.push(family.clone());
                }
            }
            let plan = CouncilPlan::from_healthy_families(&families).ok()?;
            let judges = round
                .expected_judges
                .iter()
                .filter(|(m, _)| !round.submitted_judges.contains(m))
                .cloned()
                .collect();
            Some(SchedulerAction::StartBlindCouncil {
                round_id,
                plan,
                judges,
                head_sha: round.head_sha.clone(),
                code_tree_oid: round.code_tree_oid.clone(),
                followup: None,
            })
        }
        CouncilStatus::Auditing => Some(SchedulerAction::StartTraceAudit {
            round_id,
            finding_ids: round
                .findings
                .iter()
                .filter(|f| f.severity.is_blocking() && f.audit_verdict.is_none())
                .map(|f| f.id)
                .collect(),
        }),
        CouncilStatus::Fixing => Some(SchedulerAction::StartCouncilFixRound {
            round_id,
            confirmed_finding_ids: round
                .findings
                .iter()
                .filter(|f| {
                    f.severity.is_blocking() && f.audit_verdict == Some(AuditVerdict::Confirmed)
                })
                .map(|f| f.id)
                .collect(),
            head: None,
        }),
        CouncilStatus::Passed | CouncilStatus::Escalated => None,
    }
}
