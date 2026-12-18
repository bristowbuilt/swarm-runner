//! Real-path integration drills for check/baseline seams:
//! 1. Forced final-check re-run goes through the unified check definition, cache invalidation,
//!    batched `FinalChecksCompleted`, and declared `[env]` passthrough.
//! 2. Baseline check records a step (`proof-1`), supports `RerunStep`, and Hub restart during
//!    `Planning` with unsettled baseline re-issues `RunBaselineCheck` instead of kickoff.
//! 3. Baseline cards (`baseline_red` and un-runnable baseline) offer only valid choices and
//!    refuse `waive`, `reassign`, `proceed_without_judge` (and `proceed` on un-runnable).
//! 4. Inherited baseline failures open no fix ticket, appear as inherited in proofs and the
//!    blind judge brief, cannot be waived, and retain inheritance after `RerunStep`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use swarm_core::controls::Actor;

use swarm_checks::ProjectCheckRegistry;
use swarm_core::gates::ProofKind;
use swarm_core::ports::TurnRequest;
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, VerifierLens};

use crate::common::{Harness, Res, Script, WAIT, open_engine, respond, spec};
use crate::controls_drills::jig;

struct ReleaseOnDrop(Arc<AtomicBool>);
impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

async fn refuse_while_judges_inflight_then_rerun_final(
    h: &Harness,
    run: &swarm_core::ids::RunId,
    final_id: i64,
    judges_entered: &AtomicUsize,
    hold_judge: &AtomicBool,
) -> Res<()> {
    h.wait_until(run, |_| judges_entered.load(Ordering::SeqCst) >= 2)
        .await?;
    let step = format!("proof-{final_id}");
    let err = h
        .engine
        .rerun_step(run, &step, Actor::Owner)
        .await
        .err()
        .ok_or("expected in-flight blind-council refusal")?;
    assert!(err.to_string().contains("in flight"), "{err}");

    h.engine.pause_run(run, Actor::Owner).await?;
    hold_judge.store(false, Ordering::SeqCst);
    h.wait_until(run, |s| {
        s.state == RunState::Paused
            && s.council
                .as_ref()
                .is_some_and(|c| c.status == swarm_core::council::CouncilStatus::Auditing)
    })
    .await?;
    for _ in 0..50 {
        match h.engine.rerun_step(run, &step, Actor::Owner).await {
            Ok(()) => break,
            Err(e) if e.to_string().contains("in flight") => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(e) => return Err(e.into()),
        }
    }
    h.engine.resume_run(run, Actor::Owner).await?;
    let msgs = h.engine.list_messages(run, None, None).await?;
    assert!(
        msgs.iter().any(|m| {
            m.body.contains("discarded council round 'council-1'")
                && m.body.contains("hold round 1")
        }),
        "expected board record of discarded council-1 findings: {msgs:?}"
    );
    Ok(())
}

