//! Real-path integration drills for coverage follow-up fault routing and driver error
//! propagation (Seams 6 & 7).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use swarm_checks::ProjectCheckRegistry;
use swarm_core::ids::MemberName;
use swarm_core::ports::{TurnOutcome, TurnRequest, TurnStatus};
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, RoleId, UsageMetrics, VerifierLens};
use swarm_drivers::{DriverError, MockDriverExecutor};
use swarm_engine::DecisionResolution;

use crate::common::{Harness, Res, Script, WAIT, respond, spec};
use crate::controls_drills::wait_env_card;
use crate::seam_council_drills::{two_file_builder, two_file_plan};

/// Seam 6: a coverage follow-up turn (blind judge AND diff review) hitting an environment fault
/// pauses on one card and re-runs ONLY that follow-up (never re-running the initial batch),
/// keeps prior coverage and findings, and works cleanly with `session_id = None` on blinded turns.
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end diff-review and blind-judge follow-up fault drill"
)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn coverage_followup_fault_reruns_only_followup_without_session_id() -> Res<()> {
    let diff_calls = Arc::new(AtomicUsize::new(0));
    let diff_c = Arc::clone(&diff_calls);
    let j1_calls = Arc::new(AtomicUsize::new(0));
    let j1_c = Arc::clone(&j1_calls);
    let script = Script::default();
    let handler = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        match (req.role, req.lens) {
            (RoleId::Coordinator, _) => Ok(two_file_plan()),
            (RoleId::Builder, _) => two_file_builder(req),
            (RoleId::Verifier, Some(VerifierLens::DiffReview)) => {
                let n = diff_c.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // Initial diff-review batch covers only src/a.rs -> triggers follow-up for src/b.rs.
                    Ok(TurnOutcome {
                        session_id: Some("sess-diff-0".to_owned()),
                        final_text:
                            r#"{"approved":true,"summary":"a ok","reviewed_files":["src/a.rs"]}"#
                                .to_owned(),
                        status: TurnStatus::Completed,
                        usage: UsageMetrics::default(),
                        error: None,
                    })
                } else if n <= 2 {
                    // Follow-up faults (initial + 1 retry) -> pauses on one EnvironmentFault card!
                    assert!(
                        req.prompt.contains("follow-up for unreviewed files"),
                        "expected diff follow-up prompt:\n{}",
                        req.prompt
                    );
                    Ok(TurnOutcome {
                        session_id: None,
                        final_text: String::new(),
                        status: TurnStatus::QuotaExhausted,
                        usage: UsageMetrics::default(),
                        error: Some("diff followup quota 429".to_owned()),
                    })
                } else {
                    // After card approval: MUST re-run ONLY the follow-up for src/b.rs!
                    assert!(
                        req.prompt.contains("follow-up for unreviewed files"),
                        "rerun must re-run follow-up, not initial diff review:\n{}",
                        req.prompt
                    );
                    Ok(TurnOutcome {
                        session_id: Some("sess-diff-ok".to_owned()),
                        final_text:
                            r#"{"approved":true,"summary":"b ok","reviewed_files":["src/b.rs"]}"#
                                .to_owned(),
                        status: TurnStatus::Completed,
                        usage: UsageMetrics::default(),
                        error: None,
                    })
                }
            }
            (RoleId::Verifier, Some(VerifierLens::BlindJudge))
                if req.member.as_str() == "judge-1-1" =>
            {
                let n = j1_c.fetch_add(1, Ordering::SeqCst);
                // Blinded turns must never carry a persisted session_id.
                assert_eq!(
                    req.session_id, None,
                    "blinded judge turn {n} had session_id"
                );
                if n == 0 {
                    // Initial turn covers only src/a.rs with a P2 finding + returns a session_id
                    // (which must NOT be persisted).
                    Ok(TurnOutcome {
                        session_id: Some("ephemeral-blind-session".to_owned()),
                        final_text: r#"{"findings":[{"severity":"P2","file_path":"src/a.rs","summary":"nit on a"}],"reviewed_files":["src/a.rs"]}"#
                            .to_owned(),
                        status: TurnStatus::Completed,
                        usage: UsageMetrics::default(),
                        error: None,
                    })
                } else if n <= 2 {
                    // Follow-up faults (initial + 1 retry).
                    assert!(
                        req.prompt
                            .contains("## Follow-up: unreviewed hand-written files"),
                        "expected judge follow-up prompt:\n{}",
                        req.prompt
                    );
                    Ok(TurnOutcome {
                        session_id: None,
                        final_text: String::new(),
                        status: TurnStatus::QuotaExhausted,
                        usage: UsageMetrics::default(),
                        error: Some("judge followup quota 429".to_owned()),
                    })
                } else {
                    // Re-run after card approval: MUST re-run ONLY the follow-up for src/b.rs!
                    assert!(
                        req.prompt
                            .contains("## Follow-up: unreviewed hand-written files"),
                        "rerun must re-run follow-up, not initial judge batch:\n{}",
                        req.prompt
                    );
                    Ok(TurnOutcome {
                        session_id: Some("ephemeral-blind-session-2".to_owned()),
                        final_text: r#"{"findings":[],"reviewed_files":["src/b.rs"]}"#.to_owned(),
                        status: TurnStatus::Completed,
                        usage: UsageMetrics::default(),
                        error: None,
                    })
                }
            }
            _ => respond(req, &script),
        }
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    // Part A: Fast rigour runs DiffReview follow-up fault and re-runs ONLY the follow-up.
    let run_fast = h
        .engine
        .launch_run(spec(
            &h.repo_entry.id,
            "seam-6-diff",
            "two files",
            Rigour::Fast,
            None,
        ))
        .await?;
    let diff_card = wait_env_card(&h, &run_fast).await?;
    assert!(
        diff_card.body.contains("diff followup quota 429"),
        "{}",
        diff_card.body
    );
    h.engine
        .resolve_decision(
            &run_fast,
            &diff_card.id,
            DecisionResolution {
                approved: true,
                ..DecisionResolution::default()
            },
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run_fast, WAIT).await?,
        RunState::Completed
    );

    // Part B: Standard rigour runs BlindJudge follow-up fault (with session_id = None) and
    // re-runs ONLY the follow-up while preserving initial coverage and findings.
    let run = h
        .engine
        .launch_run(spec(
            &h.repo_entry.id,
            "seam-6-judge",
            "two files",
            Rigour::Standard,
            None,
        ))
        .await?;
    let judge_card = wait_env_card(&h, &run).await?;
    assert!(
        judge_card.body.contains("judge followup quota 429"),
        "{}",
        judge_card.body
    );
    h.engine
        .resolve_decision(
            &run,
            &judge_card.id,
            DecisionResolution {
                approved: true,
                ..DecisionResolution::default()
            },
        )
        .await?;

    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    // Initial batches ran ONCE (n=0); follow-up ran 2 failed attempts (n=1,2) + 1 rerun (n=3) = 4 total.
    assert_eq!(diff_calls.load(Ordering::SeqCst), 4);
    assert_eq!(j1_calls.load(Ordering::SeqCst), 4);
    let snap = h.engine.snapshot(&run).await?;
    let round = snap.council.ok_or("missing council")?;
    let j1_cov = round
        .judge_coverage
        .get(&MemberName::parse("judge-1-1")?)
        .ok_or("missing judge-1-1 coverage")?;
    assert_eq!(j1_cov.reviewed_files, vec!["src/a.rs", "src/b.rs"]);
    assert!(
        round.findings.iter().any(|f| f.summary == "nit on a"),
        "initial P2 finding must survive follow-up fault & rerun: {:?}",
        round.findings
    );
    h.engine.shutdown().await;
    Ok(())
}

