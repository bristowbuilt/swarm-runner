//! Decision cards, gate overrides, required-checks updates, mixed final-check routing,
//! multi-choice approval refusals, terminal supersession, JSON round-trip, and completion-gate
//! proptest.

use std::collections::BTreeMap;

use proptest::prelude::*;
use swarm_core::controls::Actor::Owner;
use swarm_core::council::{AuditVerdict, FindingSeverity, ReviewCoverage};
use swarm_core::error::CoreError;
use swarm_core::gates::{DecisionKind, DecisionStatus, ProofKind, evaluate_completion_gate};
use swarm_core::ports::CheckStatus;
use swarm_core::scheduler::{
    CoordinatorException, FinalCheckOutcome, PauseReason, RunSnapshot, RunState, SchedulerAction,
    SchedulerEvent,
};
use swarm_core::spec::SpecState;
use swarm_core::ticket::TicketState;
use swarm_core::types::{ModelFamily, Rigour};

use crate::controls::approve_choice;
use crate::support::{
    Actions, R, TS, adv, audit, commit, fast_check, final_check, finding, finish_ticket, judge,
    launch, lock_spec, member, merge_with, opened_card, owner_paused, owner_resumed,
    pass_final_checks, resolve, sha, signoff, snapshot, test_path, ticket, tid, tree, two_families,
    usage,
};

