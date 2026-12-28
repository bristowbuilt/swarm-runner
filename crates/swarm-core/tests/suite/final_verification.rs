use std::collections::BTreeMap;

use swarm_core::council::{AuditVerdict, FindingSeverity};
use swarm_core::error::CoreError;
use swarm_core::gates::{DecisionStatus, ProofKind};
use swarm_core::ids::{CommitSha, RunId};
use swarm_core::ports::CheckStatus;
use swarm_core::scheduler::{
    CoordinatorException, PauseReason, RunSnapshot, RunState, SchedulerAction, SchedulerEvent,
};
use swarm_core::types::{BudgetConfig, BudgetStatus, ModelFamily, Rigour};

use crate::support::{
    Actions, R, TS, adv, audit, commit, fast_check, final_check, finding, finish_ticket, judge,
    launch, locked_hashes, member, merge_with, opened_card, owner_paused, owner_resumed,
    pass_final_checks, resolve, run_root, sha, signoff, snapshot, ticket, two_families, usage,
};

fn project_check(
    snap: &mut RunSnapshot,
    id: &str,
    ran_on: char,
    new_run_root_head: Option<CommitSha>,
) -> R<Actions> {
    let code_tree_oid = snap.code_tree_oid.clone().ok_or("no tree")?;
    Ok(adv(
        snap,
        SchedulerEvent::FinalChecksCompleted {
            results: vec![swarm_core::scheduler::FinalCheckOutcome {
                kind: ProofKind::ProjectCheck(id.to_owned()),
                commit_sha: sha(ran_on)?,
                new_run_root_head,
                code_tree_oid,
                actor: member("broker")?,
                status: CheckStatus::Passed,
                summary: id.to_owned(),
                output: None,
                duration_ms: 0,
                env_keys: Vec::new(),
                failure_signature: None,
                timestamp_utc: TS.to_owned(),
            }],
        },
    )?)
}

fn request_and_approve_override(snap: &mut RunSnapshot, gate_id: &str) -> R<Actions> {
    let asked = adv(
        snap,
        SchedulerEvent::GateOverrideRequested {
            gate_id: gate_id.to_owned(),
            reason: "known flake".to_owned(),
        },
    )?;
    Ok(resolve(
        snap,
        &opened_card(&asked)?,
        DecisionStatus::Approved,
        None,
    )?)
}

#[test]
fn concurrent_project_check_cannot_rewind_an_artifact_commit_head() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &["formal", "bench"])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    finish_ticket(&mut snap, "t1", "unused", '1')?;
    final_check(&mut snap, ProofKind::FullCheck, CheckStatus::Passed)?;
    project_check(&mut snap, "formal", '1', Some(sha('2')?))?;
    assert_eq!(snap.run_root_head, Some(sha('2')?));
    let done = project_check(&mut snap, "bench", '1', None)?;
    assert_eq!(
        done,
        vec![SchedulerAction::CompleteRun {
            waived_gates: vec![]
        }]
    );
    assert_eq!(snap.run_root_head, Some(sha('2')?));
    assert_eq!(snap.proofs.last().ok_or("no proof")?.commit_sha, sha('1')?);
    Ok(())
}

#[test]
fn approving_a_gate_card_with_an_unwaivable_blocker_wakes_coordinator_instead_of_deadlocking() -> R
{
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    commit(&mut snap, "t1", '1')?;
    fast_check(&mut snap, "t1", '1', CheckStatus::Passed)?;
    signoff(&mut snap, "t1", '1', true)?;
    merge_with(&mut snap, "t1", '1', 1, &BTreeMap::new())?;
    let card = opened_card(&pass_final_checks(&mut snap)?)?;
    assert_eq!(
        (snap.pause_reason, snap.paused_from),
        (
            Some(PauseReason::GateOverridePending),
            Some(RunState::FinalVerification)
        )
    );

    snap.tickets.push(ticket("t2", &["src/b.rs"], &[])?);
    let actions = resolve(&mut snap, &card, DecisionStatus::Approved, None)?;
    assert_eq!(actions.first(), Some(&SchedulerAction::ResumeRun));
    assert!(actions.iter().any(|a| matches!(
        a,
        SchedulerAction::WakeCoordinatorException(CoordinatorException::FinalCheckFailed { check_id, .. })
            if check_id == "all_tickets_merged"
    )));
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, SchedulerAction::OpenDecisionCard { .. }))
    );
    assert_eq!(
        (snap.state, snap.pause_reason, snap.paused_from),
        (RunState::FinalVerification, None, None)
    );
    Ok(())
}

