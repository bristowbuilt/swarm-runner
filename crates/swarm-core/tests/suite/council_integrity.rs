//! Blind-council fix recovery (bounces, escalation, append rejection) and the single-family
//! auto-pass block.

use swarm_core::council::{AuditVerdict, CouncilOutcome, CouncilStatus, FindingSeverity};
use swarm_core::gates::{DecisionKind, ProofKind, ProofRecord};
use swarm_core::ports::CheckStatus;
use swarm_core::scheduler::{
    CoordinatorException, PauseReason, RunSnapshot, RunState, SchedulerAction, SchedulerEvent,
};
use swarm_core::types::{ModelFamily, Rigour};

use crate::controls::approve_choice;
use crate::support::{
    R, TS, adv, audit, finding, finish_ticket, judge, launch, member, no_coordinator_wake,
    opened_card, pass_final_checks, sha, snapshot, three_families, ticket, tree, two_families,
};

/// A council with one confirmed P1 finding, awaiting its fix (`Fixing`).
fn fixing(families: &[ModelFamily], max_fix_rounds: u32) -> R<RunSnapshot> {
    let mut snap = snapshot(Rigour::Standard, families, &[])?;
    snap.budget.max_council_fix_rounds = Some(max_fix_rounds);
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    finish_ticket(&mut snap, "t1", "unused", '1')?;
    pass_final_checks(&mut snap)?;
    judge(&mut snap, 0, vec![finding(FindingSeverity::P1, "src/a.rs")])?;
    let n = snap
        .council
        .as_ref()
        .ok_or("no council")?
        .expected_judges
        .len();
    for idx in 1..n {
        judge(&mut snap, idx, vec![])?;
    }
    audit(&mut snap, 1, "auditor-1", AuditVerdict::Confirmed)?;
    assert_eq!(
        snap.council.as_ref().map(|c| c.status),
        Some(CouncilStatus::Fixing)
    );
    Ok(snap)
}

fn bounce(
    snap: &mut RunSnapshot,
    detail: &str,
    check: Option<ProofRecord>,
) -> R<Vec<SchedulerAction>> {
    let round_id = snap.council.as_ref().ok_or("no council")?.id.clone();
    Ok(adv(
        snap,
        SchedulerEvent::CouncilFixBounced {
            round_id,
            detail: detail.to_owned(),
            head: None,
            check,
        },
    )?)
}

fn proof(status: CheckStatus) -> R<ProofRecord> {
    Ok(ProofRecord {
        ticket_id: None,
        kind: ProofKind::FullCheck,
        commit_sha: sha('9')?,
        code_tree_oid: tree('9')?,
        actor: member("broker")?,
        passed: false,
        status,
        summary: "fix check".to_owned(),
        output: None,
        duration_ms: 0,
        env_keys: Vec::new(),
        inherited_from_baseline: false,
        created_at_utc: TS.to_owned(),
    })
}

#[test]
fn non_environment_bounces_retry_with_feedback_without_waking_the_coordinator() -> R {
    for check in [None, Some(proof(CheckStatus::Failed)?)] {
        let mut snap = fixing(&three_families(), 2)?;
        let actions = bounce(&mut snap, "the fix broke the path fence: x", check)?;
        assert!(no_coordinator_wake(&actions), "{actions:?}");
        assert!(matches!(
            actions.as_slice(),
            [SchedulerAction::StartCouncilFixRound {
                confirmed_finding_ids, head: None, bounce_feedback: Some(fb), ..
            }] if confirmed_finding_ids == &[1] && fb.contains("path fence")
        ));
        let round = snap.council.as_ref().ok_or("no council")?;
        assert_eq!((round.fix_round, round.status), (1, CouncilStatus::Fixing));
        assert_eq!(snap.state, RunState::BlindCouncil);
    }
    Ok(())
}

