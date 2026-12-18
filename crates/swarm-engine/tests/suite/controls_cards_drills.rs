//! Environment-fault card choice drills on the real engine path: waiving a check through the
//! existing gate-override path and proceeding without a failing blind judge.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use swarm_checks::ProjectCheckRegistry;
use swarm_core::council::CouncilOutcome;
use swarm_core::ports::{DomainEvent, TurnRequest};
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, VerifierLens};
use swarm_engine::DecisionResolution;

use crate::common::{Harness, Res, Script, WAIT, respond, spec};
use crate::controls_drills::{jig, quota, wait_env_card};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn waive_check_from_env_card_reports_waived_in_judge_brief() -> Res<()> {
    let dir = tempfile::tempdir()?;
    let h = Harness::new(true, Script::default()).await?;
    jig(
        &h,
        dir.path(),
        "[ \"$SWARM_CHECK_MODE\" = full ] && [ -f src/w1.txt ] && { echo 'missing-tool: not found'; exit 2; }\nexit 0\n",
    )?;
    let run = h
        .engine
        .launch_run(spec(
            &h.repo_entry.id,
            "waive-env",
            "tickets: w1",
            Rigour::Standard,
            None,
        ))
        .await?;
    let card = wait_env_card(&h, &run).await?;
    assert!(card.options.iter().any(|o| o == "Waive Check"));

    h.engine
        .resolve_decision(
            &run,
            &card.id,
            DecisionResolution {
                approved: true,
                choice: Some("waive".to_owned()),
                note: Some("tool not installed".to_owned()),
                ..DecisionResolution::default()
            },
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );

    let judge_req = h
        .mock
        .requests()
        .into_iter()
        .find(|r| r.lens == Some(VerifierLens::BlindJudge))
        .ok_or("no blind judge turn")?;
    assert!(
        judge_req
            .prompt
            .contains("`full_check` FAILED, waived by owner decision"),
        "judge brief must report waived check:\n{}",
        judge_req.prompt
    );
    let controls = h.engine.controls_view(&run).await?;
    assert!(
        controls
            .waived_checks
            .iter()
            .any(|w| w.gate_id == "full_check_on_head"),
        "{:?}",
        controls.waived_checks
    );
    let events = h.engine.list_events(&run, None).await?;
    assert!(events.iter().any(|e| matches!(
        &e.event,
        DomainEvent::RunCompleted { waived_gates, .. }
            if waived_gates.iter().any(|g| g == "full_check_on_head")
    )));
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn proceed_without_judge_records_reduced_council_and_informs_later_judges() -> Res<()> {
    let failed = Arc::new(AtomicUsize::new(0));
    let script = Script {
        p1_in_first_council: true, // round 1 triggers a fix round, so round 2 judges see round 1's drop!
        ..Script::default()
    };
    let handler = move |req: &TurnRequest| {
        if req.member.as_str() == "judge-1-2" && failed.fetch_add(1, Ordering::SeqCst) < 2 {
            return Ok(quota(req));
        }
        respond(req, &script)
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    let run = h
        .engine
        .launch_run(spec(
            &h.repo_entry.id,
            "drop-judge",
            "tickets: d1",
            Rigour::Standard,
            None,
        ))
        .await?;
    let card = wait_env_card(&h, &run).await?;
    assert!(card.options.iter().any(|o| o == "Proceed Without Judge"));

    h.engine
        .resolve_decision(
            &run,
            &card.id,
            DecisionResolution {
                approved: true,
                choice: Some("proceed_without_judge".to_owned()),
                note: Some("gemini out of quota".to_owned()),
                ..DecisionResolution::default()
            },
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );

    let rounds = h.engine.list_council_rounds(&run).await?;
    assert!(
        rounds.len() >= 2,
        "round 1 fixed -> round 2 ran: {rounds:?}"
    );
    let r1 = &rounds[0];
    assert!(r1.is_reduced());
    assert_eq!(r1.configured_judge_count(), 2);
    assert_eq!(r1.expected_judges.len(), 1);
    assert_eq!(r1.dropped_judges.len(), 1);
    assert_eq!(r1.dropped_judges[0].member.as_str(), "judge-1-2");
    assert!(r1.degraded_single_family);

    // Round 2 runs with the full 2-judge panel, so its brief must NOT falsely claim
    // it is running short-handed based on round 1's drop.
    let r2 = rounds.last().ok_or("missing round 2")?;
    assert!(!r2.is_reduced());
    assert_eq!(r2.expected_judges.len(), 2);
    let r2_judge = h
        .mock
        .requests()
        .into_iter()
        .find(|r| r.member.as_str().starts_with("judge-2-"))
        .ok_or("missing round 2 judge")?;
    assert!(
        !r2_judge
            .prompt
            .contains("this blind council is running with 1 of 2 configured judge(s)"),
        "full later round must not be told it is running short-handed:\n{}",
        r2_judge.prompt
    );
    assert!(
        !r2_judge.prompt.contains("judge-1-2"),
        "blind judge brief must not leak member names:\n{}",
        r2_judge.prompt
    );
    let controls = h.engine.controls_view(&run).await?;
    assert_eq!(controls.reduced_councils.len(), 1);
    assert_eq!(controls.reduced_councils[0].active_judges, 1);
    assert_eq!(controls.reduced_councils[0].configured_judges, 2);
    assert!(matches!(
        rounds
            .last()
            .map(swarm_core::council::CouncilRound::evaluate),
        Some(CouncilOutcome::Passed { .. })
    ));
    h.engine.shutdown().await;
    Ok(())
}