#[test]
fn terminal_usage_paused_exception_non_finite_spend_and_atomic_decision_validation() -> R {
    // 1. Late usage after Completed is kept; other events rejected.
    let mut done = snapshot(Rigour::Tweak, &[ModelFamily::Claude], &[])?;
    launch(&mut done, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    finish_ticket(&mut done, "t1", "unused", 'a')?;
    final_check(&mut done, ProofKind::FullCheck, CheckStatus::Passed)?;
    assert_eq!(
        adv(
            &mut done,
            SchedulerEvent::TurnUsageRecorded {
                member: member("builder-1")?,
                usage: usage(0.75),
                member_turns: 99
            }
        )?,
        Vec::new()
    );
    assert_eq!(done.usage.cost_usd, Some(0.75));
    assert!(adv(&mut done, owner_paused()).is_err());

    // 2. Coordinator exception while paused waits in held until resume.
    let mut paused = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(&mut paused, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    adv(&mut paused, owner_paused())?;
    let exc = CoordinatorException::FinalCheckFailed {
        check_id: "x".to_owned(),
        detail: "y".to_owned(),
    };
    assert_eq!(
        adv(
            &mut paused,
            SchedulerEvent::CoordinatorExceptionRaised(exc.clone())
        )?,
        Vec::new()
    );
    assert_eq!(
        adv(&mut paused, owner_resumed())?,
        vec![
            SchedulerAction::ResumeRun,
            SchedulerAction::WakeCoordinatorException(exc)
        ]
    );
    assert_eq!(paused.held, Vec::new());

    // 3. Non-finite spend fails closed only under a cost cap.
    let who = member("builder-1")?;
    let capped = BudgetConfig {
        max_cost_usd: Some(1.0),
        ..BudgetConfig::default()
    };
    for spend in [f64::NAN, f64::INFINITY] {
        assert!(matches!(
            capped.check(&who, 0, spend),
            BudgetStatus::CostLimitReached { .. }
        ));
        assert_eq!(
            BudgetConfig::default().check(&who, 0, spend),
            BudgetStatus::Ok
        );
    }

    // 4. Decision resolution validates before mutating card or budget.
    let mut bsnap = snapshot(Rigour::Fast, &two_families(), &[])?;
    bsnap.budget.max_cost_usd = Some(1.0);
    launch(&mut bsnap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    let card = opened_card(&adv(
        &mut bsnap,
        SchedulerEvent::TurnUsageRecorded {
            member: who,
            usage: usage(1.5),
            member_turns: 1,
        },
    )?)?;
    bsnap.decisions[0].run_id = RunId::parse("run-other")?;
    assert!(resolve(&mut bsnap, &card, DecisionStatus::Approved, Some(3.0)).is_err());
    bsnap.decisions[0].run_id = bsnap.run_id.clone();
    bsnap.paused_from = None;
    assert!(matches!(
        resolve(&mut bsnap, &card, DecisionStatus::Approved, Some(3.0)),
        Err(CoreError::CorruptState(_))
    ));
    assert_eq!(
        (bsnap.decisions[0].status, bsnap.budget.max_cost_usd),
        (DecisionStatus::Pending, Some(1.0))
    );
    Ok(())
}

fn assert_council_fix_bounce_recovery(snap: &RunSnapshot) -> R {
    let mut bounced = snap.clone();
    let max = bounced.council.as_ref().ok_or("no council")?.max_fix_rounds;
    let mut retries = 0;
    loop {
        let bounce = SchedulerEvent::CouncilFixBounced {
            round_id: "council-1".to_owned(),
            detail: "path fence".to_owned(),
            head: None,
            check: None,
        };
        let actions = adv(&mut bounced, bounce)?;
        let [
            SchedulerAction::StartCouncilFixRound {
                confirmed_finding_ids,
                bounce_feedback,
                ..
            },
        ] = actions.as_slice()
        else {
            break;
        };
        // P0-1: retry with bounce feedback, preserving confirmed findings.
        assert_eq!(bounce_feedback.as_deref(), Some("path fence"));
        assert_eq!(confirmed_finding_ids.len(), 1);
        retries += 1;
        assert!(retries <= max, "retries must stop at max_fix_rounds");
        // TicketsAppended is rejected while Fixing.
        let append = SchedulerEvent::TicketsAppended {
            tickets: vec![ticket("fix1", &["src/a.rs"], &[])?],
        };
        assert!(adv(&mut bounced.clone(), append).is_err());
        assert_eq!(
            bounced.council.as_ref().map(|c| c.status),
            Some(swarm_core::council::CouncilStatus::Fixing)
        );
    }
    assert!(retries >= 1);
    // Exhausted: the CouncilEscalation card opens and its waiver completes the run.
    let card = bounced.decisions.last().ok_or("no escalation card")?;
    assert_eq!(
        card.kind,
        swarm_core::gates::DecisionKind::CouncilEscalation
    );
    assert_eq!(card.gate_id.as_deref(), Some("blind_council_passed"));
    let card = card.clone();
    let done = crate::controls::approve_choice(&mut bounced, &card.id, "Waive Blind Council")?;
    assert!(matches!(
        done.as_slice(),
        [SchedulerAction::CompleteRun { waived_gates }]
            if waived_gates == &vec!["blind_council_passed".to_owned()]
    ));
    assert_eq!(bounced.state, RunState::Completed);
    Ok(())
}

#[test]
fn approved_final_check_overrides_start_blind_council_including_after_fix_round() -> R {
    // 1. Waiving full_check & spec_tests starts blind council instead of waiving council.
    let mut snap = snapshot(Rigour::Formal, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    finish_ticket(&mut snap, "t1", "spec-1", '1')?;
    final_check(&mut snap, ProofKind::FullCheck, CheckStatus::Failed)?;
    final_check(&mut snap, ProofKind::SpecTests, CheckStatus::Failed)?;
    final_check(
        &mut snap,
        ProofKind::ProjectCheck("formal".to_owned()),
        CheckStatus::Passed,
    )?;
    let next = request_and_approve_override(&mut snap, "full_check_on_head")?;
    assert_eq!(
        snap.decisions.last().and_then(|c| c.gate_id.as_deref()),
        Some("locked_spec_tests")
    );
    let started = resolve(
        &mut snap,
        &opened_card(&next)?,
        DecisionStatus::Approved,
        None,
    )?;
    assert!(
        started
            .iter()
            .any(|a| matches!(a, SchedulerAction::StartBlindCouncil { .. }))
    );
    assert_eq!(
        (snap.state, snap.decisions.len()),
        (RunState::BlindCouncil, 2)
    );
    judge(&mut snap, 0, vec![])?;
    assert_eq!(
        judge(&mut snap, 1, vec![])?,
        vec![SchedulerAction::CompleteRun {
            waived_gates: vec![
                "full_check_on_head".to_owned(),
                "locked_spec_tests".to_owned()
            ],
        }]
    );

    // 2. Gate override after council fix round starts round 2 instead of opening unreviewed waiver.
    let mut fix = snapshot(Rigour::Formal, &two_families(), &[])?;
    launch(&mut fix, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    finish_ticket(&mut fix, "t1", "spec-1", '1')?;
    pass_final_checks(&mut fix)?;
    judge(&mut fix, 0, vec![finding(FindingSeverity::P0, "src/a.rs")])?;
    judge(&mut fix, 1, vec![])?;
    audit(&mut fix, 1, "auditor-1", AuditVerdict::Confirmed)?;
    assert_council_fix_bounce_recovery(&fix)?;
    let hashes = locked_hashes(&fix);
    adv(
        &mut fix,
        SchedulerEvent::CouncilFixMerged {
            round_id: "council-1".to_owned(),
            run_root: run_root('2', 1, 2, &hashes)?,
            check: None,
            repaired: Vec::new(),
        },
    )?;
    final_check(&mut fix, ProofKind::FullCheck, CheckStatus::Failed)?;
    final_check(&mut fix, ProofKind::SpecTests, CheckStatus::Passed)?;
    final_check(
        &mut fix,
        ProofKind::ProjectCheck("formal".to_owned()),
        CheckStatus::Passed,
    )?;
    let started2 = request_and_approve_override(&mut fix, "full_check_on_head")?;
    assert!(
        started2
            .iter()
            .any(|a| matches!(a, SchedulerAction::StartBlindCouncil { .. }))
            && !started2
                .iter()
                .any(|a| matches!(a, SchedulerAction::OpenDecisionCard { .. }))
    );
    judge(&mut fix, 0, vec![])?;
    assert_eq!(
        judge(&mut fix, 1, vec![])?,
        vec![SchedulerAction::CompleteRun {
            waived_gates: vec!["full_check_on_head".to_owned()],
        }]
    );
    Ok(())
}

#[test]
fn waiving_one_final_check_before_siblings_ran_redispatches_unrun_final_checks() -> R {
    for (waive_gate, pass_first) in [("full_check_on_head", false), ("locked_spec_tests", true)] {
        let mut snap = snapshot(Rigour::Formal, &two_families(), &[])?;
        launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
        finish_ticket(&mut snap, "t1", "spec-1", '1')?;
        if pass_first {
            final_check(&mut snap, ProofKind::FullCheck, CheckStatus::Passed)?;
            final_check(&mut snap, ProofKind::SpecTests, CheckStatus::Failed)?;
        } else {
            final_check(&mut snap, ProofKind::FullCheck, CheckStatus::Failed)?;
        }
        let actions = request_and_approve_override(&mut snap, waive_gate)?;
        assert_eq!(
            (snap.state, snap.decisions.len()),
            (RunState::FinalVerification, 1)
        );
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, SchedulerAction::RunFinalChecks { .. }))
        );
        if !pass_first {
            assert_eq!(
                final_check(&mut snap, ProofKind::SpecTests, CheckStatus::Passed)?,
                Vec::new()
            );
        }
        let council = final_check(
            &mut snap,
            ProofKind::ProjectCheck("formal".to_owned()),
            CheckStatus::Passed,
        )?;
        assert!(
            council
                .iter()
                .any(|a| matches!(a, SchedulerAction::StartBlindCouncil { .. }))
        );
    }
    Ok(())
}

#[test]
fn final_check_rerun_refuses_coordinator_exception_and_unmerged_tickets() -> R {
    use swarm_core::controls::Actor::{Agent, Owner};

    let mut snap = snapshot(Rigour::Standard, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    finish_ticket(&mut snap, "t1", "unused", '1')?;
    let exc_actions = final_check(&mut snap, ProofKind::FullCheck, CheckStatus::Failed)?;
    let step = format!("proof-{}", snap.proofs.len());
    for actor in [Agent, Owner] {
        let ev = SchedulerEvent::StepRerunRequested {
            step_id: step.clone(),
            actor,
            inflight: exc_actions.clone(),
        };
        assert!(adv(&mut snap.clone(), ev).is_err_and(|e| e.to_string().contains("in flight")));
    }

    let mut wedged = snap.clone();
    final_check(&mut wedged, ProofKind::FullCheck, CheckStatus::MissingTool)?;
    adv(
        &mut wedged,
        SchedulerEvent::TicketsAppended {
            tickets: vec![ticket("fix1", &["src/fix.rs"], &[])?],
        },
    )?;
    assert_eq!(wedged.stage(), RunState::Running);
    assert!(wedged.pending_card().is_none());
    commit(&mut wedged, "fix1", '2')?;

    let mut unmerged = snap;
    final_check(
        &mut unmerged,
        ProofKind::FullCheck,
        CheckStatus::MissingTool,
    )?;
    let card_id = unmerged.pending_card().ok_or("card")?.id.clone();
    unmerged.tickets.push(ticket("fix2", &["src/f2.rs"], &[])?);
    assert!(
        crate::controls::approve_choice(&mut unmerged, &card_id, "waive")
            .is_err_and(|e| e.to_string().contains("unmerged"))
    );
    Ok(())
}
