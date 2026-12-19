//! Runtime control drills on the real engine path (real git, checks, scheduler, SQLite, Hub
//! restart): judge/check re-runs, same-family and overridden reassignment, verifier-role updates.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use swarm_checks::ProjectCheckRegistry;
use swarm_core::controls::Actor::Owner;
use swarm_core::controls::{ModelReassignmentInput, ModelTarget};
use swarm_core::council::CouncilStatus;
use swarm_core::gates::{DecisionKind, ProofKind};
use swarm_core::ids::{MemberName, RunId};
use swarm_core::ports::{DomainEvent, DriverKind, TurnOutcome, TurnRequest, TurnStatus};
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, RoleId, UsageMetrics, VerifierLens};
use swarm_engine::{DecisionResolution, ReassignModelSpec};

use crate::common::{Harness, Res, Script, WAIT, open_engine, respond, spec};
use crate::support::{ReleaseOnDrop, approve_card, jig, quota, wait_env_card, wait_rerun_ok};

/// P0-4: a degraded council pass pauses on the owner card; waive it.
async fn waive_degraded_council_card(h: &Harness, run: &RunId) -> Res<()> {
    let snap = h
        .wait_until(run, |s| {
            s.state == RunState::Completed
                || s.pending_card()
                    .is_some_and(|c| c.kind == DecisionKind::CouncilEscalation)
        })
        .await?;
    assert_eq!(snap.state, RunState::Paused);
    let round = snap.council.as_ref().ok_or("no council")?;
    assert!(round.degraded_single_family);
    let card = snap.pending_card().ok_or("no council card")?.clone();
    assert_eq!(card.gate_id.as_deref(), Some("blind_council_passed"));
    approve_card(&h.engine, run, &card, Some("Waive Blind Council")).await
}

fn owner_reassign(
    target: ModelTarget,
    driver: DriverKind,
    provider: &str,
    model: &str,
    override_family_rule: bool,
) -> ReassignModelSpec {
    ReassignModelSpec {
        target,
        driver: Some(driver),
        provider: provider.to_owned(),
        model: model.to_owned(),
        override_family_rule,
        reason: Some("drill reassign".to_owned()),
        actor: Owner,
    }
}

fn j2_quota_handler()
-> impl Fn(&TurnRequest) -> Result<TurnOutcome, swarm_drivers::DriverError> + Send + Sync {
    let failed = Arc::new(AtomicUsize::new(0));
    let script = Script::default();
    move |req: &TurnRequest| {
        if req.member.as_str() == "judge-1-2"
            && req.model == "gemini-pro"
            && failed.fetch_add(1, Ordering::SeqCst) < 2
        {
            return Ok(quota(req));
        }
        respond(req, &script)
    }
}

