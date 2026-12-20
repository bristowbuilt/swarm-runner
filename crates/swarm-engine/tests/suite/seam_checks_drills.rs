//! Real-path integration drills for check/baseline seams:
//! 1. Forced final-check re-run uses the unified check definition, bypasses cache, and preserves
//!    declared `[env]` passthrough.
//! 2. Baseline check records `proof-1` and Hub restart with unsettled baseline re-issues it.
//! 3. Inherited baseline failure flows into the blind judge brief and stays inherited on `RerunStep`.
//! 4. Cancelling a check or re-running `baseline_fault` cleans up detached check worktrees.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use swarm_checks::ProjectCheckRegistry;
#[cfg(unix)]
use swarm_core::baseline::BASELINE_FAULT_GATE_ID;
use swarm_core::baseline::{BASELINE_PROCEED_CHOICE, BASELINE_RED_GATE_ID, BaselineState};
use swarm_core::controls::Actor;
use swarm_core::council::CouncilStatus;
#[cfg(unix)]
use swarm_core::gates::DecisionKind;
use swarm_core::gates::ProofKind;
use swarm_core::ports::{CheckStatus, TurnOutcome, TurnRequest, TurnStatus};
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, RoleId, UsageMetrics, VerifierLens};

#[cfg(unix)]
use crate::common::git;
use crate::common::{Harness, Res, Script, WAIT, commit_all, open_engine, respond, spec, write};
use crate::support::{ReleaseOnDrop, approve_card, jig, wait_env_card, wait_rerun_ok};

fn hold_round_one_judge_turn(
    req: &TurnRequest,
    script: &Script,
    entered: &AtomicUsize,
    hold: &AtomicBool,
    file: &str,
) -> Result<TurnOutcome, swarm_drivers::DriverError> {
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
            let rf = crate::support::manifest_review_files(&req.prompt);
            return Ok(TurnOutcome {
                session_id: Some("s-j1-r1".to_owned()),
                final_text: serde_json::json!({
                    "findings": [{"severity":"P1","file_path":file,"summary":"hold round 1"}],
                    "reviewed_files": rf,
                })
                .to_string(),
                status: TurnStatus::Completed,
                usage: UsageMetrics::default(),
                error: None,
            });
        }
    }
    respond(req, script)
}

