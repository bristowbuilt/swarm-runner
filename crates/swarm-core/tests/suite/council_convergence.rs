//! The council fix loop always ends: after the last fix round leftover P1s ship as listed
//! follow-ups, while a P0 still stops the run for the owner.

use swarm_core::council::{AuditVerdict, CouncilStatus, FindingSeverity, ReviewCoverage};
use swarm_core::gates::DecisionStatus;
use swarm_core::scheduler::{RunSnapshot, RunState, SchedulerAction, SchedulerEvent};
use swarm_core::types::{MAX_COUNCIL_FIX_ROUNDS_LIMIT, ModelFamily, Rigour};

use crate::controls::approve_choice;
use crate::support::{
    R, adv, audit, finding, finish_ticket, judge, launch, locked_hashes, opened_card,
    pass_final_checks, run_root, snapshot, ticket, two_families,
};

/// A council on its `fix_round`-th review with one finding per severity, all awaiting audit.
fn reviewed(fix_round: u32, severities: &[FindingSeverity]) -> R<RunSnapshot> {
    let mut snap = snapshot(Rigour::Standard, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    finish_ticket(&mut snap, "t1", "unused", '1')?;
    pass_final_checks(&mut snap)?;
    snap.council.as_mut().ok_or("no council")?.fix_round = fix_round;
    let findings = severities.iter().map(|s| finding(*s, "src/a.rs")).collect();
    judge(&mut snap, 0, findings)?;
    judge(&mut snap, 1, vec![])?;
    Ok(snap)
}

/// A fix that fails for a new reason each time, so only the round limit stops it.
fn bounce(snap: &mut RunSnapshot) -> R<Vec<SchedulerAction>> {
    let detail = format!("conflicts in part {}", snap.repair_attempts.len());
    let round_id = snap.council.as_ref().ok_or("no council")?.id.clone();
    Ok(adv(
        snap,
        SchedulerEvent::CouncilFixBounced {
            round_id,
            detail,
            head: None,
            check: None,
        },
    )?)
}

fn assert_shipped_with(snap: &RunSnapshot, actions: &[SchedulerAction], open: &[u64]) -> R {
    assert_eq!(
        actions,
        [SchedulerAction::CompleteRun {
            waived_gates: Vec::new()
        }]
    );
    assert_eq!(snap.state, RunState::Completed);
    let round = snap.council.as_ref().ok_or("no council")?;
    assert_eq!(round.status, CouncilStatus::Passed);
    let ids: Vec<u64> = round.open_findings().iter().map(|f| f.id).collect();
    assert_eq!(ids, open);
    Ok(())
}

#[test]
fn leftover_p1s_ship_only_after_the_last_fix_round() -> R {
    let mut early = reviewed(MAX_COUNCIL_FIX_ROUNDS_LIMIT - 1, &[FindingSeverity::P1])?;
    let actions = audit(&mut early, 1, "auditor-1", AuditVerdict::Confirmed)?;
    assert!(matches!(
        actions.as_slice(),
        [SchedulerAction::StartCouncilFixRound { .. }]
    ));
    let open = early.council.as_ref().map(|c| c.open_findings().len());
    assert_eq!(open, Some(0));

    let two = [FindingSeverity::P1, FindingSeverity::P1];
    let mut last = reviewed(MAX_COUNCIL_FIX_ROUNDS_LIMIT, &two)?;
    audit(&mut last, 1, "auditor-1", AuditVerdict::FalsePositive)?;
    let actions = audit(&mut last, 2, "auditor-1", AuditVerdict::Confirmed)?;
    assert_shipped_with(&last, &actions, &[2])
}

#[test]
fn a_p0_after_the_last_fix_round_stops_the_run_without_offering_another() -> R {
    let mixed = [FindingSeverity::P1, FindingSeverity::P0];
    let mut snap = reviewed(MAX_COUNCIL_FIX_ROUNDS_LIMIT, &mixed)?;
    audit(&mut snap, 1, "auditor-1", AuditVerdict::Confirmed)?;
    let actions = audit(&mut snap, 2, "auditor-1", AuditVerdict::Confirmed)?;
    opened_card(&actions)?;
    assert_eq!(snap.state, RunState::Paused);
    let card = snap.pending_card().ok_or("no card")?;
    assert_eq!(card.status, DecisionStatus::Pending);
    assert_eq!(
        card.options,
        ["Re-run Judges", "Waive Blind Council", "Cancel Run"]
    );
    Ok(())
}

#[test]
fn leftover_p1s_never_ship_past_files_nobody_reviewed() -> R {
    let mut snap = reviewed(MAX_COUNCIL_FIX_ROUNDS_LIMIT, &[FindingSeverity::P1])?;
    let round = snap.council.as_mut().ok_or("no council")?;
    let judge = round.expected_judges[0].0.clone();
    round.judge_coverage.insert(
        judge,
        ReviewCoverage {
            files_to_review: vec!["src/a.rs".to_owned()],
            ..ReviewCoverage::default()
        },
    );
    let actions = audit(&mut snap, 1, "auditor-1", AuditVerdict::Confirmed)?;
    opened_card(&actions)?;
    let card = snap.pending_card().ok_or("no card")?;
    assert!(card.title.contains("incomplete"), "{}", card.title);
    assert!(
        card.body.contains("still open:\n- [P1] `src/a.rs`"),
        "{}",
        card.body
    );
    Ok(())
}

#[test]
fn a_single_family_card_names_the_p1s_it_would_accept() -> R {
    let mut snap = snapshot(Rigour::Standard, &[ModelFamily::Claude], &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    finish_ticket(&mut snap, "t1", "unused", '1')?;
    pass_final_checks(&mut snap)?;
    snap.council.as_mut().ok_or("no council")?.fix_round = MAX_COUNCIL_FIX_ROUNDS_LIMIT;
    judge(&mut snap, 0, vec![finding(FindingSeverity::P1, "src/a.rs")])?;
    let actions = audit(&mut snap, 1, "auditor-1", AuditVerdict::Confirmed)?;
    opened_card(&actions)?;
    let body = &snap.pending_card().ok_or("no card")?.body;
    assert!(body.contains("- [P1] `src/a.rs`"), "{body}");
    assert!(!body.contains("no confirmed P0/P1"), "{body}");
    Ok(())
}

/// A fix that bounced before landing still counts, so a run never exceeds the cap in total.
#[test]
fn bounced_attempts_count_toward_the_run_total() -> R {
    let mut snap = reviewed(0, &[FindingSeverity::P1])?;
    audit(&mut snap, 1, "auditor-1", AuditVerdict::Confirmed)?;
    bounce(&mut snap)?;
    bounce(&mut snap)?;
    let landed = SchedulerEvent::CouncilFixMerged {
        round_id: "council-1".to_owned(),
        run_root: run_root('5', 0, 2, &locked_hashes(&snap))?,
        check: None,
        repaired: Vec::new(),
    };
    adv(&mut snap, landed)?;
    assert_eq!(snap.completed_council_fix_rounds, 3);
    Ok(())
}

#[test]
fn fixes_that_never_land_use_up_the_rounds_too() -> R {
    let mut snap = reviewed(0, &[FindingSeverity::P1])?;
    audit(&mut snap, 1, "auditor-1", AuditVerdict::Confirmed)?;
    for _ in 1..MAX_COUNCIL_FIX_ROUNDS_LIMIT {
        let actions = bounce(&mut snap)?;
        assert!(matches!(
            actions.as_slice(),
            [SchedulerAction::StartCouncilFixRound { .. }]
        ));
    }
    let actions = bounce(&mut snap)?;
    assert_shipped_with(&snap, &actions, &[1])
}

#[test]
fn rerunning_judges_after_failed_fixes_does_not_reset_the_count() -> R {
    let mut snap = reviewed(0, &[FindingSeverity::P0])?;
    let mut actions = audit(&mut snap, 1, "auditor-1", AuditVerdict::Confirmed)?;
    for _ in 0..MAX_COUNCIL_FIX_ROUNDS_LIMIT {
        actions = bounce(&mut snap)?;
    }
    let card = opened_card(&actions)?;
    approve_choice(&mut snap, &card, "Re-run Judges")?;
    let fix_round = snap.council.as_ref().map(|c| c.fix_round);
    assert_eq!(fix_round, Some(MAX_COUNCIL_FIX_ROUNDS_LIMIT));
    Ok(())
}

/// Runs saved by a build that allowed ten rounds must neither loop on nor get stuck.
#[test]
fn runs_saved_under_the_old_ten_round_cap_converge() -> R {
    let mut fixing = reviewed(0, &[FindingSeverity::P1])?;
    audit(&mut fixing, 1, "auditor-1", AuditVerdict::Confirmed)?;
    let round = fixing.council.as_mut().ok_or("no council")?;
    (round.fix_round, round.max_fix_rounds) = (5, 10);
    let actions = bounce(&mut fixing)?;
    assert_shipped_with(&fixing, &actions, &[1])?;

    // Paused on an escalation card with only a P1 left: judges can still be re-run.
    let mut paused = reviewed(MAX_COUNCIL_FIX_ROUNDS_LIMIT, &[FindingSeverity::P0])?;
    let card = opened_card(&audit(
        &mut paused,
        1,
        "auditor-1",
        AuditVerdict::Confirmed,
    )?)?;
    let round = paused.council.as_mut().ok_or("no council")?;
    (round.fix_round, round.max_fix_rounds) = (10, 10);
    round.findings[0].severity = FindingSeverity::P1;
    let actions = approve_choice(&mut paused, &card, "Re-run Judges")?;
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, SchedulerAction::StartBlindCouncil { .. })),
        "{actions:?}"
    );
    Ok(())
}
