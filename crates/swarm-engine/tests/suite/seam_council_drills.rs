//! Real-path integration drills for council/coverage/driver seams:
//! 1. Reduced council still escalates incomplete coverage; reassign + `reset_judge` freshness.
//! 2. Incomplete-coverage `CouncilEscalation` resolved via `Reassign & Re-run` updates
//!    `expected_judges` without waiving the council.
//! 3. Coverage follow-up fault (diff review & blind judge) re-runs only the follow-up with
//!    `session_id = None` on blinded turns.
//! 4. `TurnOutcome::error` is stored on `turn-N` and quoted on fault cards across re-runs.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use swarm_checks::ProjectCheckRegistry;
use swarm_core::controls::{Actor, ModelReassignmentInput, ModelTarget};
use swarm_core::council::CouncilStatus;
use swarm_core::gates::DecisionKind;
use swarm_core::ids::MemberName;
use swarm_core::ports::{DriverKind, TurnOutcome, TurnRequest, TurnStatus};
use swarm_core::scheduler::{PauseReason, RunState};
use swarm_core::types::{ModelFamily, Rigour, RoleId, UsageMetrics, VerifierLens};
use swarm_drivers::{DriverError, MockDriverExecutor};
use swarm_engine::{DecisionResolution, ReassignModelSpec};

use crate::common::{Harness, Res, Script, WAIT, respond, spec};
use crate::support::{
    approve_card, coord_plan_or_brief, quota, quota_msg, wait_env_card, write_files_builder,
};

const AB_FILES: &[(&str, &str)] = &[
    ("src/a.rs", "pub const A: i32 = 1;\n"),
    ("src/b.rs", "pub const B: i32 = 2;\n"),
];

