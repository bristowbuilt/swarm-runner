//! Phase-D2 scheduler events: diff-triggered required checks, coordinator gate-override
//! requests, and a failed red test retiring its draft.

use swarm_core::gates::{DecisionKind, ProofKind};
use swarm_core::ids::SpecId;
use swarm_core::ports::CheckStatus;
use swarm_core::scheduler::{PauseReason, RunState, SchedulerAction, SchedulerEvent};
use swarm_core::spec::{RedTestEvidence, SpecState};
use swarm_core::types::Rigour;

use crate::support::{
    R, adv, final_check, finish_ticket, launch, member, opened_card, sha, snapshot, test_path,
    ticket, tid, two_families,
};

#[test]
fn required_checks_update_dedups_and_gates_completion() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &["verify"])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    let update = SchedulerEvent::RequiredChecksUpdated {
        check_ids: vec!["verify".to_owned(), "benchmark".to_owned()],
    };
    assert_eq!(adv(&mut snap, update.clone())?, Vec::new());
    assert_eq!(snap.required_project_checks, ["verify", "benchmark"]);

    finish_ticket(&mut snap, "t1", "unused", '1')?;
    assert_eq!(snap.state, RunState::FinalVerification);
    adv(&mut snap, update)?;
    assert_eq!(snap.required_project_checks.len(), 2, "no duplicates");
    final_check(&mut snap, ProofKind::FullCheck, CheckStatus::Passed)?;
    let verify = ProofKind::ProjectCheck("verify".to_owned());
    assert_eq!(
        final_check(&mut snap, verify, CheckStatus::Passed)?,
        Vec::new()
    );
    assert_eq!(snap.state, RunState::FinalVerification, "benchmark pending");
    let bench = ProofKind::ProjectCheck("benchmark".to_owned());
    let done = final_check(&mut snap, bench, CheckStatus::Passed)?;
    assert!(matches!(
        done.as_slice(),
        [SchedulerAction::CompleteRun { .. }]
    ));
    Ok(())
}

#[test]
fn required_checks_update_is_rejected_outside_running_and_final_verification() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    let update = SchedulerEvent::RequiredChecksUpdated {
        check_ids: vec!["benchmark".to_owned()],
    };
    assert!(adv(&mut snap, update).is_err(), "planning");
    assert_eq!(snap.required_project_checks, Vec::<String>::new());
    Ok(())
}

#[test]
fn gate_override_request_opens_an_owner_card_only_in_final_verification() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    let request = SchedulerEvent::GateOverrideRequested {
        gate_id: "full_check".to_owned(),
        reason: "flaky host tool".to_owned(),
    };
    assert!(adv(&mut snap, request.clone()).is_err(), "running");
    finish_ticket(&mut snap, "t1", "unused", '1')?;
    let opened = adv(&mut snap, request)?;
    let card_id = opened_card(&opened)?;
    assert_eq!(snap.state, RunState::Paused);
    assert_eq!(snap.paused_from, Some(RunState::FinalVerification));
    assert_eq!(snap.pause_reason, Some(PauseReason::GateOverridePending));
    let card = snap
        .decisions
        .iter()
        .find(|c| c.id == card_id)
        .ok_or("no card")?;
    assert_eq!(card.kind, DecisionKind::GateOverride);
    assert_eq!(card.gate_id.as_deref(), Some("full_check"));
    assert_eq!(card.body, "flaky host tool");
    Ok(())
}

#[test]
fn failed_red_test_supersedes_the_draft() -> R {
    let mut snap = snapshot(Rigour::Formal, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    let spec_id = SpecId::parse("spec-1")?;
    adv(
        &mut snap,
        SchedulerEvent::SpecSubmitted {
            ticket_id: tid("t1")?,
            spec_id: spec_id.clone(),
            author: member("spec-t1")?,
            commit_sha: sha('5')?,
            test_paths: vec![test_path("t1")],
            non_goals: vec![],
        },
    )?;
    assert_eq!(snap.specs[0].state, SpecState::Draft, "red test pending");
    let hollow = RedTestEvidence {
        compiled: true,
        total_tests: 1,
        failed_tests: 0,
        non_hollow: true,
        detail: "nothing failed".to_owned(),
    };
    let bounced = adv(
        &mut snap,
        SchedulerEvent::RedTestEvaluated {
            ticket_id: tid("t1")?,
            spec_id,
            evidence: hollow,
            check: None,
        },
    )?;
    assert_eq!(snap.specs[0].state, SpecState::Superseded);
    assert_eq!(
        bounced,
        vec![SchedulerAction::DispatchSpecAuthor {
            ticket_id: tid("t1")?
        }]
    );
    Ok(())
}
