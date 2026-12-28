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
    let before = snap.clone();
    assert!(matches!(
        adv(snap, event),
        Err(CoreError::InvalidTransition { .. })
    ));
    assert_eq!(snap, &before);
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
                    assessments: swarm_core::delivery::Assessments::default(),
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

#[test]
fn summary_separates_verdicts_and_advisories() -> R {
    use swarm_core::council::{
        AuditVerdict::{FalsePositive, OutOfScope},
        CouncilRoundSummary,
    };
    let mut snap = council(0, 3)?;
    judge(
        &mut snap,
        0,
        [P0, P1, P0, P1, P0, FindingSeverity::P2, P1]
            .into_iter()
            .map(|s| finding(s, "a"))
            .collect(),
    )?;
    judge(&mut snap, 1, vec![])?;
    audit(&mut snap, 1, "auditor-1", Confirmed)?;
    assert_eq!(
        snap.council.as_ref().ok_or("round")?.summary(),
        CouncilRoundSummary {
            raw_reports: 7,
            confirmed_blockers: 1,
            confirmed_p0: 1,
            advisories: 1,
            pending_audits: 5,
            ..CouncilRoundSummary::default()
        }
    );
    for (id, verdict) in (2..).zip([Confirmed, Duplicate, FalsePositive, OutOfScope]) {
        audit(&mut snap, id, "auditor-1", verdict)?;
    }
    assert_eq!(
        snap.council.ok_or("round")?.summary(),
        CouncilRoundSummary {
            raw_reports: 7,
            confirmed_blockers: 2,
            confirmed_p0: 1,
            confirmed_p1: 1,
            duplicates: 1,
            false_positives: 1,
            out_of_scope: 1,
            advisories: 1,
            pending_audits: 1
        }
    );
    Ok(())
}

#[test]
fn scope_wire_names_and_legacy_defaults() -> R {
    use swarm_core::council::{CouncilRound, CouncilScopeDisposition as Scope};
    for (scope, name) in [
        (Scope::InitialFull, "initial_full"),
        (Scope::Scoped, "scoped"),
        (
            Scope::FallbackMissingPreviousHead,
            "fallback_missing_previous_head",
        ),
        (Scope::FallbackIdenticalHead, "fallback_identical_head"),
        (Scope::FallbackNonAncestor, "fallback_non_ancestor"),
        (
            Scope::FallbackAncestryCheckFailed,
            "fallback_ancestry_check_failed",
        ),
    ] {
        assert_eq!(serde_json::to_value(scope)?, name);
        assert_eq!(serde_json::from_value::<Scope>(name.into())?, scope);
    }
    let wire = serde_json::to_value(council(0, 3)?)?;
    assert!(wire.get("unresolved_defects").is_none());
    assert_eq!(
        serde_json::from_value::<RunSnapshot>(wire.clone())?.unresolved_defects,
        Vec::new()
    );
    let round = serde_json::from_value::<CouncilRound>(wire["council"].clone())?;
    assert_eq!(round.scope_disposition, None);
    assert!(
        serde_json::to_value(round)?
            .get("scope_disposition")
            .is_none()
    );
    Ok(())
}

#[test]
fn scope_is_write_once_for_active_round() -> R {
    use swarm_core::council::CouncilScopeDisposition::{FallbackNonAncestor, Scoped};
    let event = |id: &str, disposition, scope_base_sha| SchedulerEvent::CouncilScopeRecorded {
        round_id: id.into(),
        disposition,
        scope_base_sha,
    };
    let mut snap = council(1, 3)?;
    let id = "council-1";
    let scoped = event(id, Scoped, None);
    let fallback = event(id, FallbackNonAncestor, None);
    snap.state = RunState::FinalVerification;
    rejected(&mut snap, fallback.clone());
    snap.state = RunState::BlindCouncil;
    rejected(&mut snap, event("old", Scoped, None));
    let mut full = snap.clone();
    adv(&mut full, fallback.clone())?;
    let round = full.council.ok_or("round")?;
    assert_eq!(round.scope_disposition, Some(FallbackNonAncestor));
    assert_eq!(round.scope_base_sha, None);
    assert_eq!(adv(&mut snap, scoped.clone())?, Vec::new());
    let saved = snap.council.clone().ok_or("round")?;
    assert_eq!(saved.scope_disposition, Some(Scoped));
    assert_eq!(saved.scope_base_sha, Some(sha('5')?));
    adv(&mut snap, scoped)?;
    rejected(&mut snap, fallback);
    rejected(&mut snap, event(id, Scoped, Some(sha('6')?)));
    assert_eq!(snap.council, Some(saved));
    let mut unset = council(0, 3)?;
    adv(&mut unset, event(id, Scoped, Some(sha('6')?)))?;
    assert_eq!(
        unset.council.ok_or("round")?.scope_base_sha,
        Some(sha('6')?)
    );
    Ok(())
}

