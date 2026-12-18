//! Real-path integration drills for baseline cards and inherited failures (Seams 3 & 4).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use swarm_checks::ProjectCheckRegistry;
use swarm_core::baseline::{
    BASELINE_FAULT_GATE_ID, BASELINE_PROCEED_CHOICE, BASELINE_RED_GATE_ID, BASELINE_RERUN_CHOICE,
};
use swarm_core::controls::{Actor, ModelReassignmentInput, ModelTarget};
use swarm_core::council::CouncilStatus;
use swarm_core::gates::ProofKind;
use swarm_core::ids::MemberName;
use swarm_core::ports::{CheckStatus, DriverKind, TurnRequest};
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, RoleId, VerifierLens};
use swarm_engine::DecisionResolution;

use crate::common::{Harness, Res, Script, WAIT, respond, spec};
use crate::controls_drills::{jig, wait_env_card};

struct ReleaseOnDrop(Arc<AtomicBool>);
impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Seam 3: baseline cards offer only valid choices and explicitly refuse `waive`, `reassign`,
/// `proceed_without_judge`, and (for un-runnable baseline) `Proceed with Known Failures`.
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end baseline red and missing-tool card drills"
)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn baseline_cards_offer_only_valid_choices_and_refuse_invalid_ones() -> Res<()> {
    // Part A: red baseline (`baseline_red`).
    let dir_a = tempfile::tempdir()?;
    let ha = Harness::new(true, Script::default()).await?;
    jig(
        &ha,
        dir_a.path(),
        "if [ \"$SWARM_CHECK_MODE\" = full ] && [ ! -f \"$DRILL/fixed\" ]; then echo 'test_base ... FAILED'; exit 1; fi\nexit 0\n",
    )?;
    let run_a = ha
        .engine
        .launch_run(
            spec(
                &ha.repo_entry.id,
                "seam-3a",
                "tickets: b3a",
                Rigour::Tweak,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    let card_a = wait_env_card(&ha, &run_a).await?;
    assert_eq!(card_a.gate_id.as_deref(), Some(BASELINE_RED_GATE_ID));
    assert_eq!(
        card_a.options,
        vec![
            BASELINE_RERUN_CHOICE.to_owned(),
            BASELINE_PROCEED_CHOICE.to_owned(),
            "Cancel Run".to_owned(),
        ]
    );
    // Waive, reassign, and proceed_without_judge must all be refused clearly.
    for (label, res) in [
        (
            "waive",
            DecisionResolution {
                approved: true,
                choice: Some("waive".to_owned()),
                ..DecisionResolution::default()
            },
        ),
        (
            "reassign",
            DecisionResolution {
                approved: true,
                choice: Some("reassign".to_owned()),
                reassign: Some(ModelReassignmentInput {
                    target: Some(ModelTarget::Role(RoleId::Builder)),
                    driver: Some(DriverKind::ClaudeCli),
                    provider: "anthropic".to_owned(),
                    model: "claude-sonnet".to_owned(),
                    override_family_rule: false,
                    reason: None,
                }),
                ..DecisionResolution::default()
            },
        ),
        (
            "proceed_without_judge",
            DecisionResolution {
                approved: true,
                choice: Some("proceed_without_judge".to_owned()),
                drop_judge: Some(MemberName::parse("judge-1-1")?),
                ..DecisionResolution::default()
            },
        ),
    ] {
        let err = ha
            .engine
            .resolve_decision(&run_a, &card_a.id, res, Actor::Owner)
            .await
            .err()
            .ok_or_else(|| format!("expected baseline_red to refuse {label}"))?;
        assert!(
            err.to_string().contains("baseline"),
            "{label} error must mention baseline: {err}"
        );
    }
    // Fix and re-run baseline succeeds.
    std::fs::write(dir_a.path().join("fixed"), "")?;
    ha.engine
        .resolve_decision(
            &run_a,
            &card_a.id,
            DecisionResolution {
                approved: true,
                choice: Some(BASELINE_RERUN_CHOICE.to_owned()),
                ..DecisionResolution::default()
            },
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        ha.engine.wait_for_run(&run_a, WAIT).await?,
        RunState::Completed
    );
    ha.engine.shutdown().await;

    // Part B: un-runnable baseline (exit 2 = MissingTool) refuses Proceed with Known Failures & waive.
    let dir_b = tempfile::tempdir()?;
    let hb = Harness::new(true, Script::default()).await?;
    jig(
        &hb,
        dir_b.path(),
        "if [ \"$SWARM_CHECK_MODE\" = full ] && [ ! -f \"$DRILL/installed\" ]; then echo 'tool: not found'; exit 2; fi\nexit 0\n",
    )?;
    let run_b = hb
        .engine
        .launch_run(
            spec(
                &hb.repo_entry.id,
                "seam-3b",
                "tickets: b3b",
                Rigour::Tweak,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    let card_b = wait_env_card(&hb, &run_b).await?;
    assert_eq!(card_b.gate_id.as_deref(), Some(BASELINE_FAULT_GATE_ID));
    assert!(!card_b.options.iter().any(|o| o == BASELINE_PROCEED_CHOICE));
    assert!(!card_b.options.iter().any(|o| o == "Waive Check"));
    for choice in [BASELINE_PROCEED_CHOICE, "waive"] {
        let err = hb
            .engine
            .resolve_decision(
                &run_b,
                &card_b.id,
                DecisionResolution {
                    approved: true,
                    choice: Some(choice.to_owned()),
                    ..DecisionResolution::default()
                },
                Actor::Owner,
            )
            .await
            .err()
            .ok_or_else(|| format!("expected un-runnable baseline to refuse {choice}"))?;
        assert!(
            err.to_string().contains("baseline"),
            "{choice} error must mention baseline: {err}"
        );
    }
    std::fs::write(dir_b.path().join("installed"), "")?;
    hb.engine
        .resolve_decision(
            &run_b,
            &card_b.id,
            DecisionResolution {
                approved: true,
                ..DecisionResolution::default()
            },
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        hb.engine.wait_for_run(&run_b, WAIT).await?,
        RunState::Completed
    );
    hb.engine.shutdown().await;
    Ok(())
}

/// Seam 4: an inherited baseline failure opens no fix ticket, appears as inherited in proofs
/// and the blind judge brief (`## Mechanical final checks` + `## Run facts`), is never offered
/// as waivable, and retains `inherited_from_baseline = true` after an explicit `RerunStep`.
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end inherited baseline failure and rerun drill"
)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inherited_baseline_failure_flows_through_brief_and_keeps_inheritance_on_rerun() -> Res<()>
{
    let hold_judge = Arc::new(AtomicBool::new(true));
    let _release = ReleaseOnDrop(Arc::clone(&hold_judge));
    let hold_c = Arc::clone(&hold_judge);
    let judges_entered = Arc::new(AtomicUsize::new(0));
    let entered_c = Arc::clone(&judges_entered);
    let script = Script::default();
    let handler = move |req: &TurnRequest| {
        if req.lens == Some(VerifierLens::BlindJudge) {
            if req.member.as_str().starts_with("judge-1-") {
                entered_c.fetch_add(1, Ordering::SeqCst);
            }
            tokio::task::block_in_place(|| {
                while hold_c.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(20));
                }
            });
            if req.member.as_str() == "judge-1-1" {
                return Ok(swarm_core::ports::TurnOutcome {
                    session_id: Some("s-j1-r1".to_owned()),
                    final_text: r#"{"findings":[{"severity":"P1","file_path":"src/s4.txt","summary":"hold round 1"}],"reviewed_files":["src/s4.txt"]}"#
                        .to_owned(),
                    status: swarm_core::ports::TurnStatus::Completed,
                    usage: swarm_core::types::UsageMetrics::default(),
                    error: None,
                });
            }
        }
        respond(req, &script)
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    crate::common::write(&h.repo, ".swarm.toml", "[project]\njigs = [\"python\"]\n")?;
    crate::common::write(&h.repo, "pyproject.toml", "[project]\nname = \"demo\"\n")?;
    crate::common::write(&h.repo, "legacy.py", "import os\n")?;
    crate::common::commit_all(&h.repo, "add python ruff red baseline")?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "seam-4",
                "tickets: s4",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    let card = wait_env_card(&h, &run).await?;
    assert_eq!(card.gate_id.as_deref(), Some(BASELINE_RED_GATE_ID));
    h.engine
        .resolve_decision(
            &run,
            &card.id,
            DecisionResolution {
                approved: true,
                choice: Some(BASELINE_PROCEED_CHOICE.to_owned()),
                ..DecisionResolution::default()
            },
            Actor::Owner,
        )
        .await?;
    // Run must pass through FinalVerification straight into BlindCouncil without opening any
    // fix ticket or gate-override card!
    let snap = h
        .wait_until(&run, |s| {
            s.state == RunState::BlindCouncil
                && s.council
                    .as_ref()
                    .is_some_and(|c| c.status == CouncilStatus::Judging)
        })
        .await?;
    assert_eq!(snap.decisions.len(), 1, "only baseline card should exist");
    let proofs = h.engine.list_proofs(&run, false).await?;
    let (inherited_id, inherited_proof) = proofs
        .iter()
        .rev()
        .find(|(_, p)| p.kind == ProofKind::FullCheck && p.inherited_from_baseline)
        .ok_or("expected final FullCheck marked inherited_from_baseline")?;
    assert_eq!(inherited_proof.status, CheckStatus::Failed);

    // Wait until both round-1 judges are mid-turn; re-running while in flight is refused.
    // Pause and let round 1 settle into held Auditing, then re-run that inherited final check
    // and resume: must STILL mark inherited!
    h.wait_until(&run, |_| judges_entered.load(Ordering::SeqCst) >= 2)
        .await?;
    let step = format!("proof-{inherited_id}");
    assert!(
        h.engine
            .rerun_step(&run, &step, Actor::Owner)
            .await
            .is_err_and(|e| e.to_string().contains("in flight"))
    );
    h.engine.pause_run(&run, Actor::Owner).await?;
    hold_judge.store(false, Ordering::SeqCst);
    h.wait_until(&run, |s| {
        s.state == RunState::Paused
            && s.council
                .as_ref()
                .is_some_and(|c| c.status == CouncilStatus::Auditing)
    })
    .await?;
    for _ in 0..50 {
        match h.engine.rerun_step(&run, &step, Actor::Owner).await {
            Ok(()) => break,
            Err(e) if e.to_string().contains("in flight") => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(e) => return Err(e.into()),
        }
    }
    h.engine.resume_run(&run, Actor::Owner).await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );

    let after_proofs = h.engine.list_proofs(&run, false).await?;
    let inherited_count = after_proofs
        .iter()
        .filter(|(_, p)| p.kind == ProofKind::FullCheck && p.inherited_from_baseline)
        .count();
    assert_eq!(
        inherited_count, 2,
        "re-running an inherited final check must preserve inherited_from_baseline: {after_proofs:?}"
    );
    // Coordinator must never have been woken with final_check_failed.
    assert!(
        !h.mock
            .requests()
            .iter()
            .any(|r| r.role == RoleId::Coordinator && r.prompt.contains("final_check_failed")),
        "inherited baseline failure must open no fix ticket"
    );
    // Blind judge brief must state both the inherited final check and the baseline fact.
    let judge_req = h
        .mock
        .requests()
        .into_iter()
        .find(|r| r.lens == Some(VerifierLens::BlindJudge))
        .ok_or("missing blind judge request")?;
    assert!(
        judge_req
            .prompt
            .contains("`full_check` FAILED (inherited from baseline)"),
        "{}",
        judge_req.prompt
    );
    assert!(
        judge_req.prompt.contains("## Run facts")
            && judge_req
                .prompt
                .contains("baseline check failure present before run (owner chose to proceed)"),
        "{}",
        judge_req.prompt
    );
    h.engine.shutdown().await;
    Ok(())
}

struct DupKeyCapture(Arc<std::sync::Mutex<Vec<String>>>);

impl tracing::Subscriber for DupKeyCapture {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        use std::fmt::Write as _;
        struct Visitor(String);
        impl tracing::field::Visit for Visitor {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                let _ = write!(self.0, "{}={value:?} ", field.name());
            }
        }
        let mut v = Visitor(String::new());
        event.record(&mut v);
        if v.0.contains("skipping duplicate spawn")
            && let Ok(mut guard) = self.0.lock()
        {
            guard.push(v.0);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// Real-engine drill (live-run defect 3): approving a baseline environment-fault card on a
/// `Rigour::Tweak` run spawns the baseline re-run exactly once (no duplicate `RunLaunched`
/// producer from `recover`, and no duplicate-spawn warning for this run's baseline key).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tweak_baseline_fault_card_approval_spawns_single_rerun() -> Res<()> {
    let dup_warns = Arc::new(std::sync::Mutex::new(Vec::new()));
    let _ = tracing::subscriber::set_global_default(DupKeyCapture(Arc::clone(&dup_warns)));

    let dir = tempfile::tempdir()?;
    let h = Harness::new(true, Script::default()).await?;
    jig(
        &h,
        dir.path(),
        "if [ \"$SWARM_CHECK_MODE\" = full ] && [ ! -f src/tweak.txt ]; then\n\
           echo hit >> \"$DRILL/base-count.log\"\n\
           if [ ! -f \"$DRILL/tool-ok\" ]; then\n\
             echo 'drill-tool: command not found'; exit 2\n\
           fi\n\
           sleep 0.15\n\
         fi\nexit 0\n",
    )?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "tweak-baseline-single",
                "tweak: t1",
                Rigour::Tweak,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    let card = wait_env_card(&h, &run).await?;
    let base_tree = h
        .engine
        .snapshot(&run)
        .await?
        .code_tree_oid
        .ok_or("missing base code_tree_oid")?;
    assert_eq!(
        card.gate_id.as_deref(),
        Some(swarm_core::baseline::BASELINE_FAULT_GATE_ID)
    );
    std::fs::write(dir.path().join("tool-ok"), "")?;
    h.engine
        .resolve_decision(
            &run,
            &card.id,
            DecisionResolution {
                approved: true,
                choice: None,
                ..DecisionResolution::default()
            },
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    let base_key = format!("baseline:{base_tree}");
    let matched: Vec<String> = dup_warns
        .lock()
        .map_err(|e| format!("lock poisoned: {e}"))?
        .iter()
        .filter(|w| w.contains(&base_key))
        .cloned()
        .collect();
    assert!(
        matched.is_empty(),
        "approving baseline card must not trigger a duplicate spawn for {base_key}: {matched:?}"
    );
    let base_hits = std::fs::read_to_string(dir.path().join("base-count.log"))?
        .lines()
        .count();
    assert_eq!(
        base_hits, 2,
        "baseline check must run exactly twice (initial fault + single re-run), got {base_hits}"
    );
    h.engine.shutdown().await;
    Ok(())
}
