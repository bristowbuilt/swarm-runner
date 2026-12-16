//! Restart: `run.db` is the truth and `hub.db` is reconciled to it; a paused run resumes
//! after the restart. GC never deletes a finished run that has not been applied.

use std::path::Path;
use std::sync::Arc;

use swarm_core::ids::MemberName;
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, RoleId};
use swarm_engine::DecisionResolution;
use swarm_store::HubStore;

use crate::common::{Harness, Res, Script, WAIT, open_engine, spec};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restart_reconciles_and_gc_protects_unapplied_runs() -> Res<()> {
    let script = Script {
        cost_per_turn: 1.0,
        ..Script::default()
    };
    let h = Harness::new(true, script).await?;
    let id = &h.repo_entry.id;
    let done = h
        .engine
        .launch_run(spec(id, "done", "tickets: r1", Rigour::Fast, None))
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&done, WAIT).await?,
        RunState::Completed
    );
    let paused = h
        .engine
        .launch_run(spec(id, "paused", "tickets: r2", Rigour::Fast, Some(1.5)))
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&paused, WAIT).await?,
        RunState::Paused
    );
    let cancelled = h
        .engine
        .launch_run(spec(id, "gone", "tickets: r3", Rigour::Fast, None))
        .await?;
    h.engine.cancel_run(&cancelled).await?;
    assert_eq!(
        h.engine.wait_for_run(&cancelled, WAIT).await?,
        RunState::Cancelled
    );
    h.engine.shutdown().await;
    let turns_before = h.mock.requests().len();

    // A crash left hub.db stale: it still shows the finished run as running.
    {
        let hub = HubStore::open(h.home.join("hub.db")).await?;
        hub.update_run_state(&done, RunState::Running, "2026-01-01T00:00:00Z")
            .await?;
    }
    let config = h.home.join("owner-config.toml");
    let engine = open_engine(&h.home, &config, Arc::clone(&h.mock)).await?;
    let entry = engine.get_run(&done).await?;
    assert_eq!(
        entry.state,
        RunState::Completed,
        "hub.db reconciled from run.db"
    );
    assert!(entry.finished_at_utc.is_some());
    assert_eq!(engine.get_run(&paused).await?.state, RunState::Paused);
    assert_eq!(engine.get_run(&cancelled).await?.state, RunState::Cancelled);
    assert_eq!(
        h.mock.requests().len(),
        turns_before,
        "restart re-ran nothing"
    );

    // The paused run is live again and resumes warm.
    let card = engine
        .list_decisions(Some(&paused))
        .await?
        .pop()
        .ok_or("no card")?
        .card;
    let raise = DecisionResolution {
        approved: true,
        new_max_cost_usd: Some(100.0),
        ..DecisionResolution::default()
    };
    engine.resolve_decision(&paused, &card.id, raise).await?;
    assert_eq!(
        engine.wait_for_run(&paused, WAIT).await?,
        RunState::Completed
    );
    let builder = MemberName::parse("build-r2")?;
    let resumed = h
        .requests_of(RoleId::Builder)
        .into_iter()
        .rfind(|r| r.member == builder)
        .ok_or("no resumed builder turn")?;
    assert_eq!(resumed.session_id.as_deref(), Some("sess-build-r2"));

    // GC: completed-but-unapplied runs keep their workspaces; the cancelled one goes.
    let dir_of = |run_root: &str| Path::new(run_root).parent().map(Path::to_path_buf);
    let done_dir = dir_of(&engine.get_run(&done).await?.run_root_path).ok_or("dir")?;
    let paused_dir = dir_of(&engine.get_run(&paused).await?.run_root_path).ok_or("dir")?;
    let gone_dir = dir_of(&engine.get_run(&cancelled).await?.run_root_path).ok_or("dir")?;
    let report = engine.gc_workspaces(None, None, false).await?;
    assert!(done_dir.exists() && paused_dir.exists());
    assert!(!gone_dir.exists());
    assert!(report.removed_dirs.contains(&gone_dir));

    // Once applied, a finished run is no longer protected.
    engine.apply_run(&done).await?;
    let report = engine.gc_workspaces(None, None, false).await?;
    assert!(!done_dir.exists());
    assert!(report.removed_dirs.contains(&done_dir));
    assert!(paused_dir.exists());
    engine.shutdown().await;
    Ok(())
}