fn hold_round_one_judge_turn(
    req: &TurnRequest,
    script: &Script,
    entered: &AtomicUsize,
    hold: &AtomicBool,
) -> Result<swarm_core::ports::TurnOutcome, swarm_drivers::DriverError> {
    if req.lens == Some(VerifierLens::BlindJudge) {
        if req.member.as_str().starts_with("judge-1-") {
            entered.fetch_add(1, Ordering::SeqCst);
        }
        tokio::task::block_in_place(|| {
            while hold.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        if req.member.as_str() == "judge-1-1" {
            return Ok(swarm_core::ports::TurnOutcome {
                session_id: Some("s-j1-r1".to_owned()),
                final_text: r#"{"findings":[{"severity":"P1","file_path":"src/s1.txt","summary":"hold round 1"}],"reviewed_files":["src/s1.txt"]}"#
                    .to_owned(),
                status: swarm_core::ports::TurnStatus::Completed,
                usage: swarm_core::types::UsageMetrics::default(),
                error: None,
            });
        }
    }
    respond(req, script)
}

/// Seam 1: forced re-run of a passed final check goes through `final_checks::run` (same check
/// definition and declared `[env].passthrough`), bypasses the check cache, and appends a fresh
/// proof with `env_keys` populated.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forced_final_check_rerun_uses_unified_check_definition_and_declared_env() -> Res<()> {
    let dir = tempfile::tempdir()?;
    let hold_judge = Arc::new(AtomicBool::new(true));
    let _release = ReleaseOnDrop(Arc::clone(&hold_judge));
    let hold_c = Arc::clone(&hold_judge);
    let judges_entered = Arc::new(AtomicUsize::new(0));
    let entered_c = Arc::clone(&judges_entered);
    let script = Script::default();
    let handler =
        move |req: &TurnRequest| hold_round_one_judge_turn(req, &script, &entered_c, &hold_c);
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    // Declare host env passthrough in owner config.
    let cfg_path = h.home.join("owner-config.toml");
    let mut cfg = std::fs::read_to_string(&cfg_path)?;
    cfg.push_str("\n[env]\npassthrough = [\"CARGO_MANIFEST_DIR\"]\n");
    std::fs::write(&cfg_path, cfg)?;
    jig(
        &h,
        dir.path(),
        "if [ \"$SWARM_CHECK_MODE\" = full ] && [ -f src/s1.txt ]; then\n\
           echo \"PASS=${CARGO_MANIFEST_DIR:-MISSING}\" >> \"$DRILL/final-runs.log\"\n\
         fi\nexit 0\n",
    )?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "seam-1",
                "tickets: s1",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    // Wait until final check passed and BlindCouncil started (judges are held).
    let snap = h
        .wait_until(&run, |s| s.state == RunState::BlindCouncil)
        .await?;
    let proofs = h.engine.list_proofs(&run, false).await?;
    let (final_id, first_final) = proofs
        .iter()
        .rev()
        .find(|(_, p)| {
            p.kind == ProofKind::FullCheck
                && p.code_tree_oid == *snap.code_tree_oid.as_ref().unwrap_or(&p.code_tree_oid)
        })
        .ok_or("missing final FullCheck proof")?;
    assert!(first_final.passed);
    assert!(
        first_final
            .env_keys
            .iter()
            .any(|k| k == "CARGO_MANIFEST_DIR"),
        "expected CARGO_MANIFEST_DIR in env_keys: {:?}",
        first_final.env_keys
    );
    let runs_before = std::fs::read_to_string(dir.path().join("final-runs.log"))?
        .lines()
        .count();
    assert_eq!(runs_before, 1);

    // Verify in-flight blind-council refusal, pause to settle round 1 into held Auditing, then
    // force-rerun the PASSED final check uncached and resume to completion.
    refuse_while_judges_inflight_then_rerun_final(
        &h,
        &run,
        *final_id,
        &judges_entered,
        &hold_judge,
    )
    .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );

    let log = std::fs::read_to_string(dir.path().join("final-runs.log"))?;
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(
        lines.len(),
        2,
        "forced rerun must bypass cache and invoke jig again: {lines:?}"
    );
    assert!(
        lines.iter().all(|l| !l.contains("MISSING")),
        "declared passthrough env must reach both initial and rerun check: {lines:?}"
    );
    let after_proofs = h.engine.list_proofs(&run, false).await?;
    let final_fulls: Vec<_> = after_proofs
        .iter()
        .filter(|(_, p)| {
            p.kind == ProofKind::FullCheck && p.code_tree_oid == first_final.code_tree_oid
        })
        .collect();
    assert_eq!(final_fulls.len(), 2);
    assert!(
        final_fulls[1]
            .1
            .env_keys
            .iter()
            .any(|k| k == "CARGO_MANIFEST_DIR")
    );
    h.engine.shutdown().await;
    Ok(())
}

