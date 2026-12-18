//! Tweak needs no @coordinator (the MCP tool surfaces are unit-tested in `src/mcp_tests.rs`).

use swarm_core::controls::Actor;
use swarm_core::scheduler::RunState;
use swarm_core::ticket::TicketState;
use swarm_core::types::{Rigour, RoleId};

use crate::common::{Harness, Res, Script, WAIT, spec};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tweak_runs_without_coordinator_turns() -> Res<()> {
    let h = Harness::new(true, Script::default()).await?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "tweak",
                "tickets: tw",
                Rigour::Tweak,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    assert!(
        h.requests_of(RoleId::Coordinator).is_empty(),
        "0 coordinator turns"
    );
    assert!(
        h.requests_of(RoleId::Verifier).is_empty(),
        "tweak has no review"
    );
    let builders = h.requests_of(RoleId::Builder);
    assert_eq!(builders.len(), 1);
    assert_eq!(builders[0].member.as_str(), "build-tweak");
    let snap = h.engine.snapshot(&run).await?;
    assert_eq!(snap.tickets.len(), 1);
    assert_eq!(snap.tickets[0].state, TicketState::Merged);
    assert_eq!(snap.tickets[0].owned_paths, vec!["**".to_owned()]);
    h.engine.shutdown().await;
    Ok(())
}
