//! Merged and terminal-run builder worktrees are swept (with their sibling caches) while
//! `run-root` stays intact.

use std::path::Path;

use swarm_core::controls::Actor;
use swarm_core::ids::TicketId;
use swarm_core::scheduler::RunState;
use swarm_core::ticket::TicketState;
use swarm_core::types::{Rigour, RoleId};

use crate::common::{Harness, Res, Script, spec};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn merged_builder_worktree_is_removed_and_cancelled_run_sweeps_builders() -> Res<()> {
    let h = Harness::new(true, Script::default()).await?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "cleanup",
                "tickets: w1",
                Rigour::Fast,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    let w1 = TicketId::parse("w1")?;
    h.wait_until(&run, |s| {
        s.tickets
            .iter()
            .any(|t| t.id == w1 && t.state == TicketState::Merged)
    })
    .await?;
    let req = h
        .requests_of(RoleId::Builder)
        .into_iter()
        .next()
        .ok_or("no builder turn")?;
    let wt = Path::new(&req.workspace_path).to_path_buf();
    let run_dir = wt
        .parent()
        .and_then(Path::parent)
        .ok_or("no run dir")?
        .to_path_buf();
    let mut gone = false;
    for _ in 0..50 {
        gone = !wt.exists();
        if gone {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(
        gone,
        "merged builder worktree {} must be removed",
        wt.display()
    );
    assert!(run_dir.join("run-root/src/w1.txt").is_file());

    h.engine.cancel_run(&run, Actor::Owner).await?;
    assert_eq!(h.engine.snapshot(&run).await?.state, RunState::Cancelled);
    h.engine.shutdown().await;
    let leftovers = std::fs::read_dir(run_dir.join("builders")).map_or(0, Iterator::count);
    assert_eq!(leftovers, 0, "terminal run sweeps builders/*");
    assert!(run_dir.join("run-root").is_dir());
    Ok(())
}