#[test]
fn exhausted_bounces_escalate_with_card_and_grant_restarts_the_fix() -> R {
    let state = |s: &RunSnapshot| {
        s.council
            .as_ref()
            .map(|c| (c.fix_round, c.max_fix_rounds, c.status))
    };
    // max_fix_rounds = 1: initial fix attempt is #1, so the first bounce exhausts the cap.
    let mut snap = fixing(&three_families(), 1)?;
    let actions = bounce(&mut snap, "the fix changed nothing", None)?;
    assert!(no_coordinator_wake(&actions), "{actions:?}");
    let card_id = opened_card(&actions)?;
    assert_eq!(state(&snap), Some((1, 1, CouncilStatus::Escalated)));
    assert_eq!(snap.pause_reason, Some(PauseReason::CouncilEscalated));
    let card = snap.pending_card().ok_or("no card")?.clone();
    assert_eq!(card.kind, DecisionKind::CouncilEscalation);
    assert!(card.body.contains("[1]") && card.body.contains("the fix changed nothing"));
    assert_eq!(
        card.options,
        vec![
            "Grant One More Fix Round",
            "Re-run Judges",
            "Waive Blind Council",
            "Cancel Run"
        ]
    );
    let granted = approve_choice(&mut snap, &card_id, "Grant One More Fix Round")?;
    assert!(granted.iter().any(|a| matches!(
        a,
        SchedulerAction::StartCouncilFixRound { confirmed_finding_ids, .. }
            if confirmed_finding_ids == &[1]
    )));
    assert_eq!(state(&snap), Some((1, 2, CouncilStatus::Fixing)));
    // Bouncing the granted attempt hits the new cap of 2 and escalates again.
    opened_card(&bounce(&mut snap, "still broken", None)?)?;
    assert_eq!(state(&snap), Some((2, 2, CouncilStatus::Escalated)));

    // max_fix_rounds = 2: first bounce retries with feedback, second bounce escalates (2 total).
    let mut two_snap = fixing(&three_families(), 2)?;
    let retry = bounce(&mut two_snap, "merge conflict", None)?;
    assert!(matches!(
        retry.as_slice(),
        [SchedulerAction::StartCouncilFixRound {
            confirmed_finding_ids, head: None, bounce_feedback: Some(fb), ..
        }] if confirmed_finding_ids == &[1] && fb == "merge conflict"
    ));
    assert_eq!(state(&two_snap), Some((1, 2, CouncilStatus::Fixing)));
    opened_card(&bounce(&mut two_snap, "second failure", None)?)?;
    assert_eq!(state(&two_snap), Some((2, 2, CouncilStatus::Escalated)));
    Ok(())
}

#[test]
fn environment_bounce_pauses_and_relands_same_head_unchanged() -> R {
    let mut snap = fixing(&three_families(), 2)?;
    let round_id = snap.council.as_ref().ok_or("no council")?.id.clone();
    let head = Some(sha('8')?);
    let actions = adv(
        &mut snap,
        SchedulerEvent::CouncilFixBounced {
            round_id: round_id.clone(),
            detail: "env".to_owned(),
            head: head.clone(),
            check: Some(proof(CheckStatus::EnvironmentFailure)?),
        },
    )?;
    assert!(no_coordinator_wake(&actions), "{actions:?}");
    opened_card(&actions)?;
    assert_eq!(snap.pause_reason, Some(PauseReason::EnvironmentFault));
    assert_eq!(snap.council.as_ref().map(|c| c.fix_round), Some(0));
    let reruns: Vec<_> = snap
        .decisions
        .iter()
        .flat_map(|c| c.reruns.iter().map(|r| r.action.clone()))
        .collect();
    assert!(reruns.contains(&SchedulerAction::StartCouncilFixRound {
        round_id,
        confirmed_finding_ids: vec![1],
        head,
        bounce_feedback: None,
    }));
    assert!(!actions.iter().any(|a| matches!(
        a,
        SchedulerAction::WakeCoordinatorException(CoordinatorException::FinalCheckFailed { .. })
    )));
    Ok(())
}

#[test]
fn tickets_appended_is_rejected_while_fixing_and_keeps_findings() -> R {
    let mut snap = fixing(&three_families(), 2)?;
    let append = SchedulerEvent::TicketsAppended {
        tickets: vec![ticket("t2", &["src/b.rs"], &[])?],
    };
    assert!(adv(&mut snap, append).is_err());
    let round = snap.council.as_ref().ok_or("council wiped")?;
    assert_eq!(round.status, CouncilStatus::Fixing);
    assert_eq!(round.findings.len(), 1);
    assert_eq!(snap.state, RunState::BlindCouncil);
    Ok(())
}