/// Seam 7: `TurnOutcome::error` is persisted on the `turn-N` step record AND quoted on the
/// environment-fault card, both on the initial fault and after re-running that step.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turn_outcome_error_quoted_on_step_and_card_including_after_rerun() -> Res<()> {
    let attempts = Arc::new(AtomicUsize::new(0));
    let att = Arc::clone(&attempts);
    let script = Script::default();
    let handler = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        if req.role == RoleId::Builder {
            let n = att.fetch_add(1, Ordering::SeqCst);
            if n < 2 {
                return Ok(TurnOutcome {
                    session_id: None,
                    final_text: "partial stdout 1".to_owned(),
                    status: TurnStatus::Failed("provider crashed".to_owned()),
                    usage: UsageMetrics::default(),
                    error: Some("exact provider diagnostic 503".to_owned()),
                });
            }
            if n < 4 {
                return Ok(TurnOutcome {
                    session_id: None,
                    final_text: "partial stdout 2".to_owned(),
                    status: TurnStatus::Failed("provider crashed again".to_owned()),
                    usage: UsageMetrics::default(),
                    error: Some("rerun provider diagnostic 504".to_owned()),
                });
            }
        }
        respond(req, &script)
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    let run = h
        .engine
        .launch_run(spec(
            &h.repo_entry.id,
            "seam-7",
            "tickets: s7",
            Rigour::Tweak,
            None,
        ))
        .await?;

    let card1 = wait_env_card(&h, &run).await?;
    assert!(
        card1.body.contains("exact provider diagnostic 503"),
        "card 1 must quote TurnOutcome::error:\n{}",
        card1.body
    );
    let turns1 = h.engine.list_turn_usage(&run, true).await?;
    assert!(
        turns1
            .iter()
            .any(|t| t.error_message.as_deref() == Some("exact provider diagnostic 503")),
        "turn-N step record must store TurnOutcome::error: {turns1:?}"
    );

    // Approve card 1 to re-run -> hits second provider error on rerun!
    h.engine
        .resolve_decision(
            &run,
            &card1.id,
            DecisionResolution {
                approved: true,
                ..DecisionResolution::default()
            },
        )
        .await?;
    let card2 = wait_env_card(&h, &run).await?;
    assert_ne!(card2.id, card1.id);
    assert!(
        card2.body.contains("rerun provider diagnostic 504"),
        "rerun card must quote second TurnOutcome::error:\n{}",
        card2.body
    );
    let turns2 = h.engine.list_turn_usage(&run, true).await?;
    assert!(
        turns2
            .iter()
            .any(|t| t.error_message.as_deref() == Some("rerun provider diagnostic 504")),
        "rerun turn-M step record must store second TurnOutcome::error: {turns2:?}"
    );

    // Approve card 2 -> builder succeeds and run completes.
    h.engine
        .resolve_decision(
            &run,
            &card2.id,
            DecisionResolution {
                approved: true,
                ..DecisionResolution::default()
            },
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    h.engine.shutdown().await;
    Ok(())
}