fn run_with_waivable_blocker() -> R<(RunSnapshot, Vec<SchedulerAction>)> {
    let mut snap = snapshot(Rigour::Formal, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    lock_spec(&mut snap, "t1", "spec-1")?;
    commit(&mut snap, "t1", '1')?;
    fast_check(&mut snap, "t1", '1', CheckStatus::Passed)?;
    signoff(&mut snap, "t1", '1', true)?;
    let tampered = BTreeMap::from([(test_path("t1"), "e".repeat(40))]);
    merge_with(&mut snap, "t1", '1', 1, &tampered)?;
    pass_final_checks(&mut snap)?;
    judge(&mut snap, 0, vec![])?;
    let actions = judge(&mut snap, 1, vec![])?;
    Ok((snap, actions))
}

fn final_res(
    snap: &RunSnapshot,
    kind: ProofKind,
    status: CheckStatus,
    summary: &str,
) -> R<FinalCheckOutcome> {
    Ok(FinalCheckOutcome {
        kind,
        commit_sha: snap.run_root_head.clone().ok_or("no head")?,
        new_run_root_head: None,
        code_tree_oid: snap.code_tree_oid.clone().ok_or("no tree")?,
        actor: member("hub")?,
        status,
        summary: summary.to_owned(),
        output: Some(format!("{summary} detail")),
        failure_signature: None,
        duration_ms: 1,
        env_keys: vec!["PATH".to_owned()],
        timestamp_utc: TS.to_owned(),
    })
}

fn reach_final(rigour: Rigour, required: &[&str]) -> R<RunSnapshot> {
    let mut snap = snapshot(rigour, &two_families(), required)?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    finish_ticket(&mut snap, "t1", "unused", '1')?;
    Ok(snap)
}

fn judge_cov(
    snap: &mut RunSnapshot,
    rid: &str,
    name: &str,
    fam: ModelFamily,
    cov: ReviewCoverage,
) -> R<Actions> {
    Ok(adv(
        snap,
        SchedulerEvent::CouncilJudgeSubmitted {
            round_id: rid.to_owned(),
            judge: member(name)?,
            judge_family: fam,
            findings: Vec::new(),
            coverage: Some(cov),
        },
    )?)
}

#[test]
fn gate_override_approve_and_reject_and_required_checks_gating() -> R {
    let (mut snap, actions) = run_with_waivable_blocker()?;
    let card_id = opened_card(&actions)?;
    let card = snap.decisions.last().ok_or("no card")?;
    assert_eq!(card.kind, DecisionKind::GateOverride);
    assert_eq!(card.gate_id.as_deref(), Some("locked_spec_tests"));

    let mut rejected = snap.clone();
    let res = resolve(&mut rejected, &card_id, DecisionStatus::Rejected, None)?;
    assert_eq!(
        (res, rejected.state),
        (vec![SchedulerAction::CancelRun], RunState::Cancelled)
    );
    assert!(adv(&mut rejected, owner_resumed()).is_err());

    let done = resolve(&mut snap, &card_id, DecisionStatus::Approved, None)?;
    assert_eq!(
        done,
        vec![SchedulerAction::CompleteRun {
            waived_gates: vec!["locked_spec_tests".to_owned()],
        }]
    );
    assert!(matches!(
        resolve(&mut snap, &card_id, DecisionStatus::Approved, None),
        Err(CoreError::InvalidTransition { .. })
    ));
    assert!(evaluate_completion_gate(&snap.gate_input()).passed);

    let mut rsnap = snapshot(Rigour::Fast, &two_families(), &["verify"])?;
    let upd = SchedulerEvent::RequiredChecksUpdated {
        check_ids: vec!["verify".to_owned(), "benchmark".to_owned()],
    };
    assert!(adv(&mut rsnap, upd.clone()).is_err());
    launch(&mut rsnap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    adv(&mut rsnap, upd.clone())?;
    assert_eq!(rsnap.required_project_checks, ["verify", "benchmark"]);
    let override_req = SchedulerEvent::GateOverrideRequested {
        gate_id: "full_check".to_owned(),
        reason: "flaky host tool".to_owned(),
    };
    assert!(adv(&mut rsnap, override_req.clone()).is_err());
    finish_ticket(&mut rsnap, "t1", "unused", '1')?;
    adv(&mut rsnap, upd)?;
    assert_eq!(rsnap.required_project_checks.len(), 2);

    let mut ov = rsnap.clone();
    let ov_id = opened_card(&adv(&mut ov, override_req)?)?;
    assert_eq!(ov.pause_reason, Some(PauseReason::GateOverridePending));
    assert_eq!(
        ov.decisions
            .iter()
            .find(|c| c.id == ov_id)
            .map(|c| c.body.as_str()),
        Some("flaky host tool")
    );

    final_check(&mut rsnap, ProofKind::FullCheck, CheckStatus::Passed)?;
    let verify = ProofKind::ProjectCheck("verify".to_owned());
    let bench = ProofKind::ProjectCheck("benchmark".to_owned());
    assert_eq!(
        final_check(&mut rsnap, verify, CheckStatus::Passed)?,
        Vec::new()
    );
    assert!(matches!(
        final_check(&mut rsnap, bench, CheckStatus::Passed)?.as_slice(),
        [SchedulerAction::CompleteRun { .. }]
    ));
    Ok(())
}

#[test]
fn budget_pause_cap_validation_and_owner_pause_restore() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    adv(&mut snap, owner_paused())?;
    assert_eq!(snap.paused_from, Some(RunState::Planning));
    assert_eq!(adv(&mut snap, owner_paused())?, Vec::new());
    adv(&mut snap, owner_resumed())?;
    assert_eq!(snap.state, RunState::Planning);
    assert!(adv(&mut snap, owner_resumed()).is_err());

    snap.budget.max_cost_usd = Some(1.0);
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    let card = opened_card(&adv(
        &mut snap,
        SchedulerEvent::TurnUsageRecorded {
            member: member("builder-1")?,
            usage: usage(1.5),
            member_turns: 1,
        },
    )?)?;
    assert!(matches!(
        adv(&mut snap, owner_resumed()),
        Err(CoreError::InvalidTransition { .. })
    ));
    assert!(matches!(
        resolve(&mut snap, &card, DecisionStatus::Approved, Some(-1.0)),
        Err(CoreError::InvalidConfig(_))
    ));
    for cap in [None, Some(1.5), Some(1.2)] {
        assert!(matches!(
            resolve(&mut snap, &card, DecisionStatus::Approved, cap),
            Err(CoreError::InvalidTransition { .. })
        ));
    }
    assert_eq!(
        resolve(&mut snap, &card, DecisionStatus::Approved, Some(3.0))?,
        vec![SchedulerAction::ResumeRun]
    );
    assert_eq!(snap.state, RunState::Running);
    assert_eq!(snap.budget.max_cost_usd, Some(3.0));
    Ok(())
}

#[test]
fn populated_snapshot_and_events_round_trip_through_json() -> R {
    let (snap, _) = run_with_waivable_blocker()?;
    assert!(!snap.ticket_builders.is_empty() && !snap.decisions.is_empty());
    assert!(snap.specs.iter().any(|s| s.state == SpecState::Locked));
    let back: RunSnapshot = serde_json::from_str(&serde_json::to_string(&snap)?)?;
    assert_eq!(back, snap);

    let bench = ProofKind::ProjectCheck("bench".to_owned());
    let events = vec![
        owner_paused(),
        SchedulerEvent::TicketsAppended {
            tickets: vec![ticket("t9", &["src/z.rs"], &[])?],
        },
        SchedulerEvent::CouncilJudgeSubmitted {
            round_id: "council-1".to_owned(),
            judge: member("judge-1-1")?,
            judge_family: ModelFamily::Other("mistral".to_owned()),
            findings: vec![finding(FindingSeverity::P0, "src/a.rs")],
            coverage: None,
        },
        SchedulerEvent::DecisionResolved {
            card_id: snap.decisions[0].id.clone(),
            status: DecisionStatus::Approved,
            choice: Some("Approve".to_owned()),
            note: None,
            new_max_cost_usd: Some(2.5),
            new_max_turns_per_worker: Some(50),
            reassignment: None,
            drop_judge: None,
            actor: Owner,
        },
        SchedulerEvent::FinalChecksCompleted {
            results: vec![final_res(
                &snap,
                bench,
                CheckStatus::EnvironmentFailure,
                "no gpu",
            )?],
        },
    ];
    let back: Vec<SchedulerEvent> = serde_json::from_str(&serde_json::to_string(&events)?)?;
    assert_eq!(back, events);
    Ok(())
}

fn run_random_ops(ops: Vec<u8>) -> R {
    let mut snap = snapshot(Rigour::Tweak, &[ModelFamily::Claude], &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    for op in ops {
        let _ = match op {
            0 => commit(&mut snap, "t1", 'a'),
            1 => fast_check(&mut snap, "t1", 'a', CheckStatus::Passed),
            2 => merge_with(&mut snap, "t1", 'a', 0, &BTreeMap::new()),
            3 => final_check(&mut snap, ProofKind::FullCheck, CheckStatus::Passed)
                .map_err(|e| CoreError::CorruptState(e.to_string())),
            4 => adv(&mut snap, owner_paused()),
            5 => adv(&mut snap, owner_resumed()),
            _ => adv(
                &mut snap,
                SchedulerEvent::TicketRetried {
                    ticket_id: tid("t1")?,
                    actor: Owner,
                },
            ),
        };
        if snap.state == RunState::Completed
            && (!evaluate_completion_gate(&snap.gate_input()).passed
                || snap.tickets.iter().any(|t| t.state != TicketState::Merged))
        {
            return Err("completed run violated invariant".into());
        }
    }
    Ok(())
}

proptest! {
    #[test]
    fn completed_runs_always_satisfy_the_completion_gate(ops in proptest::collection::vec(0u8..7, 1..24)) {
        let result = run_random_ops(ops);
        prop_assert!(result.is_ok(), "{:?}", result.err().map(|e| e.to_string()));
    }
}

#[test]
fn mixed_final_checks_share_card_waive_selectively_and_route_work_failure() -> R {
    let vis = ProofKind::ProjectCheck("visual".to_owned());
    let ver = ProofKind::ProjectCheck("verify".to_owned());

    let mut s1 = reach_final(Rigour::Standard, &["visual"])?;
    let b1 = vec![
        final_res(&s1, ProofKind::FullCheck, CheckStatus::MissingTool, "cargo")?,
        final_res(&s1, vis.clone(), CheckStatus::MissingTool, "node")?,
    ];
    let c1 = opened_card(&adv(
        &mut s1,
        SchedulerEvent::FinalChecksCompleted { results: b1 },
    )?)?;
    assert_eq!(s1.pending_card().ok_or("c")?.reruns.len(), 2);
    let act1 = approve_choice(&mut s1, &c1, "waive")?;
    assert!(
        act1.iter()
            .any(|a| matches!(a, SchedulerAction::StartBlindCouncil { .. }))
    );
    let w1: Vec<_> = s1.waived_checks().into_iter().map(|w| w.gate_id).collect();
    assert!(
        w1.contains(&"full_check_on_head".to_owned())
            && w1.contains(&"project_check:visual".to_owned())
    );

    let mut s2 = reach_final(Rigour::Standard, &["verify", "visual"])?;
    let b2 = vec![
        final_res(&s2, ProofKind::FullCheck, CheckStatus::Passed, "ok")?,
        final_res(&s2, ver, CheckStatus::Failed, "contract violated")?,
        final_res(&s2, vis, CheckStatus::MissingTool, "playwright")?,
    ];
    let c2 = opened_card(&adv(
        &mut s2,
        SchedulerEvent::FinalChecksCompleted { results: b2 },
    )?)?;
    assert!(
        s2.pending_card()
            .ok_or("c")?
            .body
            .contains("contract violated")
    );
    let act2 = approve_choice(&mut s2, &c2, "waive")?;
    assert_eq!(s2.waived_checks().len(), 1);
    assert!(act2.iter().any(|a| matches!(
        a,
        SchedulerAction::WakeCoordinatorException(CoordinatorException::FinalCheckFailed { check_id, .. })
            if check_id == "verify"
    )));

    let mut s3 = reach_final(Rigour::Fast, &["docs", "fmt", "lint"])?;
    let (docs, fmt, lint) = (
        ProofKind::ProjectCheck("docs".to_owned()),
        ProofKind::ProjectCheck("fmt".to_owned()),
        ProofKind::ProjectCheck("lint".to_owned()),
    );
    let b3 = vec![
        final_res(&s3, ProofKind::FullCheck, CheckStatus::Passed, "ok")?,
        final_res(&s3, docs.clone(), CheckStatus::MissingTool, "docs")?,
        final_res(&s3, fmt.clone(), CheckStatus::MissingTool, "fmt")?,
        final_res(&s3, lint, CheckStatus::Failed, "lint failed")?,
    ];
    let c3 = opened_card(&adv(
        &mut s3,
        SchedulerEvent::FinalChecksCompleted { results: b3 },
    )?)?;
    approve_choice(&mut s3, &c3, "Approve & Re-run")?;
    assert_eq!(final_check(&mut s3, docs, CheckStatus::Passed)?, Vec::new());
    assert!(matches!(
        final_check(&mut s3, fmt, CheckStatus::Passed)?.as_slice(),
        [SchedulerAction::WakeCoordinatorException(CoordinatorException::FinalCheckFailed { check_id, .. })]
            if check_id == "lint"
    ));
    Ok(())
}

#[test]
fn multi_choice_cards_refuse_bare_approve_rerun_without_waiving_and_supersede_on_terminal() -> R {
    let mut base = snapshot(Rigour::Fast, &two_families(), &[])?;
    let pre = Some(vec![ticket("t1", &["src/a.rs"], &[])?]);
    adv(
        &mut base,
        SchedulerEvent::RunLaunched {
            pre_split_tickets: pre,
        },
    )?;
    let bcard = opened_card(&adv(
        &mut base,
        SchedulerEvent::BaselineChecked {
            commit_sha: sha('0')?,
            code_tree_oid: tree('0')?,
            actor: member("broker")?,
            status: CheckStatus::Failed,
            summary: "tests failed".to_owned(),
            output: Some("test foo ... FAILED".to_owned()),
            duration_ms: 1,
            env_keys: Vec::new(),
            failure_signature: None,
            timestamp_utc: TS.to_owned(),
        },
    )?)?;
    let berr = resolve(&mut base, &bcard, DecisionStatus::Approved, None)
        .err()
        .ok_or("bare approve")?
        .to_string();
    assert!(berr.contains("Fix & Re-run Baseline") && berr.contains("Proceed with Known Failures"));

    let mut inc = reach_final(Rigour::Standard, &[])?;
    pass_final_checks(&mut inc)?;
    let rid = inc.council.as_ref().ok_or("c")?.id.clone();
    let files = vec!["src/a.rs".to_owned(), "src/b.rs".to_owned()];
    let complete = ReviewCoverage::from_submission(files.clone(), Vec::new(), &files);
    let partial = ReviewCoverage::from_submission(files, Vec::new(), &["src/a.rs".to_owned()]);
    judge_cov(&mut inc, &rid, "judge-1-1", ModelFamily::Claude, partial)?;
    let inc_card = opened_card(&judge_cov(
        &mut inc,
        &rid,
        "judge-1-2",
        ModelFamily::Gemini,
        complete.clone(),
    )?)?;
    assert!(
        resolve(&mut inc, &inc_card, DecisionStatus::Approved, None)
            .is_err_and(|e| e.to_string().contains("Re-run Judge"))
    );
    assert!(approve_choice(&mut inc, &inc_card, "Cancel Run").is_err());
    let rerun = approve_choice(&mut inc, &inc_card, "Re-run Judge")?;
    assert!(rerun.iter().any(|a| matches!(
        a,
        SchedulerAction::StartBlindCouncil { judges, followup: None, .. }
            if judges.len() == 1 && judges[0].0.as_str() == "judge-1-1"
    )));
    assert_eq!(
        judge_cov(&mut inc, &rid, "judge-1-1", ModelFamily::Claude, complete)?,
        vec![SchedulerAction::CompleteRun {
            waived_gates: Vec::new()
        }]
    );

    let mut snap = reach_final(Rigour::Standard, &[])?;
    snap.budget.max_cost_usd = Some(5.0);
    pass_final_checks(&mut snap)?;
    snap.council.as_mut().ok_or("c")?.max_fix_rounds = 0;
    judge(&mut snap, 0, vec![finding(FindingSeverity::P1, "src/a.rs")])?;
    judge(&mut snap, 1, vec![])?;
    let cc = opened_card(&audit(&mut snap, 1, "auditor-1", AuditVerdict::Confirmed)?)?;
    let cerr = resolve(&mut snap, &cc, DecisionStatus::Approved, None)
        .err()
        .ok_or("bare approve")?
        .to_string();
    assert!(cerr.contains("Grant One More Fix Round") && cerr.contains("Waive Blind Council"));
    let cost_ev = SchedulerEvent::TurnUsageRecorded {
        member: member("judge-1-1")?,
        usage: usage(10.0),
        member_turns: 1,
    };
    let cost_card = opened_card(&adv(&mut snap, cost_ev)?)?;

    let mut done = snap.clone();
    approve_choice(&mut done, &cc, "Waive Blind Council")?;
    let ca = done
        .decisions
        .iter()
        .find(|c| c.id == cost_card)
        .ok_or("cost")?;
    assert_eq!(done.state, RunState::Completed);
    assert_eq!(
        (ca.status, ca.resolution_choice.as_deref()),
        (DecisionStatus::Rejected, Some("superseded"))
    );

    let mut cancelled = snap;
    resolve(&mut cancelled, &cost_card, DecisionStatus::Rejected, None)?;
    assert_eq!(cancelled.state, RunState::Cancelled);
    assert!(cancelled.pending_card().is_none());
    assert_eq!(cancelled.waived_checks(), Vec::new());
    Ok(())
}
