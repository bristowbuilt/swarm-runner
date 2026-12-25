use crate::controls::approve_choice;
use crate::support::{
    R, adv, audit, finding, finish_ticket, judge, launch, member, opened_card, pass_final_checks,
    sha, snapshot, ticket, two_families,
};
use swarm_core::council::{
    AuditVerdict::{Confirmed, Duplicate},
    CouncilOutcome,
    FindingSeverity::{self, P0, P1},
    PriorCouncilFinding, confirmed_blocking_blind_summary,
};
use swarm_core::error::CoreError;
use swarm_core::scheduler::{Actor, RunSnapshot, RunState, SchedulerAction, SchedulerEvent};
use swarm_core::types::{
    ModelFamily::{self, Claude, Gemini, OpenAi},
    Rigour,
};

fn council(done: u32, max: u32) -> R<RunSnapshot> {
    let mut snap = snapshot(Rigour::Standard, &two_families(), &[])?;
    snap.budget.max_council_fix_rounds = Some(max);
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    finish_ticket(&mut snap, "t1", "unused", '1')?;
    snap.completed_council_fix_rounds = done;
    if done > 0 {
        snap.prev_council_head = Some(sha('5')?);
        snap.prev_council_findings = vec![prior(P0, " ./src//a.rs ")];
    }
    pass_final_checks(&mut snap)?;
    Ok(snap)
}

fn prior(severity: FindingSeverity, path: &str) -> PriorCouncilFinding {
    PriorCouncilFinding {
        severity,
        file_path: path.into(),
        summary: "prior".into(),
        audit_note: None,
    }
}

