//! Council repairs that do not land: every rejected commit stays recoverable, one refused
//! group never blocks the others, and faults of the machine cost no fix round.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use swarm_checks::ProjectCheckRegistry;
use swarm_core::controls::Actor;
use swarm_core::council::{RepairAttempt, RepairFailure};
use swarm_core::delivery::DeliveryState;
use swarm_core::gates::DecisionKind;
use swarm_core::ids::RunId;
use swarm_core::ports::{TurnOutcome, TurnRequest};
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, RoleId, UsageMetrics, VerifierLens};
use swarm_drivers::{DriverError, MockDriverExecutor};

use crate::common::{
    Harness, Res, Script, WAIT, commit_all, git, manifest_review_files, open_engine, respond, spec,
    write,
};
use crate::support::{ReleaseOnDrop, approve_card, io_err, wait_env_card};

/// One finding a repair can fix, and one whose repair only ever edits a protected file.
const FEASIBLE: &str = "src/a1.txt";
const PROTECTED: &str = "src/b1.txt";

fn done(req: &TurnRequest, json: &serde_json::Value) -> TurnOutcome {
    MockDriverExecutor::completed(
        &format!("sess-{}", req.member),
        &json.to_string(),
        UsageMetrics::default(),
    )
}

/// The first round's judge reports both findings; every audit confirms what it is asked.
fn two_defects(req: &TurnRequest) -> Option<TurnOutcome> {
    let judge = req.lens == Some(VerifierLens::BlindJudge);
    if judge && req.member.as_str() == "judge-1-1" {
        return Some(done(
            req,
            &serde_json::json!({
                "findings": [
                    {"severity": "P1", "file_path": FEASIBLE, "summary": "feasible defect"},
                    {"severity": "P1", "file_path": PROTECTED, "summary": "protected defect"},
                ],
                "reviewed_files": manifest_review_files(&req.prompt),
            }),
        ));
    }
    if req.lens != Some(VerifierLens::TraceAudit) {
        return None;
    }
    let verdicts: Vec<_> = (1..=2)
        .filter(|id| req.prompt.contains(&format!("finding {id} ")))
        .map(|id| serde_json::json!({"finding_id": id, "verdict": "confirmed", "note": "traced"}))
        .collect();
    Some(done(req, &serde_json::json!({"verdicts": verdicts})))
}

fn is_fix(req: &TurnRequest) -> bool {
    req.role == RoleId::Builder && req.member.as_str().starts_with("fix-")
}

fn wrote(req: &TurnRequest, rel: &str, body: &str) -> Result<TurnOutcome, DriverError> {
    write(Path::new(&req.workspace_path), rel, body).map_err(io_err)?;
    Ok(done(req, &serde_json::json!({"summary": "repaired"})))
}

async fn launch(h: &Harness, title: &str) -> Res<RunId> {
    let request = spec(
        &h.repo_entry.id,
        title,
        "tickets: a1 b1",
        Rigour::Standard,
        None,
    );
    Ok(h.engine.launch_run(request, Actor::Owner).await?)
}