fn council_with(families: &[ModelFamily]) -> R<RunSnapshot> {
    let mut snap = snapshot(Rigour::Standard, families, &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    finish_ticket(&mut snap, "t1", "unused", '1')?;
    pass_final_checks(&mut snap)?;
    Ok(snap)
}

#[test]
fn multi_family_councils_auto_complete_without_findings() -> R {
    let distinct = [
        ModelFamily::Claude,
        ModelFamily::Gemini,
        ModelFamily::OpenAi,
    ];
    for families in [two_families(), three_families(), distinct.to_vec()] {
        let mut snap = council_with(&families)?;
        let n = snap
            .council
            .as_ref()
            .ok_or("no council")?
            .expected_judges
            .len();
        assert!(n >= 2);
        let mut last = Vec::new();
        for idx in 0..n {
            last = judge(&mut snap, idx, vec![])?;
        }
        assert!(
            last.iter()
                .any(|a| matches!(a, SchedulerAction::CompleteRun { .. })),
            "{last:?}"
        );
        assert_eq!(snap.state, RunState::Completed);
    }
    Ok(())
}

#[test]
fn single_family_council_pauses_on_card_until_waived_or_rerun() -> R {
    let mut snap = council_with(&[ModelFamily::Gemini])?;
    let done = judge(&mut snap, 0, vec![])?;
    let card_id = opened_card(&done)?;
    assert!(
        !done
            .iter()
            .any(|a| matches!(a, SchedulerAction::CompleteRun { .. }))
    );
    assert_eq!(snap.state, RunState::Paused);
    assert_eq!(snap.pause_reason, Some(PauseReason::CouncilEscalated));
    let card = snap.pending_card().ok_or("no card")?.clone();
    assert_eq!(card.gate_id.as_deref(), Some("blind_council_passed"));
    assert!(
        card.body.contains("same model family as the builders"),
        "{}",
        card.body
    );
    assert_eq!(
        card.options,
        vec!["Re-run Judges", "Waive Blind Council", "Cancel Run"]
    );

    // Re-run with a still-single-family pool starts a fresh round and pauses again.
    let mut rerun = snap.clone();
    let started = approve_choice(&mut rerun, &card_id, "Re-run Judges")?;
    assert!(
        started
            .iter()
            .any(|a| matches!(a, SchedulerAction::StartBlindCouncil { .. }))
    );
    assert_eq!(
        rerun.council.as_ref().map(|c| c.id.as_str()),
        Some("council-2")
    );
    let again = judge(&mut rerun, 0, vec![])?;
    opened_card(&again)?;

    let waived = approve_choice(&mut snap, &card_id, "Waive Blind Council")?;
    assert!(waived.iter().any(|a| matches!(
        a,
        SchedulerAction::CompleteRun { waived_gates } if waived_gates.iter().any(|g| g == "blind_council_passed")
    )));
    assert_eq!(snap.state, RunState::Completed);
    Ok(())
}

#[test]
fn reduced_three_to_one_council_pauses_instead_of_passing() -> R {
    let distinct = [
        ModelFamily::Claude,
        ModelFamily::Gemini,
        ModelFamily::OpenAi,
    ];
    let mut snap = council_with(&distinct)?;
    let round = snap.council.as_mut().ok_or("no council")?;
    // Owner dropped two judges: only one active judge and family remain.
    round.expected_judges.truncate(1);
    round.submitted_judges.clear();
    round.degraded_single_family = true;
    round
        .dropped_judges
        .push(swarm_core::controls::DroppedJudge {
            member: member("judge-1-2")?,
            family: ModelFamily::Gemini,
            reason: Some("quota".to_owned()),
        });
    let done = judge(&mut snap, 0, vec![])?;
    opened_card(&done)?;
    assert_eq!(snap.state, RunState::Paused);
    assert!(
        snap.pending_card()
            .ok_or("no card")?
            .body
            .contains("single family"),
    );
    Ok(())
}

#[test]
fn reduced_three_to_two_distinct_family_council_auto_completes() -> R {
    let distinct = [
        ModelFamily::Claude,
        ModelFamily::Gemini,
        ModelFamily::OpenAi,
    ];
    let mut snap = council_with(&distinct)?;
    let round = snap.council.as_mut().ok_or("no council")?;
    let dropped = round
        .expected_judges
        .get(2)
        .ok_or("no third judge")?
        .0
        .clone();
    let after_drop = round.drop_judge(&dropped, Some("quota".to_owned()))?;
    assert_eq!(after_drop, CouncilOutcome::WaitingForJudges);
    assert_eq!(round.expected_judges.len(), 2);
    assert!(round.is_reduced());
    assert!(!round.degraded_single_family);

    let first = judge(&mut snap, 0, vec![])?;
    assert!(first.is_empty(), "{first:?}");
    let done = judge(&mut snap, 1, vec![])?;
    assert!(
        !done
            .iter()
            .any(|a| matches!(a, SchedulerAction::OpenDecisionCard { .. })),
        "3->2 distinct-family council must not pause: {done:?}"
    );
    assert!(
        done.iter().any(|a| matches!(
            a,
            SchedulerAction::CompleteRun { waived_gates } if waived_gates.is_empty()
        )),
        "expected unwaived CompleteRun, got {done:?}"
    );
    assert_eq!(snap.state, RunState::Completed);
    assert_eq!(snap.pause_reason, None);
    assert!(snap.pending_card().is_none());
    let round = snap.council.as_ref().ok_or("no council")?;
    assert_eq!(round.status, CouncilStatus::Passed);
    assert!(round.is_reduced());
    assert!(!round.degraded_single_family);
    Ok(())
}

#[test]
fn environment_bounce_on_final_fix_attempt_preserves_confirmed_ids() -> R {
    let mut snap = fixing(&three_families(), 1)?;
    let round = snap.council.as_mut().ok_or("no council")?;
    round.fix_round = round.max_fix_rounds;
    let round_id = round.id.clone();
    let head = Some(sha('9')?);
    let actions = adv(
        &mut snap,
        SchedulerEvent::CouncilFixBounced {
            round_id: round_id.clone(),
            detail: "env".to_owned(),
            head: head.clone(),
            check: Some(proof(CheckStatus::EnvironmentFailure)?),
        },
    )?;
    assert!(no_coordinator_wake(&actions), "{actions:?}");
    opened_card(&actions)?;
    assert_eq!(snap.pause_reason, Some(PauseReason::EnvironmentFault));
    let reruns: Vec<_> = snap
        .decisions
        .iter()
        .flat_map(|c| c.reruns.iter().map(|r| r.action.clone()))
        .collect();
    assert!(reruns.contains(&SchedulerAction::StartCouncilFixRound {
        round_id,
        confirmed_finding_ids: vec![1],
        head,
        bounce_feedback: None,
    }));
    Ok(())
}

#[test]
fn appended_ticket_strips_already_merged_deps_under_standard() -> R {
    let mut snap = snapshot(Rigour::Standard, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    finish_ticket(&mut snap, "t1", "unused", '1')?;
    // Simulate a late append referencing already-merged leaf `t1`.
    let actions = adv(
        &mut snap,
        SchedulerEvent::TicketsAppended {
            tickets: vec![ticket("t2", &["src/b.rs"], &["t1"])?],
        },
    )?;
    assert_eq!(
        snap.tickets
            .iter()
            .find(|t| t.id.as_str() == "t2")
            .ok_or("missing t2")?
            .depends_on,
        Vec::<swarm_core::ids::TicketId>::new()
    );
    assert!(actions.contains(&SchedulerAction::DispatchBuilder {
        ticket_id: crate::support::tid("t2")?,
    }));
    finish_ticket(&mut snap, "t2", "unused", '2')?;
    pass_final_checks(&mut snap)?;
    let done = judge(&mut snap, 0, vec![])?;
    assert!(
        !done
            .iter()
            .any(|a| matches!(a, SchedulerAction::CompleteRun { .. }))
    );
    let completed = judge(&mut snap, 1, vec![])?;
    assert!(
        completed
            .iter()
            .any(|a| matches!(a, SchedulerAction::CompleteRun { .. }))
    );
    assert_eq!(snap.state, RunState::Completed);
    Ok(())
}

#[test]
fn reset_judge_from_auditing_clears_stale_audit_verdicts_and_reaudits() -> R {
    let mut snap = council_with(&two_families())?;
    let round = snap.council.as_ref().ok_or("no council")?;
    let (rid, j0, (j1, j1_fam)) = (
        round.id.clone(),
        round.expected_judges[0].0.clone(),
        round.expected_judges[1].clone(),
    );
    let step_act = SchedulerAction::StartBlindCouncil {
        round_id: rid.clone(),
        plan: swarm_core::council::CouncilPlan::TwoJudgeCrossFamily(
            ModelFamily::Claude,
            ModelFamily::Gemini,
        ),
        judges: vec![(j1.clone(), j1_fam)],
        head_sha: snap.run_root_head.clone().ok_or("head")?,
        code_tree_oid: snap.code_tree_oid.clone().ok_or("tree")?,
        followup: None,
    };
    snap.step_reruns.insert("turn-j1".to_owned(), step_act);
    judge(&mut snap, 0, vec![finding(FindingSeverity::P1, "src/a.rs")])?;
    judge(&mut snap, 1, vec![finding(FindingSeverity::P1, "src/b.rs")])?;
    for ev in [
        SchedulerEvent::CouncilAuditSubmitted {
            round_id: rid.clone(),
            finding_id: 1,
            auditor: member("auditor-1")?,
            verdict: AuditVerdict::FalsePositive,
            note: Some("duplicate_of: 2".to_owned()),
        },
        SchedulerEvent::StepRerunRequested {
            step_id: "turn-j1".to_owned(),
            actor: swarm_core::controls::Actor::Owner,
            inflight: Vec::new(),
        },
    ] {
        adv(&mut snap, ev)?;
    }
    let round = snap.council.as_ref().ok_or("no council")?;
    assert_eq!(round.status, CouncilStatus::Judging);
    assert!(round.submitted_judges.contains(&j0) && !round.submitted_judges.contains(&j1));
    let [f1] = round.findings.as_slice() else {
        return Err("expected 1 surviving finding".into());
    };
    assert_eq!(
        (f1.id, &f1.auditor, f1.audit_verdict, &f1.audit_note),
        (1, &None, None, &None)
    );
    assert_eq!(
        judge(&mut snap, 1, vec![])?,
        vec![SchedulerAction::StartTraceAudit {
            round_id: rid,
            finding_ids: vec![1]
        }]
    );
    Ok(())
}
