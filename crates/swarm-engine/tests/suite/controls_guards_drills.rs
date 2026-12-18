//! Real-path engine drills for runtime step re-run and pause/card guards (real git,
//! SQLite stores, checks, and run loop):
//! 1. Step re-runs refused while merge or council fixing is active/in-flight and never dropped.
//! 2. Ticket cancel/retry prunes moot card steps without dead-ending, and owner pause survives
//!    an environment fault until the owner resumes.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use swarm_checks::ProjectCheckRegistry;
use swarm_core::council::CouncilStatus;
use swarm_core::gates::{DecisionKind, ProofKind};
use swarm_core::ids::TicketId;
use swarm_core::ports::TurnRequest;
use swarm_core::scheduler::{PauseReason, RunState, SchedulerAction};
use swarm_core::ticket::TicketState;
use swarm_core::types::{Rigour, RoleId};
use swarm_engine::DecisionResolution;

use crate::common::{Harness, Res, Script, WAIT, respond, spec};
use crate::controls_drills::jig;

struct ReleaseOnDrop(Arc<AtomicBool>);
impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

async fn assert_refuses_council_fixing_reruns(
    h: &Harness,
    run: &swarm_core::ids::RunId,
) -> Res<()> {
    let turns = h.engine.list_turn_usage(run, false).await?;
    let j1_id = turns
        .iter()
        .find(|t| t.member.as_str() == "judge-1-1")
        .ok_or("missing judge-1-1 turn")?
        .id;
    let audit_id = turns
        .iter()
        .find(|t| t.member.as_str() == "audit-council-1")
        .ok_or("missing audit turn")?
        .id;
    assert!(
        h.engine
            .rerun_step(run, &format!("turn-{j1_id}"), "owner")
            .await
            .is_err()
    );
    assert!(
        h.engine
            .rerun_step(run, &format!("turn-{audit_id}"), "owner")
            .await
            .is_err()
    );
    assert!(
        h.engine
            .rerun_step(run, &format!("turn-{j1_id}"), "agent")
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rerun_refuses_inflight_merge_and_council_fixing_then_completes_cleanly() -> Res<()> {
    let dir = tempfile::tempdir()?;
    let hold_fix = Arc::new(AtomicBool::new(false));
    let _release_fix = ReleaseOnDrop(Arc::clone(&hold_fix));
    let fix_entered = Arc::new(AtomicBool::new(false));
    let (fix_c, entered_c) = (Arc::clone(&hold_fix), Arc::clone(&fix_entered));
    let script = Script {
        p1_in_first_council: true,
        ..Script::default()
    };
    let handler = move |req: &TurnRequest| {
        if req.role == RoleId::Builder && req.member.as_str().starts_with("fix-") {
            entered_c.store(true, Ordering::SeqCst);
            tokio::task::block_in_place(|| {
                while !fix_c.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(20));
                }
            });
        }
        respond(req, &script)
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    std::fs::write(dir.path().join("hold_merge"), "")?;
    jig(
        &h,
        dir.path(),
        "case \"$PWD\" in *merge-tmp*)\n\
           touch \"$DRILL/merge_entered\"\n\
           while [ -f \"$DRILL/hold_merge\" ]; do sleep 0.05; done\n\
         ;; esac\nexit 0\n",
    )?;
    let run = h
        .engine
        .launch_run(spec(
            &h.repo_entry.id,
            "rerun-guards",
            "tickets: m1 m2",
            Rigour::Standard,
            None,
        ))
        .await?;
    let snap = h
        .wait_until(&run, |s| {
            s.tickets
                .iter()
                .any(|t| t.state == TicketState::MergeQueued)
                && dir.path().join("merge_entered").exists()
        })
        .await?;
    let queued_tid = snap
        .tickets
        .iter()
        .find(|t| t.state == TicketState::MergeQueued)
        .ok_or("no MergeQueued ticket")?
        .id
        .clone();
    let proofs = h.engine.list_proofs(&run, false).await?;
    let (fast_id, _) = proofs
        .iter()
        .find(|(_, p)| {
            p.kind == ProofKind::FastCheck && p.passed && p.ticket_id.as_ref() == Some(&queued_tid)
        })
        .ok_or("missing passed fast check for queued ticket")?;
    let err = h
        .engine
        .rerun_step(&run, &format!("proof-{fast_id}"), "owner")
        .await
        .err()
        .ok_or("expected fast-check rerun refusal while MergeQueued / merge in flight")?;
    assert!(
        err.to_string().contains("in flight") || err.to_string().contains("merge_queued"),
        "{err}"
    );
    let _ = std::fs::remove_file(dir.path().join("hold_merge"));
    h.wait_until(&run, |s| {
        s.council
            .as_ref()
            .is_some_and(|c| c.status == CouncilStatus::Fixing)
            && fix_entered.load(Ordering::SeqCst)
    })
    .await?;
    assert_refuses_council_fixing_reruns(&h, &run).await?;
    hold_fix.store(true, Ordering::SeqCst);
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ticket_cancel_prunes_moot_card_step_without_dead_ending() -> Res<()> {
    let dir1 = tempfile::tempdir()?;
    let h1 = Harness::new(true, Script::default()).await?;
    jig(
        &h1,
        dir1.path(),
        "[ \"$SWARM_CHECK_MODE\" = fast ] && [ ! -f \"$DRILL/ok\" ] || exit 0\n\
         touch \"$DRILL/f-$$\"; i=0\n\
         while [ \"$(ls \"$DRILL\" | grep -c '^f-')\" -lt 2 ] && [ $i -lt 100 ]; do sleep 0.05; i=$((i+1)); done\n\
         echo 'missing-tool: not found'; exit 2\n",
    )?;
    let run1 = h1
        .engine
        .launch_run(spec(
            &h1.repo_entry.id,
            "moot-card",
            "tickets: t1 t2",
            Rigour::Fast,
            None,
        ))
        .await?;
    let snap1 = h1
        .wait_until(&run1, |s| {
            s.pending_card()
                .is_some_and(|c| c.kind == DecisionKind::EnvironmentFault && c.reruns.len() >= 2)
        })
        .await?;
    let card1 = snap1.pending_card().ok_or("no card")?.clone();
    h1.engine
        .cancel_ticket(&run1, &TicketId::parse("t1")?)
        .await?;
    let after_cancel = h1.engine.snapshot(&run1).await?;
    let remaining_card = after_cancel.pending_card().ok_or("t2 card should remain")?;
    assert_eq!(remaining_card.reruns.len(), 1);
    std::fs::write(dir1.path().join("ok"), "")?;
    h1.engine
        .resolve_decision(
            &run1,
            &card1.id,
            DecisionResolution {
                approved: true,
                ..DecisionResolution::default()
            },
        )
        .await?;
    assert_eq!(
        h1.engine.wait_for_run(&run1, WAIT).await?,
        RunState::Completed
    );
    h1.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn owner_pause_survives_environment_fault_until_owner_resumes() -> Res<()> {
    let dir2 = tempfile::tempdir()?;
    let h2 = Harness::new(true, Script::default()).await?;
    std::fs::write(dir2.path().join("hold_fast"), "")?;
    jig(
        &h2,
        dir2.path(),
        "if [ \"$SWARM_CHECK_MODE\" = fast ] && [ ! -f \"$DRILL/ok\" ]; then\n\
           touch \"$DRILL/fast_started\"\n\
           while [ -f \"$DRILL/hold_fast\" ]; do sleep 0.05; done\n\
           echo 'missing-tool: not found'; exit 2\n\
         fi\nexit 0\n",
    )?;
    let run2 = h2
        .engine
        .launch_run(spec(
            &h2.repo_entry.id,
            "owner-pause",
            "tickets: p1",
            Rigour::Fast,
            None,
        ))
        .await?;
    h2.wait_until(&run2, |_| dir2.path().join("fast_started").exists())
        .await?;
    h2.engine.pause_run(&run2).await?;
    let _ = std::fs::remove_file(dir2.path().join("hold_fast"));
    let paused = h2
        .wait_until(&run2, |s| {
            s.pending_card()
                .is_some_and(|c| c.kind == DecisionKind::EnvironmentFault)
        })
        .await?;
    assert_eq!(paused.pause_reason, Some(PauseReason::OwnerRequested));
    let card2 = paused.pending_card().ok_or("no card2")?.clone();

    std::fs::write(dir2.path().join("ok"), "")?;
    h2.engine
        .resolve_decision(
            &run2,
            &card2.id,
            DecisionResolution {
                approved: true,
                ..DecisionResolution::default()
            },
        )
        .await?;
    let still_paused = h2.engine.snapshot(&run2).await?;
    assert_eq!(still_paused.state, RunState::Paused);
    assert_eq!(still_paused.pause_reason, Some(PauseReason::OwnerRequested));
    assert!(
        still_paused
            .held
            .iter()
            .any(|a| matches!(a, SchedulerAction::RunFastCheck { .. })),
        "{:?}",
        still_paused.held
    );
    h2.engine.resume_run(&run2).await?;
    assert_eq!(
        h2.engine.wait_for_run(&run2, WAIT).await?,
        RunState::Completed
    );
    h2.engine.shutdown().await;
    Ok(())
}