/// The attempt's commit, read from the repository through its recovery ref.
fn recovered(h: &Harness, attempt: &RepairAttempt, rel: &str) -> Res<String> {
    let name = attempt.recovery_ref.as_ref().ok_or("no recovery ref")?;
    let head = attempt.head.as_ref().ok_or("no commit")?;
    assert_eq!(git(&h.repo, &["rev-parse", name])?, head.as_str());
    git(&h.repo, &["show", &format!("{name}:{rel}")])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_group_is_kept_carried_forward_and_never_blocks_the_other_repair() -> Res<()> {
    let script = Script::default();
    let handler = move |req: &TurnRequest| {
        if let Some(reply) = two_defects(req) {
            return Ok(reply);
        }
        if !is_fix(req) {
            return respond(req, &script);
        }
        if req.prompt.contains("- finding 1 ") {
            return wrote(req, "src/repair-a.txt", "repaired\n");
        }
        if req.member.as_str() == "fix-council-1" {
            return wrote(req, ".swarm.toml", "[project]\njigs = []\n");
        }
        wrote(req, "src/repair-b.txt", "repaired\n")
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    let run = launch(&h, "carry-forward").await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed,
        "{:?}",
        h.engine.snapshot(&run).await?.decisions
    );
    let snap = h.engine.snapshot(&run).await?;
    let rounds = h.engine.list_council_rounds(&run).await?;
    assert_eq!(rounds.len(), 3);
    let carried: Vec<_> = rounds[1].findings.iter().map(|f| &f.summary).collect();
    assert_eq!(carried, ["protected defect"], "only the refused group");
    assert_eq!(snap.completed_council_fix_rounds, 2);

    let [attempt] = snap.repair_attempts.as_slice() else {
        return Err(format!("{:?}", snap.repair_attempts).into());
    };
    assert_eq!(attempt.failure, RepairFailure::Validation);
    assert_eq!(attempt.file_paths, [PROTECTED]);
    assert!(attempt.reason.contains(".swarm.toml"), "{}", attempt.reason);
    assert_eq!(
        recovered(&h, attempt, ".swarm.toml")?,
        "[project]\njigs = []"
    );
    assert_eq!(
        recovered(&h, attempt, "src/repair-a.txt")?,
        "repaired",
        "the refused repair was built on the accepted one"
    );

    let root = h.engine.get_run(&run).await?.run_root_path;
    for landed in ["src/repair-a.txt", "src/repair-b.txt"] {
        assert!(Path::new(&root).join(landed).exists(), "{landed}");
    }
    let fixes: Vec<_> = h.mock.requests().into_iter().filter(is_fix).collect();
    assert_eq!(fixes.len(), 3);
    assert!(!fixes[0].prompt.contains("protected defect"));
    assert!(!fixes[1].prompt.contains("feasible defect"));
    let history = "Your fix must not bring any of these back.";
    let (_, landed) = fixes[2].prompt.split_once(history).ok_or("no history")?;
    assert!(landed.contains("feasible defect"));
    assert!(
        !landed.contains("protected defect"),
        "a refused repair is not listed as already fixed: {landed}"
    );
    assert_eq!(snap.delivery_status().state, DeliveryState::Ready);
    h.engine.apply_run(&run).await?;
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_repair_that_only_repeats_its_failure_stops_early_with_its_commits_listed() -> Res<()> {
    let script = Script {
        p1_in_first_council: true,
        ..Script::default()
    };
    let handler = move |req: &TurnRequest| {
        if is_fix(req) {
            return wrote(req, ".swarm.toml", "[project]\njigs = []\n");
        }
        respond(req, &script)
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    let run = launch(&h, "deterministic").await?;
    assert_eq!(h.engine.wait_for_run(&run, WAIT).await?, RunState::Paused);
    let snap = h.engine.snapshot(&run).await?;
    let kinds: Vec<_> = snap.repair_attempts.iter().map(|a| a.failure).collect();
    assert_eq!(
        kinds,
        [
            RepairFailure::Validation,
            RepairFailure::RepeatedDeterministic
        ]
    );
    let fixes = h.mock.requests().into_iter().filter(is_fix).count();
    assert_eq!(fixes, 2, "no third turn is spent on a known failure");
    let card = snap.pending_card().ok_or("no card")?.clone();
    assert_eq!(card.kind, DecisionKind::CouncilEscalation);
    for attempt in &snap.repair_attempts {
        recovered(&h, attempt, ".swarm.toml")?;
        let kept = attempt.recovery_ref.as_ref().ok_or("no ref")?;
        assert!(card.body.contains(kept.as_str()), "{}", card.body);
    }

    // The owner waives the review; the confirmed P1 still blocks delivery.
    approve_card(&h.engine, &run, &card, Some("Waive Blind Council")).await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    let snap = h.engine.snapshot(&run).await?;
    assert_eq!(snap.delivery_status().state, DeliveryState::Blocked);
    let refused = h.engine.apply_run(&run).await.err().ok_or("applied")?;
    assert!(refused.to_string().contains("missing fix"), "{refused}");
    assert!(!h.repo.join("src/a1.txt").exists());
    h.engine.shutdown().await;
    Ok(())
}

/// The landing check misses a tool: the finished repair waits, survives a Hub restart, and
/// lands as it is. No second turn, no fix round spent on the fault.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_repair_whose_landing_could_not_be_checked_lands_after_a_restart() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let tool = tmp.path().join("tool");
    let script = Script {
        p1_in_first_council: true,
        ..Script::default()
    };
    let handler = move |req: &TurnRequest| respond(req, &script);
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    let jig = format!(
        "#!/bin/sh\nif [ \"$SWARM_CHECK_MODE\" = \"fast\" ] && [ -f src/fix.txt ] \
         && [ ! -f '{}' ]; then echo 'missing tool xyz'; exit 2; fi\nexit 0\n",
        tool.to_string_lossy().replace('\\', "/")
    );
    write(&h.repo, ".swarm/jigs/sh/check", &jig)?;
    commit_all(&h.repo, "jig")?;
    let run = launch(&h, "infra").await?;
    let card = wait_env_card(&h, &run).await?;
    let paused = h.engine.snapshot(&run).await?;
    let [attempt] = paused.repair_attempts.as_slice() else {
        return Err(format!("{:?}", paused.repair_attempts).into());
    };
    assert_eq!(attempt.failure, RepairFailure::Infrastructure);
    assert_eq!(recovered(&h, attempt, "src/fix.txt")?, "fixed");
    assert_eq!(paused.completed_council_fix_rounds, 0);
    h.engine.shutdown().await;

    std::fs::write(&tool, "installed\n")?;
    let config = h.home.join("owner-config.toml");
    let engine = open_engine(&h.home, &config, Arc::clone(&h.mock)).await?;
    approve_card(&engine, &run, &card, Some("Approve & Re-run")).await?;
    assert_eq!(engine.wait_for_run(&run, WAIT).await?, RunState::Completed);
    let snap = engine.snapshot(&run).await?;
    assert_eq!(snap.completed_council_fix_rounds, 1);
    assert_eq!(snap.repair_attempts, paused.repair_attempts);
    let fixes = h.mock.requests().into_iter().filter(is_fix).count();
    assert_eq!(fixes, 1, "the saved commit landed without another turn");
    assert_eq!(snap.delivery_status().state, DeliveryState::Ready);
    engine.shutdown().await;
    Ok(())
}

/// A harness whose second repair turn writes half a file, signals `entered` and hangs while
/// `hold` is set.
async fn hanging_second_repair(hold: &Arc<AtomicBool>, entered: &Arc<AtomicBool>) -> Res<Harness> {
    let script = Script::default();
    let (hold, entered) = (Arc::clone(hold), Arc::clone(entered));
    let turns = AtomicUsize::new(0);
    let handler = move |req: &TurnRequest| {
        if let Some(reply) = two_defects(req) {
            return Ok(reply);
        }
        if !is_fix(req) {
            return respond(req, &script);
        }
        if req.prompt.contains("- finding 1 ") {
            return wrote(req, "src/repair-a.txt", "repaired\n");
        }
        if turns.fetch_add(1, Ordering::SeqCst) > 0 {
            return wrote(req, "src/repair-b.txt", "repaired\n");
        }
        let reply = wrote(req, "src/half.txt", "half\n");
        entered.store(true, Ordering::SeqCst);
        tokio::task::block_in_place(|| {
            while hold.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        reply
    };
    Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await
}

async fn wait_for_flag(flag: &AtomicBool) -> Res<()> {
    let start = std::time::Instant::now();
    while !flag.load(Ordering::SeqCst) {
        if start.elapsed() > WAIT {
            return Err("the repair turn never started".into());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hub_stopped_mid_repair_keeps_the_work_and_finishes_after_restart() -> Res<()> {
    let hold = Arc::new(AtomicBool::new(true));
    let _release = ReleaseOnDrop::set_false(Arc::clone(&hold));
    let entered = Arc::new(AtomicBool::new(false));
    let h = hanging_second_repair(&hold, &entered).await?;
    let run = launch(&h, "restart").await?;
    wait_for_flag(&entered).await?;
    let (stopped, ()) = tokio::join!(h.engine.shutdown(), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        hold.store(false, Ordering::SeqCst);
    });
    let () = stopped;

    let config = h.home.join("owner-config.toml");
    let engine = open_engine(&h.home, &config, Arc::clone(&h.mock)).await?;
    assert_eq!(
        engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed,
        "{:?}",
        engine.snapshot(&run).await?.decisions
    );
    let snap = engine.snapshot(&run).await?;
    let kept = snap.repair_attempts.first().ok_or("nothing kept")?;
    assert_eq!(kept.failure, RepairFailure::Infrastructure);
    assert_eq!(recovered(&h, kept, "src/half.txt")?, "half");
    assert_eq!(recovered(&h, kept, "src/repair-a.txt")?, "repaired");
    assert_eq!(snap.completed_council_fix_rounds, 1);
    let root = engine.get_run(&run).await?.run_root_path;
    assert!(Path::new(&root).join("src/repair-b.txt").exists());
    assert!(!Path::new(&root).join("src/half.txt").exists());
    engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelling_mid_repair_keeps_its_commits() -> Res<()> {
    let hold = Arc::new(AtomicBool::new(true));
    let _release = ReleaseOnDrop::set_false(Arc::clone(&hold));
    let entered = Arc::new(AtomicBool::new(false));
    let h = hanging_second_repair(&hold, &entered).await?;
    let run = launch(&h, "cancel").await?;
    wait_for_flag(&entered).await?;
    h.engine.cancel_run(&run, Actor::Owner).await?;
    hold.store(false, Ordering::SeqCst);
    let snap = h
        .wait_until(&run, |s| !s.repair_attempts.is_empty())
        .await?;
    assert_eq!(snap.state, RunState::Cancelled);
    let kept = &snap.repair_attempts[0];
    assert_eq!(recovered(&h, kept, "src/half.txt")?, "half");
    assert_eq!(recovered(&h, kept, "src/repair-a.txt")?, "repaired");
    h.engine.shutdown().await;
    let root = h.engine.get_run(&run).await?.run_root_path;
    let builders = Path::new(&root).parent().ok_or("run dir")?.join("builders");
    assert!(!builders.join("fix-council-1").exists(), "still swept");
    Ok(())
}
