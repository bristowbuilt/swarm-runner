//! Pure scheduler tests for runtime controls: step re-runs (passed, failed, fit guards,
//! council-finding authority), model reassignment & verifier-role sync, `step_reruns` pruning
//! & eviction safety, `SpecReview` followup replacement, and card choices (`waive`,
//! `proceed_without_judge`, missing coverage).

use swarm_core::controls::Actor::{Agent, Owner};
use swarm_core::controls::{Actor, ModelReassignment, ModelTarget};
use swarm_core::council::{
    AuditVerdict, CouncilOutcome, CouncilPlan, CouncilStatus, FindingSeverity, JudgeFindingInput,
    ReviewCoverage,
};
use swarm_core::error::CoreError;
use swarm_core::gates::{DecisionKind, DecisionStatus, ProofKind};
use swarm_core::ids::DecisionCardId;
use swarm_core::ports::{CheckStatus, DriverKind, TurnStatus};
use swarm_core::scheduler::{
    CoordinatorException, RunSnapshot, RunState, SchedulerAction, SchedulerEvent, WorkflowScheduler,
};
use swarm_core::ticket::TicketState;
use swarm_core::types::{ModelFamily, Rigour, RoleId, UsageMetrics};

use crate::support::{
    Actions, R, adv, audit, commit, fast_check, final_check, finding, finish_ticket, launch,
    member, merge_with, pass_final_checks, resolve, sha, snapshot, ticket, tid, tree, two_families,
};

pub(crate) fn approve_choice(
    snap: &mut RunSnapshot,
    card_id: &DecisionCardId,
    choice: &str,
) -> Result<Actions, CoreError> {
    adv(
        snap,
        SchedulerEvent::DecisionResolved {
            card_id: card_id.clone(),
            status: DecisionStatus::Approved,
            choice: Some(choice.to_owned()),
            note: None,
            new_max_cost_usd: None,
            new_max_turns_per_worker: None,
            reassignment: None,
            drop_judge: None,
            actor: Owner,
        },
    )
}

fn reassign_ev(
    target: ModelTarget,
    family: ModelFamily,
    override_rule: Option<&str>,
    actor: Actor,
    inflight: Vec<SchedulerAction>,
) -> SchedulerEvent {
    SchedulerEvent::ModelReassigned {
        reassignment: ModelReassignment {
            target,
            driver: DriverKind::PiRpc,
            provider: "p".to_owned(),
            model: "m".to_owned(),
            family,
            family_rule_override: override_rule.map(str::to_owned),
            actor,
            reason: None,
            created_at_utc: "2026-12-17T00:00:00Z".to_owned(),
        },
        inflight,
    }
}

fn rerun_ev(step: &str, actor: Actor, inflight: Vec<SchedulerAction>) -> SchedulerEvent {
    SchedulerEvent::StepRerunRequested {
        step_id: step.to_owned(),
        actor,
        inflight,
    }
}

fn submit_judge(
    snap: &mut RunSnapshot,
    round_id: &str,
    name: &str,
    family: ModelFamily,
    findings: Vec<JudgeFindingInput>,
    coverage: Option<ReviewCoverage>,
) -> R<Actions> {
    Ok(adv(
        snap,
        SchedulerEvent::CouncilJudgeSubmitted {
            round_id: round_id.to_owned(),
            judge: member(name)?,
            judge_family: family,
            findings,
            coverage,
        },
    )?)
}

fn step_rec(step: &str, action: SchedulerAction) -> SchedulerEvent {
    SchedulerEvent::StepRecorded {
        step: step.to_owned(),
        action,
    }
}