#[test]
fn unresolved_lineage_survives_append_until_clean_pass() -> R {
    use swarm_core::types::MAX_COUNCIL_FIX_ROUNDS_LIMIT as LIMIT;
    let mut snap = council(LIMIT, LIMIT)?;
    let mut input = finding(P1, "src/a.rs");
    input.summary = "x".repeat(501);
    judge(&mut snap, 0, vec![input.clone(); 21])?;
    judge(&mut snap, 1, vec![])?;
    for id in 1..=21 {
        audit(&mut snap, id, "auditor-1", Confirmed)?;
    }
    assert_eq!(snap.state, RunState::Completed);
    assert_eq!(snap.unresolved_defects.len(), 21);
    for (id, d) in (1..).zip(&snap.unresolved_defects) {
        assert_eq!(d.origin_run_id, snap.run_id);
        assert_eq!(d.round_id, "council-1");
        assert_eq!(d.finding_id, id);
        assert_eq!(d.severity, P1);
        assert_eq!(d.file_path, input.file_path);
        assert_eq!(d.summary, input.summary);
    }
    let mut next = council(0, 3)?;
    next.run_id = swarm_core::ids::RunId::parse("replacement")?;
    next.unresolved_defects.clone_from(&snap.unresolved_defects);
    adv(
        &mut next,
        SchedulerEvent::TicketsAppended {
            tickets: vec![ticket("t2", &["src/b.rs"], &[])?],
        },
    )?;
    assert_eq!(next.unresolved_defects, snap.unresolved_defects);
    finish_ticket(&mut next, "t2", "unused", '2')?;
    pass_final_checks(&mut next)?;
    // The additional ticket changes b. The original a must still be covered by both judges.
    let paths = &["src/a.rs", "src/b.rs"];
    crate::support::judge_reviewed(&mut next, 0, vec![], paths)?;
    let mut missed = next.clone();
    crate::support::judge_reviewed(&mut missed, 1, vec![], &["src/b.rs"])?;
    assert_eq!(missed.unresolved_defects, snap.unresolved_defects);
    crate::support::judge_reviewed(&mut next, 1, vec![], paths)?;
    assert_eq!(next.state, RunState::Completed);
    assert_eq!(next.unresolved_defects, Vec::new());

    let mut escalated = council(LIMIT, LIMIT)?;
    escalated.run_id = next.run_id;
    escalated
        .unresolved_defects
        .push(snap.unresolved_defects[0].clone());
    judge(&mut escalated, 0, vec![finding(P0, "a"), finding(P1, "b")])?;
    judge(&mut escalated, 1, vec![])?;
    audit(&mut escalated, 1, "auditor-1", Confirmed)?;
    audit(&mut escalated, 2, "auditor-1", Confirmed)?;
    assert_eq!(escalated.state, RunState::Paused);
    assert_eq!(
        escalated
            .unresolved_defects
            .iter()
            .map(|d| d.severity)
            .collect::<Vec<_>>(),
        [P1, P0, P1]
    );
    Ok(())
}

#[test]
fn ordinary_repair_records_confirmed_blockers_before_dispatch() -> R {
    let mut snap = council(0, 3)?;
    judge(&mut snap, 0, vec![finding(P1, "a"), finding(P0, "b")])?;
    judge(&mut snap, 1, vec![])?;
    audit(&mut snap, 1, "auditor-1", Duplicate)?;
    let actions = audit(&mut snap, 2, "auditor-1", Confirmed)?;
    assert!(matches!(
        actions.as_slice(),
        [SchedulerAction::StartCouncilFixRound { .. }]
    ));
    assert_eq!(snap.unresolved_defects.len(), 1);
    assert_eq!(snap.unresolved_defects[0].finding_id, 2);
    Ok(())
}
