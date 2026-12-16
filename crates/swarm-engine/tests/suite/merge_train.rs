//! The merge train: a conflict and a failing speculative fast check both bounce without
//! moving `run-root`; the builder worktree is retargeted, fixed, and lands.

use std::path::Path;

use swarm_core::ids::TicketId;
use swarm_core::ports::{DomainEvent, TurnRequest};
use swarm_core::scheduler::RunState;
use swarm_core::ticket::TicketState;
use swarm_core::types::{Rigour, RoleId};

use crate::common::{Harness, Res, Script, git};

fn builder_turns(h: &Harness, member: &str) -> Vec<TurnRequest> {
    h.requests_of(RoleId::Builder)
        .into_iter()
        .filter(|r| r.member.as_str() == member)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn conflict_bounces_then_retargeted_builder_lands() -> Res<()> {
    let h = Harness::new(true, Script::default()).await?;
    let mut events = h.engine.subscribe_events();
    let run = h
        .engine
        .launch_run(
            &h.repo_entry.id,
            "conflict",
            "tickets: c1:conflict",
            Rigour::Fast,
            None,
            None,
        )
        .await?;
    let c1 = TicketId::parse("c1")?;
    let snap = h
        .wait_until(&run, |s| {
            s.tickets
                .iter()
                .any(|t| t.id == c1 && t.state == TicketState::Merged)
        })
        .await?;
    let ticket = snap.tickets.iter().find(|t| t.id == c1).ok_or("no c1")?;
    assert_eq!(ticket.revision_count, 1, "exactly one bounce");
    let turns = builder_turns(&h, "build-c1");
    assert_eq!(turns.len(), 2, "first build, then the retargeted fix");
    // The second turn ran in the same worktree, which held the conflict for the builder.
    assert!(turns[1].prompt.contains("merge bounced"));
    let ws = Path::new(&turns[1].workspace_path);
    assert_eq!(std::fs::read_to_string(ws.join("src/c1.txt"))?, "done-c1\n");
    let run_root = ws
        .parent()
        .and_then(Path::parent)
        .ok_or("no run dir")?
        .join("run-root");
    assert_eq!(
        std::fs::read_to_string(run_root.join("src/c1.txt"))?,
        "done-c1\n"
    );
    // The landed head descends from the out-of-band drift commit: the bounce never moved
    // run-root, the retarget merged it into the ticket.
    let log = git(&run_root, &["log", "--format=%s"])?;
    assert!(log.lines().any(|l| l == "drift"));
    let mut saw_bounce = false;
    while let Ok(event) = events.try_recv() {
        if let DomainEvent::TicketStateChanged { state, .. } = event {
            saw_bounce |= state == TicketState::Building;
        }
    }
    assert!(saw_bounce);
    h.engine.stop_run(&run).await?;
    assert_eq!(h.engine.snapshot(&run).await?.state, RunState::Cancelled);
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failing_speculative_check_bounces_and_rebuilt_ticket_lands() -> Res<()> {
    let h = Harness::new(true, Script::default()).await?;
    let run = h
        .engine
        .launch_run(
            &h.repo_entry.id,
            "flags",
            "tickets: f1:flag f2:flag",
            Rigour::Fast,
            None,
            None,
        )
        .await?;
    let state = h.engine.wait_for_run(&run, crate::common::WAIT).await?;
    assert_eq!(state, RunState::Completed);
    let snap = h.engine.snapshot(&run).await?;
    // Each flag passes alone; together they fail. Exactly one ticket bounced on the merged
    // candidate and was rebuilt against the new run-root.
    let bounced: Vec<_> = snap
        .tickets
        .iter()
        .filter(|t| t.revision_count > 0)
        .collect();
    assert_eq!(bounced.len(), 1);
    let loser = bounced[0].id.as_str();
    let winner = if loser == "f1" { "f2" } else { "f1" };
    let run_root = Path::new(&h.engine.get_run(&run).await?.run_root_path).to_path_buf();
    assert!(run_root.join(format!("src/{winner}.flag")).exists());
    assert!(!run_root.join(format!("src/{loser}.flag")).exists());
    assert_eq!(
        std::fs::read_to_string(run_root.join(format!("src/{loser}.txt")))?,
        format!("done-{loser}\n")
    );
    let turns = builder_turns(&h, &format!("build-{loser}"));
    assert!(turns.len() >= 2);
    assert!(
        turns[1..]
            .iter()
            .any(|t| t.prompt.contains("speculative fast check failed")
                || t.prompt.contains("fast check failed")),
        "the rebuild saw why it bounced"
    );
    h.engine.shutdown().await;
    Ok(())
}