async fn refuse_inflight_then_rerun_final(
    h: &Harness,
    run: &swarm_core::ids::RunId,
    step: &str,
    judges_entered: &AtomicUsize,
    hold_judge: &AtomicBool,
) -> Res<()> {
    h.wait_until(run, |_| judges_entered.load(Ordering::SeqCst) >= 2)
        .await?;
    assert!(
        h.engine
            .rerun_step(run, step, Actor::Owner)
            .await
            .is_err_and(|e| e.to_string().contains("in flight"))
    );
    h.engine.pause_run(run, Actor::Owner).await?;
    hold_judge.store(false, Ordering::SeqCst);
    h.wait_until(run, |s| {
        s.state == RunState::Paused
            && s.council
                .as_ref()
                .is_some_and(|c| c.status == CouncilStatus::Auditing)
    })
    .await?;
    wait_rerun_ok(&h.engine, run, step).await?;
    h.engine.resume_run(run, Actor::Owner).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forced_final_check_rerun_uses_unified_check_definition_and_declared_env() -> Res<()> {
    let dir = tempfile::tempdir()?;
    let hold_judge = Arc::new(AtomicBool::new(true));
    let _rel = ReleaseOnDrop::set_false(Arc::clone(&hold_judge));
    let judges_entered = Arc::new(AtomicUsize::new(0));
    let (hold_c, entered_c) = (Arc::clone(&hold_judge), Arc::clone(&judges_entered));
    let script = Script::default();
    let handler = move |req: &TurnRequest| {
        hold_round_one_judge_turn(req, &script, &entered_c, &hold_c, "src/s1.txt")
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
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
            .any(|k| k == "CARGO_MANIFEST_DIR")
    );

    refuse_inflight_then_rerun_final(
        &h,
        &run,
        &format!("proof-{final_id}"),
        &judges_entered,
        &hold_judge,
    )
    .await?;
    let msgs = h.engine.list_messages(&run, None, None).await?;
    assert!(
        msgs.iter()
            .any(|m| m.body.contains("discarded council round 'council-1'")
                && m.body.contains("hold round 1"))
    );
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );

    let log = std::fs::read_to_string(dir.path().join("final-runs.log"))?;
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 2);
    assert!(lines.iter().all(|l| !l.contains("MISSING")));
    let after = h.engine.list_proofs(&run, false).await?;
    let final_fulls: Vec<_> = after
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn baseline_step_rerun_and_restart_recovery_reissues_baseline() -> Res<()> {
    let dir = tempfile::tempdir()?;
    let h = Harness::new(true, Script::default()).await?;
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
    let deadline = Instant::now() + Duration::from_secs(10);
    while !dir.path().join("base-hits.log").exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mid = h.engine.snapshot(&run).await?;
    assert_eq!(mid.state, RunState::Planning);
    assert!(!mid.baseline.is_settled());

    std::fs::remove_file(dir.path().join("hold_base"))?;
    h.engine.shutdown().await;

    let store =
        swarm_store::RunStore::open(h.home.join("runs").join(run.as_str()).join("run.db")).await?;
    let mut saved = store.load_snapshot().await?.ok_or("missing snapshot")?;
    saved.state = RunState::Planning;
    saved.baseline = BaselineState::Pending;
    saved.proofs.clear();
    saved.decisions.clear();
    saved.step_reruns.clear();
    store.save_snapshot(&saved).await?;
    drop(store);

    let config = h.home.join("owner-config.toml");
    let engine = open_engine(&h.home, &config, Arc::clone(&h.mock)).await?;
    assert_eq!(engine.wait_for_run(&run, WAIT).await?, RunState::Completed);
    let final_snap = engine.snapshot(&run).await?;
    assert!(final_snap.baseline.is_settled());
    assert!(
        final_snap
            .proofs
            .first()
            .is_some_and(|p| p.kind == ProofKind::FullCheck && p.passed)
    );
    assert!(final_snap.step_reruns.is_empty());
    engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inherited_baseline_failure_flows_through_brief_and_keeps_inheritance_on_rerun() -> Res<()>
{
    let hold_judge = Arc::new(AtomicBool::new(true));
    let _rel = ReleaseOnDrop::set_false(Arc::clone(&hold_judge));
    let judges_entered = Arc::new(AtomicUsize::new(0));
    let (hold_c, entered_c) = (Arc::clone(&hold_judge), Arc::clone(&judges_entered));
    let script = Script::default();
    let handler = move |req: &TurnRequest| {
        hold_round_one_judge_turn(req, &script, &entered_c, &hold_c, "src/s4.txt")
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    write(&h.repo, ".swarm.toml", "[project]\njigs = [\"rust\"]\n")?;
    write(
        &h.repo,
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    )?;
    write(
        &h.repo,
        "src/lib.rs",
        "pub fn ok() -> i32 {\n    1\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn legacy_broken() {\n        assert_eq!(super::ok(), 2);\n    }\n}\n",
    )?;
    commit_all(&h.repo, "add rust red baseline")?;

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
    approve_card(&h.engine, &run, &card, Some(BASELINE_PROCEED_CHOICE)).await?;

    let snap = h
        .wait_until(&run, |s| {
            s.state == RunState::BlindCouncil
                && s.council
                    .as_ref()
                    .is_some_and(|c| c.status == CouncilStatus::Judging)
        })
        .await?;
    assert_eq!(snap.decisions.len(), 1);
    let proofs = h.engine.list_proofs(&run, false).await?;
    let (inherited_id, inherited_proof) = proofs
        .iter()
        .rev()
        .find(|(_, p)| p.kind == ProofKind::FullCheck && p.inherited_from_baseline)
        .ok_or("expected inherited FullCheck")?;
    assert_eq!(inherited_proof.status, CheckStatus::Failed);

    refuse_inflight_then_rerun_final(
        &h,
        &run,
        &format!("proof-{inherited_id}"),
        &judges_entered,
        &hold_judge,
    )
    .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );

    let inherited_count = h
        .engine
        .list_proofs(&run, false)
        .await?
        .iter()
        .filter(|(_, p)| p.kind == ProofKind::FullCheck && p.inherited_from_baseline)
        .count();
    assert_eq!(inherited_count, 2);
    assert!(
        !h.mock
            .requests()
            .iter()
            .any(|r| r.role == RoleId::Coordinator && r.prompt.contains("final_check_failed"))
    );
    let judge_req = h
        .mock
        .requests()
        .into_iter()
        .find(|r| r.lens == Some(VerifierLens::BlindJudge))
        .ok_or("missing blind judge request")?;
    assert!(
        judge_req
            .prompt
            .contains("`full_check` FAILED (inherited from baseline)")
            && judge_req.prompt.contains("## Run facts")
            && judge_req
                .prompt
                .contains("baseline check failure present before run (owner chose to proceed)")
    );
    h.engine.shutdown().await;
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelled_check_and_baseline_fault_rerun_clean_detached_check_worktrees() -> Res<()> {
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
               touch \"{}\"; sleep 10; exit 0\n\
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
    let t0 = Instant::now();
    while !started_flag.exists() && t0.elapsed() < WAIT {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(started_flag.exists());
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
    let clean_t0 = Instant::now();
    let mut wt_list = String::new();
    while clean_t0.elapsed() < WAIT {
        wt_list = git(&h.repo, &["worktree", "list", "--porcelain"])?;
        if !checks_dir.exists() && !wt_list.contains("/checks/") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!checks_dir.exists() && !wt_list.contains("/checks/"));

    let run2 = h
        .engine
        .launch_run(
            spec(&h.repo_entry.id, "base-fault", "b2", Rigour::Tweak, None),
            Actor::Owner,
        )
        .await?;
    let card = wait_env_card(&h, &run2).await?;
    assert_eq!(card.kind, DecisionKind::EnvironmentFault);
    assert_eq!(card.gate_id.as_deref(), Some(BASELINE_FAULT_GATE_ID));
    std::fs::write(&pass_flag, "ok")?;
    approve_card(&h.engine, &run2, &card, None).await?;
    assert_eq!(
        h.engine.wait_for_run(&run2, WAIT).await?,
        RunState::Completed
    );
    assert!(!git(&h.repo, &["worktree", "list", "--porcelain"])?.contains("/checks/"));
    h.engine.shutdown().await;
    Ok(())
}
