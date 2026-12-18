//! Environment-fault card choice drills and live in-flight rerun/dedup guards on the real
//! engine path: waiving checks, proceeding without a judge, mixed final-check batches,
//! in-flight merge/council-fixing rerun refusals, and concurrent judge multi-batch timeout dedup.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use swarm_checks::{BoxFuture, CheckContext, CheckError, ProjectCheck, ProjectCheckRegistry};
use swarm_core::controls::Actor;
use swarm_core::council::{CouncilOutcome, CouncilStatus};
use swarm_core::gates::ProofKind;
use swarm_core::ports::{
    CheckOutcome, CheckStatus, DomainEvent, ProjectCheckSpec, ProjectCheckTrigger, TurnOutcome,
    TurnRequest, TurnStatus,
};
use swarm_core::scheduler::RunState;
use swarm_core::ticket::TicketState;
use swarm_core::types::{Rigour, RoleId, UsageMetrics, VerifierLens};
use swarm_drivers::MockDriverExecutor;
use swarm_engine::DecisionResolution;

use crate::common::{Harness, Res, Script, WAIT, respond, spec};
use crate::support::{
    ReleaseOnDrop, approve_card, jig, ok_json, plan_or_build_large_files, quota, wait_env_card,
};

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
    approve_card(&h.engine, &run, &card, Some("waive")).await?;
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
            .contains("`full_check` FAILED, waived by owner decision")
    );
    let controls = h.engine.controls_view(&run).await?;
    assert!(
        controls
            .waived_checks
            .iter()
            .any(|w| w.gate_id == "full_check_on_head")
    );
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
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(completed_waived.iter().any(|g| g == "full_check_on_head"));
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn proceed_without_judge_records_reduced_council_and_informs_later_judges() -> Res<()> {
    let failed = Arc::new(AtomicUsize::new(0));
    let script = Script {
        p1_in_first_council: true,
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
    approve_card(&h.engine, &run, &card, Some("proceed_without_judge")).await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );

    let rounds = h.engine.list_council_rounds(&run).await?;
    assert!(rounds.len() >= 2);
    let r1 = &rounds[0];
    assert!(r1.is_reduced() && r1.degraded_single_family);
    assert_eq!(r1.expected_judges.len(), 1);
    assert_eq!(r1.dropped_judges[0].member.as_str(), "judge-1-2");
    let r2 = rounds.last().ok_or("missing round 2")?;
    assert!(!r2.is_reduced() && r2.expected_judges.len() == 2);
    let r2_judge = h
        .mock
        .requests()
        .into_iter()
        .find(|r| r.member.as_str().starts_with("judge-2-"))
        .ok_or("missing round 2 judge")?;
    assert!(
        !r2_judge
            .prompt
            .contains("this blind council is running with 1 of 2 configured judge(s)")
            && !r2_judge.prompt.contains("judge-1-2")
    );
    let controls = h.engine.controls_view(&run).await?;
    assert_eq!(controls.reduced_councils.len(), 1);
    assert!(matches!(r2.evaluate(), CouncilOutcome::Passed { .. }));
    h.engine.shutdown().await;
    Ok(())
}

struct StubCheck {
    id: &'static str,
    missing_tool: bool,
}

