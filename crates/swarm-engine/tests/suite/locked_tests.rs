//! An owner-approved change to a locked test survives a council repair exactly as approved;
//! a later change to the same file is tampering again.

use std::path::Path;
use std::time::{Duration, Instant};

use swarm_checks::ProjectCheckRegistry;
use swarm_core::controls::Actor;
use swarm_core::delivery::DeliveryState;
use swarm_core::gates::{DecisionKind, ProofKind};
use swarm_core::ids::RunId;
use swarm_core::ports::TurnRequest;
use swarm_core::scheduler::{RunSnapshot, RunState};
use swarm_core::types::{Rigour, RoleId, UsageMetrics, VerifierLens};
use swarm_drivers::{DriverError, MockDriverExecutor};

use crate::common::{Harness, Res, Script, WAIT, commit_all, git, respond, spec};
use crate::support::{approve_card, io_err};

const LOCKED: &str = "tests/t1.sh";

/// Changes the locked test of the merged `t1` behind the hub's back.
fn drift(req: &TurnRequest, line: &str) -> Result<(), DriverError> {
    let run_dir = Path::new(&req.workspace_path)
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| io_err("no run dir"))?;
    let run_root = run_dir.join("run-root");
    let file = run_root.join(LOCKED);
    // The hub drops t1's worktree once its merge is done; a commit during the merge fails it.
    let builder = run_dir.join("builders").join("t1");
    tokio::task::block_in_place(|| {
        let start = Instant::now();
        while (!file.exists() || builder.exists()) && start.elapsed() < WAIT {
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    let body = std::fs::read_to_string(&file).map_err(io_err)?;
    std::fs::write(&file, format!("{body}{line}\n")).map_err(io_err)?;
    commit_all(&run_root, "drift").map_err(io_err)
}

/// Pauses on the owner card for the drifted locked test, having `tamper` change it once more
/// while the council repair runs.
async fn drifted_run(tamper: bool) -> Res<(Harness, RunId, RunSnapshot)> {
    let script = Script {
        p1_in_first_council: true,
        ..Script::default()
    };
    let handler = move |req: &TurnRequest| {
        let member = req.member.as_str();
        if req.role == RoleId::Coordinator && req.prompt.contains("final_check_failed") {
            let ask = serde_json::json!({
                "action": "request_gate_override",
                "gate_id": "locked_spec_tests",
                "reason": "the locked test had to move with its module",
            });
            return Ok(MockDriverExecutor::completed(
                "sess-coord",
                &ask.to_string(),
                UsageMetrics::default(),
            ));
        }
        if req.lens == Some(VerifierLens::DiffReview) && req.prompt.contains("src/t2.txt") {
            drift(req, "# approved change")?;
        }
        if tamper && member.starts_with("fix-") {
            drift(req, "# sneaked in later")?;
        }
        respond(req, &script)
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    let request = spec(
        &h.repo_entry.id,
        "locked",
        "tickets: t1 t2",
        Rigour::Formal,
        None,
    );
    let run = h.engine.launch_run(request, Actor::Owner).await?;
    let paused = wait_paused(&h, &run).await?;
    Ok((h, run, paused))
}

async fn wait_paused(h: &Harness, run: &RunId) -> Res<RunSnapshot> {
    let state = h.engine.wait_for_run(run, WAIT).await?;
    let snap = h.engine.snapshot(run).await?;
    if state == RunState::Paused {
        return Ok(snap);
    }
    Err(format!("{state:?}: {:?}", snap.proofs.last()).into())
}

fn blob(h: &Harness, snap: &RunSnapshot) -> Res<String> {
    let head = snap.run_root_head.as_ref().ok_or("no head")?;
    git(&h.repo, &["rev-parse", &format!("{head}:{LOCKED}")])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_approved_locked_test_change_survives_a_council_repair() -> Res<()> {
    let (h, run, paused) = drifted_run(false).await?;
    let card = paused.pending_card().ok_or("no card")?.clone();
    assert_eq!(card.kind, DecisionKind::GateOverride);
    let approved = blob(&h, &paused)?;
    assert!(card.body.contains(&approved), "{}", card.body);
    approve_card(&h.engine, &run, &card, None).await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed,
        "{:?}",
        h.engine.snapshot(&run).await?.decisions
    );
    let snap = h.engine.snapshot(&run).await?;
    assert_eq!(snap.completed_council_fix_rounds, 1);
    assert_eq!(snap.repair_attempts, Vec::new());
    assert_eq!(blob(&h, &snap)?, approved);
    let tree = snap.code_tree_oid.clone().ok_or("no tree")?;
    let last = snap
        .proofs
        .iter()
        .rev()
        .find(|p| p.kind == ProofKind::SpecTests)
        .ok_or("no spec run")?;
    assert!(last.passed, "{}", last.summary);
    assert_eq!(last.code_tree_oid, tree, "the approved tests really ran");
    assert_eq!(snap.delivery_status().state, DeliveryState::Ready);
    h.engine.apply_run(&run).await?;
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_after_the_approval_is_tampering_again() -> Res<()> {
    let (h, run, paused) = drifted_run(true).await?;
    let card = paused.pending_card().ok_or("no card")?.clone();
    let approved = blob(&h, &paused)?;
    approve_card(&h.engine, &run, &card, None).await?;
    let again = wait_paused(&h, &run).await?;
    let last = again
        .proofs
        .iter()
        .rev()
        .find(|p| p.kind == ProofKind::SpecTests)
        .ok_or("no spec run")?;
    assert!(!last.passed);
    let what = "modified after its approved exception";
    assert!(last.summary.contains(what), "{}", last.summary);
    let now = blob(&h, &again)?;
    assert_ne!(now, approved);
    let asked = again.pending_card().ok_or("no second card")?;
    assert_ne!(asked.id, card.id);
    assert!(asked.body.contains(&now), "{}", asked.body);
    assert_eq!(again.delivery_status().state, DeliveryState::Pending);
    assert!(h.engine.apply_run(&run).await.is_err());
    h.engine.shutdown().await;
    Ok(())
}
