//! Rejected council repairs: how each is classified, what is retried, when the run stops for
//! the owner, and how unrepaired defects reach the next round.

use swarm_core::council::{
    AuditVerdict, CouncilStatus, FindingSeverity, RejectedRepair, RepairFailure,
};
use swarm_core::gates::{ProofKind, ProofRecord};
use swarm_core::ports::CheckStatus;
use swarm_core::scheduler::{RunSnapshot, RunState, SchedulerAction, SchedulerEvent};
use swarm_core::types::Rigour;

use crate::controls::approve_choice;
use crate::support::{
    Actions, R, TS, adv, audit, finding, finish_ticket, judge, launch, locked_hashes, member,
    opened_card, pass_final_checks, round_id, run_root, sha, snapshot, ticket, tree, two_families,
};

const RECOVERY: &str = "refs/swarm/rejected/run-1/council-1/abc";

/// A round being fixed for one confirmed finding per path.
pub(crate) fn fixing(severity: FindingSeverity, paths: &[&str]) -> R<RunSnapshot> {
    let mut snap = snapshot(Rigour::Standard, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    finish_ticket(&mut snap, "t1", "unused", '1')?;
    pass_final_checks(&mut snap)?;
    let findings = paths.iter().map(|p| finding(severity, p)).collect();
    judge(&mut snap, 0, findings)?;
    judge(&mut snap, 1, vec![])?;
    for (id, _) in (1..).zip(paths) {
        audit(&mut snap, id, "auditor-1", AuditVerdict::Confirmed)?;
    }
    assert_eq!(fix_status(&snap), Some(CouncilStatus::Fixing));
    Ok(snap)
}

fn fix_status(snap: &RunSnapshot) -> Option<CouncilStatus> {
    snap.council.as_ref().map(|c| c.status)
}

fn reject(snap: &mut RunSnapshot, ids: &[u64], failure: RepairFailure, reason: &str) -> R {
    let rejected = RejectedRepair {
        finding_ids: ids.to_vec(),
        failure,
        reason: reason.to_owned(),
        head: Some(sha('c')?),
        recovery_ref: Some(RECOVERY.to_owned()),
    };
    let round_id = round_id(snap)?;
    adv(
        snap,
        SchedulerEvent::CouncilRepairRejected { round_id, rejected },
    )?;
    Ok(())
}

fn bounce(snap: &mut RunSnapshot, detail: &str, check: Option<ProofRecord>) -> R<Actions> {
    let round_id = round_id(snap)?;
    Ok(adv(
        snap,
        SchedulerEvent::CouncilFixBounced {
            round_id,
            detail: detail.to_owned(),
            head: Some(sha('c')?),
            check,
        },
    )?)
}

/// Lands the fix on tree `seed`, passes the final checks and opens the next round.
pub(crate) fn land(snap: &mut RunSnapshot, seed: char, repaired: &[u64]) -> R<Actions> {
    let landed = SchedulerEvent::CouncilFixMerged {
        round_id: round_id(snap)?,
        run_root: run_root(seed, 0, 2, &locked_hashes(snap))?,
        check: None,
        repaired: repaired.to_vec(),
    };
    adv(snap, landed)?;
    pass_final_checks(snap)
}

fn fast_check(status: CheckStatus) -> R<ProofRecord> {
    Ok(ProofRecord {
        ticket_id: None,
        kind: ProofKind::FastCheck,
        commit_sha: sha('c')?,
        code_tree_oid: tree('c')?,
        actor: member("broker")?,
        passed: status == CheckStatus::Passed,
        status,
        summary: "speculative fast check".to_owned(),
        output: None,
        duration_ms: 1,
        env_keys: Vec::new(),
        inherited_from_baseline: false,
        created_at_utc: TS.to_owned(),
    })
}

fn retried(actions: &[SchedulerAction]) -> Option<&[u64]> {
    actions.iter().find_map(|a| match a {
        SchedulerAction::StartCouncilFixRound {
            confirmed_finding_ids,
            ..
        } => Some(confirmed_finding_ids.as_slice()),
        _ => None,
    })
}

#[test]
fn environment_failures_spend_no_fix_round_and_land_the_same_commit_again() -> R {
    let mut snap = fixing(FindingSeverity::P1, &["src/a.rs", "tests/locked.rs"])?;
    // One group was fenced; the other reached a landing check the machine could not run.
    let fenced = "locked spec file tests/locked.rs";
    reject(&mut snap, &[2], RepairFailure::Validation, fenced)?;
    for _ in 0..4 {
        reject(&mut snap, &[1], RepairFailure::Infrastructure, "no disk")?;
        let check = fast_check(CheckStatus::EnvironmentFailure)?;
        let card = opened_card(&bounce(&mut snap, "no disk", Some(check))?)?;
        assert_eq!(snap.state, RunState::Paused);
        let actions = approve_choice(&mut snap, &card, "Approve & Resume")?;
        assert!(
            actions.iter().any(|a| matches!(
                a,
                SchedulerAction::StartCouncilFixRound { confirmed_finding_ids, head: Some(h), .. }
                    if confirmed_finding_ids == &[1] && Some(h) == sha('c').ok().as_ref()
            )),
            "{actions:?}"
        );
    }
    assert_eq!(snap.completed_council_fix_rounds, 0);
    assert_eq!(snap.council.as_ref().map(|c| c.fix_round), Some(0));
    let infra =
        |a: &&swarm_core::council::RepairAttempt| a.failure == RepairFailure::Infrastructure;
    assert_eq!(snap.repair_attempts.iter().filter(infra).count(), 4);
    Ok(())
}

#[test]
fn rejections_are_classified_and_keep_their_commit_and_reason() -> R {
    let mut snap = fixing(FindingSeverity::P1, &["src/a.rs"])?;
    reject(&mut snap, &[1], RepairFailure::Validation, "path fence")?;
    bounce(&mut snap, "path fence", None)?;
    let check = fast_check(CheckStatus::Failed)?;
    // Not reported beforehand: the bounce itself still leaves a record.
    bounce(&mut snap, "2 failed", Some(check))?;
    let saved: RunSnapshot = serde_json::from_value(serde_json::to_value(&snap)?)?;
    assert_eq!(saved, snap);
    let [first, second] = saved.repair_attempts.as_slice() else {
        return Err(format!("{:?}", saved.repair_attempts).into());
    };
    assert_eq!(first.failure, RepairFailure::Validation);
    assert_eq!((first.attempt, first.fix_round), (1, 0));
    assert_eq!(first.file_paths, ["src/a.rs"]);
    assert_eq!(first.reason, "path fence");
    assert_eq!(first.head, Some(sha('c')?));
    assert_eq!(first.recovery_ref.as_deref(), Some(RECOVERY));
    assert_eq!(second.failure, RepairFailure::Defect);
    assert_eq!((second.attempt, second.fix_round), (2, 1));
    assert_eq!(snap.completed_council_fix_rounds, 2);
    Ok(())
}

#[test]
fn a_repeated_failure_stops_for_the_owner_with_rounds_left() -> R {
    let mut snap = fixing(FindingSeverity::P1, &["src/a.rs"])?;
    for detail in ["2 failed in 0.31s", "2 failed in 4.07s"] {
        assert_eq!(snap.state, RunState::BlindCouncil);
        reject(&mut snap, &[1], RepairFailure::Defect, detail)?;
        bounce(&mut snap, detail, None)?;
    }
    assert_eq!(snap.completed_council_fix_rounds, 2);
    let last = snap.repair_attempts.last().ok_or("no attempt")?;
    assert_eq!(last.failure, RepairFailure::RepeatedDeterministic);
    let card = snap.pending_card().ok_or("no card")?.clone();
    assert!(card.title.contains("same reason"), "{}", card.title);
    assert!(card.body.contains(RECOVERY), "{}", card.body);
    assert!(card.body.contains("2 failed in 0.31s"), "{}", card.body);

    let mut rejudged = snap.clone();
    let actions = approve_choice(&mut rejudged, &card.id, "Re-run Judges")?;
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, SchedulerAction::StartBlindCouncil { .. }))
    );

    // The owner may still grant a try; the same failure stops it again at once.
    let actions = approve_choice(&mut snap, &card.id, "Grant One More Fix Round")?;
    assert_eq!(retried(&actions), Some([1].as_slice()));
    reject(&mut snap, &[1], RepairFailure::Defect, "2 failed in 1s")?;
    let card = opened_card(&bounce(&mut snap, "2 failed in 1s", None)?)?;
    assert_eq!(snap.state, RunState::Paused);
    let options = &snap.pending_card().ok_or("no card")?.options;
    assert!(!options.iter().any(|o| o.contains("Fix Round")));
    approve_choice(&mut snap, &card, "Waive Blind Council")?;
    assert_eq!(snap.state, RunState::Completed);
    Ok(())
}

