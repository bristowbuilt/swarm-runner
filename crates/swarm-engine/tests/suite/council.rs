//! Standard (Batch Council) rigour end to end: cross-family plan gate, parallel builders,
//! merge train, full check, enriched blind council brief, trace audit, fix round, and
//! single-family degraded council.

use std::path::Path;
use swarm_core::controls::Actor;

use swarm_core::council::{AuditVerdict, CouncilStatus, FindingSeverity};
use swarm_core::gates::{DecisionKind, ProofKind};
use swarm_core::ports::TurnRequest;
use swarm_core::scheduler::RunState;
use swarm_core::ticket::TicketState;
use swarm_core::types::{Rigour, RoleId, VerifierLens};
use swarm_engine::DecisionResolution;
use swarm_store::RunStore;

use crate::common::{Harness, Res, Script, WAIT, spec};

async fn assert_completed(h: &Harness, run: &swarm_core::ids::RunId) -> Res<()> {
    let state = h.engine.wait_for_run(run, WAIT).await?;
    if state != RunState::Completed {
        let snap = h.engine.snapshot(run).await?;
        let msgs = h.engine.list_messages(run, None, None).await?;
        return Err(format!(
            "expected Completed, got {state:?}; pause_reason={:?}; decisions={:?}; messages={msgs:?}",
            snap.pause_reason, snap.decisions
        )
        .into());
    }
    Ok(())
}