#[expect(clippy::too_many_lines, reason = "end-to-end council rerun drill")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rerun_passed_judge_replaces_its_verdict_while_keeping_siblings() -> Res<()> {
    let j1_calls = Arc::new(AtomicUsize::new(0));
    let j2_entered = Arc::new(AtomicBool::new(false));
    let j2_release = Arc::new(AtomicBool::new(false));
    let _rel = ReleaseOnDrop::set_true(Arc::clone(&j2_release));
    let (j1_c, j2_ent_c, j2_rel_c) = (
        Arc::clone(&j1_calls),
        Arc::clone(&j2_entered),
        Arc::clone(&j2_release),
    );
    let script = Script::default();
    let handler = move |req: &TurnRequest| {
        if req.member.as_str() == "judge-1-1" {
            let n = j1_c.fetch_add(1, Ordering::SeqCst);
            let text = if n == 0 {
                r#"{"findings":[],"reviewed_files":["src/j1.txt"]}"#
            } else {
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
            j2_ent_c.store(true, Ordering::SeqCst);
            tokio::task::block_in_place(|| {
                while !j2_rel_c.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(20));
                }
            });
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
        .launch_run(
            spec(
                &h.repo_entry.id,
                "rerun-judge",
                "tickets: j1",
                Rigour::Standard,
                None,
            ),
            Owner,
        )
        .await?;
    h.wait_until(&run, |_| j2_entered.load(Ordering::SeqCst))
        .await?;
    h.engine.pause_run(&run, Owner).await?;
    j2_release.store(true, Ordering::SeqCst);
    h.wait_until(&run, |s| {
        s.state == RunState::Paused
            && s.council
                .as_ref()
                .is_some_and(|c| c.status == CouncilStatus::Auditing)
    })
    .await?;
    let turns = h.engine.list_turn_usage(&run, false).await?;
    let j1_turn = turns
        .iter()
        .find(|t| t.member.as_str() == "judge-1-1")
        .ok_or("missing judge-1-1 turn")?;
    let step_id = format!("turn-{}", j1_turn.id);
    wait_rerun_ok(&h.engine, &run, &step_id).await?;
    h.engine.resume_run(&run, Owner).await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );

    let reqs = h.mock.requests();
    assert_eq!(
        reqs.iter()
            .filter(|r| r.member.as_str() == "judge-1-1")
            .count(),
        2
    );
    assert_eq!(
        reqs.iter()
            .filter(|r| r.member.as_str() == "judge-1-2")
            .count(),
        1
    );
    let round = h.engine.snapshot(&run).await?.council.ok_or("no council")?;
    assert!(
        round
            .findings
            .iter()
            .any(|f| f.judge_member.as_str() == "judge-1-1" && f.summary == "j1 rerun defect")
    );
    assert!(
        round
            .findings
            .iter()
            .any(|f| f.judge_member.as_str() == "judge-1-2" && f.summary == "j2 kept defect")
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
    let h = Harness::new(true, Script::default()).await?;
    jig(
        &h,
        dir.path(),
        "if [ \"$SWARM_CHECK_MODE\" = full ] && [ -f src/tweak.txt ] && [ ! -f \"$DRILL/fixed\" ]; then\n\
           touch \"$DRILL/in_final\"\n\
           while [ ! -f \"$DRILL/release_final\" ]; do sleep 0.02; done\n\
           echo 'flaky fail'; exit 1\n\
         fi\nexit 0\n",
    )?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "rerun-final",
                "tickets: f1",
                Rigour::Tweak,
                None,
            ),
            Owner,
        )
        .await?;
    h.wait_until(&run, |_| dir.path().join("in_final").exists())
        .await?;
    h.engine.pause_run(&run, Owner).await?;
    std::fs::write(dir.path().join("release_final"), "")?;
    let snap = h
        .wait_until(&run, |s| {
            s.state == RunState::Paused
                && s.stage() == RunState::FinalVerification
                && s.proofs
                    .iter()
                    .any(|p| p.kind == ProofKind::FullCheck && !p.passed)
        })
        .await?;
    assert_eq!(snap.decisions.len(), 0);
    let proofs = h.engine.list_proofs(&run, false).await?;
    let (failed_id, _) = proofs
        .iter()
        .find(|(_, p)| p.kind == ProofKind::FullCheck && !p.passed)
        .ok_or("no failed full check proof")?;

    std::fs::write(dir.path().join("fixed"), "")?;
    wait_rerun_ok(&h.engine, &run, &format!("proof-{failed_id}")).await?;
    h.engine.resume_run(&run, Owner).await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    let final_snap = h.engine.snapshot(&run).await?;
    assert_eq!(final_snap.decisions.len(), 0);
    let full_proofs: Vec<bool> = final_snap
        .proofs
        .iter()
        .filter(|p| p.kind == ProofKind::FullCheck)
        .map(|p| p.passed)
        .collect();
    assert_eq!(full_proofs, [true, false, true]);
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reassign_judge_slot_same_family_survives_hub_restart() -> Res<()> {
    let h = Harness::with_handler(
        true,
        ProjectCheckRegistry::new(),
        j2_quota_handler(),
        |_| {},
    )
    .await?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "reassign-restart",
                "tickets: r1",
                Rigour::Standard,
                None,
            ),
            Owner,
        )
        .await?;
    let card = wait_env_card(&h, &run).await?;
    let j2 = MemberName::parse("judge-1-2")?;
    let reassigned = h
        .engine
        .reassign_model(
            &run,
            owner_reassign(
                ModelTarget::Member(j2.clone()),
                DriverKind::Acp,
                "antigravity",
                "gemini-2.5-flash",
                false,
            ),
        )
        .await?;
    assert_eq!(reassigned.model, "gemini-2.5-flash");
    assert!(reassigned.family_rule_override.is_none());

    h.engine.shutdown().await;
    let config = h.home.join("owner-config.toml");
    let engine = open_engine(&h.home, &config, Arc::clone(&h.mock)).await?;
    let controls = engine.controls_view(&run).await?;
    let slot = controls.member_models.get(&j2).ok_or("missing judge-1-2")?;
    assert_eq!(slot.model, "gemini-2.5-flash");
    assert!(slot.reassigned);

    approve_card(&engine, &run, &card, Some("Approve & Re-run")).await?;
    assert_eq!(engine.wait_for_run(&run, WAIT).await?, RunState::Completed);
    let last_model = h
        .mock
        .requests()
        .into_iter()
        .rev()
        .find(|r| r.member == j2)
        .map(|r| r.model);
    assert_eq!(last_model.as_deref(), Some("gemini-2.5-flash"));
    engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn duplicate_judge_family_is_refused_then_accepted_with_owner_override_in_brief() -> Res<()> {
    let h = Harness::with_handler(
        true,
        ProjectCheckRegistry::new(),
        j2_quota_handler(),
        |_| {},
    )
    .await?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "family-override",
                "tickets: o1",
                Rigour::Standard,
                None,
            ),
            Owner,
        )
        .await?;
    let card = wait_env_card(&h, &run).await?;
    let j2 = ModelTarget::Member(MemberName::parse("judge-1-2")?);
    let err = h
        .engine
        .reassign_model(
            &run,
            owner_reassign(
                j2,
                DriverKind::ClaudeCli,
                "anthropic",
                "claude-sonnet",
                false,
            ),
        )
        .await
        .err()
        .ok_or("expected family rule refusal")?;
    assert!(
        err.to_string().contains("cross-family council judge rule"),
        "{err}"
    );

    h.engine
        .resolve_decision(
            &run,
            &card.id,
            DecisionResolution {
                approved: true,
                choice: Some("reassign".to_owned()),
                note: Some("gemini unavailable".to_owned()),
                reassign: Some(ModelReassignmentInput {
                    target: None,
                    driver: Some(DriverKind::ClaudeCli),
                    provider: "anthropic".to_owned(),
                    model: "claude-sonnet".to_owned(),
                    override_family_rule: true,
                    reason: Some("gemini unavailable".to_owned()),
                }),
                ..DecisionResolution::default()
            },
            Owner,
        )
        .await?;
    waive_degraded_council_card(&h, &run).await?;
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
            )
    );
    assert!(!j2_rerun.prompt.contains("claude-sonnet") && !j2_rerun.prompt.contains("anthropic"));
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn verifier_role_reassignment_with_override_updates_expected_judges_and_completes() -> Res<()>
{
    let h = Harness::with_handler(
        true,
        ProjectCheckRegistry::new(),
        j2_quota_handler(),
        |_| {},
    )
    .await?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "role-verifier",
                "tickets: v1",
                Rigour::Standard,
                None,
            ),
            Owner,
        )
        .await?;
    let card = wait_env_card(&h, &run).await?;
    assert!(
        h.engine
            .reassign_model(
                &run,
                owner_reassign(
                    ModelTarget::Role(RoleId::Verifier),
                    DriverKind::ClaudeCli,
                    "anthropic",
                    "claude-sonnet",
                    false,
                ),
            )
            .await
            .is_err()
    );
    h.engine
        .reassign_model(
            &run,
            owner_reassign(
                ModelTarget::Role(RoleId::Verifier),
                DriverKind::ClaudeCli,
                "anthropic",
                "claude-sonnet",
                true,
            ),
        )
        .await?;
    let controls = h.engine.controls_view(&run).await?;
    assert_eq!(
        controls
            .member_models
            .get(&MemberName::parse("judge-1-2")?)
            .map(|e| e.model.as_str()),
        Some("claude-sonnet")
    );
    approve_card(&h.engine, &run, &card, Some("Approve & Re-run")).await?;
    waive_degraded_council_card(&h, &run).await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    let last_j2 = h
        .mock
        .requests()
        .into_iter()
        .rev()
        .find(|r| r.member.as_str() == "judge-1-2")
        .ok_or("missing judge-1-2 rerun")?;
    assert_eq!(last_j2.model, "claude-sonnet");
    h.engine.shutdown().await;
    Ok(())
}