#[test]
fn duplicate_round_trip_passes_and_allows_agent_audit_rerun() -> R {
    assert_eq!(serde_json::to_string(&Duplicate)?, r#""duplicate""#);
    assert_eq!(
        serde_json::from_str::<swarm_core::council::AuditVerdict>(r#""duplicate""#)?,
        Duplicate
    );
    let mut snap = council(2, 3)?;
    judge(
        &mut snap,
        0,
        vec![finding(P0, "src/a.rs"), finding(P1, "src/b.rs")],
    )?;
    judge(&mut snap, 1, vec![])?;
    let action = SchedulerAction::StartTraceAudit {
        round_id: "council-1".into(),
        finding_ids: vec![1],
    };
    adv(
        &mut snap,
        SchedulerEvent::StepRecorded {
            step: "turn-90".into(),
            action: action.clone(),
        },
    )?;
    let mut blocked = snap.clone();
    let rerun = SchedulerEvent::StepRerunRequested {
        step_id: "turn-90".into(),
        actor: Actor::Agent,
        inflight: vec![],
    };
    audit(&mut blocked, 1, "auditor-1", Confirmed)?;
    assert!(adv(&mut blocked, rerun.clone()).is_err());
    audit(&mut snap, 1, "auditor-1", Duplicate)?;
    assert_eq!(adv(&mut snap, rerun)?, vec![action]);
    audit(&mut snap, 1, "auditor-1", Duplicate)?;
    audit(&mut snap, 2, "auditor-1", Duplicate)?;
    let round = snap.council.as_ref().ok_or("round")?;
    assert_eq!(confirmed_blocking_blind_summary(round), Vec::new());
    assert!(matches!(round.evaluate(), CouncilOutcome::Passed { .. }));
    assert_eq!(snap.state, RunState::Completed);
    Ok(())
}

fn rotation(id: &str, seat: &str, from_family: ModelFamily) -> R<SchedulerEvent> {
    Ok(SchedulerEvent::CouncilJudgeFamilyRotated {
        round_id: id.into(),
        judge: member(seat)?,
        from_family,
        to_family: OpenAi,
    })
}

fn rejected(snap: &mut RunSnapshot, event: SchedulerEvent) {
    let before = snap.council.clone();
    assert!(matches!(
        adv(snap, event),
        Err(CoreError::InvalidTransition { .. })
    ));
    assert_eq!(snap.council, before);
}

#[test]
fn rotation_validates_and_serializes_competing_seats_atomically() -> R {
    let mut snap = council(0, 3)?;
    let id = "council-1";
    let first = "judge-1-1";
    let event = rotation(id, first, Claude)?;
    snap.state = RunState::FinalVerification;
    rejected(&mut snap, event.clone());
    snap.state = RunState::BlindCouncil;
    rejected(&mut snap, rotation("old", first, Claude)?);
    let before = snap.council.clone();
    assert!(matches!(
        adv(&mut snap, rotation(id, "judge-1-9", Claude)?),
        Err(CoreError::InvalidTransition { event, .. }) if event == "CouncilJudgeFamilyRotated"
    ));
    assert_eq!(snap.council, before);
    rejected(&mut snap, rotation(id, first, Gemini)?);
    let mut submitted = snap.clone();
    judge(&mut submitted, 0, vec![])?;
    rejected(&mut submitted, event.clone());
    assert_eq!(adv(&mut snap, event)?, Vec::new());
    rejected(&mut snap, rotation(id, "judge-1-2", Gemini)?);
    let round = snap.council.as_ref().ok_or("round")?;
    assert_eq!(
        round.expected_judges,
        vec![(member(first)?, OpenAi), (member("judge-1-2")?, Gemini)]
    );
    assert!(!round.degraded_single_family);
    judge(&mut snap, 0, vec![finding(P1, "src/a.rs")])?;
    assert_eq!(
        snap.council.as_ref().ok_or("round")?.findings[0].judge_family,
        OpenAi
    );
    Ok(())
}

#[test]
fn rotation_discards_only_replaced_seat_progress() -> R {
    let mut snap = council(0, 3)?;
    let round = snap.council.as_ref().ok_or("round")?;
    for (step, seat) in ["turn-1", "turn-2"].into_iter().zip(&round.expected_judges) {
        snap.step_reruns.insert(
            step.into(),
            SchedulerAction::StartBlindCouncil {
                round_id: round.id.clone(),
                plan: swarm_core::council::CouncilPlan::from_healthy_families(
                    &snap.healthy_families,
                )?,
                judges: vec![seat.clone()],
                head_sha: round.head_sha.clone(),
                code_tree_oid: round.code_tree_oid.clone(),
                followup: Some(swarm_core::scheduler::JudgeFollowup {
                    covered_files: vec!["src/a.rs".into()],
                    findings: vec![finding(P1, "src/a.rs")],
                    followup_round: 1,
                    ignored_unshown_claims: vec![],
                }),
            },
        );
    }
    let fault = SchedulerEvent::TurnFailed {
        member: member("judge-1-1")?,
        step: "turn-3".into(),
        model: "anthropic/sonnet".into(),
        status: swarm_core::ports::TurnStatus::QuotaExhausted,
        error: "quota exhausted".into(),
        rerun: snap.step_reruns["turn-1"].clone(),
    };
    let card = opened_card(&adv(&mut snap, fault)?)?;
    approve_choice(&mut snap, &card, "Approve & Re-run")?;
    let progress = |s: &RunSnapshot| {
        s.decisions.iter().any(|c| {
            c.id == card
                && matches!(
                    &c.reruns[0].action,
                    SchedulerAction::StartBlindCouncil {
                        followup: Some(_),
                        ..
                    }
                )
        })
    };
    assert!(progress(&snap));
    adv(&mut snap, rotation("council-1", "judge-1-1", Claude)?)?;
    assert!(!progress(&snap));
    assert!(matches!(
        &snap.step_reruns["turn-1"],
        SchedulerAction::StartBlindCouncil { followup: None, .. }
    ));
    assert!(matches!(
        &snap.step_reruns["turn-2"],
        SchedulerAction::StartBlindCouncil {
            followup: Some(_),
            ..
        }
    ));
    Ok(())
}