#[expect(clippy::too_many_lines, reason = "two-part council coverage drill")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn coverage_meets_proceed_without_judge_and_reassign_rerun() -> Res<()> {
    // Part A: proceed_without_judge omits dropped judge while incomplete remaining judge escalates.
    let j2_faults = Arc::new(AtomicUsize::new(0));
    let script = Script::default();
    let handler = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        match (req.role, req.lens) {
            (RoleId::Coordinator, _) => Ok(coord_plan_or_brief(req, "t1")),
            (RoleId::Builder, _) => write_files_builder(req, AB_FILES),
            (RoleId::Verifier, Some(VerifierLens::BlindJudge))
                if req.member.as_str() == "judge-1-2" =>
            {
                if j2_faults.fetch_add(1, Ordering::SeqCst) < 2 {
                    return Ok(quota(req));
                }
                Ok(MockDriverExecutor::completed(
                    "sess-j2",
                    r#"{"findings":[],"reviewed_files":["src/a.rs","src/b.rs"]}"#,
                    UsageMetrics::default(),
                ))
            }
            (RoleId::Verifier, Some(VerifierLens::BlindJudge))
                if req.member.as_str() == "judge-1-1" =>
            {
                Ok(MockDriverExecutor::completed(
                    "sess-j1",
                    r#"{"findings":[],"reviewed_files":["src/a.rs"]}"#,
                    UsageMetrics::default(),
                ))
            }
            _ => respond(req, &script),
        }
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "seam-5",
                "two files",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    let env_card = wait_env_card(&h, &run).await?;
    approve_card(&h.engine, &run, &env_card, Some("proceed_without_judge")).await?;
    let paused = h
        .wait_until(&run, |s| {
            s.state == RunState::Paused
                && s.pending_card()
                    .is_some_and(|c| c.kind == DecisionKind::CouncilEscalation)
        })
        .await?;
    assert_eq!(paused.pause_reason, Some(PauseReason::CouncilEscalated));
    let esc_card = paused.pending_card().ok_or("missing escalation card")?;
    assert!(
        esc_card
            .body
            .contains("Reduced council: proceeded without judge-1-2")
            && esc_card.body.contains("src/b.rs")
    );
    let round = paused.council.as_ref().ok_or("missing council")?;
    assert_eq!(round.status, CouncilStatus::Escalated);
    assert!(
        !round
            .judge_coverage
            .contains_key(&MemberName::parse("judge-1-2")?)
    );
    h.engine.shutdown().await;

    // Part B: reassign judge-1-2 on env-fault card & verify reset_judge clears only that judge.
    let j2_faults_b = Arc::new(AtomicUsize::new(0));
    let script_b = Script::default();
    let handler_b = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        match (req.role, req.lens) {
            (RoleId::Coordinator, _) => Ok(coord_plan_or_brief(req, "t1")),
            (RoleId::Builder, _) => write_files_builder(req, AB_FILES),
            (RoleId::Verifier, Some(VerifierLens::BlindJudge))
                if req.member.as_str() == "judge-1-2" =>
            {
                if req.model == "gemini-pro" && j2_faults_b.fetch_add(1, Ordering::SeqCst) < 2 {
                    return Ok(quota(req));
                }
                Ok(MockDriverExecutor::completed(
                    "sess-j2b",
                    r#"{"findings":[],"reviewed_files":["src/a.rs","src/b.rs"]}"#,
                    UsageMetrics::default(),
                ))
            }
            (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => {
                Ok(MockDriverExecutor::completed(
                    "sess-j1b",
                    r#"{"findings":[],"reviewed_files":["src/a.rs","src/b.rs"]}"#,
                    UsageMetrics::default(),
                ))
            }
            _ => respond(req, &script_b),
        }
    };
    let hb = Harness::with_handler(true, ProjectCheckRegistry::new(), handler_b, |_| {}).await?;
    let run_b = hb
        .engine
        .launch_run(
            spec(
                &hb.repo_entry.id,
                "seam-5b",
                "two files",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    let card_b = wait_env_card(&hb, &run_b).await?;
    hb.engine
        .reassign_model(
            &run_b,
            ReassignModelSpec {
                target: ModelTarget::Member(MemberName::parse("judge-1-1")?),
                driver: Some(DriverKind::ClaudeCli),
                provider: "anthropic".to_owned(),
                model: "claude-opus".to_owned(),
                override_family_rule: false,
                reason: Some("upgrade judge".to_owned()),
                actor: Actor::Owner,
            },
        )
        .await?;
    hb.engine
        .resolve_decision(
            &run_b,
            &card_b.id,
            DecisionResolution {
                approved: true,
                choice: Some("reassign".to_owned()),
                reassign: Some(ModelReassignmentInput {
                    target: None,
                    driver: Some(DriverKind::Acp),
                    provider: "antigravity".to_owned(),
                    model: "gemini-2.5-flash".to_owned(),
                    override_family_rule: false,
                    reason: Some("pro out of quota".to_owned()),
                }),
                ..DecisionResolution::default()
            },
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        hb.engine.wait_for_run(&run_b, WAIT).await?,
        RunState::Completed
    );
    let mut round_b = hb
        .engine
        .snapshot(&run_b)
        .await?
        .council
        .ok_or("no council")?;
    let j1 = MemberName::parse("judge-1-1")?;
    let j2 = MemberName::parse("judge-1-2")?;
    assert_eq!(
        round_b.judge_coverage[&j2].reviewed_files,
        vec!["src/a.rs", "src/b.rs"]
    );
    assert!(round_b.reset_judge(&j1).is_err());
    round_b.status = CouncilStatus::Judging;
    round_b.reset_judge(&j1)?;
    assert!(!round_b.judge_coverage.contains_key(&j1) && round_b.judge_coverage.contains_key(&j2));
    hb.engine.shutdown().await;
    Ok(())
}

#[expect(clippy::too_many_lines, reason = "incomplete coverage reassign drill")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn incomplete_coverage_card_reassign_updates_expected_judges_and_completes() -> Res<()> {
    let calls = Arc::new(AtomicUsize::new(0));
    let script = Script::default();
    let h = Harness::with_handler(
        true,
        ProjectCheckRegistry::new(),
        move |req| match (req.role, req.lens) {
            (RoleId::Coordinator, _) => Ok(coord_plan_or_brief(req, "t1")),
            (RoleId::Builder, _) => write_files_builder(req, AB_FILES),
            (RoleId::Verifier, Some(VerifierLens::BlindJudge))
                if req.member.as_str() == "judge-1-2" =>
            {
                if calls.fetch_add(1, Ordering::SeqCst) < 3 {
                    return Ok(MockDriverExecutor::completed(
                        "s-j2-inc",
                        r#"{"findings":[],"reviewed_files":["src/a.rs"]}"#,
                        UsageMetrics::default(),
                    ));
                }
                assert_eq!(req.model, "gpt-5.4");
                Ok(MockDriverExecutor::completed(
                    "s-j2-ok",
                    r#"{"findings":[],"reviewed_files":["src/a.rs","src/b.rs"]}"#,
                    UsageMetrics::default(),
                ))
            }
            (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => {
                Ok(MockDriverExecutor::completed(
                    "s-j1",
                    r#"{"findings":[],"reviewed_files":["src/a.rs","src/b.rs"]}"#,
                    UsageMetrics::default(),
                ))
            }
            _ => respond(req, &script),
        },
        |opts| {
            opts.available_drivers = Some(vec![
                DriverKind::ClaudeCli,
                DriverKind::Acp,
                DriverKind::PiRpc,
            ]);
        },
    )
    .await?;

    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "inc-reassign",
                "a and b",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(h.engine.wait_for_run(&run, WAIT).await?, RunState::Paused);
    let card = h
        .engine
        .snapshot(&run)
        .await?
        .pending_card()
        .cloned()
        .ok_or("missing council escalation card")?;
    assert_eq!(card.kind, DecisionKind::CouncilEscalation);
    assert_eq!(card.reruns.len(), 1);
    h.engine
        .resolve_decision(
            &run,
            &card.id,
            DecisionResolution {
                approved: true,
                choice: Some("Reassign & Re-run".to_owned()),
                reassign: Some(ModelReassignmentInput {
                    target: None,
                    driver: Some(DriverKind::PiRpc),
                    provider: "openai".to_owned(),
                    model: "gpt-5.4".to_owned(),
                    override_family_rule: false,
                    reason: Some("switch incomplete judge".to_owned()),
                }),
                ..DecisionResolution::default()
            },
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    let done = h.engine.snapshot(&run).await?;
    let round = done.council.as_ref().ok_or("missing council")?;
    assert!(
        round
            .expected_judges
            .iter()
            .any(|(m, f)| m.as_str() == "judge-1-2" && *f == ModelFamily::OpenAi)
    );
    assert_eq!(done.waived_checks().len(), 0);
    h.engine.shutdown().await;
    Ok(())
}

#[expect(clippy::too_many_lines, reason = "diff + judge follow-up fault drill")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn coverage_followup_fault_reruns_only_followup_without_session_id() -> Res<()> {
    let diff_calls = Arc::new(AtomicUsize::new(0));
    let j1_calls = Arc::new(AtomicUsize::new(0));
    let (diff_c, j1_c) = (Arc::clone(&diff_calls), Arc::clone(&j1_calls));
    let script = Script::default();
    let handler = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        match (req.role, req.lens) {
            (RoleId::Coordinator, _) => Ok(coord_plan_or_brief(req, "t1")),
            (RoleId::Builder, _) => write_files_builder(req, AB_FILES),
            (RoleId::Verifier, Some(VerifierLens::DiffReview)) => {
                match diff_c.fetch_add(1, Ordering::SeqCst) {
                    0 => Ok(MockDriverExecutor::completed(
                        "sess-diff-0",
                        r#"{"approved":true,"summary":"a ok","reviewed_files":["src/a.rs"]}"#,
                        UsageMetrics::default(),
                    )),
                    1 | 2 => {
                        assert!(req.prompt.contains("follow-up for unreviewed files"));
                        Ok(quota_msg("diff followup quota 429"))
                    }
                    _ => {
                        assert!(req.prompt.contains("follow-up for unreviewed files"));
                        Ok(MockDriverExecutor::completed(
                            "sess-diff-ok",
                            r#"{"approved":true,"summary":"b ok","reviewed_files":["src/b.rs"]}"#,
                            UsageMetrics::default(),
                        ))
                    }
                }
            }
            (RoleId::Verifier, Some(VerifierLens::BlindJudge))
                if req.member.as_str() == "judge-1-1" =>
            {
                assert_eq!(
                    req.session_id, None,
                    "blinded turn must not carry session_id"
                );
                match j1_c.fetch_add(1, Ordering::SeqCst) {
                    0 => Ok(MockDriverExecutor::completed(
                        "ephemeral-blind-session",
                        r#"{"findings":[{"severity":"P2","file_path":"src/a.rs","summary":"nit on a"}],"reviewed_files":["src/a.rs"]}"#,
                        UsageMetrics::default(),
                    )),
                    1 | 2 => {
                        assert!(
                            req.prompt
                                .contains("## Follow-up: unreviewed hand-written files")
                        );
                        Ok(quota_msg("judge followup quota 429"))
                    }
                    _ => {
                        assert!(
                            req.prompt
                                .contains("## Follow-up: unreviewed hand-written files")
                        );
                        Ok(MockDriverExecutor::completed(
                            "ephemeral-blind-session-2",
                            r#"{"findings":[],"reviewed_files":["src/b.rs"]}"#,
                            UsageMetrics::default(),
                        ))
                    }
                }
            }
            _ => respond(req, &script),
        }
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    let run_fast = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "seam-6-diff",
                "two files",
                Rigour::Fast,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    let diff_card = wait_env_card(&h, &run_fast).await?;
    assert!(diff_card.body.contains("diff followup quota 429"));
    approve_card(&h.engine, &run_fast, &diff_card, Some("Approve & Re-run")).await?;
    assert_eq!(
        h.engine.wait_for_run(&run_fast, WAIT).await?,
        RunState::Completed
    );

    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "seam-6-judge",
                "two files",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    let judge_card = wait_env_card(&h, &run).await?;
    assert!(judge_card.body.contains("judge followup quota 429"));
    approve_card(&h.engine, &run, &judge_card, Some("Approve & Re-run")).await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    assert_eq!(diff_calls.load(Ordering::SeqCst), 4);
    assert_eq!(j1_calls.load(Ordering::SeqCst), 4);
    let round = h.engine.snapshot(&run).await?.council.ok_or("no council")?;
    assert_eq!(
        round.judge_coverage[&MemberName::parse("judge-1-1")?].reviewed_files,
        vec!["src/a.rs", "src/b.rs"]
    );
    assert!(round.findings.iter().any(|f| f.summary == "nit on a"));
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turn_outcome_error_quoted_on_step_and_card_including_after_rerun() -> Res<()> {
    let attempts = Arc::new(AtomicUsize::new(0));
    let script = Script::default();
    let handler = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        if req.role == RoleId::Builder {
            let n = attempts.fetch_add(1, Ordering::SeqCst);
            if n < 4 {
                let diag = if n < 2 {
                    "exact provider diagnostic 503"
                } else {
                    "rerun provider diagnostic 504"
                };
                return Ok(TurnOutcome {
                    session_id: None,
                    final_text: "partial stdout".to_owned(),
                    status: TurnStatus::Failed("provider crashed".to_owned()),
                    usage: UsageMetrics::default(),
                    error: Some(diag.to_owned()),
                });
            }
        }
        respond(req, &script)
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "seam-7",
                "tickets: s7",
                Rigour::Tweak,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    for expected in [
        "exact provider diagnostic 503",
        "rerun provider diagnostic 504",
    ] {
        let card = wait_env_card(&h, &run).await?;
        assert!(card.body.contains(expected), "{}", card.body);
        let turns = h.engine.list_turn_usage(&run, true).await?;
        assert!(
            turns
                .iter()
                .any(|t| t.error_message.as_deref() == Some(expected))
        );
        approve_card(&h.engine, &run, &card, Some("Approve & Re-run")).await?;
    }
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    h.engine.shutdown().await;
    Ok(())
}
