//! `TicketRespecced`: `@coordinator` supersedes a defective locked spec and the ticket goes
//! back to `@spec-author`, then completes against the v2 spec.

use std::collections::BTreeMap;

use swarm_core::error::CoreError;
use swarm_core::gates::evaluate_completion_gate;
use swarm_core::ids::SpecId;
use swarm_core::ports::CheckStatus;
use swarm_core::scheduler::{RunSnapshot, RunState, SchedulerAction, SchedulerEvent};
use swarm_core::spec::SpecState;
use swarm_core::ticket::TicketState;
use swarm_core::types::Rigour;

use crate::support::{
    R, SPEC_AUTHOR, adv, blob, commit, fast_check, judge, launch, lock_spec, locked_hashes, member,
    merge_with, pass_final_checks, pass_verdict, red_ok, sha, signoff, snapshot, ticket, tid,
    two_families,
};

fn respec(
    snap: &mut RunSnapshot,
    id: &str,
    reason: &str,
) -> Result<Vec<SchedulerAction>, CoreError> {
    adv(
        snap,
        SchedulerEvent::TicketRespecced {
            ticket_id: tid(id)?,
            reason: reason.to_owned(),
        },
    )
}

/// Submits, red-tests and locks a v2 spec at a new path (so its hash differs from v1's).
fn lock_v2_spec(snap: &mut RunSnapshot, path: &str) -> R {
    let spec_id = SpecId::parse("spec-v2")?;
    adv(
        snap,
        SchedulerEvent::SpecSubmitted {
            ticket_id: tid("t1")?,
            spec_id: spec_id.clone(),
            author: member(SPEC_AUTHOR)?,
            commit_sha: sha('6')?,
            test_paths: vec![path.to_owned()],
            non_goals: vec![],
        },
    )?;
    adv(
        snap,
        SchedulerEvent::RedTestEvaluated {
            ticket_id: tid("t1")?,
            spec_id: spec_id.clone(),
            evidence: red_ok(),
            check: None,
        },
    )?;
    adv(
        snap,
        SchedulerEvent::SpecVerdictSubmitted {
            ticket_id: tid("t1")?,
            spec_id,
            verdict: pass_verdict("spec-rev-1")?,
            file_hashes: BTreeMap::from([(path.to_owned(), blob(path))]),
        },
    )?;
    Ok(())
}

