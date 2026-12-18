//! Handler-control drills on the real engine path (real git, checks, scheduler, SQLite stores
//! and Hub restart): re-running passed judges & failed checks, same-family and overridden
//! model reassignment across restart, waiving checks, and proceeding without a judge.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use swarm_checks::ProjectCheckRegistry;
use swarm_core::controls::{ModelReassignmentInput, ModelTarget};
use swarm_core::council::CouncilStatus;
use swarm_core::gates::{DecisionCard, DecisionKind, ProofKind};
use swarm_core::ids::MemberName;
use swarm_core::ports::{DomainEvent, DriverKind, TurnOutcome, TurnRequest, TurnStatus};
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, RoleId, UsageMetrics, VerifierLens};
use swarm_engine::{DecisionResolution, EngineManager, ReassignModelSpec};

use crate::common::{Harness, Res, Script, WAIT, commit_all, open_engine, respond, spec, write};

const QUOTA: &str = "Individual quota reached. Resets in 6h.";

struct ReleaseOnDrop(Arc<AtomicBool>);
impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

pub(super) fn quota(req: &TurnRequest) -> TurnOutcome {
    TurnOutcome {
        session_id: Some(format!("sess-{}", req.member)),
        final_text: QUOTA.to_owned(),
        status: TurnStatus::QuotaExhausted,
        usage: UsageMetrics::default(),
        error: Some(QUOTA.to_owned()),
    }
}

pub(super) fn jig(h: &Harness, dir: &Path, body: &str) -> Res<()> {
    let full = format!("#!/bin/sh\nDRILL='{}'\n{body}", dir.display());
    write(&h.repo, ".swarm/jigs/sh/check", &full)?;
    commit_all(&h.repo, "drill jig")
}

pub(super) async fn wait_env_card(h: &Harness, run: &swarm_core::ids::RunId) -> Res<DecisionCard> {
    let snap = h
        .wait_until(run, |s| {
            s.state == RunState::Completed
                || s.pending_card()
                    .is_some_and(|c| c.kind == DecisionKind::EnvironmentFault)
        })
        .await?;
    assert_eq!(snap.state, RunState::Paused);
    Ok(snap.pending_card().ok_or("no env card")?.clone())
}

