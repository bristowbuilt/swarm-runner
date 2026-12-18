use std::collections::BTreeMap;
use swarm_core::controls::Actor;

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
    launch, locked_hashes, member, merge_with, opened_card, pass_final_checks, resolve, run_root,
    sha, signoff, snapshot, ticket, two_families, usage,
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

#[test]
fn concurrent_project_check_cannot_rewind_an_artifact_commit_head() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &["formal", "bench"])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    finish_ticket(&mut snap, "t1", "unused", '1')?;
    final_check(&mut snap, ProofKind::FullCheck, CheckStatus::Passed)?;

    // `formal` commits its artifacts as C2 on top of C1.
    project_check(&mut snap, "formal", '1', Some(sha('2')?))?;
    assert_eq!(snap.run_root_head, Some(sha('2')?));

    // `bench` ran concurrently on C1 and committed nothing.
    let done = project_check(&mut snap, "bench", '1', None)?;
    assert_eq!(
        done,
        vec![SchedulerAction::CompleteRun {
            waived_gates: vec![]
        }]
    );
    assert_eq!(snap.run_root_head, Some(sha('2')?));
    let bench = snap.proofs.last().ok_or("no proof")?;
    assert_eq!(bench.commit_sha, sha('1')?);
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
    let opened = pass_final_checks(&mut snap)?;
    let card = opened_card(&opened)?;
    assert_eq!(snap.pause_reason, Some(PauseReason::GateOverridePending));
    assert_eq!(snap.paused_from, Some(RunState::FinalVerification));

    // An unmerged ticket (unwaivable) appears while the owner is deciding.
    snap.tickets.push(ticket("t2", &["src/b.rs"], &[])?);
    let actions = resolve(&mut snap, &card, DecisionStatus::Approved, None)?;
    assert_eq!(actions.first(), Some(&SchedulerAction::ResumeRun));
    assert!(actions.iter().any(|a| matches!(
        a,
        SchedulerAction::WakeCoordinatorException(CoordinatorException::FinalCheckFailed {
            check_id, ..
        }) if check_id == "all_tickets_merged"
    )));
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, SchedulerAction::OpenDecisionCard { .. }))
    );
    assert_eq!(snap.state, RunState::FinalVerification);
    assert_eq!((snap.pause_reason, snap.paused_from), (None, None));
    Ok(())
}

