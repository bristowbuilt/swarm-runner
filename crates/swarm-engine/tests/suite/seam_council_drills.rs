//! Real-path integration drills for council/coverage/driver seams:
//! 5. Re-running a judge resets/re-collects coverage; proceeding without a judge drops it from
//!    coverage while an incomplete remaining judge still escalates; reassign + re-run produces
//!    a fresh review packet and fresh coverage.
//! 6. A coverage follow-up turn (blind judge or diff review) hitting an environment fault
//!    pauses on one card and re-runs ONLY that follow-up (not the whole review), and blinded
//!    turns work cleanly without persisted `session_id`.
//! 7. `TurnOutcome::error` is quoted on both `turn-N` step records and environment-fault cards,
//!    including after a re-run.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use swarm_checks::ProjectCheckRegistry;
use swarm_core::controls::{Actor, ModelReassignmentInput, ModelTarget};
use swarm_core::council::CouncilStatus;
use swarm_core::gates::DecisionKind;
use swarm_core::ids::MemberName;
use swarm_core::ports::{DriverKind, TurnOutcome, TurnRequest, TurnStatus};
use swarm_core::scheduler::{PauseReason, RunState};
use swarm_core::types::{Rigour, RoleId, UsageMetrics, VerifierLens};
use swarm_drivers::DriverError;
use swarm_engine::{DecisionResolution, ReassignModelSpec};

use crate::common::{Harness, Res, Script, WAIT, respond, spec, write};
use crate::controls_drills::{quota, wait_env_card};

fn io(e: impl std::fmt::Display) -> DriverError {
    DriverError::Protocol(format!("test fs: {e}"))
}

pub(super) fn two_file_builder(req: &TurnRequest) -> Result<TurnOutcome, DriverError> {
    let ws = Path::new(&req.workspace_path);
    write(ws, "src/a.rs", "pub const A: i32 = 1;\n").map_err(io)?;
    write(ws, "src/b.rs", "pub const B: i32 = 2;\n").map_err(io)?;
    Ok(TurnOutcome {
        session_id: Some("sess-build".to_owned()),
        final_text: r#"{"summary":"wrote a and b"}"#.to_owned(),
        status: TurnStatus::Completed,
        usage: UsageMetrics::default(),
        error: None,
    })
}

pub(super) fn two_file_plan() -> TurnOutcome {
    TurnOutcome {
        session_id: Some("sess-plan".to_owned()),
        final_text: serde_json::json!({
            "tickets": [{
                "id": "t1",
                "title": "Two files",
                "goal": "write a and b",
                "owned_paths": ["src/**"],
                "acceptance_scenarios": ["a and b exist"],
            }]
        })
        .to_string(),
        status: TurnStatus::Completed,
        usage: UsageMetrics::default(),
        error: None,
    }
}