impl ProjectCheck for StubCheck {
    fn id(&self) -> &str {
        self.id
    }
    fn spec(&self) -> ProjectCheckSpec {
        ProjectCheckSpec {
            id: self.id.to_owned(),
            description: "stub check".to_owned(),
            trigger: ProjectCheckTrigger::Always,
        }
    }
    fn run<'a>(&'a self, ctx: &'a CheckContext) -> BoxFuture<'a, Result<CheckOutcome, CheckError>> {
        let (status, summary) = if self.missing_tool {
            (
                CheckStatus::MissingTool,
                format!("{}: playwright not installed", self.id),
            )
        } else if ctx.worktree_path.join("src/fix.txt").exists() {
            (CheckStatus::Passed, format!("{}: ok", self.id))
        } else {
            (CheckStatus::Failed, format!("{}: contract broken", self.id))
        };
        let out = ctx.outcome(
            ProofKind::ProjectCheck(self.id.to_owned()),
            status,
            summary,
            None,
            0,
        );
        Box::pin(async move { Ok(out) })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mixed_final_batch_waiving_visual_wakes_coordinator_for_verify_failure() -> Res<()> {
    let mut checks = ProjectCheckRegistry::new();
    checks.register(Arc::new(StubCheck {
        id: "verify",
        missing_tool: false,
    }))?;
    checks.register(Arc::new(StubCheck {
        id: "visual",
        missing_tool: true,
    }))?;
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
    assert!(card.title.contains("visual") && card.body.contains("contract broken"));
    approve_card(&h.engine, &run, &card, Some("waive")).await?;

    let card2 = wait_env_card(&h, &run).await?;
    assert_ne!(card2.id, card.id);
    assert!(
        h.requests_of(RoleId::Coordinator)
            .iter()
            .any(|r| r.prompt.contains("final_check_failed") && r.prompt.contains("verify"))
    );
    approve_card(&h.engine, &run, &card2, Some("waive")).await?;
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

#[expect(clippy::too_many_lines, reason = "end-to-end in-flight guard drill")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rerun_refuses_inflight_merge_and_council_fixing_then_completes_cleanly() -> Res<()> {
    let dir = tempfile::tempdir()?;
    let hold_fix = Arc::new(AtomicBool::new(false));
    let _release_fix = ReleaseOnDrop::set_true(Arc::clone(&hold_fix));
    let fix_entered = Arc::new(AtomicBool::new(false));
    let (fix_c, entered_c) = (Arc::clone(&hold_fix), Arc::clone(&fix_entered));
    let script = Script {
        p1_in_first_council: true,
        ..Script::default()
    };
    let handler = move |req: &TurnRequest| {
        if req.role == RoleId::Builder && req.member.as_str().starts_with("fix-") {
            entered_c.store(true, Ordering::SeqCst);
            tokio::task::block_in_place(|| {
                while !fix_c.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(20));
                }
            });
        }
        respond(req, &script)
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    std::fs::write(dir.path().join("hold_merge"), "")?;
    jig(
        &h,
        dir.path(),
        "case \"$PWD\" in *merge-tmp*)\n\
           touch \"$DRILL/merge_entered\"\n\
           while [ -f \"$DRILL/hold_merge\" ]; do sleep 0.05; done\n\
         ;; esac\nexit 0\n",
    )?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "rerun-guards",
                "tickets: m1 m2",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    let snap = h
        .wait_until(&run, |s| {
            s.tickets
                .iter()
                .any(|t| t.state == TicketState::MergeQueued)
                && dir.path().join("merge_entered").exists()
        })
        .await?;
    let queued_tid = snap
        .tickets
        .iter()
        .find(|t| t.state == TicketState::MergeQueued)
        .ok_or("no MergeQueued ticket")?
        .id
        .clone();
    let proofs = h.engine.list_proofs(&run, false).await?;
    let (fast_id, _) = proofs
        .iter()
        .find(|(_, p)| {
            p.kind == ProofKind::FastCheck && p.passed && p.ticket_id.as_ref() == Some(&queued_tid)
        })
        .ok_or("missing passed fast check")?;
    let err = h
        .engine
        .rerun_step(&run, &format!("proof-{fast_id}"), Actor::Owner)
        .await
        .err()
        .ok_or("expected fast-check rerun refusal while merge in flight")?;
    assert!(
        err.to_string().contains("in flight") || err.to_string().contains("merge_queued"),
        "{err}"
    );
    let _ = std::fs::remove_file(dir.path().join("hold_merge"));

    h.wait_until(&run, |s| {
        s.council
            .as_ref()
            .is_some_and(|c| c.status == CouncilStatus::Fixing)
            && fix_entered.load(Ordering::SeqCst)
    })
    .await?;
    let turns = h.engine.list_turn_usage(&run, false).await?;
    for member in ["judge-1-1", "audit-council-1"] {
        let id = turns
            .iter()
            .find(|t| t.member.as_str() == member)
            .ok_or("missing council turn")?
            .id;
        assert!(
            h.engine
                .rerun_step(&run, &format!("turn-{id}"), Actor::Owner)
                .await
                .is_err()
        );
    }
    hold_fix.store(true, Ordering::SeqCst);
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    h.engine.shutdown().await;
    Ok(())
}

#[expect(clippy::too_many_lines, reason = "concurrent two-judge budget drill")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_judges_hitting_zero_budget_do_not_collapse_in_card_dedup() -> Res<()> {
    let entered = Arc::new(AtomicUsize::new(0));
    let j1_calls = Arc::new(AtomicUsize::new(0));
    let j2_calls = Arc::new(AtomicUsize::new(0));
    let (entered_cl, j1_c, j2_c) = (
        Arc::clone(&entered),
        Arc::clone(&j1_calls),
        Arc::clone(&j2_calls),
    );
    let script = Script::default();
    let h = Harness::with_handler(
        true,
        ProjectCheckRegistry::new(),
        move |req| {
            if let Some(res) = plan_or_build_large_files(req, "t1", 2) {
                return res;
            }
            match req.lens {
                Some(VerifierLens::DiffReview) => Ok(ok_json(
                    "s-v",
                    &serde_json::json!({
                        "approved": true, "summary": "ok",
                        "reviewed_files": crate::support::batch_diff_files(&req.prompt)
                    }),
                )),
                Some(VerifierLens::BlindJudge) => {
                    let counter = if req.member.as_str() == "judge-1-1" {
                        &j1_c
                    } else {
                        &j2_c
                    };
                    if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                        entered_cl.fetch_add(1, Ordering::SeqCst);
                        let until = Instant::now() + Duration::from_secs(2);
                        while entered_cl.load(Ordering::SeqCst) < 2 && Instant::now() < until {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Ok(TurnOutcome {
                            session_id: None,
                            final_text: r#"{"findings":[],"reviewed_files":["src/part1.rs"]}"#
                                .to_owned(),
                            status: TurnStatus::Completed,
                            usage: UsageMetrics {
                                duration_ms: 11_000,
                                ..UsageMetrics::default()
                            },
                            error: None,
                        })
                    } else {
                        assert!(
                            req.prompt.contains("src/part2.rs")
                                && !req.prompt.contains("diff --git a/src/part1.rs")
                        );
                        Ok(MockDriverExecutor::completed(
                            "s-j-b2",
                            r#"{"findings":[],"reviewed_files":["src/part2.rs"]}"#,
                            UsageMetrics::default(),
                        ))
                    }
                }
                _ => respond(req, &script),
            }
        },
        |opts| opts.judge_turn_timeout = Duration::from_secs(10),
    )
    .await?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "both-judges-budget",
                "g",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    let card = h
        .wait_until(&run, |s| {
            s.pending_card().is_some_and(|c| c.reruns.len() == 2)
        })
        .await?
        .pending_card()
        .ok_or("expected 2 judge reruns")?
        .clone();
    assert_ne!(card.reruns[0].step, card.reruns[1].step);
    h.engine
        .resolve_decision(
            &run,
            &card.id,
            DecisionResolution {
                approved: true,
                choice: Some("Approve & Re-run".to_owned()),
                ..DecisionResolution::default()
            },
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    assert_eq!(j1_calls.load(Ordering::SeqCst), 2);
    assert_eq!(j2_calls.load(Ordering::SeqCst), 2);
    h.engine.shutdown().await;
    Ok(())
}
