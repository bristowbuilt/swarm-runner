//! Environment-fault card choice drills on the real engine path: waiving a check through the
//! existing gate-override path and proceeding without a failing blind judge.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use swarm_core::controls::Actor;

use swarm_checks::{BoxFuture, CheckContext, CheckError, ProjectCheck, ProjectCheckRegistry};
use swarm_core::council::CouncilOutcome;
use swarm_core::gates::{DecisionKind, ProofKind};
use swarm_core::ports::{
    CheckOutcome, CheckStatus, DomainEvent, ProjectCheckSpec, ProjectCheckTrigger, TurnRequest,
};
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, RoleId, UsageMetrics, VerifierLens};
use swarm_drivers::MockDriverExecutor;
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
        .launch_run(
            spec(
                &h.repo_entry.id,
                "waive-env",
                "tickets: w1",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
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
            Actor::Owner,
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
    // Engine commits `RunState::Completed` before emitting `DomainEvent::RunCompleted`; wait for
    // the persisted event so this assertion never races the post-commit action loop.
    let deadline = tokio::time::Instant::now() + WAIT;
    let completed_waived = loop {
        let events = h.engine.list_events(&run, None).await?;
        if let Some(waived) = events.into_iter().find_map(|e| match e.event {
            DomainEvent::RunCompleted { waived_gates, .. } => Some(waived_gates),
            _ => None,
        }) {
            break waived;
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("timed out waiting for DomainEvent::RunCompleted".into());
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    assert!(
        completed_waived.iter().any(|g| g == "full_check_on_head"),
        "{completed_waived:?}"
    );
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
        .launch_run(
            spec(
                &h.repo_entry.id,
                "drop-judge",
                "tickets: d1",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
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
            Actor::Owner,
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

struct FailingUntilFixed(&'static str);

impl ProjectCheck for FailingUntilFixed {
    fn id(&self) -> &str {
        self.0
    }
    fn spec(&self) -> ProjectCheckSpec {
        ProjectCheckSpec {
            id: self.0.to_owned(),
            description: "fails until src/fix.txt exists".to_owned(),
            trigger: ProjectCheckTrigger::Always,
        }
    }
    fn run<'a>(&'a self, ctx: &'a CheckContext) -> BoxFuture<'a, Result<CheckOutcome, CheckError>> {
        let ok = ctx.worktree_path.join("src/fix.txt").exists();
        let (status, summary) = if ok {
            (CheckStatus::Passed, format!("{}: ok", self.0))
        } else {
            (CheckStatus::Failed, format!("{}: contract broken", self.0))
        };
        let out = ctx.outcome(
            ProofKind::ProjectCheck(self.0.to_owned()),
            status,
            summary,
            None,
            0,
        );
        Box::pin(async move { Ok(out) })
    }
}

struct AlwaysMissingTool(&'static str);

impl ProjectCheck for AlwaysMissingTool {
    fn id(&self) -> &str {
        self.0
    }
    fn spec(&self) -> ProjectCheckSpec {
        ProjectCheckSpec {
            id: self.0.to_owned(),
            description: "always MissingTool".to_owned(),
            trigger: ProjectCheckTrigger::Always,
        }
    }
    fn run<'a>(&'a self, ctx: &'a CheckContext) -> BoxFuture<'a, Result<CheckOutcome, CheckError>> {
        let out = ctx.outcome(
            ProofKind::ProjectCheck(self.0.to_owned()),
            CheckStatus::MissingTool,
            format!("{}: playwright not installed", self.0),
            None,
            0,
        );
        Box::pin(async move { Ok(out) })
    }
}

/// Real-engine drill for Carbon A2 + mixed batch: `verify` fails with a real work bug and
/// `visual` hits `MissingTool` in one pass. The card mentions both; waiving `visual` waives
/// ONLY `project_check:visual` and wakes `@coordinator` to fix `verify`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mixed_final_batch_waiving_visual_wakes_coordinator_for_verify_failure() -> Res<()> {
    let mut checks = ProjectCheckRegistry::new();
    checks.register(Arc::new(FailingUntilFixed("verify")))?;
    checks.register(Arc::new(AlwaysMissingTool("visual")))?;
    let script = Script {
        final_fix: Some("fix"),
        ..Script::default()
    };
    let h = Harness::with_checks(true, script, checks).await?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "mixed-waive",
                "tickets: m1",
                Rigour::Fast,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    let card = wait_env_card(&h, &run).await?;
    assert!(card.title.contains("visual"), "{}", card.title);
    assert!(
        card.body.contains("verify") && card.body.contains("contract broken"),
        "card must also report work failure in same batch:\n{}",
        card.body
    );

    // Waive `visual` -> `@coordinator` MUST wake for `verify`, build `fix`, then `visual`
    // hits `MissingTool` again on the new tree (since waivers are tree-scoped) and is waived.
    h.engine
        .resolve_decision(
            &run,
            &card.id,
            DecisionResolution {
                approved: true,
                choice: Some("waive".to_owned()),
                note: Some("no browser".to_owned()),
                ..DecisionResolution::default()
            },
            Actor::Owner,
        )
        .await?;
    let card2 = wait_env_card(&h, &run).await?;
    assert_ne!(
        card2.id, card.id,
        "after fix changes tree, visual re-runs on new tree"
    );
    assert!(
        h.requests_of(RoleId::Coordinator)
            .iter()
            .any(|r| r.prompt.contains("final_check_failed") && r.prompt.contains("verify")),
        "coordinator must have been woken for verify"
    );
    h.engine
        .resolve_decision(
            &run,
            &card2.id,
            DecisionResolution {
                approved: true,
                choice: Some("waive".to_owned()),
                note: Some("still no browser".to_owned()),
                ..DecisionResolution::default()
            },
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    let snap = h.engine.snapshot(&run).await?;
    let final_tree = snap.code_tree_oid.as_ref().ok_or("no tree")?;
    assert!(snap.proofs.iter().any(|p| {
        p.code_tree_oid == *final_tree
            && p.kind == ProofKind::ProjectCheck("verify".to_owned())
            && p.passed
    }));
    h.engine.shutdown().await;
    Ok(())
}

/// Real-engine drill: incomplete-coverage `CouncilEscalation` card rejects `"Cancel Run"` with
/// Approve, and supports `"Re-run Judge"` without waiving the council.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn incomplete_coverage_council_card_reruns_judge_without_waiving_council() -> Res<()> {
    let j1_calls = Arc::new(AtomicUsize::new(0));
    let script = Script::default();
    let handler = move |req: &TurnRequest| {
        if req.role == RoleId::Coordinator {
            return Ok(MockDriverExecutor::completed(
                "sess-coord",
                &serde_json::json!({
                    "tickets": [{"id": "c1", "title": "Two files", "goal": "write two", "owned_paths": ["src/**"]}]
                })
                .to_string(),
                UsageMetrics::default(),
            ));
        }
        if req.role == RoleId::Builder {
            std::fs::create_dir_all(std::path::Path::new(&req.workspace_path).join("src"))?;
            std::fs::write(
                std::path::Path::new(&req.workspace_path).join("src/one.rs"),
                "pub fn one() {}\n",
            )?;
            std::fs::write(
                std::path::Path::new(&req.workspace_path).join("src/two.rs"),
                "pub fn two() {}\n",
            )?;
            return Ok(MockDriverExecutor::completed(
                "sess-b",
                r#"{"summary":"wrote two files"}"#,
                UsageMetrics::default(),
            ));
        }
        if req.member.as_str() == "judge-1-1" {
            let n = j1_calls.fetch_add(1, Ordering::SeqCst);
            let text = if n < 3 {
                // Initial + 2 follow-ups omit src/two.rs -> triggers IncompleteCoverage card.
                r#"{"findings":[],"reviewed_files":["src/one.rs"]}"#
            } else {
                r#"{"findings":[],"reviewed_files":["src/one.rs","src/two.rs"]}"#
            };
            return Ok(MockDriverExecutor::completed(
                "sess-j1",
                text,
                UsageMetrics::default(),
            ));
        }
        if req.lens == Some(VerifierLens::BlindJudge) || req.lens == Some(VerifierLens::DiffReview)
        {
            return Ok(MockDriverExecutor::completed(
                "sess-v",
                r#"{"approved":true,"summary":"ok","findings":[],"reviewed_files":["src/one.rs","src/two.rs"]}"#,
                UsageMetrics::default(),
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
                "cov-rerun",
                "tickets: c1",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(h.engine.wait_for_run(&run, WAIT).await?, RunState::Paused);
    let snap = h.engine.snapshot(&run).await?;
    let card = snap.pending_card().ok_or("no escalation card")?.clone();
    assert_eq!(card.kind, DecisionKind::CouncilEscalation);
    assert!(card.options.iter().any(|o| o == "Re-run Judge"));
    assert!(card.options.iter().any(|o| o == "Reassign & Re-run"));

    // Selecting "Cancel Run" with approved=true must be rejected, never waiving the council.
    assert!(
        h.engine
            .resolve_decision(
                &run,
                &card.id,
                DecisionResolution {
                    approved: true,
                    choice: Some("Cancel Run".to_owned()),
                    ..DecisionResolution::default()
                },
                Actor::Owner
            )
            .await
            .is_err()
    );

    // Choosing "Re-run Judge" re-runs judge-1-1 fresh and completes cleanly with 0 waived gates.
    h.engine
        .resolve_decision(
            &run,
            &card.id,
            DecisionResolution {
                approved: true,
                choice: Some("Re-run Judge".to_owned()),
                ..DecisionResolution::default()
            },
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    let controls = h.engine.controls_view(&run).await?;
    assert!(
        controls.waived_checks.is_empty(),
        "{:?}",
        controls.waived_checks
    );
    h.engine.shutdown().await;
    Ok(())
}
