//! Standard (Batch Council) rigour end to end: cross-family plan gate, parallel builders,
//! merge train, full check, enriched blind council brief, trace audit, fix round, and
//! single-family degraded council.

use std::path::Path;

use swarm_core::council::{AuditVerdict, CouncilStatus, FindingSeverity};
use swarm_core::gates::ProofKind;
use swarm_core::ports::TurnRequest;
use swarm_core::scheduler::RunState;
use swarm_core::ticket::TicketState;
use swarm_core::types::{Rigour, RoleId, VerifierLens};
use swarm_store::RunStore;

use crate::common::{Harness, Res, Script, WAIT, spec};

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
        .launch_run(spec(
            &h.repo_entry.id,
            "std",
            "tickets: s1 s2",
            Rigour::Standard,
            None,
        ))
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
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
        .launch_run(spec(
            &h.repo_entry.id,
            "solo",
            "tickets: d1",
            Rigour::Standard,
            None,
        ))
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    let snap = h.engine.snapshot(&run).await?;
    let round = snap.council.as_ref().ok_or("no council")?;
    assert!(round.degraded_single_family);
    assert_eq!(round.expected_judges.len(), 1);
    assert_eq!(round.status, CouncilStatus::Passed);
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
        .launch_run(spec(
            &h.repo_entry.id,
            "audit-brief",
            "tickets: a1",
            Rigour::Standard,
            None,
        ))
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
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