#[test]
fn rerun_is_refused_on_terminal_runs_open_cards_and_rewinds_passed_fast_check() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/*"], &[])?])?;
    commit(&mut snap, "t1", '1')?;
    fast_check(&mut snap, "t1", '1', CheckStatus::MissingTool)?;
    let card_id = snap.decisions[0].id.clone();

    let err = WorkflowScheduler::advance(&mut snap, rerun_ev("proof-2", Owner, Vec::new()))
        .err()
        .ok_or("expected open-card refusal")?;
    assert!(err.to_string().contains(card_id.as_str()));

    let re = reassign_ev(
        ModelTarget::Role(RoleId::Builder),
        ModelFamily::Gemini,
        None,
        Owner,
        Vec::new(),
    );
    adv(&mut snap, re)?;
    assert_eq!(snap.model_reassignments.len(), 1);
    assert_eq!(snap.state, RunState::Paused);

    let actions = resolve(&mut snap, &card_id, DecisionStatus::Approved, None)?;
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, SchedulerAction::RunFastCheck { .. }))
    );
    fast_check(&mut snap, "t1", '1', CheckStatus::Passed)?;

    let rerun = adv(&mut snap, rerun_ev("proof-3", Owner, Vec::new()))?;
    assert_eq!(snap.tickets[0].state, TicketState::Building);
    assert!(matches!(
        rerun.as_slice(),
        [SchedulerAction::RunFastCheck { uncached: true, .. }]
    ));

    adv(&mut snap, SchedulerEvent::OwnerCancelled { actor: Owner })?;
    assert!(
        WorkflowScheduler::advance(&mut snap, rerun_ev("proof-3", Owner, Vec::new()))
            .is_err_and(|e| e.to_string().contains("terminal"))
    );
    Ok(())
}

#[test]
fn environment_fault_card_choices_waive_and_proceed_without_judge_enforce_rules() -> R {
    let mut snap = snapshot(Rigour::Standard, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/*"], &[])?])?;
    commit(&mut snap, "t1", '1')?;
    fast_check(&mut snap, "t1", '1', CheckStatus::Passed)?;
    merge_with(&mut snap, "t1", '2', 0, &std::collections::BTreeMap::new())?;
    final_check(&mut snap, ProofKind::FullCheck, CheckStatus::MissingTool)?;
    let env_card = snap.decisions[0].clone();
    assert!(env_card.options.iter().any(|o| o == "Waive Check"));

    let actions = approve_choice(&mut snap, &env_card.id, "waive")?;
    assert!(snap.decisions.iter().any(|c| {
        c.kind == DecisionKind::GateOverride
            && c.status == DecisionStatus::Approved
            && c.gate_id.as_deref() == Some("full_check_on_head")
    }));
    assert!(matches!(
        actions.as_slice(),
        [
            SchedulerAction::ResumeRun,
            SchedulerAction::StartBlindCouncil { .. }
        ]
    ));

    let round_id = snap.council.as_ref().ok_or("no council")?.id.clone();
    let f = vec![finding(FindingSeverity::P2, "src/a.rs")];
    submit_judge(
        &mut snap,
        &round_id,
        "judge-1-1",
        ModelFamily::Claude,
        f,
        Some(ReviewCoverage::default()),
    )?;
    let judge2_step = SchedulerAction::StartBlindCouncil {
        round_id,
        plan: CouncilPlan::TwoJudgeCrossFamily(ModelFamily::Claude, ModelFamily::Gemini),
        judges: vec![(member("judge-1-2")?, ModelFamily::Gemini)],
        head_sha: sha('2')?,
        code_tree_oid: tree('2')?,
        followup: None,
    };
    adv(
        &mut snap,
        SchedulerEvent::TurnFailed {
            member: member("judge-1-2")?,
            step: "turn-9".to_owned(),
            model: "google/gemini-pro".to_owned(),
            status: TurnStatus::QuotaExhausted,
            error: "quota".to_owned(),
            rerun: judge2_step,
        },
    )?;
    let judge_card = snap.pending_card().ok_or("no judge card")?.clone();
    assert!(
        judge_card
            .options
            .iter()
            .any(|o| o == "Proceed Without Judge")
    );
    assert!(judge_card.options.iter().any(|o| o == "Reassign & Re-run"));

    let held = approve_choice(&mut snap, &judge_card.id, "proceed_without_judge")?;
    assert!(
        held.iter()
            .any(|a| matches!(a, SchedulerAction::OpenDecisionCard { .. }))
    );
    assert_eq!(snap.state, RunState::Paused);
    let single_card = snap.pending_card().ok_or("no single-family card")?.clone();
    let done = approve_choice(&mut snap, &single_card.id, "waive")?;
    assert_eq!(snap.state, RunState::Completed);
    let round = snap.council.as_ref().ok_or("no council")?;
    assert!(round.is_reduced() && round.dropped_judges.len() == 1);
    assert_eq!(
        round.evaluate(),
        CouncilOutcome::Passed {
            degraded_single_family: true,
            reduced_council: true,
        }
    );
    assert!(matches!(
        done.last(),
        Some(SchedulerAction::CompleteRun { waived_gates })
            if waived_gates.iter().any(|g| g == "full_check_on_head")
    ));
    Ok(())
}

#[test]
fn rerun_and_reassign_fit_rules_refuse_conflicting_states_inflight_and_agent_discard() -> R {
    let mut snap = snapshot(Rigour::Standard, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/*"], &[])?])?;
    commit(&mut snap, "t1", '1')?;
    fast_check(&mut snap, "t1", '1', CheckStatus::Passed)?;
    assert_eq!(snap.tickets[0].state, TicketState::MergeQueued);

    let merge_inf = vec![SchedulerAction::EnqueueMerge {
        ticket_id: tid("t1")?,
        commit_sha: sha('1')?,
    }];
    assert!(
        adv(&mut snap, rerun_ev("proof-2", Owner, merge_inf))
            .is_err_and(|e| e.to_string().contains("in flight"))
    );
    assert!(
        adv(&mut snap, rerun_ev("proof-2", Owner, Vec::new()))
            .is_err_and(|e| e.to_string().contains("merge_queued"))
    );

    merge_with(&mut snap, "t1", '2', 0, &std::collections::BTreeMap::new())?;
    pass_final_checks(&mut snap)?;
    let rid = snap.council.as_ref().ok_or("no council")?.id.clone();
    let j1_act = SchedulerAction::StartBlindCouncil {
        round_id: rid.clone(),
        plan: CouncilPlan::TwoJudgeCrossFamily(ModelFamily::Claude, ModelFamily::Gemini),
        judges: vec![(member("judge-1-1")?, ModelFamily::Claude)],
        head_sha: sha('2')?,
        code_tree_oid: tree('2')?,
        followup: None,
    };
    adv(&mut snap, step_rec("turn-1", j1_act.clone()))?;

    assert!(
        adv(&mut snap, rerun_ev("proof-3", Owner, vec![j1_act.clone()]))
            .is_err_and(|e| e.to_string().contains("in flight"))
    );
    assert!(
        adv(&mut snap, rerun_ev("proof-3", Agent, Vec::new()))
            .is_err_and(|e| e.to_string().contains("owner-only"))
    );
    let j1_t = ModelTarget::Member(member("judge-1-1")?);
    assert!(
        adv(
            &mut snap,
            reassign_ev(j1_t, ModelFamily::Gemini, Some("ov"), Owner, vec![j1_act]),
        )
        .is_err_and(|e| e.to_string().contains("in flight"))
    );

    let vr = ModelTarget::Role(RoleId::Verifier);
    assert!(
        adv(
            &mut snap,
            reassign_ev(vr.clone(), ModelFamily::Claude, None, Owner, Vec::new())
        )
        .is_err()
    );
    adv(
        &mut snap,
        reassign_ev(vr, ModelFamily::Claude, Some("ov"), Owner, Vec::new()),
    )?;
    let round = snap.council.as_ref().ok_or("c")?;
    assert!(
        round.degraded_single_family
            && round
                .expected_judges
                .iter()
                .all(|(_, f)| *f == ModelFamily::Claude)
    );

    let p1 = vec![finding(FindingSeverity::P1, "src/a.rs")];
    submit_judge(&mut snap, &rid, "judge-1-1", ModelFamily::Claude, p1, None)?;
    assert!(
        adv(&mut snap, rerun_ev("turn-1", Agent, Vec::new()))
            .is_err_and(|e| e.to_string().contains("only the owner"))
    );
    submit_judge(
        &mut snap,
        &rid,
        "judge-1-2",
        ModelFamily::Claude,
        Vec::new(),
        None,
    )?;
    let aud_act = SchedulerAction::StartTraceAudit {
        round_id: rid,
        finding_ids: vec![1],
    };
    adv(&mut snap, step_rec("turn-2", aud_act))?;
    audit(&mut snap, 1, "audit-council-1", AuditVerdict::Confirmed)?;
    assert_eq!(
        snap.council.as_ref().ok_or("c")?.status,
        CouncilStatus::Fixing
    );
    assert!(adv(&mut snap, rerun_ev("turn-1", Owner, Vec::new())).is_err());
    assert!(adv(&mut snap, rerun_ev("turn-2", Owner, Vec::new())).is_err());
    Ok(())
}

#[test]
fn scheduler_refuses_agent_reassign_under_budget_card_and_handles_missing_coverage() -> R {
    let mut bsnap = snapshot(Rigour::Fast, &two_families(), &[])?;
    bsnap.budget.max_cost_usd = Some(1.0);
    launch(&mut bsnap, vec![ticket("t1", &["src/*"], &[])?])?;
    adv(
        &mut bsnap,
        SchedulerEvent::TurnUsageRecorded {
            member: member("build-t1")?,
            usage: UsageMetrics {
                cost_usd: Some(2.0),
                ..UsageMetrics::default()
            },
            member_turns: 1,
        },
    )?;
    let bt = ModelTarget::Role(RoleId::Builder);
    assert!(
        adv(
            &mut bsnap,
            reassign_ev(bt.clone(), ModelFamily::Gemini, None, Agent, Vec::new())
        )
        .is_err_and(|e| e.to_string().contains("owner must approve"))
    );
    adv(
        &mut bsnap,
        reassign_ev(bt, ModelFamily::Gemini, None, Owner, Vec::new()),
    )?;
    assert_eq!(bsnap.model_reassignments.len(), 1);

    let fams = vec![
        ModelFamily::Claude,
        ModelFamily::Gemini,
        ModelFamily::OpenAi,
    ];
    let mut snap = snapshot(Rigour::Standard, &fams, &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/*"], &[])?])?;
    finish_ticket(&mut snap, "t1", "unused", '1')?;
    pass_final_checks(&mut snap)?;
    let rid = snap.council.as_ref().ok_or("no council")?.id.clone();
    let cov = ReviewCoverage::from_submission(
        vec!["src/a.rs".to_owned()],
        Vec::new(),
        &["src/a.rs".to_owned()],
    );
    submit_judge(
        &mut snap,
        &rid,
        "judge-1-1",
        ModelFamily::Claude,
        Vec::new(),
        None,
    )?;
    submit_judge(
        &mut snap,
        &rid,
        "judge-1-2",
        ModelFamily::Gemini,
        Vec::new(),
        None,
    )?;
    submit_judge(
        &mut snap,
        &rid,
        "judge-1-3",
        ModelFamily::OpenAi,
        Vec::new(),
        Some(cov),
    )?;
    let card = snap.pending_card().ok_or("card")?.clone();
    assert_eq!(
        (card.kind, card.reruns.len()),
        (DecisionKind::CouncilEscalation, 2)
    );
    assert!(adv(&mut snap, rerun_ev(&card.reruns[0].step, Agent, Vec::new())).is_err());

    let actions = adv(
        &mut snap,
        SchedulerEvent::DecisionResolved {
            card_id: card.id,
            status: DecisionStatus::Approved,
            choice: Some("Proceed Without Judge".to_owned()),
            note: Some("drop j1".to_owned()),
            new_max_cost_usd: None,
            new_max_turns_per_worker: None,
            reassignment: None,
            drop_judge: Some(member("judge-1-1")?),
            actor: Owner,
        },
    )?;
    assert!(snap.pending_card().is_none());
    assert_eq!(
        snap.council.as_ref().ok_or("c")?.status,
        CouncilStatus::Judging
    );
    assert!(actions.iter().any(|a| matches!(
        a,
        SchedulerAction::StartBlindCouncil { judges, .. }
            if judges.len() == 1 && judges[0].0.as_str() == "judge-1-2"
    )));
    Ok(())
}

#[test]
fn step_reruns_prunes_obsolete_keeps_live_builder_and_handles_followup_and_stale_faults() -> R {
    let mut snap = snapshot(Rigour::Standard, &two_families(), &[])?;
    let tickets = (0..16)
        .map(|i| ticket(&format!("t{i}"), &[&format!("src/t{i}/*")], &[]))
        .collect::<Result<Vec<_>, _>>()?;
    let kickoff = SchedulerAction::WakeCoordinatorKickoff {
        draft: tickets.clone(),
        feedback: None,
    };
    adv(&mut snap, step_rec("turn-1", kickoff))?;
    launch(&mut snap, tickets)?;
    assert!(!snap.step_reruns.contains_key("turn-1"));
    let b0 = SchedulerAction::DispatchBuilder {
        ticket_id: tid("t0")?,
    };
    adv(&mut snap, step_rec("turn-100", b0.clone()))?;
    let mut seq = 101;
    for i in 1..16 {
        let act = SchedulerAction::DispatchBuilder {
            ticket_id: tid(&format!("t{i}"))?,
        };
        for _ in 0..5 {
            adv(&mut snap, step_rec(&format!("turn-{seq}"), act.clone()))?;
            seq += 1;
        }
    }
    assert!(snap.step_reruns.len() <= 64 && snap.step_reruns.contains_key("turn-100"));
    assert_eq!(
        adv(&mut snap, rerun_ev("turn-100", Owner, Vec::new()))?,
        vec![b0]
    );
    let exc = CoordinatorException::FinalCheckFailed {
        check_id: "fast_check:t2".to_owned(),
        detail: "d".to_owned(),
    };
    let err = adv(
        &mut snap,
        rerun_ev(
            "turn-100",
            Owner,
            vec![SchedulerAction::WakeCoordinatorException(exc)],
        ),
    )
    .err()
    .ok_or("expected in-flight conflict")?;
    let msg = err.to_string();
    assert!(!msg.contains("or pause the run first") && msg.contains("wait for it to finish"));
    adv(&mut snap, SchedulerEvent::OwnerCancelled { actor: Owner })?;
    assert_eq!(snap.step_reruns.len(), 0);
    Ok(())
}