async fn approve(
    engine: &EngineManager,
    run: &swarm_core::ids::RunId,
    card: &DecisionCard,
) -> Res<()> {
    engine
        .resolve_decision(
            run,
            &card.id,
            DecisionResolution {
                approved: true,
                ..DecisionResolution::default()
            },
        )
        .await?;
    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "end-to-end drill with full mock council"
)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rerun_passed_judge_replaces_its_verdict_while_keeping_siblings() -> Res<()> {
    let j1_calls = Arc::new(AtomicUsize::new(0));
    let audit_gate = Arc::new(AtomicBool::new(false));
    let _release_audit = ReleaseOnDrop(Arc::clone(&audit_gate));
    let j1_c = Arc::clone(&j1_calls);
    let gate_c = Arc::clone(&audit_gate);
    let script = Script::default();
    let handler = move |req: &TurnRequest| {
        if req.member.as_str() == "judge-1-1" {
            let n = j1_c.fetch_add(1, Ordering::SeqCst);
            let text = if n == 0 {
                // First pass: shallow 0-finding review covering the changed file.
                r#"{"findings":[],"reviewed_files":["src/j1.txt"]}"#
            } else {
                // Re-run: reports a real P1 finding (marked false_positive by auditor so run finishes).
                r#"{"findings":[{"severity":"P1","file_path":"src/j1.txt","summary":"j1 rerun defect"}],"reviewed_files":["src/j1.txt"]}"#
            };
            return Ok(TurnOutcome {
                session_id: Some(format!("s-j1-{n}")),
                final_text: text.to_owned(),
                status: TurnStatus::Completed,
                usage: UsageMetrics::default(),
                error: None,
            });
        }
        if req.member.as_str() == "judge-1-2" {
            return Ok(TurnOutcome {
                session_id: Some("s-j2".to_owned()),
                final_text: r#"{"findings":[{"severity":"P1","file_path":"src/j1.txt","summary":"j2 kept defect"}],"reviewed_files":["src/j1.txt"]}"#
                    .to_owned(),
                status: TurnStatus::Completed,
                usage: UsageMetrics::default(),
                error: None,
            });
        }
        if req.lens == Some(VerifierLens::TraceAudit) {
            while !gate_c.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(20));
            }
            // Mark every finding false_positive so the round passes after auditing both.
            let verdicts: Vec<serde_json::Value> = req
                .prompt
                .lines()
                .filter_map(|l| l.strip_prefix("- finding "))
                .filter_map(|rest| rest.split_whitespace().next()?.parse::<u64>().ok())
                .map(|id| serde_json::json!({"finding_id": id, "verdict": "false_positive"}))
                .collect();
            return Ok(TurnOutcome {
                session_id: Some("s-audit".to_owned()),
                final_text: serde_json::json!({"verdicts": verdicts}).to_string(),
                status: TurnStatus::Completed,
                usage: UsageMetrics::default(),
                error: None,
            });
        }
        respond(req, &script)
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    let run = h
        .engine
        .launch_run(spec(
            &h.repo_entry.id,
            "rerun-judge",
            "tickets: j1",
            Rigour::Standard,
            None,
        ))
        .await?;
    // Wait until council reaches Auditing (both judges submitted, judge-1-1 had 0 findings).
    h.wait_until(&run, |s| {
        s.council
            .as_ref()
            .is_some_and(|c| c.status == CouncilStatus::Auditing)
    })
    .await?;
    let turns = h.engine.list_turn_usage(&run, false).await?;
    let j1_turn = turns
        .iter()
        .find(|t| t.member.as_str() == "judge-1-1")
        .ok_or("missing judge-1-1 turn")?;
    assert_eq!(j1_turn.outcome, TurnStatus::Completed);
    let step_id = format!("turn-{}", j1_turn.id);
    // Re-run the PASSED judge-1-1 turn with no card open.
    h.engine.rerun_step(&run, &step_id, "owner").await?;
    audit_gate.store(true, Ordering::SeqCst);
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );

    let reqs = h.mock.requests();
    assert_eq!(
        reqs.iter()
            .filter(|r| r.member.as_str() == "judge-1-1")
            .count(),
        2,
        "judge-1-1 must have run twice"
    );
    assert_eq!(
        reqs.iter()
            .filter(|r| r.member.as_str() == "judge-1-2")
            .count(),
        1,
        "judge-1-2 must not be re-run; its verdict is kept"
    );
    let snap = h.engine.snapshot(&run).await?;
    let round = snap.council.ok_or("no council")?;
    assert!(
        round
            .findings
            .iter()
            .any(|f| f.judge_member.as_str() == "judge-1-1" && f.summary == "j1 rerun defect"),
        "judge-1-1's replacement finding must be recorded: {:?}",
        round.findings
    );
    assert!(
        round
            .findings
            .iter()
            .any(|f| f.judge_member.as_str() == "judge-1-2" && f.summary == "j2 kept defect"),
        "judge-1-2's finding must be kept: {:?}",
        round.findings
    );
    let events = h.engine.list_events(&run, None).await?;
    assert!(events.iter().any(|e| matches!(
        &e.event,
        DomainEvent::StepRerunRequested { step_id: s, actor, .. } if s == &step_id && actor == "owner"
    )));
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rerun_failed_final_check_with_no_card_open() -> Res<()> {
    let dir = tempfile::tempdir()?;
    let exc_gate = Arc::new(AtomicBool::new(false));
    let _release_exc = ReleaseOnDrop(Arc::clone(&exc_gate));
    let gate_c = Arc::clone(&exc_gate);
    let script = Script::default();
    let handler = move |req: &TurnRequest| {
        if req.role == RoleId::Coordinator && req.prompt.contains("final_check_failed") {
            // Hold coordinator exception so the run stays active in FinalVerification with no card.
            while !gate_c.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        respond(req, &script)
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    jig(
        &h,
        dir.path(),
        "[ \"$SWARM_CHECK_MODE\" = full ] && [ -f src/tweak.txt ] && [ ! -f \"$DRILL/fixed\" ] && { echo 'flaky fail'; exit 1; }\nexit 0\n",
    )?;
    let run = h
        .engine
        .launch_run(spec(
            &h.repo_entry.id,
            "rerun-final",
            "tickets: f1",
            Rigour::Tweak,
            None,
        ))
        .await?;
    let snap = h
        .wait_until(&run, |s| {
            s.state == RunState::FinalVerification
                && s.proofs
                    .iter()
                    .any(|p| p.kind == ProofKind::FullCheck && !p.passed)
        })
        .await?;
    assert!(snap.decisions.is_empty(), "no card open on work fault");
    let proofs = h.engine.list_proofs(&run, false).await?;
    let (failed_id, _) = proofs
        .iter()
        .find(|(_, p)| p.kind == ProofKind::FullCheck && !p.passed)
        .ok_or("no failed full check proof")?;

    // Fix the flaky condition and re-run the failed final check directly (no card open).
    std::fs::write(dir.path().join("fixed"), "")?;
    h.engine
        .rerun_step(&run, &format!("proof-{failed_id}"), "owner")
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    exc_gate.store(true, Ordering::SeqCst);

    let final_snap = h.engine.snapshot(&run).await?;
    assert_eq!(final_snap.decisions.len(), 0);
    let full_proofs: Vec<bool> = final_snap
        .proofs
        .iter()
        .filter(|p| p.kind == ProofKind::FullCheck)
        .map(|p| p.passed)
        .collect();
    assert_eq!(
        full_proofs,
        [true, false, true],
        "baseline passed, final failed, rerun passed"
    );
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reassign_judge_slot_same_family_survives_hub_restart() -> Res<()> {
    let failed = Arc::new(AtomicUsize::new(0));
    let script = Script::default();
    let handler = move |req: &TurnRequest| {
        if req.member.as_str() == "judge-1-2"
            && req.model == "gemini-pro"
            && failed.fetch_add(1, Ordering::SeqCst) < 2
        {
            return Ok(quota(req));
        }
        respond(req, &script)
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    let run = h
        .engine
        .launch_run(spec(
            &h.repo_entry.id,
            "reassign-restart",
            "tickets: r1",
            Rigour::Standard,
            None,
        ))
        .await?;
    let card = wait_env_card(&h, &run).await?;
    assert!(card.title.contains("@judge-1-2"), "{}", card.title);

    // Reassign judge-1-2 within the same family (Gemini) while paused on the card.
    let reassigned = h
        .engine
        .reassign_model(
            &run,
            ReassignModelSpec {
                target: ModelTarget::Member(MemberName::parse("judge-1-2")?),
                driver: Some(DriverKind::Acp),
                provider: "antigravity".to_owned(),
                model: "gemini-2.5-flash".to_owned(),
                override_family_rule: false,
                reason: Some("pro out of quota".to_owned()),
                actor: "owner".to_owned(),
            },
        )
        .await?;
    assert_eq!(reassigned.model, "gemini-2.5-flash");
    assert!(reassigned.family_rule_override.is_none());

    // Shut down Hub and reopen from run.db: reassignment must survive.
    h.engine.shutdown().await;
    let config = h.home.join("owner-config.toml");
    let engine = open_engine(&h.home, &config, Arc::clone(&h.mock)).await?;
    let controls = engine.controls_view(&run).await?;
    let slot = controls
        .member_models
        .get(&MemberName::parse("judge-1-2")?)
        .ok_or("missing judge-1-2 in controls")?;
    assert_eq!(slot.model, "gemini-2.5-flash");
    assert!(slot.reassigned);

    approve(&engine, &run, &card).await?;
    assert_eq!(engine.wait_for_run(&run, WAIT).await?, RunState::Completed);

    let j2_models: Vec<String> = h
        .mock
        .requests()
        .into_iter()
        .filter(|r| r.member.as_str() == "judge-1-2")
        .map(|r| r.model)
        .collect();
    assert_eq!(
        j2_models.last().map(String::as_str),
        Some("gemini-2.5-flash")
    );
    engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn duplicate_judge_family_is_refused_then_accepted_with_owner_override_in_brief() -> Res<()> {
    let failed = Arc::new(AtomicUsize::new(0));
    let script = Script::default();
    let handler = move |req: &TurnRequest| {
        if req.member.as_str() == "judge-1-2"
            && req.model == "gemini-pro"
            && failed.fetch_add(1, Ordering::SeqCst) < 2
        {
            return Ok(quota(req));
        }
        respond(req, &script)
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    let run = h
        .engine
        .launch_run(spec(
            &h.repo_entry.id,
            "family-override",
            "tickets: o1",
            Rigour::Standard,
            None,
        ))
        .await?;
    let card = wait_env_card(&h, &run).await?;

    // Reassigning judge-1-2 to Claude (already held by judge-1-1) without override is refused.
    let err = h
        .engine
        .reassign_model(
            &run,
            ReassignModelSpec {
                target: ModelTarget::Member(MemberName::parse("judge-1-2")?),
                driver: Some(DriverKind::ClaudeCli),
                provider: "anthropic".to_owned(),
                model: "claude-sonnet".to_owned(),
                override_family_rule: false,
                reason: None,
                actor: "owner".to_owned(),
            },
        )
        .await
        .err()
        .ok_or("expected family rule refusal")?;
    assert!(
        err.to_string().contains("cross-family council judge rule"),
        "{err}"
    );

    // Owner resolves the card in ONE call with reassign + override_family_rule = true.
    h.engine
        .resolve_decision(
            &run,
            &card.id,
            DecisionResolution {
                approved: true,
                choice: Some("reassign".to_owned()),
                note: Some("gemini unavailable".to_owned()),
                reassign: Some(ModelReassignmentInput {
                    target: None, // inferred from the single-member card
                    driver: Some(DriverKind::ClaudeCli),
                    provider: "anthropic".to_owned(),
                    model: "claude-sonnet".to_owned(),
                    override_family_rule: true,
                    reason: Some("gemini unavailable".to_owned()),
                }),
                ..DecisionResolution::default()
            },
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );

    let j2_rerun = h
        .mock
        .requests()
        .into_iter()
        .rev()
        .find(|r| r.member.as_str() == "judge-1-2")
        .ok_or("missing judge-1-2 rerun")?;
    assert_eq!(j2_rerun.model, "claude-sonnet");
    assert!(
        j2_rerun.prompt.contains("## Run facts")
            && j2_rerun.prompt.contains(
                "model family independence rule was overridden by owner for 1 reassignment(s)"
            ),
        "judge brief must state the owner family override:\n{}",
        j2_rerun.prompt
    );
    assert!(
        !j2_rerun.prompt.contains("claude-sonnet") && !j2_rerun.prompt.contains("anthropic"),
        "blind judge brief must not leak model/provider names:\n{}",
        j2_rerun.prompt
    );
    h.engine.shutdown().await;
    Ok(())
}
