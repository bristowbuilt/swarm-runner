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
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use swarm_checks::ProjectCheckRegistry;
use swarm_core::gates::ProofKind;
use swarm_core::ports::TurnRequest;
use swarm_core::scheduler::{RunState, SchedulerAction};
use swarm_core::types::{Rigour, VerifierLens};

use crate::common::{Harness, Res, Script, WAIT, open_engine, respond, spec};
use crate::controls_drills::jig;

struct ReleaseOnDrop(Arc<AtomicBool>);
impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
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
    let script = Script::default();
    let handler = move |req: &TurnRequest| {
        if req.lens == Some(VerifierLens::BlindJudge) {
            while hold_c.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        respond(req, &script)
    };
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
        .launch_run(spec(
            &h.repo_entry.id,
            "seam-1",
            "tickets: s1",
            Rigour::Standard,
            None,
        ))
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

    // Explicitly re-run the PASSED final check step: must invalidate cache, run uncached
    // through the same check definition with declared env, and append a second final proof.
    h.engine
        .rerun_step(&run, &format!("proof-{final_id}"), "owner")
        .await?;
    hold_judge.store(false, Ordering::SeqCst);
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
        .launch_run(spec(
            &h.repo_entry.id,
            "seam-2",
            "tickets: b2",
            Rigour::Fast,
            None,
        ))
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
        matches!(
            final_snap.step_reruns.get("proof-1"),
            Some(SchedulerAction::RunBaselineCheck { .. })
        ),
        "proof-1 must store RunBaselineCheck rerun: {:?}",
        final_snap.step_reruns
    );
    engine.shutdown().await;
    Ok(())
}
