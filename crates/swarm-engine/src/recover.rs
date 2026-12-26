//! Pending work derived purely from a snapshot: used on resume and on Hub restart, so a
//! parked or interrupted step is re-dispatched (warm, via the member's persisted session).

use swarm_core::council::{AuditVerdict, CouncilPlan, CouncilStatus};
use swarm_core::gates::ProofKind;
use swarm_core::ids::{CommitSha, MemberName, TicketId};
use swarm_core::ports::Fault;
use swarm_core::scheduler::{
    CoordinatorException, DiffReviewFollowup, JudgeFollowup, RunSnapshot, RunState, SchedulerAction,
};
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
        RunState::BlindCouncil => council_actions(snapshot),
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
        TicketState::SpecReview => spec_in(SpecState::Reviewing).map(|spec| {
            let followup = latest_verifier_followup(
                snapshot,
                &ticket_id,
                VerifierLens::SpecReview,
                &spec.commit_sha,
            );
            SchedulerAction::DispatchVerifier {
                ticket_id,
                lens: VerifierLens::SpecReview,
                commit_sha: spec.commit_sha.clone(),
                followup,
            }
        }),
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
        TicketState::DiffReview => ticket.head_sha.clone().map(|commit_sha| {
            let followup = latest_verifier_followup(
                snapshot,
                &ticket_id,
                VerifierLens::DiffReview,
                &commit_sha,
            );
            SchedulerAction::DispatchVerifier {
                ticket_id,
                lens: VerifierLens::DiffReview,
                commit_sha,
                followup,
            }
        }),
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

fn council_actions(snapshot: &RunSnapshot) -> Vec<SchedulerAction> {
    let Some(round) = snapshot.council.as_ref() else {
        return Vec::new();
    };
    let round_id = round.id.clone();
    match round.status {
        CouncilStatus::Judging => {
            let mut families = Vec::new();
            for (_, family) in &round.expected_judges {
                if !families.contains(family) {
                    families.push(family.clone());
                }
            }
            let Ok(plan) = CouncilPlan::from_healthy_families(&families) else {
                return Vec::new();
            };
            let pending: Vec<(MemberName, swarm_core::types::ModelFamily)> = round
                .expected_judges
                .iter()
                .filter(|(m, _)| !round.submitted_judges.contains(m))
                .cloned()
                .collect();
            let with_followups: Vec<(
                (MemberName, swarm_core::types::ModelFamily),
                Option<JudgeFollowup>,
            )> = pending
                .into_iter()
                .map(|entry| {
                    let fu = latest_judge_followup(snapshot, &round_id, &round.head_sha, &entry.0);
                    (entry, fu)
                })
                .collect();
            if with_followups.iter().any(|(_, fu)| fu.is_some()) {
                with_followups
                    .into_iter()
                    .map(|(entry, followup)| SchedulerAction::StartBlindCouncil {
                        round_id: round_id.clone(),
                        plan: plan.clone(),
                        judges: vec![entry],
                        head_sha: round.head_sha.clone(),
                        code_tree_oid: round.code_tree_oid.clone(),
                        followup,
                    })
                    .collect()
            } else {
                vec![SchedulerAction::StartBlindCouncil {
                    round_id,
                    plan,
                    judges: with_followups.into_iter().map(|(e, _)| e).collect(),
                    head_sha: round.head_sha.clone(),
                    code_tree_oid: round.code_tree_oid.clone(),
                    followup: None,
                }]
            }
        }
        CouncilStatus::Auditing => vec![SchedulerAction::StartTraceAudit {
            round_id,
            finding_ids: round
                .findings
                .iter()
                .filter(|f| f.severity.is_blocking() && f.audit_verdict.is_none())
                .map(|f| f.id)
                .collect(),
        }],
        CouncilStatus::Fixing => {
            let confirmed: Vec<u64> = round
                .findings
                .iter()
                .filter(|f| {
                    f.severity.is_blocking() && f.audit_verdict == Some(AuditVerdict::Confirmed)
                })
                .map(|f| f.id)
                .collect();
            // Leaves out what only fails the same way again, as the live retry does.
            let repairable = snapshot.repairable_findings(&round_id, &confirmed);
            vec![SchedulerAction::StartCouncilFixRound {
                round_id,
                confirmed_finding_ids: if repairable.is_empty() {
                    confirmed
                } else {
                    repairable
                },
                head: None,
                bounce_feedback: None,
            }]
        }
        CouncilStatus::Passed | CouncilStatus::Escalated => Vec::new(),
    }
}

fn turn_seq(step: &str) -> u64 {
    step.strip_prefix("turn-")
        .and_then(|n| n.parse::<u64>().ok())
        .unwrap_or(0)
}

/// All recorded rerun actions in `snapshot` (from `step_reruns` and `decisions`), paired with
/// their turn sequence number so recovery can pick the newest recorded progress for a re-run
/// that was in flight at Hub restart.
fn recorded_actions(snapshot: &RunSnapshot) -> impl Iterator<Item = (u64, &SchedulerAction)> {
    let from_steps = snapshot
        .step_reruns
        .iter()
        .map(|(step, action)| (turn_seq(step), action));
    let from_cards = snapshot
        .decisions
        .iter()
        .flat_map(|card| card.reruns.iter().map(|r| (turn_seq(&r.step), &r.action)));
    from_steps.chain(from_cards)
}

fn latest_verifier_followup(
    snapshot: &RunSnapshot,
    ticket_id: &TicketId,
    lens: VerifierLens,
    commit_sha: &CommitSha,
) -> Option<DiffReviewFollowup> {
    recorded_actions(snapshot)
        .filter_map(|(seq, action)| match action {
            SchedulerAction::DispatchVerifier {
                ticket_id: tid,
                lens: l,
                commit_sha: sha,
                followup,
            } if tid == ticket_id && *l == lens && sha == commit_sha => Some((seq, followup)),
            _ => None,
        })
        .max_by_key(|(seq, fu)| (*seq, fu.is_some()))
        .and_then(|(_, fu)| fu.clone())
}

fn latest_judge_followup(
    snapshot: &RunSnapshot,
    round_id: &str,
    head_sha: &CommitSha,
    judge: &MemberName,
) -> Option<JudgeFollowup> {
    recorded_actions(snapshot)
        .filter_map(|(seq, action)| match action {
            SchedulerAction::StartBlindCouncil {
                round_id: rid,
                judges,
                head_sha: sha,
                followup,
                ..
            } if rid == round_id
                && sha == head_sha
                && judges.len() == 1
                && &judges[0].0 == judge =>
            {
                Some((seq, followup))
            }
            _ => None,
        })
        .max_by_key(|(seq, fu)| (*seq, fu.is_some()))
        .and_then(|(_, fu)| fu.clone())
}
