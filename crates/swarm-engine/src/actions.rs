//! The run loop's action table: each action's in-flight key, what it works on, and the
//! flow that runs it.

use std::sync::Arc;

use swarm_core::scheduler::{CoordinatorException, SchedulerAction};

use crate::context::RunCtx;
use crate::controls;
use crate::error::EngineError;
use crate::time::short_uuid;
use crate::{coordinator, council, final_checks, flow_build, flow_spec, merge};

/// In-flight dedup key: the same stage of the same work is never run twice at once. A task's
/// own follow-up action always has a different key (a task may still be finishing when the
/// event it sent has already been applied).
pub(crate) fn action_key(action: &SchedulerAction) -> String {
    match action {
        SchedulerAction::RunBaselineCheck { code_tree_oid, .. } => {
            format!("baseline:{code_tree_oid}")
        }
        SchedulerAction::WakeCoordinatorKickoff { .. } => "kickoff".to_owned(),
        SchedulerAction::WakeCoordinatorException(exc) => match exc {
            CoordinatorException::FenceExpansionRequested { ticket_id, .. }
            | CoordinatorException::ReviewRoundsExceeded { ticket_id, .. }
            | CoordinatorException::SpecDispute { ticket_id, .. }
            | CoordinatorException::MergeConflictEscalated { ticket_id, .. } => {
                format!("exc:{ticket_id}")
            }
            CoordinatorException::FinalCheckFailed { check_id, .. } => {
                format!("exc:check:{check_id}")
            }
        },
        SchedulerAction::DispatchSpecAuthor { ticket_id } => format!("spec:{ticket_id}"),
        SchedulerAction::RunRedTestCheck {
            ticket_id, spec_id, ..
        } => format!("red:{ticket_id}:{spec_id}"),
        SchedulerAction::DispatchBuilder { ticket_id } => format!("build:{ticket_id}"),
        SchedulerAction::RunFastCheck {
            ticket_id,
            commit_sha,
            ..
        } => format!("fast:{ticket_id}:{commit_sha}"),
        SchedulerAction::DispatchVerifier {
            ticket_id,
            lens,
            commit_sha,
        } => format!("verify:{}:{ticket_id}:{commit_sha}", lens.as_str()),
        SchedulerAction::EnqueueMerge {
            ticket_id,
            commit_sha,
        } => format!("merge:{ticket_id}:{commit_sha}"),
        SchedulerAction::RunFinalChecks {
            code_tree_oid,
            force_kind: Some(kind),
            ..
        } => format!("final:{code_tree_oid}:{kind:?}"),
        SchedulerAction::RunFinalChecks { code_tree_oid, .. } => format!("final:{code_tree_oid}"),
        // One key per judge set: a judge re-run starts while its siblings still run.
        SchedulerAction::StartBlindCouncil {
            round_id, judges, ..
        } => {
            let names: Vec<&str> = judges.iter().map(|(j, _)| j.as_str()).collect();
            format!("council:{round_id}:{}", names.join(","))
        }
        SchedulerAction::StartTraceAudit { round_id, .. } => format!("audit:{round_id}"),
        SchedulerAction::StartCouncilFixRound { round_id, .. } => format!("fix:{round_id}"),
        _ => format!("once:{}", short_uuid(12)),
    }
}

/// What an action works on, for recovery's "already running" test: its ticket, the plan,
/// the final checks, each judge, the audit or the fix.
pub(crate) fn subjects(action: &SchedulerAction) -> Vec<String> {
    match action {
        SchedulerAction::RunBaselineCheck { .. }
        | SchedulerAction::WakeCoordinatorKickoff { .. } => vec!["plan".to_owned()],
        SchedulerAction::WakeCoordinatorException(exc) => match exc {
            CoordinatorException::FenceExpansionRequested { ticket_id, .. }
            | CoordinatorException::ReviewRoundsExceeded { ticket_id, .. }
            | CoordinatorException::SpecDispute { ticket_id, .. }
            | CoordinatorException::MergeConflictEscalated { ticket_id, .. } => {
                vec![ticket_id.as_str().to_owned()]
            }
            CoordinatorException::FinalCheckFailed { .. } => vec!["final".to_owned()],
        },
        SchedulerAction::DispatchSpecAuthor { ticket_id }
        | SchedulerAction::RunRedTestCheck { ticket_id, .. }
        | SchedulerAction::DispatchBuilder { ticket_id }
        | SchedulerAction::RunFastCheck { ticket_id, .. }
        | SchedulerAction::DispatchVerifier { ticket_id, .. }
        | SchedulerAction::EnqueueMerge { ticket_id, .. } => vec![ticket_id.as_str().to_owned()],
        SchedulerAction::RunFinalChecks { .. } => vec!["final".to_owned()],
        SchedulerAction::StartBlindCouncil { judges, .. } => {
            judges.iter().map(|(j, _)| j.as_str().to_owned()).collect()
        }
        SchedulerAction::StartTraceAudit { .. } => vec!["audit".to_owned()],
        SchedulerAction::StartCouncilFixRound { .. } => vec!["fix".to_owned()],
        SchedulerAction::LockSpec { .. }
        | SchedulerAction::OpenDecisionCard { .. }
        | SchedulerAction::PauseRun { .. }
        | SchedulerAction::ResumeRun
        | SchedulerAction::CompleteRun { .. }
        | SchedulerAction::CancelRun => Vec::new(),
    }
}