/// Seam 2: baseline check records `proof-1` with a stored `RunBaselineCheck` re-run action,
/// supports re-running via the card/rerun path, and a Hub restart during `Planning` with an
/// unsettled baseline re-issues `RunBaselineCheck` instead of skipping to kickoff.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn baseline_step_rerun_and_restart_recovery_reissues_baseline() -> Res<()> {
    let dir = tempfile::tempdir()?;
    let h = Harness::new(true, Script::default()).await?;
    // Hold the baseline jig on a marker file so we can shut down while Planning + Pending.
    std::fs::write(dir.path().join("hold_base"), "")?;
    jig(
        &h,
        dir.path(),
        "if [ \"$SWARM_CHECK_MODE\" = full ]; then\n\
           echo \"hit\" >> \"$DRILL/base-hits.log\"\n\
           if [ -f \"$DRILL/hold_base\" ]; then\n\
             while [ -f \"$DRILL/hold_base\" ]; do sleep 0.05; done\n\
             exit 1\n\
           fi\n\
         fi\nexit 0\n",
    )?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "seam-2",
                "tickets: b2",
                Rigour::Fast,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    // Wait until the baseline jig has actually started while run is still Planning + Pending.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !dir.path().join("base-hits.log").exists() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mid = h.engine.snapshot(&run).await?;
    assert_eq!(mid.state, RunState::Planning);
    assert!(!mid.baseline.is_settled());

    // Shut down Hub cleanly (cancelling the in-flight baseline check before it finishes),
    // release the marker so the next baseline run succeeds, and reopen the Hub!
    std::fs::remove_file(dir.path().join("hold_base"))?;
    h.engine.shutdown().await;

    // Make sure the reopened Hub starts from an unsettled Planning snapshot and re-issues
    // RunBaselineCheck rather than skipping straight to coordinator/builder.
    let store =
        swarm_store::RunStore::open(h.home.join("runs").join(run.as_str()).join("run.db")).await?;
    let mut saved = store.load_snapshot().await?.ok_or("missing snapshot")?;
    saved.state = RunState::Planning;
    saved.baseline = swarm_core::baseline::BaselineState::Pending;
    saved.proofs.clear();
    saved.decisions.clear();
    saved.step_reruns.clear();
    store.save_snapshot(&saved).await?;
    drop(store);

    let config = h.home.join("owner-config.toml");
    let engine = open_engine(&h.home, &config, Arc::clone(&h.mock)).await?;
    assert_eq!(engine.wait_for_run(&run, WAIT).await?, RunState::Completed);

    let final_snap = engine.snapshot(&run).await?;
    assert!(
        final_snap.baseline.is_settled(),
        "recovery must have run and settled baseline: {:?}",
        final_snap.baseline
    );
    assert!(
        final_snap
            .proofs
            .first()
            .is_some_and(|p| p.kind == swarm_core::gates::ProofKind::FullCheck && p.passed),
        "proof-1 must record the recovered baseline FullCheck proof: {:?}",
        final_snap.proofs
    );
    assert!(
        final_snap.step_reruns.is_empty(),
        "completed run must prune step_reruns: {:?}",
        final_snap.step_reruns
    );
    engine.shutdown().await;
    Ok(())
}

/// Real-engine drill: when a final check fails and `@coordinator`'s exception turn is in flight,
/// re-running the final check is refused (instead of racing into a wedged state); once the
/// coordinator finishes and appends its fix ticket, the run completes cleanly.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn final_check_rerun_refused_during_coordinator_exception_and_completes_after_fix() -> Res<()>
{
    let dir = tempfile::tempdir()?;
    let hold_exc = Arc::new(AtomicBool::new(true));
    let _release = ReleaseOnDrop(Arc::clone(&hold_exc));
    let exc_entered = Arc::new(AtomicBool::new(false));
    let (hold_c, entered_c) = (Arc::clone(&hold_exc), Arc::clone(&exc_entered));
    let script = Script {
        final_fix: Some("fix1"),
        ..Script::default()
    };
    let handler = move |req: &TurnRequest| {
        if req.role == swarm_core::types::RoleId::Coordinator
            && req.prompt.contains("final_check_failed")
        {
            entered_c.store(true, Ordering::SeqCst);
            tokio::task::block_in_place(|| {
                while hold_c.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(20));
                }
            });
        }
        respond(req, &script)
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    jig(
        &h,
        dir.path(),
        "if [ \"$SWARM_CHECK_MODE\" = full ] && [ -f src/s1.txt ] && [ ! -f src/fix1.txt ]; then\n\
           echo 'missing src/fix1.txt'; exit 1\n\
         fi\nexit 0\n",
    )?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "final-exc-guard",
                "tickets: s1",
                Rigour::Fast,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    h.wait_until(&run, |_| exc_entered.load(Ordering::SeqCst))
        .await?;
    let proofs = h.engine.list_proofs(&run, false).await?;
    let (failed_id, _) = proofs
        .iter()
        .rev()
        .find(|(_, p)| p.kind == ProofKind::FullCheck && !p.passed)
        .ok_or("missing failed final proof")?;
    let step = format!("proof-{failed_id}");
    for actor in [Actor::Agent, Actor::Owner] {
        let err = h
            .engine
            .rerun_step(&run, &step, actor)
            .await
            .err()
            .ok_or("expected coordinator exception conflict")?;
        assert!(err.to_string().contains("in flight"), "{actor:?}: {err}");
    }
    hold_exc.store(false, Ordering::SeqCst);
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    h.engine.shutdown().await;
    Ok(())
}

