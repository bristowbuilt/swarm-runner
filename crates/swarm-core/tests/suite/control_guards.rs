//! Pure scheduler tests for re-run fit guards, council-finding authority, verifier-role
//! reassignment syncing `expected_judges`, and scheduler-owned agent card guards.

use swarm_core::controls::{ModelReassignment, ModelTarget};
use swarm_core::council::{AuditVerdict, CouncilPlan, CouncilStatus, FindingSeverity};
use swarm_core::gates::ProofKind;
use swarm_core::ports::{CheckStatus, DriverKind, RunRootState};
use swarm_core::scheduler::{SchedulerAction, SchedulerEvent, WorkflowScheduler};
use swarm_core::ticket::TicketState;
use swarm_core::types::{ModelFamily, Rigour, RoleId, UsageMetrics};

use crate::support::{
    R, adv, finding, launch, member, sha, snapshot, ticket, tid, tree, two_families,
};

fn reassignment(
    target: ModelTarget,
    provider: &str,
    model: &str,
    family: ModelFamily,
    override_rule: Option<&str>,
    actor: &str,
) -> ModelReassignment {
    ModelReassignment {
        target,
        driver: DriverKind::PiRpc,
        provider: provider.to_owned(),
        model: model.to_owned(),
        family,
        family_rule_override: override_rule.map(str::to_owned),
        actor: actor.to_owned(),
        reason: None,
        created_at_utc: "2026-12-17T00:00:00Z".to_owned(),
    }
}