pub(crate) async fn run_action(
    ctx: &Arc<RunCtx>,
    action: SchedulerAction,
) -> Result<(), EngineError> {
    match action {
        SchedulerAction::RunBaselineCheck {
            head_sha,
            code_tree_oid,
        } => final_checks::run_baseline(ctx, &head_sha, &code_tree_oid).await,
        SchedulerAction::WakeCoordinatorKickoff { draft, feedback } => {
            coordinator::kickoff(ctx, draft, feedback).await
        }
        SchedulerAction::WakeCoordinatorException(exc) => coordinator::exception(ctx, exc).await,
        SchedulerAction::DispatchSpecAuthor { ticket_id } => {
            flow_spec::author(ctx, &ticket_id).await
        }
        SchedulerAction::RunRedTestCheck {
            ticket_id,
            spec_id,
            commit_sha,
            ..
        } => flow_spec::red_test(ctx, &ticket_id, &spec_id, &commit_sha).await,
        SchedulerAction::DispatchVerifier {
            ticket_id,
            lens: swarm_core::types::VerifierLens::SpecReview,
            commit_sha,
        } => flow_spec::review(ctx, &ticket_id, &commit_sha).await,
        SchedulerAction::DispatchVerifier {
            ticket_id,
            commit_sha,
            ..
        } => flow_build::diff_review(ctx, &ticket_id, &commit_sha).await,
        SchedulerAction::DispatchBuilder { ticket_id } => flow_build::build(ctx, &ticket_id).await,
        SchedulerAction::RunFastCheck {
            ticket_id,
            commit_sha,
            uncached: true,
        } => controls::run_uncached_fast_check(ctx, &ticket_id, &commit_sha).await,
        SchedulerAction::RunFastCheck {
            ticket_id,
            commit_sha,
            uncached: false,
        } => flow_build::fast_check(ctx, &ticket_id, &commit_sha).await,
        SchedulerAction::EnqueueMerge {
            ticket_id,
            commit_sha,
        } => merge::enqueue(ctx, &ticket_id, &commit_sha).await,
        SchedulerAction::RunFinalChecks {
            head_sha,
            code_tree_oid,
            required_project_checks,
            force_kind: Some(kind),
        } => {
            controls::rerun_final_check(
                ctx,
                &head_sha,
                &code_tree_oid,
                &required_project_checks,
                &kind,
            )
            .await
        }
        SchedulerAction::RunFinalChecks {
            head_sha,
            code_tree_oid,
            required_project_checks,
            force_kind: None,
        } => final_checks::run(ctx, &head_sha, &code_tree_oid, &required_project_checks).await,
        SchedulerAction::StartBlindCouncil {
            round_id,
            plan,
            judges,
            head_sha,
            code_tree_oid,
        } => council::start(ctx, &round_id, &plan, judges, &head_sha, &code_tree_oid).await,
        SchedulerAction::StartTraceAudit {
            round_id,
            finding_ids,
        } => council::audit(ctx, &round_id, &finding_ids).await,
        SchedulerAction::StartCouncilFixRound {
            round_id,
            confirmed_finding_ids,
            head,
        } => council::fix(ctx, &round_id, &confirmed_finding_ids, head.as_ref()).await,
        SchedulerAction::LockSpec { .. }
        | SchedulerAction::OpenDecisionCard { .. }
        | SchedulerAction::PauseRun { .. }
        | SchedulerAction::ResumeRun
        | SchedulerAction::CompleteRun { .. }
        | SchedulerAction::CancelRun => Ok(()),
    }
}
