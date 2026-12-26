use swarm_core::controls::Actor;
use swarm_core::council::{AuditVerdict, CouncilPlan, CouncilStatus, FindingSeverity};
use swarm_core::error::CoreError;
use swarm_core::gates::{DecisionKind, DecisionStatus};
use swarm_core::scheduler::{PauseReason, RunSnapshot, RunState, SchedulerAction, SchedulerEvent};
use swarm_core::types::{ModelFamily, Rigour};

use crate::support::{
    BUILDER, R, SPEC_AUTHOR, adv, audit, finding, finish_ticket, judge, launch, locked_hashes,
    member, opened_card, pass_final_checks, resolve, round_id, snapshot, three_families, ticket,
    tree, two_families, usage,
};

fn formal_run_in_council() -> R<RunSnapshot> {
    let mut snap = snapshot(Rigour::Formal, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    finish_ticket(&mut snap, "t1", "spec-1", '1')?;
    let started = pass_final_checks(&mut snap)?;
    assert!(matches!(
        started.as_slice(),
        [SchedulerAction::StartBlindCouncil { .. }]
    ));
    assert_eq!(snap.state, RunState::BlindCouncil);
    Ok(snap)
}

#[test]
fn council_plan_selects_three_or_two_cross_family_or_degrades_gracefully() -> R {
    let three = CouncilPlan::from_healthy_families(&[
        ModelFamily::Claude,
        ModelFamily::Claude,
        ModelFamily::Gemini,
        ModelFamily::OpenAi,
        ModelFamily::DeepSeek,
    ])?;
    assert_eq!(
        three,
        CouncilPlan::ThreeJudgeCrossFamily(
            ModelFamily::Claude,
            ModelFamily::Gemini,
            ModelFamily::OpenAi,
        )
    );
    assert_eq!(three.judge_count(), 3);
    let two = CouncilPlan::from_healthy_families(&[
        ModelFamily::Claude,
        ModelFamily::Claude,
        ModelFamily::Gemini,
    ])?;
    assert_eq!(
        two,
        CouncilPlan::TwoJudgeCrossFamily(ModelFamily::Claude, ModelFamily::Gemini)
    );
    assert_eq!(two.judge_count(), 2);
    let one = CouncilPlan::from_healthy_families(&[ModelFamily::DeepSeek, ModelFamily::DeepSeek])?;
    assert!(one.is_degraded_single_family());
    assert_eq!(one.judge_count(), 1);
    assert!(matches!(
        CouncilPlan::from_healthy_families(&[]),
        Err(CoreError::InvalidConfig(_))
    ));
    Ok(())
}

#[test]
fn multi_finding_trace_audit_starts_once_and_blocks_conflicted_auditors() -> R {
    let mut snap = formal_run_in_council()?;
    let first = judge(
        &mut snap,
        0,
        vec![
            finding(FindingSeverity::P1, "src/a.rs"),
            finding(FindingSeverity::P1, "src/b.rs"),
            finding(FindingSeverity::P2, "src/c.rs"),
        ],
    )?;
    assert_eq!(first, Vec::new());
    let started = judge(&mut snap, 1, vec![])?;
    assert_eq!(
        started,
        vec![SchedulerAction::StartTraceAudit {
            round_id: "council-1".to_owned(),
            finding_ids: vec![1, 2],
        }]
    );

    for conflicted in [BUILDER, SPEC_AUTHOR, "judge-1-1", "coordinator"] {
        assert!(audit(&mut snap, 1, conflicted, AuditVerdict::FalsePositive).is_err());
    }
    let partial = audit(&mut snap, 1, "auditor-1", AuditVerdict::FalsePositive)?;
    assert!(
        partial.is_empty(),
        "StartTraceAudit must not repeat: {partial:?}"
    );
    assert!(audit(&mut snap, 1, "auditor-1", AuditVerdict::Confirmed).is_err());

    let wrong_round = adv(
        &mut snap,
        SchedulerEvent::CouncilAuditSubmitted {
            round_id: "council-9".to_owned(),
            finding_id: 2,
            auditor: member("auditor-1")?,
            verdict: AuditVerdict::OutOfScope,
            note: None,
        },
    );
    assert!(matches!(
        wrong_round,
        Err(CoreError::InvalidTransition { .. })
    ));

    let done = audit(&mut snap, 2, "auditor-1", AuditVerdict::OutOfScope)?;
    assert_eq!(
        done,
        vec![SchedulerAction::CompleteRun {
            waived_gates: vec![]
        }]
    );
    assert_eq!(snap.state, RunState::Completed);
    Ok(())
}

#[test]
fn fix_rounds_run_up_to_three_times_then_escalation_card_waives_the_council_gate() -> R {
    let mut snap = snapshot(Rigour::Standard, &three_families(), &[])?;
    assert_eq!(Rigour::Standard.max_council_fix_rounds(), 3);
    assert_eq!(Rigour::Formal.max_council_fix_rounds(), 3);
    snap.budget.max_council_fix_rounds = Some(3);
    let paths = ["src/a.rs", "src/b.rs", "src/c.rs"];
    launch(&mut snap, vec![ticket("t1", &paths, &[])?])?;
    finish_ticket(&mut snap, "t1", "unused", '1')?;
    let started = pass_final_checks(&mut snap)?;
    let Some(SchedulerAction::StartBlindCouncil { plan, judges, .. }) = started.first() else {
        return Err(format!("expected 3-judge council, got {started:?}").into());
    };
    assert_eq!(plan.judge_count(), 3);
    assert_eq!(judges.len(), 3);
    assert_eq!(snap.council.as_ref().map(|c| c.max_fix_rounds), Some(3));

    let fix_merged = |snap: &mut RunSnapshot, round_id: &str, seed: char| {
        let run_root = crate::support::run_root(seed, 0, 2, &locked_hashes(snap))?;
        adv(
            snap,
            SchedulerEvent::CouncilFixMerged {
                round_id: round_id.to_owned(),
                run_root,
                check: None,
                repaired: Vec::new(),
            },
        )
    };

    // Each fix moves the remaining blocker to a different file until the budget runs out.
    for ((round_num, seed), path) in [(1u32, '5'), (2, '6'), (3, '7')].into_iter().zip(paths) {
        let rid = format!("council-{round_num}");
        judge(&mut snap, 0, vec![finding(FindingSeverity::P0, path)])?;
        judge(&mut snap, 1, vec![])?;
        judge(&mut snap, 2, vec![])?;
        let fix = audit(&mut snap, 1, "auditor-1", AuditVerdict::Confirmed)?;
        assert_eq!(
            fix,
            vec![SchedulerAction::StartCouncilFixRound {
                round_id: rid.clone(),
                confirmed_finding_ids: vec![1],
                head: None,
                bounce_feedback: None,
            }]
        );
        if round_num == 1 {
            assert!(fix_merged(&mut snap, "council-99", seed).is_err());
        }
        let rerun = fix_merged(&mut snap, &rid, seed)?;
        assert!(matches!(
            rerun.as_slice(),
            [SchedulerAction::RunFinalChecks { .. }]
        ));
        assert_eq!(snap.state, RunState::FinalVerification);
        assert_eq!(snap.completed_council_fix_rounds, round_num);
        assert!(snap.council.is_none());

        if round_num == 1 {
            adv(&mut snap, crate::support::owner_paused())?;
            assert_eq!(snap.paused_from, Some(RunState::FinalVerification));
            adv(&mut snap, crate::support::owner_resumed())?;
            assert_eq!(snap.state, RunState::FinalVerification);
        }
        pass_final_checks(&mut snap)?;
    }

    assert_eq!(round_id(&snap)?, "council-4");
    let round = snap.council.as_ref().ok_or("no council")?;
    assert_eq!(round.fix_round, 3);
    assert_eq!(round.expected_judges[0].0.as_str(), "judge-4-1");
    assert_eq!(round.expected_judges[2].0.as_str(), "judge-4-3");

    judge(&mut snap, 0, vec![finding(FindingSeverity::P0, "src/a.rs")])?;
    judge(&mut snap, 1, vec![])?;
    judge(&mut snap, 2, vec![])?;
    let escalated = audit(&mut snap, 1, "auditor-2", AuditVerdict::Confirmed)?;
    let card_id = opened_card(&escalated)?;
    assert_eq!(snap.pause_reason, Some(PauseReason::CouncilEscalated));
    let card = snap.decisions.last().ok_or("no card")?;
    assert_eq!(card.kind, DecisionKind::CouncilEscalation);
    assert_eq!(card.gate_id.as_deref(), Some("blind_council_passed"));
    assert_eq!(card.code_tree_oid, Some(tree('7')?));
    assert_eq!(
        snap.council.as_ref().map(|c| c.status),
        Some(CouncilStatus::Escalated)
    );

    assert!(adv(&mut snap, crate::support::owner_resumed()).is_err());
    assert!(resolve(&mut snap, &card_id, DecisionStatus::Approved, None).is_err());
    let done = crate::controls::approve_choice(&mut snap, &card_id, "Waive Blind Council")?;
    assert_eq!(
        done,
        vec![SchedulerAction::CompleteRun {
            waived_gates: vec!["blind_council_passed".to_owned()]
        }]
    );
    assert_eq!(snap.state, RunState::Completed);
    Ok(())
}

#[test]
fn formal_single_family_degrades_cleanly_after_budget_raise() -> R {
    let mut snap = snapshot(Rigour::Formal, &[ModelFamily::Gemini], &[])?;
    snap.budget.max_cost_usd = Some(5.0);
    launch(&mut snap, vec![ticket("t1", &["src/lib.rs"], &[])?])?;
    let paused = adv(
        &mut snap,
        SchedulerEvent::TurnUsageRecorded {
            member: member("spec-author-1")?,
            usage: usage(5.25),
            member_turns: 2,
        },
    )?;
    assert_eq!(snap.pause_reason, Some(PauseReason::BudgetExceeded));
    let card_id = opened_card(&paused)?;
    let resumed = resolve(&mut snap, &card_id, DecisionStatus::Approved, Some(10.0))?;
    assert_eq!(resumed, vec![SchedulerAction::ResumeRun]);
    assert_eq!(snap.state, RunState::Running);
    assert_eq!(snap.budget.max_cost_usd, Some(10.0));

    finish_ticket(&mut snap, "t1", "spec-1", '3')?;
    let started = pass_final_checks(&mut snap)?;
    let Some(SchedulerAction::StartBlindCouncil { plan, judges, .. }) = started.first() else {
        return Err(format!("expected council start, got {started:?}").into());
    };
    assert!(plan.is_degraded_single_family());
    assert_eq!(judges.len(), 1);
    let done = judge(&mut snap, 0, vec![])?;
    assert!(
        done.iter()
            .any(|a| matches!(a, SchedulerAction::OpenDecisionCard { .. }))
    );
    assert_eq!(snap.pause_reason, Some(PauseReason::CouncilEscalated));
    Ok(())
}

#[test]
fn judges_without_recorded_coverage_fail_closed_and_escalate() -> R {
    let mut snap = formal_run_in_council()?;
    let round_id = round_id(&snap)?;
    let expected = snap
        .council
        .as_ref()
        .ok_or("no council")?
        .expected_judges
        .clone();
    for (name, family) in expected {
        adv(
            &mut snap,
            SchedulerEvent::CouncilJudgeSubmitted {
                round_id: round_id.clone(),
                judge: name,
                judge_family: family,
                findings: Vec::new(),
                coverage: None,
            },
        )?;
    }
    assert_eq!(snap.state, RunState::Paused);
    assert_eq!(snap.pause_reason, Some(PauseReason::CouncilEscalated));
    let round = snap.council.as_ref().ok_or("no council")?;
    assert_eq!(round.status, CouncilStatus::Escalated);
    assert!(matches!(
        round.evaluate(),
        swarm_core::council::CouncilOutcome::IncompleteCoverage { .. }
    ));
    let card = snap.pending_card().ok_or("expected escalation card")?;
    assert_eq!(card.kind, DecisionKind::CouncilEscalation);
    assert!(card.body.contains("no review coverage recorded"));
    Ok(())
}

#[test]
fn surviving_findings_escalation_allows_extra_fix_round_or_fresh_rejudge() -> R {
    let mut snap = formal_run_in_council()?;
    snap.council.as_mut().ok_or("no council")?.max_fix_rounds = 0;
    judge(&mut snap, 0, vec![finding(FindingSeverity::P1, "src/a.rs")])?;
    judge(&mut snap, 1, vec![])?;
    let escalated = audit(&mut snap, 1, "auditor-1", AuditVerdict::Confirmed)?;
    let card_id = opened_card(&escalated)?;
    let card = snap.pending_card().ok_or("no card")?.clone();
    assert!(card.options.iter().any(|o| o == "Grant One More Fix Round"));
    assert!(card.options.iter().any(|o| o == "Re-run Judges"));
    assert!(card.options.iter().any(|o| o == "Waive Blind Council"));
    // Every surviving-findings option (and rejection) is owner-only; Grant is capped at 3.
    let res_ev = |status, choice: Option<&str>, actor: swarm_core::controls::Actor| {
        SchedulerEvent::DecisionResolved {
            card_id: card_id.clone(),
            status,
            choice: choice.map(str::to_owned),
            note: None,
            new_max_cost_usd: None,
            new_max_turns_per_worker: None,
            reassignment: None,
            drop_judge: None,
            actor,
        }
    };
    for (s, c) in [
        (DecisionStatus::Approved, Some("Grant One More Fix Round")),
        (DecisionStatus::Approved, Some("Re-run Judges")),
        (DecisionStatus::Approved, Some("Waive Blind Council")),
        (DecisionStatus::Rejected, None),
    ] {
        assert!(adv(&mut snap.clone(), res_ev(s, c, Actor::Agent)).is_err());
    }
    let mut at_cap = snap.clone();
    let cap = swarm_core::types::MAX_COUNCIL_FIX_ROUNDS_LIMIT;
    let c = at_cap.council.as_mut().ok_or("no council")?;
    (c.fix_round, c.max_fix_rounds) = (cap, cap);
    c.findings[0].severity = FindingSeverity::P0;
    let err = adv(
        &mut at_cap,
        res_ev(
            DecisionStatus::Approved,
            Some("Grant One More Fix Round"),
            Actor::Owner,
        ),
    )
    .err()
    .ok_or("cap")?;
    assert!(err.to_string().contains("maximum of 3"), "{err}");

    // Branch A: Grant One More Fix Round raises max_council_fix_rounds and triggers StartCouncilFixRound.
    let mut fix_snap = snap.clone();
    let actions = adv(
        &mut fix_snap,
        res_ev(
            DecisionStatus::Approved,
            Some("Grant One More Fix Round"),
            Actor::Owner,
        ),
    )?;
    assert!(actions.iter().any(|a| matches!(
        a,
        SchedulerAction::StartCouncilFixRound { confirmed_finding_ids, .. }
            if confirmed_finding_ids == &[1]
    )));
    assert_eq!(fix_snap.budget.max_council_fix_rounds, Some(1));
    assert_eq!(
        fix_snap
            .council
            .as_ref()
            .map(|c| (c.status, c.max_fix_rounds)),
        Some((CouncilStatus::Fixing, 1))
    );
    assert_eq!(
        fix_snap
            .decisions
            .iter()
            .find(|c| c.id == card_id)
            .and_then(|c| c.gate_id.as_deref()),
        None
    );

    // Branch B: Re-run Judges starts a fresh blind council round without waiving the gate.
    let mut rejudge_snap = snap.clone();
    let actions = adv(
        &mut rejudge_snap,
        res_ev(DecisionStatus::Approved, Some("rerun"), Actor::Owner),
    )?;
    assert!(actions.iter().any(|a| matches!(
        a,
        SchedulerAction::StartBlindCouncil { round_id, .. } if round_id == "council-2"
    )));
    assert_eq!(
        rejudge_snap.council.as_ref().map(|c| c.id.as_str()),
        Some("council-2")
    );
    assert_eq!(
        rejudge_snap
            .decisions
            .iter()
            .find(|c| c.id == card_id)
            .and_then(|c| c.gate_id.as_deref()),
        None
    );
    Ok(())
}

#[test]
fn judge_rerun_conflicts_with_audit_allows_sibling_and_rejects_stale_duplicate_fault() -> R {
    let mut snap = formal_run_in_council()?;
    let rid = round_id(&snap)?;
    let (j0_name, j0_fam) = snap.council.as_ref().ok_or("c")?.expected_judges[0].clone();
    let (j1_name, j1_fam) = snap.council.as_ref().ok_or("c")?.expected_judges[1].clone();
    let plan = CouncilPlan::TwoJudgeCrossFamily(ModelFamily::Claude, ModelFamily::Gemini);
    let head = snap.run_root_head.clone().ok_or("head")?;
    let tree_oid = snap.code_tree_oid.clone().ok_or("tree")?;
    let j0_act = SchedulerAction::StartBlindCouncil {
        round_id: rid.clone(),
        plan: plan.clone(),
        judges: vec![(j0_name.clone(), j0_fam.clone())],
        head_sha: head.clone(),
        code_tree_oid: tree_oid.clone(),
        followup: None,
    };
    let j1_act = SchedulerAction::StartBlindCouncil {
        round_id: rid.clone(),
        plan: plan.clone(),
        judges: vec![(j1_name.clone(), j1_fam.clone())],
        head_sha: head.clone(),
        code_tree_oid: tree_oid.clone(),
        followup: None,
    };
    adv(
        &mut snap,
        SchedulerEvent::StepRecorded {
            step: "turn-90".to_owned(),
            action: j0_act.clone(),
        },
    )?;
    adv(
        &mut snap,
        SchedulerEvent::StepRecorded {
            step: "turn-91".to_owned(),
            action: j1_act.clone(),
        },
    )?;

    // Live-run defect 1: judge-1-1 already submitted while judge-1-2 is still running -> re-run allowed.
    judge(&mut snap, 0, vec![finding(FindingSeverity::P1, "src/a.rs")])?;
    let batch_inflight = SchedulerAction::StartBlindCouncil {
        round_id: rid.clone(),
        plan,
        judges: vec![(j0_name.clone(), j0_fam), (j1_name.clone(), j1_fam)],
        head_sha: head,
        code_tree_oid: tree_oid,
        followup: None,
    };
    assert!(
        adv(
            &mut snap.clone(),
            SchedulerEvent::StepRerunRequested {
                step_id: "turn-90".to_owned(),
                actor: Actor::Owner,
                inflight: vec![j1_act.clone()],
            },
        )
        .is_ok()
    );
    assert!(
        adv(
            &mut snap.clone(),
            SchedulerEvent::StepRerunRequested {
                step_id: "turn-90".to_owned(),
                actor: Actor::Owner,
                inflight: vec![batch_inflight],
            },
        )
        .is_ok()
    );

    // Cause group 1 item 2: owner judge re-run MUST conflict with in-flight trace audit.
    judge(&mut snap, 1, vec![])?;
    let audit_inflight = SchedulerAction::StartTraceAudit {
        round_id: rid.clone(),
        finding_ids: vec![1],
    };
    let err = adv(
        &mut snap.clone(),
        SchedulerEvent::StepRerunRequested {
            step_id: "turn-90".to_owned(),
            actor: Actor::Owner,
            inflight: vec![audit_inflight],
        },
    )
    .err()
    .ok_or("expected trace audit conflict")?;
    assert!(err.to_string().contains("council trace audit"), "{err}");
    Ok(())
}
