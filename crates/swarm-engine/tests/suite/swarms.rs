//! Two concurrent multi-ticket Fast swarms on one repo, both applied.

use std::path::Path;
use swarm_core::controls::Actor;

use swarm_core::scheduler::RunState;
use swarm_core::ticket::TicketState;
use swarm_core::types::Rigour;
use swarm_git::ApplyOutcome;

use crate::common::{Harness, Res, Script, WAIT, git, spec};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_concurrent_fast_swarms_complete_and_apply() -> Res<()> {
    let h = Harness::new(true, Script::default()).await?;
    let id = &h.repo_entry.id;
    let (a, b) = tokio::try_join!(
        h.engine.launch_run(
            spec(id, "A", "tickets: a1 a2", Rigour::Fast, None),
            Actor::Owner
        ),
        h.engine.launch_run(
            spec(id, "B", "tickets: b1 b2", Rigour::Fast, None),
            Actor::Owner
        ),
    )?;
    let (sa, sb) = tokio::try_join!(
        h.engine.wait_for_run(&a, WAIT),
        h.engine.wait_for_run(&b, WAIT)
    )?;
    assert_eq!((sa, sb), (RunState::Completed, RunState::Completed));
    for run in [&a, &b] {
        let snap = h.engine.snapshot(run).await?;
        assert_eq!(snap.tickets.len(), 2);
        assert!(snap.tickets.iter().all(|t| t.state == TicketState::Merged));
        assert_eq!(snap.unreviewed_commits, 0);
        let entry = h.engine.get_run(run).await?;
        assert_eq!(entry.state, RunState::Completed);
        assert!(entry.applied_at_utc.is_none());
    }

    let first = h.engine.apply_run(&a).await?;
    assert!(matches!(first, ApplyOutcome::FastForwarded { .. }));
    let second = h.engine.apply_run(&b).await?;
    assert!(matches!(second, ApplyOutcome::Merged { .. }));
    for run in [&a, &b] {
        assert!(h.engine.get_run(run).await?.applied_at_utc.is_some());
        assert!(h.engine.apply_run(run).await.is_err(), "a run applies once");
    }
    for f in ["a1", "a2", "b1", "b2"] {
        let body = std::fs::read_to_string(Path::new(&h.repo).join(format!("src/{f}.txt")))?;
        assert_eq!(body, format!("done-{f}\n"));
    }
    assert_eq!(git(&h.repo, &["status", "--porcelain"])?, "");
    h.engine.shutdown().await;
    Ok(())
}
