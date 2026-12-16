//! Concurrent WAL stress: readers never see a torn snapshot, writers never hit `SQLITE_BUSY`.

use swarm_core::ports::DomainEvent;
use swarm_core::scheduler::{RunSnapshot, RunState};
use swarm_store::RunStore;
use tokio::task::JoinSet;

use crate::common::{Res, TestResult, populated_snapshot, run_id, run_store};

const WRITERS: u32 = 4;
const SAVES_PER_WRITER: u32 = 25;
const READERS: u32 = 8;
const LOADS_PER_READER: u32 = 40;

/// Version `k` stamps `k` into several tables, so a load that mixes two saves
/// cannot equal any single version.
fn version(base: &RunSnapshot, k: u32) -> RunSnapshot {
    let mut snap = base.clone();
    snap.unreviewed_commits = k;
    snap.tickets[0].title = format!("v{k}");
    let shift = usize::try_from(k).unwrap_or(0) % snap.tickets.len();
    snap.tickets.rotate_left(shift);
    snap.specs[1].non_goals = vec![format!("v{k}")];
    snap.decisions[0].body = format!("v{k}");
    if k.is_multiple_of(2) {
        snap.proofs.pop();
    }
    if let Some(council) = snap.council.as_mut() {
        council.findings[0].summary = format!("v{k}");
    }
    snap
}

async fn reader(store: RunStore, base: RunSnapshot) -> Res<u32> {
    let mut seen = 0;
    for _ in 0..LOADS_PER_READER {
        let Some(loaded) = store.load_snapshot().await? else {
            return Err("snapshot vanished".into());
        };
        let k = loaded.unreviewed_commits;
        if loaded != version(&base, k) {
            return Err(format!("torn snapshot observed at version {k}").into());
        }
        seen += 1;
        tokio::task::yield_now().await;
    }
    Ok(seen)
}

async fn writer(store: RunStore, base: RunSnapshot, w: u32) -> Res<u32> {
    for i in 0..SAVES_PER_WRITER {
        let k = w * SAVES_PER_WRITER + i;
        store.save_snapshot(&version(&base, k)).await?;
        let event = DomainEvent::RunStateChanged {
            run_id: run_id()?,
            state: RunState::Running,
        };
        store.append_event(&event, &format!("w{w}-{i}")).await?;
    }
    Ok(SAVES_PER_WRITER)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_readers_and_writers_stay_consistent() -> TestResult {
    let (_dir, _path, store) = run_store().await?;
    let base = populated_snapshot()?;
    store.save_snapshot(&version(&base, 0)).await?;

    let mut tasks = JoinSet::new();
    for w in 0..WRITERS {
        tasks.spawn(writer(store.clone(), base.clone(), w));
    }
    for _ in 0..READERS {
        tasks.spawn(reader(store.clone(), base.clone()));
    }
    let mut total = 0;
    while let Some(joined) = tasks.join_next().await {
        total += joined??;
    }
    assert_eq!(
        total,
        WRITERS * SAVES_PER_WRITER + READERS * LOADS_PER_READER
    );

    let events = store.list_events(None).await?;
    assert_eq!(events.len(), usize::try_from(WRITERS * SAVES_PER_WRITER)?);
    assert!(events.windows(2).all(|w| w[0].seq < w[1].seq));
    let last = store.load_snapshot().await?.ok_or("missing snapshot")?;
    assert_eq!(last, version(&base, last.unreviewed_commits));
    Ok(())
}