#[test]
fn rerun_and_reassign_fit_rules_refuse_conflicting_states_inflight_and_agent_discard() -> R {
    let mut snap = snapshot(Rigour::Standard, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/*"], &[])?])?;
    adv(
        &mut snap,
        SchedulerEvent::BuilderCommitted {
            ticket_id: tid("t1")?,
            builder: member("build-t1")?,
            commit_sha: sha('1')?,
        },
    )?;
    adv(
        &mut snap,
        SchedulerEvent::FastCheckCompleted {
            ticket_id: tid("t1")?,
            commit_sha: sha('1')?,
            code_tree_oid: tree('1')?,
            actor: member("hub")?,
            status: CheckStatus::Passed,
            summary: "ok".to_owned(),
            output: None,
            duration_ms: 1,
            env_keys: Vec::new(),
            timestamp_utc: "2026-12-17T00:00:00Z".to_owned(),
        },
    )?;
    assert_eq!(snap.tickets[0].state, TicketState::MergeQueued);
    // Re-running passed fast check while EnqueueMerge is in flight is refused.
    let err = WorkflowScheduler::advance(
        &mut snap,
        SchedulerEvent::StepRerunRequested {
            step_id: "proof-2".to_owned(),
            actor: "owner".to_owned(),
            inflight: vec![SchedulerAction::EnqueueMerge {
                ticket_id: tid("t1")?,
                commit_sha: sha('1')?,
            }],
        },
    )
    .err()
    .ok_or("expected inflight refusal")?;
    assert!(err.to_string().contains("in flight"), "{err}");
    // Even without inflight, rewinding a MergeQueued ticket's fast check is refused.
    let err = WorkflowScheduler::advance(
        &mut snap,
        SchedulerEvent::StepRerunRequested {
            step_id: "proof-2".to_owned(),
            actor: "owner".to_owned(),
            inflight: Vec::new(),
        },
    )
    .err()
    .ok_or("expected merge_queued state refusal")?;
    assert!(err.to_string().contains("merge_queued"), "{err}");

    // Merge t1 and pass FinalVerification -> BlindCouncil (council-1).
    adv(
        &mut snap,
        SchedulerEvent::MergeCompleted {
            ticket_id: tid("t1")?,
            merged_sha: sha('2')?,
            run_root: RunRootState {
                run_root_head: sha('2')?,
                code_tree_oid: tree('2')?,
                unreviewed_commits: 0,
                changed_file_count: 1,
                spec_file_hashes: std::collections::BTreeMap::new(),
            },
            check: None,
        },
    )?;
    adv(
        &mut snap,
        SchedulerEvent::FinalChecksCompleted {
            results: vec![swarm_core::scheduler::FinalCheckOutcome {
                kind: ProofKind::FullCheck,
                commit_sha: sha('2')?,
                new_run_root_head: None,
                code_tree_oid: tree('2')?,
                actor: member("hub")?,
                status: CheckStatus::Passed,
                summary: "ok".to_owned(),
                output: None,
                duration_ms: 1,
                env_keys: Vec::new(),
                failure_signature: None,
                timestamp_utc: "2026-12-17T00:00:01Z".to_owned(),
            }],
        },
    )?;
    let round_id = snap.council.as_ref().ok_or("no council")?.id.clone();
    let j1_action = SchedulerAction::StartBlindCouncil {
        round_id: round_id.clone(),
        plan: CouncilPlan::TwoJudgeCrossFamily(ModelFamily::Claude, ModelFamily::Gemini),
        judges: vec![(member("judge-1-1")?, ModelFamily::Claude)],
        head_sha: sha('2')?,
        code_tree_oid: tree('2')?,
        followup: None,
    };
    adv(
        &mut snap,
        SchedulerEvent::StepRecorded {
            step: "turn-1".to_owned(),
            action: j1_action.clone(),
        },
    )?;
    // Re-running final check while blind judges are in flight is refused.
    let err = WorkflowScheduler::advance(
        &mut snap,
        SchedulerEvent::StepRerunRequested {
            step_id: "proof-3".to_owned(),
            actor: "owner".to_owned(),
            inflight: vec![j1_action.clone()],
        },
    )
    .err()
    .ok_or("expected inflight council refusal")?;
    assert!(err.to_string().contains("in flight"), "{err}");
    // Agent cannot re-run final check to discard council round even with nothing in flight.
    let err = WorkflowScheduler::advance(
        &mut snap,
        SchedulerEvent::StepRerunRequested {
            step_id: "proof-3".to_owned(),
            actor: "agent".to_owned(),
            inflight: Vec::new(),
        },
    )
    .err()
    .ok_or("expected agent owner-only refusal")?;
    assert!(err.to_string().contains("owner-only"), "{err}");
    // Cross-family judge reassignment while that judge is in flight is refused.
    let err = WorkflowScheduler::advance(
        &mut snap,
        SchedulerEvent::ModelReassigned {
            reassignment: reassignment(
                ModelTarget::Member(member("judge-1-1")?),
                "google",
                "gemini-pro",
                ModelFamily::Gemini,
                Some("override"),
                "owner",
            ),
            inflight: vec![j1_action],
        },
    )
    .err()
    .ok_or("expected inflight judge reassign refusal")?;
    assert!(err.to_string().contains("in flight"), "{err}");

    // Role(Verifier) reassignment without override is refused when it collides judges; with
    // owner override (and judges not in flight) it updates expected_judges so submissions match.
    assert!(
        WorkflowScheduler::advance(
            &mut snap,
            SchedulerEvent::ModelReassigned {
                reassignment: reassignment(
                    ModelTarget::Role(RoleId::Verifier),
                    "anthropic",
                    "claude-sonnet",
                    ModelFamily::Claude,
                    None,
                    "owner",
                ),
                inflight: Vec::new(),
            },
        )
        .is_err()
    );
    adv(
        &mut snap,
        SchedulerEvent::ModelReassigned {
            reassignment: reassignment(
                ModelTarget::Role(RoleId::Verifier),
                "anthropic",
                "claude-sonnet",
                ModelFamily::Claude,
                Some("cross-family override"),
                "owner",
            ),
            inflight: Vec::new(),
        },
    )?;
    let round = snap.council.as_ref().ok_or("c")?;
    assert!(
        round
            .expected_judges
            .iter()
            .all(|(_, fam)| *fam == ModelFamily::Claude)
    );
    assert!(round.degraded_single_family);

    // judge-1-1 submits a P1 finding; agent cannot re-run judge-1-1 to erase its finding.
    adv(
        &mut snap,
        SchedulerEvent::CouncilJudgeSubmitted {
            round_id: round_id.clone(),
            judge: member("judge-1-1")?,
            judge_family: ModelFamily::Claude,
            findings: vec![finding(FindingSeverity::P1, "src/a.rs")],
            coverage: None,
        },
    )?;
    let err = WorkflowScheduler::advance(
        &mut snap,
        SchedulerEvent::StepRerunRequested {
            step_id: "turn-1".to_owned(),
            actor: "agent".to_owned(),
            inflight: Vec::new(),
        },
    )
    .err()
    .ok_or("expected agent finding-discard refusal")?;
    assert!(err.to_string().contains("only the owner"), "{err}");

    // judge-1-2 submits under updated Claude family, auditor confirms -> Fixing.
    adv(
        &mut snap,
        SchedulerEvent::CouncilJudgeSubmitted {
            round_id: round_id.clone(),
            judge: member("judge-1-2")?,
            judge_family: ModelFamily::Claude,
            findings: Vec::new(),
            coverage: None,
        },
    )?;
    adv(
        &mut snap,
        SchedulerEvent::StepRecorded {
            step: "turn-2".to_owned(),
            action: SchedulerAction::StartTraceAudit {
                round_id: round_id.clone(),
                finding_ids: vec![1],
            },
        },
    )?;
    adv(
        &mut snap,
        SchedulerEvent::CouncilAuditSubmitted {
            round_id,
            finding_id: 1,
            auditor: member("audit-council-1")?,
            verdict: AuditVerdict::Confirmed,
            note: None,
        },
    )?;
    assert_eq!(
        snap.council.as_ref().ok_or("c")?.status,
        CouncilStatus::Fixing
    );
    // During Fixing, re-running judge or trace audit (even by owner) is refused.
    assert!(
        WorkflowScheduler::advance(
            &mut snap,
            SchedulerEvent::StepRerunRequested {
                step_id: "turn-1".to_owned(),
                actor: "owner".to_owned(),
                inflight: Vec::new(),
            },
        )
        .is_err()
    );
    assert!(
        WorkflowScheduler::advance(
            &mut snap,
            SchedulerEvent::StepRerunRequested {
                step_id: "turn-2".to_owned(),
                actor: "owner".to_owned(),
                inflight: Vec::new(),
            },
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn scheduler_refuses_agent_model_reassignment_while_budget_pause_card_is_open() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    snap.budget.max_cost_usd = Some(1.0);
    launch(&mut snap, vec![ticket("t1", &["src/*"], &[])?])?;
    adv(
        &mut snap,
        SchedulerEvent::TurnUsageRecorded {
            member: member("build-t1")?,
            usage: UsageMetrics {
                cost_usd: Some(2.0),
                ..UsageMetrics::default()
            },
            member_turns: 1,
        },
    )?;
    assert!(snap.pending_card().is_some());
    // Agent cannot reassign while BudgetPause card is pending.
    let err = WorkflowScheduler::advance(
        &mut snap,
        SchedulerEvent::ModelReassigned {
            reassignment: reassignment(
                ModelTarget::Role(RoleId::Builder),
                "google",
                "gemini-flash",
                ModelFamily::Gemini,
                None,
                "agent",
            ),
            inflight: Vec::new(),
        },
    )
    .err()
    .ok_or("expected budget-card refusal for agent reassign")?;
    assert!(err.to_string().contains("owner must approve"), "{err}");
    // Owner still can reassign while paused.
    adv(
        &mut snap,
        SchedulerEvent::ModelReassigned {
            reassignment: reassignment(
                ModelTarget::Role(RoleId::Builder),
                "google",
                "gemini-flash",
                ModelFamily::Gemini,
                None,
                "owner",
            ),
            inflight: Vec::new(),
        },
    )?;
    assert_eq!(snap.model_reassignments.len(), 1);
    Ok(())
}

#[test]
fn missing_coverage_escalates_with_working_owner_choices_and_refuses_agent() -> R {
    use swarm_core::council::ReviewCoverage;
    use swarm_core::gates::{DecisionKind, DecisionStatus};

    let families = vec![
        ModelFamily::Claude,
        ModelFamily::Gemini,
        ModelFamily::OpenAi,
    ];
    let mut snap = snapshot(Rigour::Standard, &families, &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/*"], &[])?])?;
    crate::support::commit(&mut snap, "t1", '1')?;
    crate::support::fast_check(&mut snap, "t1", '1', CheckStatus::Passed)?;
    crate::support::merge_with(&mut snap, "t1", '2', 0, &std::collections::BTreeMap::new())?;
    crate::support::pass_final_checks(&mut snap)?;
    let rid = snap.council.as_ref().ok_or("no council")?.id.clone();

    // judge-1-1 and judge-1-2 omit coverage (fail closed); judge-1-3 submits full coverage.
    for (j, fam, cov) in [
        ("judge-1-1", ModelFamily::Claude, None),
        ("judge-1-2", ModelFamily::Gemini, None),
        (
            "judge-1-3",
            ModelFamily::OpenAi,
            Some(ReviewCoverage::from_submission(
                vec!["src/a.rs".to_owned()],
                Vec::new(),
                &["src/a.rs".to_owned()],
            )),
        ),
    ] {
        adv(
            &mut snap,
            SchedulerEvent::CouncilJudgeSubmitted {
                round_id: rid.clone(),
                judge: member(j)?,
                judge_family: fam,
                findings: Vec::new(),
                coverage: cov,
            },
        )?;
    }
    assert_eq!(
        snap.council.as_ref().ok_or("c")?.status,
        CouncilStatus::Escalated
    );
    let card = snap.pending_card().ok_or("missing coverage card")?.clone();
    assert_eq!(card.kind, DecisionKind::CouncilEscalation);
    assert_eq!(card.reruns.len(), 2);

    // Agent cannot bypass the escalated council card via StepRerunRequested.
    assert!(
        WorkflowScheduler::advance(
            &mut snap,
            SchedulerEvent::StepRerunRequested {
                step_id: card.reruns[0].step.clone(),
                actor: "agent".to_owned(),
                inflight: Vec::new(),
            },
        )
        .is_err()
    );

    // Owner drops ONLY judge-1-1: judge-1-2 is reset and re-run without re-opening a stale card.
    let actions = adv(
        &mut snap,
        SchedulerEvent::DecisionResolved {
            card_id: card.id,
            status: DecisionStatus::Approved,
            choice: Some("Proceed Without Judge".to_owned()),
            note: Some("drop j1, rerun j2".to_owned()),
            new_max_cost_usd: None,
            new_max_turns_per_worker: None,
            reassignment: None,
            drop_judge: Some(member("judge-1-1")?),
            actor: "owner".to_owned(),
        },
    )?;
    assert!(snap.pending_card().is_none(), "must not re-open stale card");
    assert_eq!(
        snap.council.as_ref().ok_or("c")?.status,
        CouncilStatus::Judging
    );
    assert!(
        actions.iter().any(|a| matches!(
            a,
            SchedulerAction::StartBlindCouncil { judges, .. }
                if judges.len() == 1 && judges[0].0.as_str() == "judge-1-2"
        )),
        "must re-run remaining incomplete judge-1-2: {actions:?}"
    );
    Ok(())
}

#[test]
fn inflight_rerun_conflict_hint_does_not_tell_caller_to_pause_first() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(
        &mut snap,
        vec![
            ticket("t1", &["src/a.rs"], &[])?,
            ticket("t2", &["src/b.rs"], &[])?,
        ],
    )?;
    adv(
        &mut snap,
        SchedulerEvent::StepRecorded {
            step: "turn-1".to_owned(),
            action: SchedulerAction::DispatchBuilder {
                ticket_id: tid("t1")?,
            },
        },
    )?;
    let exc = swarm_core::scheduler::CoordinatorException::FinalCheckFailed {
        check_id: "fast_check:t2".to_owned(),
        detail: "d".to_owned(),
    };
    let err = adv(
        &mut snap,
        SchedulerEvent::StepRerunRequested {
            step_id: "turn-1".to_owned(),
            actor: "owner".to_owned(),
            inflight: vec![SchedulerAction::WakeCoordinatorException(exc)],
        },
    )
    .err()
    .ok_or("expected in-flight conflict")?;
    let msg = err.to_string();
    assert!(!msg.contains("or pause the run first"), "{msg}");
    assert!(msg.contains("wait for it to finish"), "{msg}");
    Ok(())
}
