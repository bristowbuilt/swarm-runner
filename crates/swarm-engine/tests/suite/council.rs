//! Standard rigour end to end: locked specs, cross-family reviews, the blind council, the
//! trace audit, a fix round, and the single-family degraded council.

use std::path::Path;

use swarm_core::council::{AuditVerdict, CouncilStatus, FindingSeverity};
use swarm_core::gates::ProofKind;
use swarm_core::ports::TurnRequest;
use swarm_core::scheduler::RunState;
use swarm_core::spec::SpecState;
use swarm_core::ticket::TicketState;
use swarm_core::types::{Rigour, RoleId, VerifierLens};
use swarm_store::RunStore;

use crate::common::{Harness, Res, Script, WAIT};

/// Cross-family blind judges, cross-family reviews, the trace audit and the fix builder.
fn assert_turn_topology(reqs: &[TurnRequest]) {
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
    // Reviews never share the author's family; the builder's family is Claude.
    for r in reqs.iter().filter(|r| {
        matches!(
            r.lens,
            Some(VerifierLens::SpecReview | VerifierLens::DiffReview)
        )
    }) {
        assert_eq!(r.provider, "antigravity");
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
            &h.repo_entry.id,
            "std",
            "tickets: s1 s2",
            Rigour::Standard,
            None,
            None,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    let snap = h.engine.snapshot(&run).await?;
    assert!(snap.tickets.iter().all(|t| t.state == TicketState::Merged));
    assert_eq!(snap.specs.len(), 2);
    assert!(snap.specs.iter().all(|s| s.state == SpecState::Locked));
    assert!(
        snap.specs
            .iter()
            .all(|s| s.red_test.as_ref().is_some_and(|r| r.failed_tests > 0))
    );
    assert!(
        snap.proofs
            .iter()
            .any(|p| p.kind == ProofKind::SpecTests && p.passed)
    );
    assert_eq!(snap.unreviewed_commits, 0);
    assert_eq!(snap.completed_council_fix_rounds, 1);
    let round = snap.council.as_ref().ok_or("no council")?;
    assert_eq!(round.id, "council-2");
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

    assert_turn_topology(&h.mock.requests());
    let run_root = h.engine.get_run(&run).await?.run_root_path;
    for f in [
        "src/s1.txt",
        "src/s2.txt",
        "src/fix.txt",
        "tests/s1.sh",
        "tests/s2.sh",
    ] {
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
            &h.repo_entry.id,
            "solo",
            "tickets: d1",
            Rigour::Standard,
            None,
            None,
        )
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
