//! Real-path drills for multi-batch review resumption: ignored unshown file claims,
//! time-budget expiry `TimedOut` card resumption, per-batch Hub-restart durability, and
//! split-file (>160 KB) `ignored_unshown_claims` accounting.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use swarm_checks::ProjectCheckRegistry;
use swarm_core::controls::Actor;
use swarm_core::gates::DecisionKind;
use swarm_core::ids::MemberName;
use swarm_core::ports::{TurnOutcome, TurnRequest, TurnStatus};
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, RoleId, UsageMetrics, VerifierLens};
use swarm_drivers::{DriverError, DriverExecutor, MockDriverExecutor};
use tokio::sync::Notify;

use crate::common::{Harness, Res, Script, WAIT, engine_options, open_engine, respond, spec};
use crate::support::{
    ParkingDriver, approve_card, batch_diff_files, clean_judge_reply, init_fixture, ok_json,
    plan_or_build_large_files, quota_msg, two_file_plan, wait_env_card, write_files_builder,
};

#[expect(clippy::too_many_lines, reason = "diff + judge unshown claims drill")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unshown_file_claims_are_ignored_noted_and_remaining_batches_still_run() -> Res<()> {
    let diff_calls = Arc::new(AtomicUsize::new(0));
    let judge_calls = Arc::new(AtomicUsize::new(0));
    let (dc, jc) = (Arc::clone(&diff_calls), Arc::clone(&judge_calls));
    let script = Script::default();
    let handler = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        if let Some(res) = plan_or_build_large_files(req, "unshown", 2) {
            return res;
        }
        match (req.role, req.lens) {
            (RoleId::Verifier, Some(VerifierLens::DiffReview)) => {
                let files = batch_diff_files(&req.prompt);
                match dc.fetch_add(1, Ordering::SeqCst) {
                    0 => {
                        assert_eq!(files, vec!["src/part1.rs"]);
                        Ok(MockDriverExecutor::completed(
                            "sess-diff-1",
                            r#"{"approved":true,"summary":"both","reviewed_files":["src/part1.rs","src/part2.rs"]}"#,
                            UsageMetrics::default(),
                        ))
                    }
                    1 | 2 => {
                        assert_eq!(files, vec!["src/part2.rs"]);
                        Ok(quota_msg("diff batch 2 quota"))
                    }
                    _ => {
                        assert_eq!(files, vec!["src/part2.rs"]);
                        Ok(MockDriverExecutor::completed(
                            "sess-diff-2",
                            r#"{"approved":true,"summary":"part2","reviewed_files":["src/part2.rs"]}"#,
                            UsageMetrics::default(),
                        ))
                    }
                }
            }
            (RoleId::Verifier, Some(VerifierLens::BlindJudge))
                if req.member.as_str() == "judge-1-1" =>
            {
                let files = batch_diff_files(&req.prompt);
                match jc.fetch_add(1, Ordering::SeqCst) {
                    0 => {
                        assert_eq!(files, vec!["src/part1.rs"]);
                        Ok(MockDriverExecutor::completed(
                            "sess-j1-1",
                            r#"{"findings":[],"reviewed_files":["src/part1.rs","src/part2.rs"]}"#,
                            UsageMetrics::default(),
                        ))
                    }
                    1 | 2 => {
                        assert_eq!(files, vec!["src/part2.rs"]);
                        Ok(quota_msg("judge batch 2 quota"))
                    }
                    _ => {
                        assert_eq!(files, vec!["src/part2.rs"]);
                        Ok(MockDriverExecutor::completed(
                            "sess-j1-2",
                            r#"{"findings":[],"reviewed_files":["src/part2.rs"]}"#,
                            UsageMetrics::default(),
                        ))
                    }
                }
            }
            (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => Ok(clean_judge_reply(req)),
            _ => respond(req, &script),
        }
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;

    let run_fast = h
        .engine
        .launch_run(
            spec(&h.repo_entry.id, "un-diff", "mb", Rigour::Fast, None),
            Actor::Owner,
        )
        .await?;
    let diff_card = wait_env_card(&h, &run_fast).await?;
    approve_card(&h.engine, &run_fast, &diff_card, Some("Approve & Re-run")).await?;
    assert_eq!(
        h.engine.wait_for_run(&run_fast, WAIT).await?,
        RunState::Completed
    );
    assert_eq!(diff_calls.load(Ordering::SeqCst), 4);
    let diff_steps: Vec<_> = h
        .engine
        .list_turn_usage(&run_fast, false)
        .await?
        .into_iter()
        .filter(|s| s.member.as_str().starts_with("review-") && s.review_coverage.is_some())
        .collect();
    assert_eq!(diff_steps.len(), 2);
    let b1 = diff_steps[0].review_coverage.as_ref().ok_or("no b1")?;
    assert_eq!(b1.reviewed_files, vec!["src/part1.rs"]);
    assert_eq!(b1.ignored_unshown_claims, vec!["src/part2.rs"]);
    assert_eq!(
        diff_steps[1]
            .review_coverage
            .as_ref()
            .ok_or("no b2")?
            .ignored_unshown_claims
            .len(),
        0
    );

    let run_std = h
        .engine
        .launch_run(
            spec(&h.repo_entry.id, "un-judge", "mb", Rigour::Standard, None),
            Actor::Owner,
        )
        .await?;
    let judge_card = wait_env_card(&h, &run_std).await?;
    approve_card(&h.engine, &run_std, &judge_card, Some("Approve & Re-run")).await?;
    assert_eq!(
        h.engine.wait_for_run(&run_std, WAIT).await?,
        RunState::Completed
    );
    assert_eq!(judge_calls.load(Ordering::SeqCst), 4);
    let round = h
        .engine
        .list_council_rounds(&run_std)
        .await?
        .pop()
        .ok_or("no round")?;
    let j1_cov = &round.judge_coverage[&MemberName::parse("judge-1-1")?];
    assert_eq!(j1_cov.reviewed_files, vec!["src/part1.rs", "src/part2.rs"]);
    assert_eq!(j1_cov.ignored_unshown_claims, vec!["src/part2.rs"]);
    assert!(
        round
            .coverage_summary()
            .contains("ignored unshown claim(s): src/part2.rs")
    );
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn multi_batch_budget_expiry_resumes_at_remaining_batches() -> Res<()> {
    let judge_calls = Arc::new(AtomicUsize::new(0));
    let judge_c = Arc::clone(&judge_calls);
    let script = Script::default();
    let handler = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        if let Some(res) = plan_or_build_large_files(req, "mb", 2) {
            return res;
        }
        match (req.role, req.lens) {
            (RoleId::Verifier, Some(VerifierLens::DiffReview)) => Ok(ok_json(
                "sess-diff",
                &serde_json::json!({"approved": true, "summary": "ok", "reviewed_files": batch_diff_files(&req.prompt)}),
            )),
            (RoleId::Verifier, Some(VerifierLens::BlindJudge))
                if req.member.as_str() == "judge-1-1" =>
            {
                let files = batch_diff_files(&req.prompt);
                let timed = |text: &str, ms: u64| TurnOutcome {
                    session_id: None,
                    final_text: text.to_owned(),
                    status: TurnStatus::Completed,
                    usage: UsageMetrics {
                        duration_ms: ms,
                        ..UsageMetrics::default()
                    },
                    error: None,
                };
                match judge_c.fetch_add(1, Ordering::SeqCst) {
                    0 => {
                        assert_eq!(files, vec!["src/part1.rs"]);
                        Ok(timed("not json at all", 6_000))
                    }
                    1 => {
                        assert!(req.prompt.contains("Your previous reply was rejected"));
                        Ok(timed(
                            r#"{"findings":[{"severity":"P2","file_path":"src/part1.rs","summary":"batch1 note"}],"reviewed_files":["src/part1.rs"]}"#,
                            5_000,
                        ))
                    }
                    _ => {
                        assert_eq!(files, vec!["src/part2.rs"]);
                        assert!(
                            !req.prompt
                                .contains("Every hand-written changed file's complete diff")
                        );
                        Ok(timed(
                            r#"{"findings":[],"reviewed_files":["src/part2.rs"]}"#,
                            1_000,
                        ))
                    }
                }
            }
            (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => Ok(clean_judge_reply(req)),
            _ => respond(req, &script),
        }
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |opts| {
        opts.judge_turn_timeout = Duration::from_secs(10);
    })
    .await?;
    let run = h
        .engine
        .launch_run(
            spec(&h.repo_entry.id, "mb-judge", "mb", Rigour::Standard, None),
            Actor::Owner,
        )
        .await?;
    let card = wait_env_card(&h, &run).await?;
    assert_eq!(card.kind, DecisionKind::EnvironmentFault);
    assert!(card.body.contains("time limit"));
    let pre_turns = h.engine.list_turn_usage(&run, false).await?;
    let timeout_id: i64 = card.reruns[0]
        .step
        .strip_prefix("turn-")
        .ok_or("bad step")?
        .parse()?;
    let timeout_row = pre_turns
        .iter()
        .find(|t| t.id == timeout_id)
        .ok_or("no timeout row")?;
    let batch1_row = pre_turns
        .iter()
        .find(|t| t.member.as_str() == "judge-1-1" && t.outcome == TurnStatus::Completed)
        .ok_or("no batch1 row")?;
    assert_eq!(timeout_row.outcome, TurnStatus::TimedOut);
    assert_ne!(timeout_row.id, batch1_row.id);

    approve_card(&h.engine, &run, &card, Some("Approve & Re-run")).await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    assert_eq!(judge_calls.load(Ordering::SeqCst), 3);
    let round = h.engine.snapshot(&run).await?.council.ok_or("no council")?;
    assert_eq!(
        round.judge_coverage[&MemberName::parse("judge-1-1")?].reviewed_files,
        vec!["src/part1.rs", "src/part2.rs"]
    );
    assert!(round.findings.iter().any(|f| f.summary == "batch1 note"));
    h.engine.shutdown().await;
    Ok(())
}

#[expect(clippy::too_many_lines, reason = "3-batch Hub restart drill")]
async fn run_three_batch_restart(rigour: Rigour, lens: VerifierLens, label: &str) -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, home, cfg) = init_fixture(tmp.path(), None)?;
    let parked = Arc::new(Notify::new());
    let pre_calls = Arc::new(AtomicUsize::new(0));
    let script = Script::default();
    let driver = Arc::new(ParkingDriver {
        inner: Arc::new(MockDriverExecutor::with_handler(
            move |req: &TurnRequest| {
                if let Some(res) = plan_or_build_large_files(req, "b3", 3) {
                    return res;
                }
                match (req.role, req.lens) {
                    (RoleId::Verifier, Some(l))
                        if l == lens
                            && (lens != VerifierLens::BlindJudge
                                || req.member.as_str() == "judge-1-1") =>
                    {
                        let n = pre_calls.fetch_add(1, Ordering::SeqCst);
                        let files = batch_diff_files(&req.prompt);
                        let body = if lens == VerifierLens::DiffReview {
                            serde_json::json!({"approved": true, "summary": "ok", "reviewed_files": files})
                        } else {
                            let findings = if n == 1 {
                                serde_json::json!([{"severity": "P1", "file_path": "src/part2.rs", "summary": "batch-2 P1 finding"}])
                            } else {
                                serde_json::json!([])
                            };
                            serde_json::json!({"findings": findings, "reviewed_files": files})
                        };
                        Ok(ok_json("sess-pre", &body))
                    }
                    (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => {
                        Ok(clean_judge_reply(req))
                    }
                    _ => respond(req, &script),
                }
            },
        )),
        park_lens: lens,
        park_on_call: 2,
        seen: AtomicUsize::new(0),
        parked: Arc::clone(&parked),
        was_parked: AtomicBool::new(false),
    });
    let engine = swarm_engine::EngineManager::open(
        engine_options(&home, &cfg),
        Arc::clone(&driver) as Arc<dyn DriverExecutor>,
        ProjectCheckRegistry::new(),
    )
    .await?;
    let repo_entry = engine.register_repo(&repo, None).await?;
    let run = engine
        .launch_run(
            spec(&repo_entry.id, label, "three", rigour, None),
            Actor::Owner,
        )
        .await?;
    if !driver.was_parked.load(Ordering::SeqCst) {
        tokio::time::timeout(WAIT, parked.notified()).await?;
    }
    engine.shutdown().await;

    let post_files: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let post_files_c = Arc::clone(&post_files);
    let post_script = Script::default();
    let post_mock = Arc::new(MockDriverExecutor::with_handler(
        move |req: &TurnRequest| {
            if req.lens == Some(lens)
                && (lens != VerifierLens::BlindJudge || req.member.as_str() == "judge-1-1")
            {
                let files = batch_diff_files(&req.prompt);
                post_files_c
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(files.clone());
                let body = if lens == VerifierLens::DiffReview {
                    serde_json::json!({"approved": true, "summary": "part3 ok", "reviewed_files": files})
                } else {
                    serde_json::json!({"findings": [], "reviewed_files": files})
                };
                return Ok(ok_json("sess-post", &body));
            }
            if req.lens == Some(VerifierLens::BlindJudge) {
                return Ok(clean_judge_reply(req));
            }
            respond(req, &post_script)
        },
    ));
    let restarted = open_engine(&home, &cfg, post_mock).await?;
    assert_eq!(
        restarted.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    let seen = post_files
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(seen, vec![vec!["src/part3.rs".to_owned()]]);
    if lens == VerifierLens::BlindJudge {
        let rounds = restarted.list_council_rounds(&run).await?;
        let r1 = rounds
            .iter()
            .find(|r| r.id == "council-1")
            .ok_or("no council-1")?;
        assert!(
            r1.findings
                .iter()
                .any(|f| f.summary == "batch-2 P1 finding" && f.file_path == "src/part2.rs")
        );
    }
    restarted.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn three_batch_review_restart_during_batch_three_preserves_batch_two_progress() -> Res<()> {
    run_three_batch_restart(Rigour::Standard, VerifierLens::BlindJudge, "judge-b3").await?;
    run_three_batch_restart(Rigour::Fast, VerifierLens::DiffReview, "diff-b3").await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn split_large_file_listed_before_final_part_not_flagged_in_ignored_unshown_claims() -> Res<()>
{
    let diff_batches = Arc::new(AtomicUsize::new(0));
    let judge_batches = Arc::new(AtomicUsize::new(0));
    let (db, jb) = (Arc::clone(&diff_batches), Arc::clone(&judge_batches));
    let script = Script::default();
    let handler = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        match (req.role, req.lens) {
            (RoleId::Coordinator, _) => Ok(two_file_plan("big")),
            (RoleId::Builder, _) => {
                let body = "// huge-file-line-padding\n".repeat(9000);
                write_files_builder(req, &[("src/huge.rs", &body)])
            }
            (RoleId::Verifier, Some(VerifierLens::DiffReview)) => {
                db.fetch_add(1, Ordering::SeqCst);
                Ok(MockDriverExecutor::completed(
                    "sess-diff",
                    r#"{"approved":true,"summary":"reviewed","reviewed_files":["src/huge.rs"]}"#,
                    UsageMetrics::default(),
                ))
            }
            (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => {
                if req.member.as_str() == "judge-1-1" {
                    jb.fetch_add(1, Ordering::SeqCst);
                }
                Ok(MockDriverExecutor::completed(
                    "sess-judge",
                    r#"{"findings":[],"reviewed_files":["src/huge.rs"]}"#,
                    UsageMetrics::default(),
                ))
            }
            _ => respond(req, &script),
        }
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    let run_fast = h
        .engine
        .launch_run(
            spec(&h.repo_entry.id, "split-diff", "big", Rigour::Fast, None),
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run_fast, WAIT).await?,
        RunState::Completed
    );
    assert_eq!(diff_batches.load(Ordering::SeqCst), 2);
    for step in h
        .engine
        .list_turn_usage(&run_fast, false)
        .await?
        .into_iter()
        .filter(|s| s.member.as_str().starts_with("review-"))
    {
        assert_eq!(
            step.review_coverage
                .as_ref()
                .ok_or("no cov")?
                .ignored_unshown_claims
                .len(),
            0
        );
    }

    let run_std = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "split-judge",
                "big",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run_std, WAIT).await?,
        RunState::Completed
    );
    assert_eq!(judge_batches.load(Ordering::SeqCst), 2);
    let round = h
        .engine
        .list_council_rounds(&run_std)
        .await?
        .pop()
        .ok_or("no round")?;
    let j1_cov = &round.judge_coverage[&MemberName::parse("judge-1-1")?];
    assert_eq!(j1_cov.reviewed_files, vec!["src/huge.rs"]);
    assert_eq!(j1_cov.ignored_unshown_claims.len(), 0);
    assert!(!round.coverage_summary().contains("ignored unshown"));
    h.engine.shutdown().await;
    Ok(())
}