fn diff_files(prompt: &str) -> Vec<String> {
    prompt
        .lines()
        .filter_map(|l| {
            l.strip_prefix("diff --git a/")?
                .split_once(" b/")
                .map(|(p, _)| p.to_owned())
        })
        .collect()
}

/// Real-path Seam 4 drill: in a 2-judge multi-batch council, judge-1-1 claims an unshown file
/// in batch 1 and completes while judge-1-2 is held in flight; owner re-runs judge-1-1 fresh
/// while judge-1-2 is still running -> judge-1-1 gets a fresh batch-1 packet, faults on batch 2,
/// resumes batch 2 only, and its final `ignored_unshown_claims` is empty (NOT leaked).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fresh_judge_rerun_while_sibling_runs_gets_fresh_packet_and_clean_ignored_claims() -> Res<()>
{
    let j1_calls = Arc::new(AtomicUsize::new(0));
    let j1_seen_fresh_b1 = Arc::new(AtomicBool::new(false));
    let j2_entered = Arc::new(AtomicBool::new(false));
    let j2_hold = Arc::new(AtomicBool::new(true));
    let (j1c, j1f, j2e, j2h) = (
        Arc::clone(&j1_calls),
        Arc::clone(&j1_seen_fresh_b1),
        Arc::clone(&j2_entered),
        Arc::clone(&j2_hold),
    );
    let script = Script::default();
    let handler = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        let ws = std::path::Path::new(&req.workspace_path);
        match (req.role, req.lens) {
            (RoleId::Coordinator, _) => Ok(MockDriverExecutor::completed(
                "sess-c",
                r#"{"tickets":[{"id":"s4","title":"Two large files","goal":"g","owned_paths":["src/**"]}]}"#,
                UsageMetrics::default(),
            )),
            (RoleId::Builder, _) => {
                let f1 = format!("{}// P1\n", "// pad-1-padding\n".repeat(6500));
                let f2 = format!("{}// P2\n", "// pad-2-padding\n".repeat(6500));
                crate::common::write(ws, "src/part1.rs", &f1)
                    .map_err(|e| DriverError::Protocol(e.to_string()))?;
                crate::common::write(ws, "src/part2.rs", &f2)
                    .map_err(|e| DriverError::Protocol(e.to_string()))?;
                Ok(MockDriverExecutor::completed(
                    "sess-b",
                    r#"{"summary":"two files"}"#,
                    UsageMetrics::default(),
                ))
            }
            (RoleId::Verifier, Some(VerifierLens::DiffReview)) => Ok(MockDriverExecutor::completed(
                "sess-d",
                &serde_json::json!({"approved": true, "summary": "ok", "reviewed_files": diff_files(&req.prompt)}).to_string(),
                UsageMetrics::default(),
            )),
            (RoleId::Verifier, Some(VerifierLens::BlindJudge))
                if req.member.as_str() == "judge-1-1" =>
            {
                let files = diff_files(&req.prompt);
                match j1c.fetch_add(1, Ordering::SeqCst) {
                    0 => Ok(MockDriverExecutor::completed(
                        "s-j1-0",
                        r#"{"findings":[],"reviewed_files":["src/part1.rs","src/part2.rs"]}"#,
                        UsageMetrics::default(),
                    )),
                    1 => Ok(MockDriverExecutor::completed(
                        "s-j1-1",
                        r#"{"findings":[],"reviewed_files":["src/part2.rs"]}"#,
                        UsageMetrics::default(),
                    )),
                    2 => {
                        assert_eq!(files, vec!["src/part1.rs"], "fresh rerun must start at batch 1");
                        j1f.store(true, Ordering::SeqCst);
                        Ok(MockDriverExecutor::completed(
                            "s-j1-2",
                            r#"{"findings":[],"reviewed_files":["src/part1.rs"]}"#,
                            UsageMetrics::default(),
                        ))
                    }
                    3 | 4 => Ok(TurnOutcome {
                        session_id: None,
                        final_text: String::new(),
                        status: TurnStatus::QuotaExhausted,
                        usage: UsageMetrics::default(),
                        error: Some("fresh b2 quota".to_owned()),
                    }),
                    _ => {
                        assert_eq!(files, vec!["src/part2.rs"], "resumed fresh b2 only");
                        Ok(MockDriverExecutor::completed(
                            "s-j1-3",
                            r#"{"findings":[],"reviewed_files":["src/part2.rs"]}"#,
                            UsageMetrics::default(),
                        ))
                    }
                }
            }
            (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => {
                j2e.store(true, Ordering::SeqCst);
                tokio::task::block_in_place(|| {
                    while j2h.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(15));
                    }
                });
                Ok(MockDriverExecutor::completed(
                    "sess-j2",
                    &serde_json::json!({"findings": [], "reviewed_files": diff_files(&req.prompt)}).to_string(),
                    UsageMetrics::default(),
                ))
            }
            _ => respond(req, &script),
        }
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    let run = h
        .engine
        .launch_run(spec(
            &h.repo_entry.id,
            "seam4",
            "s4",
            Rigour::Standard,
            None,
        ))
        .await?;
    h.wait_until(&run, |s| {
        j2_entered.load(Ordering::SeqCst)
            && s.council
                .as_ref()
                .is_some_and(|c| c.submitted_judges.iter().any(|m| m.as_str() == "judge-1-1"))
    })
    .await?;
    let j1_step = h
        .engine
        .list_turn_usage(&run, false)
        .await?
        .into_iter()
        .rev()
        .find(|t| t.member.as_str() == "judge-1-1")
        .map(|t| format!("turn-{}", t.id))
        .ok_or("missing judge-1-1 turn")?;
    h.engine.rerun_step(&run, &j1_step, "owner").await?;
    let card = wait_env_card(&h, &run).await?;
    assert!(j1_seen_fresh_b1.load(Ordering::SeqCst));
    j2_hold.store(false, Ordering::SeqCst);
    h.engine
        .resolve_decision(
            &run,
            &card.id,
            DecisionResolution {
                approved: true,
                ..DecisionResolution::default()
            },
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    let round = h
        .engine
        .list_council_rounds(&run)
        .await?
        .pop()
        .ok_or("missing round")?;
    let cov = round
        .judge_coverage
        .get(&MemberName::parse("judge-1-1")?)
        .ok_or("missing judge-1-1 coverage")?;
    assert!(cov.ignored_unshown_claims.is_empty(), "{cov:?}");
    h.engine.shutdown().await;
    Ok(())
}