#[test]
fn usage_after_completion_is_kept_and_other_events_are_rejected() -> R {
    let mut snap = snapshot(Rigour::Tweak, &[ModelFamily::Claude], &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    finish_ticket(&mut snap, "t1", "unused", 'a')?;
    final_check(&mut snap, ProofKind::FullCheck, CheckStatus::Passed)?;
    assert_eq!(snap.state, RunState::Completed);

    let late = SchedulerEvent::TurnUsageRecorded {
        member: member("builder-1")?,
        usage: usage(0.75),
        member_turns: 99,
    };
    assert_eq!(adv(&mut snap, late)?, Vec::new());
    assert_eq!(snap.usage.cost_usd, Some(0.75));
    assert!(
        adv(
            &mut snap,
            SchedulerEvent::OwnerPaused {
                actor: Actor::Owner
            }
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn coordinator_exception_raised_while_paused_waits_for_the_resume() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    adv(
        &mut snap,
        SchedulerEvent::OwnerPaused {
            actor: Actor::Owner,
        },
    )?;
    let exc = CoordinatorException::FinalCheckFailed {
        check_id: "x".to_owned(),
        detail: "y".to_owned(),
    };
    let raised = adv(
        &mut snap,
        SchedulerEvent::CoordinatorExceptionRaised(exc.clone()),
    )?;
    assert_eq!(raised, Vec::new());
    assert_eq!(snap.held.len(), 1);
    assert_eq!(
        adv(
            &mut snap,
            SchedulerEvent::OwnerResumed {
                actor: Actor::Owner
            }
        )?,
        vec![
            SchedulerAction::ResumeRun,
            SchedulerAction::WakeCoordinatorException(exc)
        ]
    );
    assert_eq!(snap.held, Vec::new());
    Ok(())
}

#[test]
fn non_finite_spend_fails_closed_only_under_a_cost_cap() -> R {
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
    Ok(())
}

#[test]
fn decision_resolution_validates_before_mutating_card_or_budget() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    snap.budget.max_cost_usd = Some(1.0);
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    let paused = adv(
        &mut snap,
        SchedulerEvent::TurnUsageRecorded {
            member: member("builder-1")?,
            usage: usage(1.5),
            member_turns: 1,
        },
    )?;
    let card = opened_card(&paused)?;

    snap.decisions[0].run_id = RunId::parse("run-other")?;
    assert!(resolve(&mut snap, &card, DecisionStatus::Approved, Some(3.0)).is_err());
    snap.decisions[0].run_id = snap.run_id.clone();

    snap.paused_from = None;
    assert!(matches!(
        resolve(&mut snap, &card, DecisionStatus::Approved, Some(3.0)),
        Err(CoreError::CorruptState(_))
    ));
    assert_eq!(snap.decisions[0].status, DecisionStatus::Pending);
    assert_eq!(snap.budget.max_cost_usd, Some(1.0));
    Ok(())
}

#[test]
fn approved_final_check_overrides_start_the_blind_council_instead_of_waiving_it() -> R {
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
    assert_eq!(snap.state, RunState::FinalVerification);

    let asked = adv(
        &mut snap,
        SchedulerEvent::GateOverrideRequested {
            gate_id: "full_check_on_head".to_owned(),
            reason: "flaky".to_owned(),
        },
    )?;
    let next = resolve(
        &mut snap,
        &opened_card(&asked)?,
        DecisionStatus::Approved,
        None,
    )?;
    let card = snap.decisions.last().ok_or("no card")?;
    assert_eq!(card.gate_id.as_deref(), Some("locked_spec_tests"));

    let started = resolve(
        &mut snap,
        &opened_card(&next)?,
        DecisionStatus::Approved,
        None,
    )?;
    assert!(
        started
            .iter()
            .any(|a| matches!(a, SchedulerAction::StartBlindCouncil { .. })),
        "{started:?}"
    );
    assert!(
        !started
            .iter()
            .any(|a| matches!(a, SchedulerAction::OpenDecisionCard { .. }))
    );
    assert_eq!(snap.state, RunState::BlindCouncil);
    assert_eq!((snap.pause_reason, snap.paused_from), (None, None));
    assert_eq!(snap.decisions.len(), 2);

    judge(&mut snap, 0, vec![])?;
    let done = judge(&mut snap, 1, vec![])?;
    assert_eq!(
        done,
        vec![SchedulerAction::CompleteRun {
            waived_gates: vec![
                "full_check_on_head".to_owned(),
                "locked_spec_tests".to_owned()
            ]
        }]
    );
    assert_eq!(snap.state, RunState::Completed);
    Ok(())
}

#[test]
fn gate_override_after_council_fix_round_starts_second_blind_council() -> R {
    let mut snap = snapshot(Rigour::Formal, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    finish_ticket(&mut snap, "t1", "spec-1", '1')?;
    pass_final_checks(&mut snap)?;

    // Council round 1 finds a P1 -> confirmed -> council fix merged with 1 unreviewed commit.
    judge(&mut snap, 0, vec![finding(FindingSeverity::P1, "src/a.rs")])?;
    judge(&mut snap, 1, vec![])?;
    audit(&mut snap, 1, "auditor-1", AuditVerdict::Confirmed)?;
    let hashes = locked_hashes(&snap);
    adv(
        &mut snap,
        SchedulerEvent::CouncilFixMerged {
            round_id: "council-1".to_owned(),
            run_root: run_root('2', 1, 2, &hashes)?,
            check: None,
        },
    )?;

    // On the post-fix tree, `full_check` fails, `spec_tests` and `formal` pass, and the owner
    // overrides `full_check_on_head`; even though `no_unreviewed_commits` is also present until
    // the council passes, `council_or_complete` must start round 2 instead of opening a waiver.
    final_check(&mut snap, ProofKind::FullCheck, CheckStatus::Failed)?;
    final_check(&mut snap, ProofKind::SpecTests, CheckStatus::Passed)?;
    final_check(
        &mut snap,
        ProofKind::ProjectCheck("formal".to_owned()),
        CheckStatus::Passed,
    )?;
    let asked = adv(
        &mut snap,
        SchedulerEvent::GateOverrideRequested {
            gate_id: "full_check_on_head".to_owned(),
            reason: "known flake".to_owned(),
        },
    )?;
    let started = resolve(
        &mut snap,
        &opened_card(&asked)?,
        DecisionStatus::Approved,
        None,
    )?;
    assert!(
        started
            .iter()
            .any(|a| matches!(a, SchedulerAction::StartBlindCouncil { .. })),
        "{started:?}"
    );
    assert!(
        !started
            .iter()
            .any(|a| matches!(a, SchedulerAction::OpenDecisionCard { .. })),
        "{started:?}"
    );
    assert_eq!(snap.state, RunState::BlindCouncil);

    judge(&mut snap, 0, vec![])?;
    let done = judge(&mut snap, 1, vec![])?;
    assert_eq!(
        done,
        vec![SchedulerAction::CompleteRun {
            waived_gates: vec!["full_check_on_head".to_owned()],
        }]
    );
    assert_eq!(snap.state, RunState::Completed);
    Ok(())
}

#[test]
fn waiving_full_check_before_spec_tests_ran_dispatches_final_checks_then_council() -> R {
    let mut snap = snapshot(Rigour::Formal, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    finish_ticket(&mut snap, "t1", "spec-1", '1')?;
    final_check(&mut snap, ProofKind::FullCheck, CheckStatus::Failed)?;

    let asked = adv(
        &mut snap,
        SchedulerEvent::GateOverrideRequested {
            gate_id: "full_check_on_head".to_owned(),
            reason: "toolchain flake".to_owned(),
        },
    )?;
    let actions = resolve(
        &mut snap,
        &opened_card(&asked)?,
        DecisionStatus::Approved,
        None,
    )?;
    assert_eq!(snap.state, RunState::FinalVerification);
    assert_eq!(actions.first(), Some(&SchedulerAction::ResumeRun));
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, SchedulerAction::RunFinalChecks { .. })),
        "{actions:?}"
    );
    assert_eq!(snap.decisions.len(), 1, "no second waiver card opened");

    assert_eq!(
        final_check(&mut snap, ProofKind::SpecTests, CheckStatus::Passed)?,
        Vec::new()
    );
    let council = final_check(
        &mut snap,
        ProofKind::ProjectCheck("formal".to_owned()),
        CheckStatus::Passed,
    )?;
    assert!(
        council
            .iter()
            .any(|a| matches!(a, SchedulerAction::StartBlindCouncil { .. })),
        "{council:?}"
    );
    judge(&mut snap, 0, vec![])?;
    let done = judge(&mut snap, 1, vec![])?;
    assert_eq!(
        done,
        vec![SchedulerAction::CompleteRun {
            waived_gates: vec!["full_check_on_head".to_owned()],
        }]
    );
    Ok(())
}

#[test]
fn waiving_non_full_check_gate_when_full_check_passed_redispatches_unrun_final_checks() -> R {
    let mut snap = snapshot(Rigour::Formal, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    finish_ticket(&mut snap, "t1", "spec-1", '1')?;
    // `full_check` passes, `spec_tests` fails, and `@coordinator` requests a waiver for
    // `locked_spec_tests` before `ProjectCheck("formal")` has run on the current tree.
    final_check(&mut snap, ProofKind::FullCheck, CheckStatus::Passed)?;
    final_check(&mut snap, ProofKind::SpecTests, CheckStatus::Failed)?;
    let asked = adv(
        &mut snap,
        SchedulerEvent::GateOverrideRequested {
            gate_id: "locked_spec_tests".to_owned(),
            reason: "spec runner flake".to_owned(),
        },
    )?;
    let actions = resolve(
        &mut snap,
        &opened_card(&asked)?,
        DecisionStatus::Approved,
        None,
    )?;
    assert_eq!(snap.state, RunState::FinalVerification);
    assert_eq!(actions.first(), Some(&SchedulerAction::ResumeRun));
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, SchedulerAction::RunFinalChecks { .. })),
        "approving locked_spec_tests must re-dispatch unrun required_project_checks: {actions:?}"
    );
    assert_eq!(
        snap.decisions.len(),
        1,
        "must not open a premature waiver card"
    );

    let council = final_check(
        &mut snap,
        ProofKind::ProjectCheck("formal".to_owned()),
        CheckStatus::Passed,
    )?;
    assert!(
        council
            .iter()
            .any(|a| matches!(a, SchedulerAction::StartBlindCouncil { .. })),
        "{council:?}"
    );
    Ok(())
}