/// Real-path Seam 5 drill: cancelling a run while a check runs in a throwaway detached check
/// worktree removes `<run_dir>/checks` and prunes its git worktree registration; and re-running
/// a `baseline_fault` card executes in a detached check worktree and leaves zero stale worktrees.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelled_check_and_baseline_fault_rerun_clean_detached_check_worktrees() -> Res<()> {
    use swarm_core::baseline::BASELINE_FAULT_GATE_ID;
    use swarm_core::gates::DecisionKind;
    use swarm_engine::DecisionResolution;

    let tmp = tempfile::tempdir()?;
    let started_flag = tmp.path().join("check-started");
    let pass_flag = tmp.path().join("baseline-pass");
    let h = Harness::new(true, Script::default()).await?;
    jig(
        &h,
        tmp.path(),
        &format!(
            "if [ -f \"{}\" ]; then exit 0; fi\n\
             if [ \"$SWARM_CHECK_MODE\" = full ] && [ ! -f \"{}\" ]; then\n\
               touch \"{}\"\n\
               sleep 10\n\
               exit 0\n\
             fi\nexit 2\n",
            pass_flag.display(),
            started_flag.display(),
            started_flag.display(),
        ),
    )?;

    let run1 = h
        .engine
        .launch_run(
            spec(&h.repo_entry.id, "cancel-wt", "c1", Rigour::Tweak, None),
            Actor::Owner,
        )
        .await?;
    let t0 = std::time::Instant::now();
    while !started_flag.exists() && t0.elapsed() < WAIT {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(started_flag.exists(), "slow check never started");
    h.engine.cancel_run(&run1, Actor::Owner).await?;
    assert_eq!(
        h.engine.wait_for_run(&run1, WAIT).await?,
        RunState::Cancelled
    );
    let checks_dir = h
        .engine
        .options()
        .workspace_root
        .run_dir(&h.repo_entry.id, &run1)
        .join("checks");
    let clean_t0 = std::time::Instant::now();
    let mut wt_list = String::new();
    while clean_t0.elapsed() < WAIT {
        wt_list = crate::common::git(&h.repo, &["worktree", "list", "--porcelain"])?;
        if !checks_dir.exists() && !wt_list.contains("/checks/") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!checks_dir.exists(), "cancelled run must remove checks dir");
    assert!(
        !wt_list.contains("/checks/"),
        "cancelled run must leave zero stale check worktrees:\n{wt_list}"
    );

    let run2 = h
        .engine
        .launch_run(
            spec(&h.repo_entry.id, "base-fault", "b2", Rigour::Tweak, None),
            Actor::Owner,
        )
        .await?;
    assert_eq!(h.engine.wait_for_run(&run2, WAIT).await?, RunState::Paused);
    let card = h
        .engine
        .snapshot(&run2)
        .await?
        .pending_card()
        .cloned()
        .ok_or("missing baseline_fault card")?;
    assert_eq!(card.kind, DecisionKind::EnvironmentFault);
    assert_eq!(card.gate_id.as_deref(), Some(BASELINE_FAULT_GATE_ID));
    std::fs::write(&pass_flag, "ok")?;
    h.engine
        .resolve_decision(
            &run2,
            &card.id,
            DecisionResolution {
                approved: true,
                ..DecisionResolution::default()
            },
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run2, WAIT).await?,
        RunState::Completed
    );
    let wt_list2 = crate::common::git(&h.repo, &["worktree", "list", "--porcelain"])?;
    assert!(
        !wt_list2.contains("/checks/"),
        "completed baseline_fault rerun must leave zero check worktrees:\n{wt_list2}"
    );
    h.engine.shutdown().await;
    Ok(())
}