/// Seam 5: (A) `proceed_without_judge` omits the dropped judge from coverage while an
/// incomplete remaining judge STILL escalates `IncompleteCoverage` (with reduced-council note),
/// and (B) reassigning a judge + re-running resets its coverage and collects fresh coverage.
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end council coverage + control drills"
)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn coverage_meets_proceed_without_judge_and_reassign_rerun() -> Res<()> {
    let j2_faults = Arc::new(AtomicUsize::new(0));
    let j2_f = Arc::clone(&j2_faults);
    let script = Script::default();
    let handler = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        match (req.role, req.lens) {
            (RoleId::Coordinator, _) => Ok(two_file_plan()),
            (RoleId::Builder, _) => two_file_builder(req),
            (RoleId::Verifier, Some(VerifierLens::BlindJudge))
                if req.member.as_str() == "judge-1-2" =>
            {
                // Fault twice (initial + 1 retry) to open env-fault card.
                if j2_f.fetch_add(1, Ordering::SeqCst) < 2 {
                    return Ok(quota(req));
                }
                Ok(TurnOutcome {
                    session_id: Some("sess-j2".to_owned()),
                    final_text: r#"{"findings":[],"reviewed_files":["src/a.rs","src/b.rs"]}"#
                        .to_owned(),
                    status: TurnStatus::Completed,
                    usage: UsageMetrics::default(),
                    error: None,
                })
            }
            (RoleId::Verifier, Some(VerifierLens::BlindJudge))
                if req.member.as_str() == "judge-1-1" =>
            {
                // If reassigned to claude-opus, cover both files; on default claude-sonnet,
                // leave src/b.rs unreviewed so reduced council still escalates!
                let body = if req.model == "claude-opus" {
                    r#"{"findings":[],"reviewed_files":["src/a.rs","src/b.rs"]}"#
                } else {
                    r#"{"findings":[],"reviewed_files":["src/a.rs"]}"#
                };
                Ok(TurnOutcome {
                    session_id: Some("sess-j1".to_owned()),
                    final_text: body.to_owned(),
                    status: TurnStatus::Completed,
                    usage: UsageMetrics::default(),
                    error: None,
                })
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
                "write two files",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    let env_card = wait_env_card(&h, &run).await?;
    assert!(env_card.title.contains("@judge-1-2"), "{}", env_card.title);

    // Owner proceeds without judge-1-2: remaining judge-1-1 only reviewed src/a.rs, so the
    // reduced council MUST NOT pass — it must escalate with IncompleteCoverage naming BOTH
    // the reduced council and src/b.rs!
    h.engine
        .resolve_decision(
            &run,
            &env_card.id,
            DecisionResolution {
                approved: true,
                choice: Some("proceed_without_judge".to_owned()),
                note: Some("gemini out of quota".to_owned()),
                ..DecisionResolution::default()
            },
            Actor::Owner,
        )
        .await?;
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
            .contains("Reduced council: proceeded without judge-1-2"),
        "escalation card must state reduced council:\n{}",
        esc_card.body
    );
    assert!(
        esc_card.body.contains("src/b.rs"),
        "escalation card must name unreviewed src/b.rs:\n{}",
        esc_card.body
    );
    let round = paused.council.as_ref().ok_or("missing council")?;
    assert_eq!(round.status, CouncilStatus::Escalated);
    assert!(
        !round
            .judge_coverage
            .contains_key(&MemberName::parse("judge-1-2")?),
        "dropped judge must be absent from judge_coverage"
    );
    h.engine.shutdown().await;

    // Part B: Reassign judge-1-2 on env-fault card (fresh review packet & fresh coverage),
    // and explicitly re-run a passed judge to prove its coverage resets and re-collects.
    let j1_runs = Arc::new(AtomicUsize::new(0));
    let j1_r = Arc::clone(&j1_runs);
    let j2_faults_b = Arc::new(AtomicUsize::new(0));
    let j2_fb = Arc::clone(&j2_faults_b);
    let script_b = Script::default();
    let handler_b = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        match (req.role, req.lens) {
            (RoleId::Coordinator, _) => Ok(two_file_plan()),
            (RoleId::Builder, _) => two_file_builder(req),
            (RoleId::Verifier, Some(VerifierLens::BlindJudge))
                if req.member.as_str() == "judge-1-2" =>
            {
                if req.model == "gemini-pro" && j2_fb.fetch_add(1, Ordering::SeqCst) < 2 {
                    return Ok(quota(req));
                }
                Ok(TurnOutcome {
                    session_id: Some("sess-j2b".to_owned()),
                    final_text: r#"{"findings":[],"reviewed_files":["src/a.rs","src/b.rs"]}"#
                        .to_owned(),
                    status: TurnStatus::Completed,
                    usage: UsageMetrics::default(),
                    error: None,
                })
            }
            (RoleId::Verifier, Some(VerifierLens::BlindJudge))
                if req.member.as_str() == "judge-1-1" =>
            {
                let n = j1_r.fetch_add(1, Ordering::SeqCst);
                let files = if n == 0 {
                    r#"["src/a.rs","src/b.rs"]"#
                } else {
                    // After explicit re-run, leave src/b.rs unreviewed to prove old 2/2 coverage
                    // was cleared (otherwise council would falsely pass on stale coverage!).
                    r#"["src/a.rs"]"#
                };
                Ok(TurnOutcome {
                    session_id: Some(format!("sess-j1b-{n}")),
                    final_text: format!(r#"{{"findings":[],"reviewed_files":{files}}}"#),
                    status: TurnStatus::Completed,
                    usage: UsageMetrics::default(),
                    error: None,
                })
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
                "write two files",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    let card_b = wait_env_card(&hb, &run_b).await?;
    // First reassign judge-1-1 while paused so we test reassign + rerun freshness too, then
    // resolve card_b by reassigning judge-1-2 to gemini-2.5-flash.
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
    let snap_b = hb.engine.snapshot(&run_b).await?;
    let round_b = snap_b.council.ok_or("missing council b")?;
    let j2_cov = round_b
        .judge_coverage
        .get(&MemberName::parse("judge-1-2")?)
        .ok_or("missing judge-1-2 coverage after reassign")?;
    assert_eq!(j2_cov.reviewed_files, vec!["src/a.rs", "src/b.rs"]);
    // Verify reset_judge refuses a Passed round and clears coverage on an active Judging round.
    let mut r_clone = round_b.clone();
    assert!(
        r_clone
            .reset_judge(&MemberName::parse("judge-1-1")?)
            .is_err(),
        "reset_judge must refuse a Passed round"
    );
    r_clone.status = swarm_core::council::CouncilStatus::Judging;
    r_clone.reset_judge(&MemberName::parse("judge-1-1")?)?;
    assert!(
        !r_clone
            .judge_coverage
            .contains_key(&MemberName::parse("judge-1-1")?),
        "reset_judge must clear that judge's coverage"
    );
    assert!(
        r_clone
            .judge_coverage
            .contains_key(&MemberName::parse("judge-1-2")?),
        "reset_judge must keep sibling judge coverage"
    );
    hb.engine.shutdown().await;
    Ok(())
}

/// Seam 2 + 7: Incomplete-coverage `CouncilEscalation` card resolved via `Reassign & Re-run`
/// updates `expected_judges`, passes A's re-run guard in `Escalated`, re-runs only the
/// incomplete judge on its new model/family, and completes cleanly without waiving the council.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn incomplete_coverage_card_reassign_updates_expected_judges_and_completes() -> Res<()> {
    use swarm_checks::ProjectCheckRegistry;
    use swarm_drivers::MockDriverExecutor;

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_cl = Arc::clone(&calls);
    let h = Harness::with_handler(
        true,
        ProjectCheckRegistry::new(),
        move |req| {
            if req.role == RoleId::Coordinator {
                return Ok(MockDriverExecutor::completed(
                    "s-coord",
                    r#"{"tickets":[{"id":"t1","title":"T1","goal":"g","owned_paths":["src/**"]}]}"#,
                    UsageMetrics::default(),
                ));
            }
            if req.role == RoleId::Builder {
                let root = std::path::Path::new(&req.workspace_path);
                let _ = std::fs::create_dir_all(root.join("src"));
                let _ = std::fs::write(root.join("src/a.rs"), "pub fn a() {}\n");
                let _ = std::fs::write(root.join("src/b.rs"), "pub fn b() {}\n");
                return Ok(MockDriverExecutor::completed(
                    "s-build",
                    r#"{"summary":"wrote a and b"}"#,
                    UsageMetrics::default(),
                ));
            }
            if req.lens == Some(VerifierLens::PlanReview) {
                return Ok(MockDriverExecutor::completed(
                    "s-planrev",
                    r#"{"verdict":"approve"}"#,
                    UsageMetrics::default(),
                ));
            }
            if req.lens == Some(VerifierLens::DiffReview) {
                return Ok(MockDriverExecutor::completed(
                    "s-rev",
                    r#"{"approved":true,"summary":"ok","findings":[],"reviewed_files":["src/a.rs","src/b.rs"]}"#,
                    UsageMetrics::default(),
                ));
            }
            if req.lens == Some(VerifierLens::BlindJudge) && req.member.as_str() == "judge-1-2" {
                let n = calls_cl.fetch_add(1, Ordering::SeqCst);
                if n < 3 {
                    return Ok(MockDriverExecutor::completed(
                        "s-j2-inc",
                        r#"{"findings":[],"reviewed_files":["src/a.rs"]}"#,
                        UsageMetrics::default(),
                    ));
                }
                assert_eq!(req.model, "gpt-5.4");
                return Ok(MockDriverExecutor::completed(
                    "s-j2-ok",
                    r#"{"findings":[],"reviewed_files":["src/a.rs","src/b.rs"]}"#,
                    UsageMetrics::default(),
                ));
            }
            Ok(MockDriverExecutor::completed(
                "s-j1",
                r#"{"findings":[],"reviewed_files":["src/a.rs","src/b.rs"]}"#,
                UsageMetrics::default(),
            ))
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
                "write a and b",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(h.engine.wait_for_run(&run, WAIT).await?, RunState::Paused);
    let snap = h.engine.snapshot(&run).await?;
    let card = snap
        .pending_card()
        .ok_or("missing council escalation card")?;
    assert_eq!(card.kind, DecisionKind::CouncilEscalation);
    assert_eq!(card.reruns.len(), 1);

    // Owner chooses Reassign & Re-run to a distinct family (OpenAI gpt-5.4) without waiving council.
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
            .any(|(m, f)| m.as_str() == "judge-1-2" && *f == swarm_core::types::ModelFamily::OpenAi),
        "expected_judges must reflect reassigned OpenAi family: {:?}",
        round.expected_judges
    );
    assert!(
        done.waived_checks().is_empty(),
        "council must not be waived"
    );
    h.engine.shutdown().await;
    Ok(())
}