#[test]
fn a_protected_group_is_dropped_from_retries_while_the_rest_continue() -> R {
    let mut snap = fixing(FindingSeverity::P1, &["src/a.rs", "tests/locked.rs"])?;
    let fenced = "locked spec file tests/locked.rs";
    reject(&mut snap, &[2], RepairFailure::Validation, fenced)?;
    reject(&mut snap, &[1], RepairFailure::Defect, "2 failed")?;
    let actions = bounce(&mut snap, "2 failed", None)?;
    assert_eq!(retried(&actions), Some([1, 2].as_slice()));
    reject(&mut snap, &[2], RepairFailure::Validation, fenced)?;
    reject(&mut snap, &[1], RepairFailure::Defect, "1 failed")?;
    let actions = bounce(&mut snap, "1 failed", None)?;
    assert_eq!(retried(&actions), Some([1].as_slice()));

    // The repair that lands does not take the other defect with it: it is audited again.
    land(&mut snap, '3', &[1])?;
    let round = snap.council.as_ref().ok_or("no council")?;
    let carried: Vec<&str> = round
        .findings
        .iter()
        .map(|f| f.file_path.as_str())
        .collect();
    assert_eq!(carried, ["tests/locked.rs"]);
    assert_eq!(round.findings[0].audit_verdict, None);
    judge(
        &mut snap,
        0,
        vec![finding(FindingSeverity::P1, "src/new.rs")],
    )?;
    let actions = judge(&mut snap, 1, vec![])?;
    assert!(
        matches!(
            actions.as_slice(),
            [SchedulerAction::StartTraceAudit { finding_ids, .. }] if finding_ids == &[2, 3]
        ),
        "{actions:?}"
    );
    Ok(())
}

#[test]
fn a_rejection_outside_the_active_fix_is_refused() -> R {
    let mut snap = fixing(FindingSeverity::P1, &["src/a.rs"])?;
    let event = SchedulerEvent::CouncilRepairRejected {
        round_id: "council-9".to_owned(),
        rejected: RejectedRepair {
            finding_ids: vec![1],
            failure: RepairFailure::Validation,
            reason: "late".to_owned(),
            head: None,
            recovery_ref: None,
        },
    };
    assert!(adv(&mut snap, event).is_err());
    land(&mut snap, '3', &[])?;
    assert!(reject(&mut snap, &[1], RepairFailure::Validation, "late").is_err());
    assert_eq!(snap.repair_attempts, Vec::new());
    Ok(())
}
