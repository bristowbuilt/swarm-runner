//! Integration drills for the 2-stage grounded kickoff (`submit_spec_brief` -> `submit_plan`),
//! mechanical brief/path validation retries, `Fast`/`Tweak` bypass, crash-recovery skipping of
//! Stage 1, and `DecisionKind::PlanReview` owner card resolution.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use serde_json::json;
use swarm_checks::ProjectCheckRegistry;
use swarm_core::controls::Actor;
use swarm_core::gates::DecisionKind;
use swarm_core::ports::{TurnOutcome, TurnRequest};
use swarm_core::scheduler::{PauseReason, RunState};
use swarm_core::types::{Rigour, RoleId, VerifierLens};
use swarm_drivers::DriverError;
use swarm_engine::DecisionResolution;

use crate::common::{Harness, Res, Script, WAIT, commit_all, respond, spec, write};
use crate::support::{
    approve_card, is_spec_brief_turn, ok_json, spec_brief_json, spec_brief_reply, wait_env_card,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fast_and_tweak_skip_spec_brief_and_plan_review() -> Res<()> {
    let h = Harness::new(true, Script::default()).await?;
    let fast = h
        .engine
        .launch_run(
            spec(&h.repo_entry.id, "fast", "tickets: f1", Rigour::Fast, None),
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&fast, WAIT).await?,
        RunState::Completed
    );
    let snap = h.engine.snapshot(&fast).await?;
    assert!(snap.spec_brief.is_none());
    assert!(
        h.requests_of(RoleId::Coordinator)
            .iter()
            .all(|r| !is_spec_brief_turn(r)),
        "Fast kickoff must skip submit_spec_brief"
    );
    assert!(
        h.requests_of(RoleId::Verifier)
            .iter()
            .all(|r| r.lens != Some(VerifierLens::PlanReview)),
        "Fast kickoff must skip plan_review"
    );

    let tweak = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "tweak",
                "tickets: tw1",
                Rigour::Tweak,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&tweak, WAIT).await?,
        RunState::Completed
    );
    assert!(h.engine.snapshot(&tweak).await?.spec_brief.is_none());
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stage1_and_stage2_retry_and_complete_on_valid_grounding() -> Res<()> {
    let brief_calls = Arc::new(AtomicUsize::new(0));
    let plan_calls = Arc::new(AtomicUsize::new(0));
    let (bc, pc) = (Arc::clone(&brief_calls), Arc::clone(&plan_calls));
    let script = Script::default();

    let handler = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        if req.role == RoleId::Coordinator && is_spec_brief_turn(req) {
            let n = bc.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return Ok(ok_json(
                    "sess-brief",
                    &json!({
                        "requirements": [{"id": "R1", "summary": "Add feature", "source": "goal"}],
                        "invariants": [{"id": "I1", "rule": "Stay frozen", "source": ".swarm.toml"}],
                        "existing_patterns": [{"existing_path": "src/does_not_exist.rs", "pattern": "fake"}],
                        "non_goals": []
                    }),
                ));
            }
            assert!(
                req.prompt.contains("does_not_exist.rs"),
                "Stage 1 retry must surface fabricated path feedback"
            );
            return Ok(spec_brief_reply());
        }
        if req.role == RoleId::Coordinator {
            let n = pc.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return Ok(ok_json(
                    "sess-plan",
                    &json!({
                        "tickets": [{
                            "id": "t1",
                            "title": "Bad plan",
                            "goal": "violates brief",
                            "owned_paths": ["frozen/**"],
                            "covers_requirements": [],
                            "must_haves": ["only-one"],
                            "reference_files": ["src/ghost.rs"],
                            "acceptance_scenarios": ["s1", "s2"]
                        }]
                    }),
                ));
            }
            assert!(
                req.prompt.contains("acceptance_scenarios")
                    || req.prompt.contains("must_haves")
                    || req.prompt.contains("dropped"),
                "Stage 2 retry must surface validate_plan_against_brief feedback"
            );
            return Ok(ok_json(
                "sess-plan",
                &json!({
                    "tickets": [{
                        "id": "t1",
                        "title": "Good",
                        "goal": "build t1",
                        "owned_paths": ["src/t1.*", "tests/t1.sh"],
                        "covers_requirements": ["R1"],
                        "must_haves": ["m1", "m2"],
                        "reference_files": ["src/base.txt"],
                        "acceptance_scenarios": ["scenario-t1-happy", "scenario-t1-offline", "scenario-t1-nav"]
                    }]
                }),
            ));
        }
        respond(req, &script)
    };

    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    write(
        &h.repo,
        ".swarm.toml",
        "[project]\njigs = [\"sh\"]\n\n[planning]\nfrozen_paths = [\"frozen/**\"]\n",
    )?;
    commit_all(&h.repo, "add frozen_paths")?;

    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "retry-ok",
                "tickets: t1",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    assert_eq!(brief_calls.load(Ordering::SeqCst), 2);
    assert_eq!(plan_calls.load(Ordering::SeqCst), 2);
    assert!(h.engine.snapshot(&run).await?.spec_brief.is_some());
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stage2_rejects_frozen_overlap_and_fabricated_reference_files() -> Res<()> {
    let plan_calls = Arc::new(AtomicUsize::new(0));
    let pc = Arc::clone(&plan_calls);
    let script = Script::default();

    let handler = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        if req.role == RoleId::Coordinator && is_spec_brief_turn(req) {
            return Ok(spec_brief_reply());
        }
        if req.role == RoleId::Coordinator {
            let n = pc.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return Ok(ok_json(
                    "sess-plan",
                    &json!({
                        "tickets": [{
                            "id": "t1",
                            "title": "Frozen overlap",
                            "goal": "touches frozen dir",
                            "owned_paths": ["frozen/a.rs"],
                            "covers_requirements": ["R1"],
                            "must_haves": ["m1", "m2"],
                            "acceptance_scenarios": ["s1", "s2", "s3"]
                        }]
                    }),
                ));
            }
            assert!(
                req.prompt.contains("[planning].frozen_paths entry"),
                "expected frozen_paths rejection feedback in Stage 2 retry"
            );
            return Ok(ok_json(
                "sess-plan",
                &json!({
                    "tickets": [{
                        "id": "t1",
                        "title": "Ghost ref",
                        "goal": "cites nonexistent file",
                        "owned_paths": ["src/t1.*"],
                        "covers_requirements": ["R1"],
                        "must_haves": ["m1", "m2"],
                        "reference_files": ["src/ghost.rs"],
                        "acceptance_scenarios": ["s1", "s2", "s3"]
                    }]
                }),
            ));
        }
        respond(req, &script)
    };

    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    write(
        &h.repo,
        ".swarm.toml",
        "[project]\njigs = [\"sh\"]\n\n[planning]\nfrozen_paths = [\"frozen/**\"]\n",
    )?;
    commit_all(&h.repo, "add frozen_paths")?;

    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "reject-ref",
                "tickets: t1",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    let card = wait_env_card(&h, &run).await?;
    assert!(
        card.body.contains("src/ghost.rs"),
        "expected fabricated reference_files path in fault card, got: {}",
        card.body
    );
    assert_eq!(plan_calls.load(Ordering::SeqCst), 2);
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resuming_after_spec_brief_submitted_skips_stage1() -> Res<()> {
    let stage1_calls = Arc::new(AtomicUsize::new(0));
    let fail_stage2 = Arc::new(AtomicBool::new(true));
    let (s1, fs2) = (Arc::clone(&stage1_calls), Arc::clone(&fail_stage2));
    let script = Script::default();

    let handler = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        if req.role == RoleId::Coordinator && is_spec_brief_turn(req) {
            s1.fetch_add(1, Ordering::SeqCst);
            return Ok(spec_brief_reply());
        }
        if req.role == RoleId::Coordinator && fs2.load(Ordering::SeqCst) {
            return Err(DriverError::Protocol(
                "simulated crash after Stage 1".into(),
            ));
        }
        respond(req, &script)
    };

    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "crash-after-brief",
                "tickets: r1",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    let card = wait_env_card(&h, &run).await?;
    let paused = h.engine.snapshot(&run).await?;
    assert!(
        paused.spec_brief.is_some(),
        "RunSpecBrief must be persisted before Stage 2 runs"
    );
    assert_eq!(paused.tickets.len(), 0);
    assert_eq!(stage1_calls.load(Ordering::SeqCst), 1);

    fail_stage2.store(false, Ordering::SeqCst);
    approve_card(&h.engine, &run, &card, Some("Approve & Re-run")).await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    assert_eq!(
        stage1_calls.load(Ordering::SeqCst),
        1,
        "resuming WakeCoordinatorKickoff when spec_brief is already persisted must skip Stage 1"
    );
    h.engine.shutdown().await;
    Ok(())
}