#[test]
fn respec_supersedes_the_locked_spec_and_completes_on_v2() -> R {
    let mut snap = snapshot(Rigour::Formal, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    lock_spec(&mut snap, "t1", "spec-v1")?;
    commit(&mut snap, "t1", 'a')?;
    fast_check(&mut snap, "t1", 'a', CheckStatus::Passed)?;
    signoff(&mut snap, "t1", 'a', false)?;
    assert_eq!(snap.tickets[0].revision_count, 1);
    let builders = snap.ticket_builders.clone();
    assert!(!builders.is_empty());

    let actions = respec(&mut snap, "t1", "locked stubs cannot be overridden")?;
    assert_eq!(
        actions,
        vec![SchedulerAction::DispatchSpecAuthor {
            ticket_id: tid("t1")?
        }]
    );
    let t1 = &snap.tickets[0];
    assert_eq!(t1.state, TicketState::SpecAuthoring);
    assert_eq!((t1.head_sha.clone(), t1.revision_count), (None, 0));
    assert_eq!(snap.specs[0].state, SpecState::Superseded);
    assert_eq!(snap.ticket_builders, builders, "role separation is kept");

    let v2_path = "tests/t1_v2.rs";
    lock_v2_spec(&mut snap, v2_path)?;
    assert_eq!(snap.tickets[0].state, TicketState::Building);
    assert_eq!(snap.specs[1].state, SpecState::Locked);
    let hashes = locked_hashes(&snap);
    assert_eq!(
        hashes,
        BTreeMap::from([(v2_path.to_owned(), blob(v2_path))])
    );

    commit(&mut snap, "t1", 'b')?;
    fast_check(&mut snap, "t1", 'b', CheckStatus::Passed)?;
    signoff(&mut snap, "t1", 'b', true)?;
    merge_with(&mut snap, "t1", 'b', 0, &hashes)?;
    assert_eq!(snap.state, RunState::FinalVerification);
    pass_final_checks(&mut snap)?;
    judge(&mut snap, 0, vec![])?;
    let done = judge(&mut snap, 1, vec![])?;
    assert_eq!(
        done,
        vec![SchedulerAction::CompleteRun {
            waived_gates: vec![]
        }]
    );
    assert_eq!(snap.state, RunState::Completed);
    assert!(evaluate_completion_gate(&snap.gate_input()).passed);
    Ok(())
}

#[test]
fn respec_rejects_spec_less_rigours_blank_reasons_and_idle_or_finished_tickets() -> R {
    for rigour in [Rigour::Fast, Rigour::Standard] {
        let mut specless = snapshot(rigour, &two_families(), &[])?;
        launch(&mut specless, vec![ticket("t1", &["src/a.rs"], &[])?])?;
        assert!(matches!(
            respec(&mut specless, "t1", "bad spec"),
            Err(CoreError::InvalidTransition { .. })
        ));
    }

    let mut snap = snapshot(Rigour::Formal, &two_families(), &[])?;
    launch(
        &mut snap,
        vec![
            ticket("t1", &["src/a.rs"], &[])?,
            ticket("t2", &["src/b.rs"], &["t1"])?,
        ],
    )?;
    for blank in ["", "   \n\t"] {
        assert!(matches!(
            respec(&mut snap, "t1", blank),
            Err(CoreError::InvalidConfig(_))
        ));
    }
    assert_eq!(snap.tickets[1].state, TicketState::WaitingDeps);
    for state in [
        TicketState::WaitingDeps,
        TicketState::MergeQueued,
        TicketState::Merged,
        TicketState::Cancelled,
    ] {
        snap.tickets[1].state = state;
        assert!(
            matches!(
                respec(&mut snap, "t2", "bad spec"),
                Err(CoreError::InvalidTransition { .. })
            ),
            "{state:?} must not be re-specced"
        );
    }
    Ok(())
}

#[test]
fn spec_review_fault_replaces_stale_followup_and_refuses_stale_duplicate() -> R {
    use swarm_core::ids::SpecId;
    use swarm_core::ports::TurnStatus;
    use swarm_core::scheduler::DiffReviewFollowup;
    use swarm_core::spec::RedTestEvidence;
    use swarm_core::types::VerifierLens;

    let mut fsnap = snapshot(Rigour::Formal, &two_families(), &[])?;
    launch(&mut fsnap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    let spec_id = SpecId::parse("spec-t1-v1")?;
    adv(
        &mut fsnap,
        SchedulerEvent::SpecSubmitted {
            ticket_id: crate::support::tid("t1")?,
            spec_id: spec_id.clone(),
            author: crate::support::member("spec-t1")?,
            commit_sha: crate::support::sha('1')?,
            test_paths: vec!["tests/a.rs".to_owned()],
            non_goals: Vec::new(),
        },
    )?;
    adv(
        &mut fsnap,
        SchedulerEvent::RedTestEvaluated {
            ticket_id: crate::support::tid("t1")?,
            spec_id,
            evidence: RedTestEvidence {
                compiled: true,
                total_tests: 1,
                failed_tests: 1,
                non_hollow: true,
                detail: "red".to_owned(),
            },
            check: None,
        },
    )?;
    let stale_act = SchedulerAction::DispatchVerifier {
        ticket_id: crate::support::tid("t1")?,
        lens: VerifierLens::SpecReview,
        commit_sha: crate::support::sha('1')?,
        followup: None,
    };
    let fresh_act = SchedulerAction::DispatchVerifier {
        ticket_id: crate::support::tid("t1")?,
        lens: VerifierLens::SpecReview,
        commit_sha: crate::support::sha('1')?,
        followup: Some(DiffReviewFollowup {
            covered_files: vec!["tests/a.rs".to_owned()],
            followup_round: 0,
        }),
    };
    let fail = |err: &str, rerun: SchedulerAction| -> R<SchedulerEvent> {
        Ok(SchedulerEvent::TurnFailed {
            member: crate::support::member("specrev-t1")?,
            step: "turn-90".to_owned(),
            model: "anthropic/sonnet".to_owned(),
            status: TurnStatus::TimedOut,
            error: err.to_owned(),
            rerun,
        })
    };
    let card = crate::support::opened_card(&adv(&mut fsnap, fail("t1", stale_act)?)?)?;
    adv(&mut fsnap, fail("t2", fresh_act.clone())?)?;
    assert!(crate::controls::approve_choice(&mut fsnap, &card, "rerun")?.contains(&fresh_act));
    assert!(adv(&mut fsnap, fail("dup", fresh_act)?).is_err());
    assert!(fsnap.pending_card().is_none());
    Ok(())
}