/// Cross-family plan gate, cross-family blind judges, trace audit and fix builder.
fn assert_batch_council_topology(reqs: &[TurnRequest]) {
    let plan_reviews: Vec<_> = reqs
        .iter()
        .filter(|r| r.lens == Some(VerifierLens::PlanReview))
        .collect();
    assert_eq!(plan_reviews.len(), 1, "one cross-family plan gate turn");
    assert_eq!(plan_reviews[0].provider, "antigravity");
    assert!(plan_reviews[0].sandbox.read_only);

    assert!(
        !reqs.iter().any(|r| r.role == RoleId::SpecAuthor
            || matches!(
                r.lens,
                Some(VerifierLens::SpecReview | VerifierLens::DiffReview)
            )),
        "Standard (Batch Council) skips PDD spec authoring and per-ticket diff reviews"
    );

    let judges: Vec<_> = reqs
        .iter()
        .filter(|r| r.lens == Some(VerifierLens::BlindJudge))
        .collect();
    assert_eq!(judges.len(), 4, "two judges per round, two rounds");
    for pair in judges.chunks(2) {
        assert_ne!(pair[0].provider, pair[1].provider, "cross-family judges");
    }
    for judge in &judges {
        assert!(judge.blinded);
        assert!(judge.workspace_path.contains("blind-exports"));
        assert!(judge.prompt.contains("scenario-s1-happy"));
        assert!(judge.prompt.contains("scenario-s2-offline"));
        assert!(
            judge
                .prompt
                .contains("## Mechanical final checks on this tree")
        );
        assert!(judge.prompt.contains("`full_check` passed:"));
        // Blind: the code and goal only, never other members or their verdicts.
        for leak in [
            "build-s1",
            "specrev-s1",
            "review-s1",
            "looks right",
            "@coordinator",
        ] {
            assert!(!judge.prompt.contains(leak), "judge prompt leaks {leak}");
        }
    }
    assert!(
        reqs.iter()
            .any(|r| r.lens == Some(VerifierLens::TraceAudit))
    );
    assert!(
        reqs.iter()
            .any(|r| r.role == RoleId::Builder && r.member.as_str() == "fix-council-1")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn standard_pipeline_with_two_family_council_and_fix_round() -> Res<()> {
    let script = Script {
        p1_in_first_council: true,
        ..Script::default()
    };
    let h = Harness::new(true, script).await?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "std",
                "tickets: s1 s2",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    assert_completed(&h, &run).await?;
    let snap = h.engine.snapshot(&run).await?;
    assert!(snap.tickets.iter().all(|t| t.state == TicketState::Merged));
    assert_eq!(snap.specs.len(), 0);
    assert!(
        snap.proofs
            .iter()
            .any(|p| p.kind == ProofKind::FullCheck && p.passed)
    );
    assert_eq!(snap.completed_council_fix_rounds, 1);
    let round = snap.council.as_ref().ok_or("no council")?;
    assert_eq!(round.id, "council-2");
    assert_eq!(round.max_fix_rounds, 3);
    assert_eq!(round.status, CouncilStatus::Passed);
    assert!(!round.degraded_single_family);

    // Round 1: one P1, confirmed by the trace audit, fixed, then a clean round 2.
    let store = RunStore::open(h.home.join("runs").join(run.as_str()).join("run.db")).await?;
    let rounds = store.list_council_rounds().await?;
    let first = rounds
        .iter()
        .find(|r| r.id == "council-1")
        .ok_or("no round 1")?;
    assert_eq!(first.findings.len(), 1);
    assert_eq!(first.findings[0].severity, FindingSeverity::P1);
    assert_eq!(
        first.findings[0].audit_verdict,
        Some(AuditVerdict::Confirmed)
    );

    assert_batch_council_topology(&h.mock.requests());
    let run_root = h.engine.get_run(&run).await?.run_root_path;
    for f in ["src/s1.txt", "src/s2.txt", "src/fix.txt"] {
        assert!(Path::new(&run_root).join(f).exists(), "{f} landed");
    }
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn single_family_degrades_to_one_blinded_judge() -> Res<()> {
    let h = Harness::new(false, Script::default()).await?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "solo",
                "tickets: d1",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    // A single-family pass never auto-completes: it pauses on an owner card.
    assert_eq!(h.engine.wait_for_run(&run, WAIT).await?, RunState::Paused);
    let snap = h.engine.snapshot(&run).await?;
    let round = snap.council.as_ref().ok_or("no council")?;
    assert!(round.degraded_single_family);
    assert_eq!(round.expected_judges.len(), 1);
    assert_eq!(round.status, CouncilStatus::Escalated);
    let card = snap
        .pending_card()
        .ok_or("expected single-family card")?
        .clone();
    assert_eq!(card.kind, DecisionKind::CouncilEscalation);
    assert_eq!(card.gate_id.as_deref(), Some("blind_council_passed"));
    h.engine
        .resolve_decision(
            &run,
            &card.id,
            DecisionResolution {
                approved: true,
                choice: Some("Waive Blind Council".to_owned()),
                ..DecisionResolution::default()
            },
            Actor::Owner,
        )
        .await?;
    assert_completed(&h, &run).await?;
    let judges: Vec<_> = h
        .mock
        .requests()
        .into_iter()
        .filter(|r| r.lens == Some(VerifierLens::BlindJudge))
        .collect();
    assert_eq!(judges.len(), 1);
    assert!(judges[0].blinded);
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn trace_audit_brief_includes_base_sha_changed_files_and_diff() -> Res<()> {
    let script = Script {
        p1_in_first_council: true,
        ..Script::default()
    };
    let h = Harness::new(true, script).await?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "audit-brief",
                "tickets: a1",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    assert_completed(&h, &run).await?;
    let base_sha = h.engine.get_run(&run).await?.base_sha;
    let audits: Vec<_> = h
        .mock
        .requests()
        .into_iter()
        .filter(|r| r.lens == Some(VerifierLens::TraceAudit))
        .collect();
    assert_eq!(audits.len(), 1);
    let audit = &audits[0];
    assert!(
        audit.prompt.contains(base_sha.as_str()),
        "trace_audit prompt missing base_sha: {}",
        audit.prompt
    );
    assert!(
        audit.prompt.contains("- `src/a1.txt`"),
        "trace_audit prompt missing changed file: {}",
        audit.prompt
    );
    let diff_pos = audit
        .prompt
        .find("+done-a1")
        .ok_or("trace_audit prompt missing base..head diff hunk")?;
    let findings_pos = audit
        .prompt
        .find("Blind council findings to trace")
        .ok_or("trace_audit prompt missing findings header")?;
    assert!(
        diff_pos < findings_pos,
        "base..head diff must appear ahead of the findings list"
    );
    assert!(
        audit
            .sandbox
            .denied_read_paths
            .iter()
            .any(|p| p.ends_with("/.git") || p.ends_with("\\.git")),
        ".git must remain denied in trace_audit sandbox"
    );
    h.engine.shutdown().await;
    Ok(())
}

struct ReleaseOnDrop(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

async fn retry_rerun_until_clear(h: &Harness, run: &swarm_core::ids::RunId, step: &str) -> Res<()> {
    for _ in 0..50 {
        match h.engine.rerun_step(run, step, Actor::Owner).await {
            Ok(()) => return Ok(()),
            Err(e) if e.to_string().contains("in flight") => {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            Err(e) => return Err(e.into()),
        }
    }
    Err(format!("step {step} remained in flight").into())
}

/// Real-engine drill: a completed blind judge can be re-run while its sibling judge is still
/// running, while re-running a judge during an in-flight trace audit is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn completed_judge_reruns_while_sibling_inflight_and_conflicts_with_trace_audit() -> Res<()> {
    use crate::common::respond;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;
    use swarm_checks::ProjectCheckRegistry;
    use swarm_core::ports::TurnRequest;

    let hold_j2 = Arc::new(AtomicBool::new(true));
    let _rel_j2 = ReleaseOnDrop(Arc::clone(&hold_j2));
    let j2_entered = Arc::new(AtomicBool::new(false));
    let hold_audit = Arc::new(AtomicBool::new(true));
    let _rel_audit = ReleaseOnDrop(Arc::clone(&hold_audit));
    let audit_entered = Arc::new(AtomicBool::new(false));
    let j1_calls = Arc::new(AtomicUsize::new(0));
    let (hj2, ej2, ha, ea, j1c) = (
        Arc::clone(&hold_j2),
        Arc::clone(&j2_entered),
        Arc::clone(&hold_audit),
        Arc::clone(&audit_entered),
        Arc::clone(&j1_calls),
    );
    let script = Script {
        p1_in_first_council: true,
        ..Script::default()
    };
    let handler = move |req: &TurnRequest| {
        if req.member.as_str() == "judge-1-1" {
            j1c.fetch_add(1, Ordering::SeqCst);
        } else if req.member.as_str() == "judge-1-2" {
            ej2.store(true, Ordering::SeqCst);
            tokio::task::block_in_place(|| {
                while hj2.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(20));
                }
            });
        } else if req.lens == Some(VerifierLens::TraceAudit) {
            ea.store(true, Ordering::SeqCst);
            tokio::task::block_in_place(|| {
                while ha.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(20));
                }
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
                "judge-sibling-audit",
                "tickets: c1",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    h.wait_until(&run, |s| {
        j2_entered.load(Ordering::SeqCst)
            && s.council
                .as_ref()
                .is_some_and(|c| c.submitted_judges.iter().any(|m| m.as_str() == "judge-1-1"))
    })
    .await?;
    let turns = h.engine.list_turn_usage(&run, false).await?;
    let j1_step = format!(
        "turn-{}",
        turns
            .iter()
            .find(|t| t.member.as_str() == "judge-1-1")
            .ok_or("missing judge-1-1 turn")?
            .id
    );
    // Re-running completed judge-1-1 while sibling judge-1-2 is STILL running must succeed.
    retry_rerun_until_clear(&h, &run, &j1_step).await?;
    h.wait_until(&run, |s| {
        j1_calls.load(Ordering::SeqCst) >= 2
            && s.council
                .as_ref()
                .is_some_and(|c| c.submitted_judges.iter().any(|m| m.as_str() == "judge-1-1"))
    })
    .await?;
    hold_j2.store(false, Ordering::SeqCst);
    h.wait_until(&run, |_| audit_entered.load(Ordering::SeqCst))
        .await?;
    let err = h
        .engine
        .rerun_step(&run, &j1_step, Actor::Owner)
        .await
        .err()
        .ok_or("expected in-flight trace audit conflict")?;
    assert!(err.to_string().contains("council trace audit"), "{err}");
    hold_audit.store(false, Ordering::SeqCst);
    assert_completed(&h, &run).await?;
    h.engine.shutdown().await;
    Ok(())
}

/// Real-engine drill: surviving P1 council escalation lets the owner grant one more fix round
/// instead of forcing a waiver; the fix lands and the run completes with zero waived gates.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn surviving_findings_escalation_grants_one_more_fix_round_and_completes() -> Res<()> {
    let script = Script {
        p1_in_first_council: true,
        ..Script::default()
    };
    let h = Harness::new(true, script).await?;
    // Set max_council_fix_rounds = 0 in owner config so the first confirmed P1 escalates.
    let cfg_path = h.home.join("owner-config.toml");
    let mut cfg = std::fs::read_to_string(&cfg_path)?;
    cfg.push_str("\n[budget]\nmax_council_fix_rounds = 0\n");
    std::fs::write(&cfg_path, cfg)?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "extra-fix-round",
                "tickets: f1",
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
        .ok_or("expected escalation card")?
        .clone();
    assert_eq!(card.kind, DecisionKind::CouncilEscalation);
    assert!(card.options.iter().any(|o| o == "Grant One More Fix Round"));
    assert!(card.options.iter().any(|o| o == "Re-run Judges"));

    h.engine
        .resolve_decision(
            &run,
            &card.id,
            DecisionResolution {
                approved: true,
                choice: Some("Grant One More Fix Round".to_owned()),
                ..DecisionResolution::default()
            },
            Actor::Owner,
        )
        .await?;
    assert_completed(&h, &run).await?;
    let done = h.engine.snapshot(&run).await?;
    assert_eq!(done.completed_council_fix_rounds, 1);
    assert!(
        done.waived_checks().is_empty(),
        "must complete via fix round without waiving: {:?}",
        done.waived_checks()
    );
    h.engine.shutdown().await;
    Ok(())
}