async fn launch_paused_plan_review(
    h: &Harness,
    review_calls: &AtomicUsize,
    title: &str,
    goal: &str,
) -> Res<(swarm_core::ids::RunId, swarm_core::gates::DecisionCard)> {
    review_calls.store(0, Ordering::SeqCst);
    let run = h
        .engine
        .launch_run(
            spec(&h.repo_entry.id, title, goal, Rigour::Standard, None),
            Actor::Owner,
        )
        .await?;
    assert_eq!(h.engine.wait_for_run(&run, WAIT).await?, RunState::Paused);
    let snap = h.engine.snapshot(&run).await?;
    assert_eq!(snap.pause_reason, Some(PauseReason::PlanReviewPending));
    let card = snap.pending_card().ok_or("no plan_review card")?.clone();
    assert_eq!(card.kind, DecisionKind::PlanReview);
    Ok((run, card))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn plan_review_card_approve_revise_and_cancel_work_and_skip_stage1() -> Res<()> {
    let review_calls = Arc::new(AtomicUsize::new(0));
    let stage1_calls = Arc::new(AtomicUsize::new(0));
    let (rc, s1) = (Arc::clone(&review_calls), Arc::clone(&stage1_calls));
    let handler = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        if req.role == RoleId::Coordinator && is_spec_brief_turn(req) {
            s1.fetch_add(1, Ordering::SeqCst);
            return Ok(ok_json(
                "sess-brief",
                &serde_json::from_str::<serde_json::Value>(&spec_brief_json()).unwrap_or_default(),
            ));
        }
        let script = if req.lens == Some(VerifierLens::PlanReview) {
            let n = rc.fetch_add(1, Ordering::SeqCst);
            Script {
                revise_plan_feedback: (n < 2).then_some("Split UI cleanly"),
                revise_plan_blocking: (n < 2).then_some(true),
                ..Script::default()
            }
        } else {
            Script::default()
        };
        respond(req, &script)
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;

    let (run, card) = launch_paused_plan_review(
        &h,
        &review_calls,
        "revise-card",
        "tickets: a1\nrevised: a1 a2",
    )
    .await?;
    let revise = DecisionResolution {
        approved: true,
        choice: Some("Revise Plan".to_owned()),
        note: Some("Keep a1 and a2 disjoint".to_owned()),
        ..DecisionResolution::default()
    };
    h.engine
        .resolve_decision(&run, &card.id, revise, Actor::Owner)
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    assert_eq!(stage1_calls.load(Ordering::SeqCst), 1);
    assert!(
        h.requests_of(RoleId::Coordinator)
            .iter()
            .any(|r| r.prompt.contains("Keep a1 and a2 disjoint"))
    );

    let (run2, card2) = launch_paused_plan_review(
        &h,
        &review_calls,
        "approve-card",
        "tickets: p1\nrevised: p1 p2",
    )
    .await?;
    approve_card(&h.engine, &run2, &card2, Some("Approve & Proceed")).await?;
    assert_eq!(
        h.engine.wait_for_run(&run2, WAIT).await?,
        RunState::Completed
    );
    let ids: Vec<_> = h
        .engine
        .snapshot(&run2)
        .await?
        .tickets
        .into_iter()
        .map(|t| t.id.as_str().to_owned())
        .collect();
    assert_eq!(ids, vec!["p1", "p2"]);

    let (run3, card3) = launch_paused_plan_review(
        &h,
        &review_calls,
        "cancel-card",
        "tickets: c1\nrevised: c1 c2",
    )
    .await?;
    h.engine
        .resolve_decision(
            &run3,
            &card3.id,
            DecisionResolution::default(),
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run3, WAIT).await?,
        RunState::Cancelled
    );
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn real_base_reference_cannot_authorize_protected_check_ownership() -> Res<()> {
    let attempts = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&attempts);
    let handler = move |req: &TurnRequest| {
        if req.role != RoleId::Coordinator {
            return respond(req, &Script::default());
        }
        assert!(req.prompt.contains("`scripts/verify.sh`"));
        if is_spec_brief_turn(req) {
            return Ok(spec_brief_reply());
        }
        if calls.fetch_add(1, Ordering::SeqCst) > 0 {
            assert!(req.prompt.contains("protected [checks] path"));
        }
        Ok(ok_json(
            "sess-plan",
            &json!({"tickets": [{
                "id": "t1", "title": "Edit check", "goal": "Update verification",
                "owned_paths": ["scripts/verify.sh"], "reference_files": ["src/base.txt"],
                "covers_requirements": ["R1"], "must_haves": ["m1", "m2"],
                "acceptance_scenarios": ["s1", "s2", "s3"]
            }]}),
        ))
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    write(
        &h.repo,
        "scripts/verify.sh",
        "#!/bin/sh\ntest -f src/base.txt\n",
    )?;
    write(
        &h.repo,
        ".swarm.toml",
        "[project]\njigs = [\"sh\"]\n[checks]\nfast = [[\"sh\", \"scripts/verify.sh\"]]\n",
    )?;
    commit_all(&h.repo, "protect verification script")?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "protected",
                "tickets: t1",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    let card = wait_env_card(&h, &run).await?;
    assert!(
        card.body.contains("protected [checks] path"),
        "{}",
        card.body
    );
    assert!(card.body.contains("scripts/verify.sh"));
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(h.engine.snapshot(&run).await?.tickets.len(), 0);
    h.engine.shutdown().await;
    Ok(())
}
