//! Reads for the execution projection. No operational text leaves the engine.
use super::{RunStore, StoreError, StoredEvent, event_from_row, query_all};
use crate::HubStore;
use swarm_core::{ids::RunId, scheduler::RunSnapshot};

impl RunStore {
    /// The snapshot loader owns its transaction. Retry if another connection
    /// committed between that read and the event read on the same WAL reader.
    /// AUTOINCREMENT retains the high water even if the last row was lost.
    pub async fn execution_source(
        &self,
        after: u64,
    ) -> Result<(Option<RunSnapshot>, u64, Vec<StoredEvent>), StoreError> {
        const EVENTS: &str = "SELECT seq, kind, payload_json, created_at FROM events
                             WHERE seq>?1 ORDER BY seq";
        const HIGH: &str =
            "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='events'),0)";
        self.db
            .read(move |conn| {
                loop {
                    let before: i64 = conn.query_row("PRAGMA data_version", [], |r| r.get(0))?;
                    let snap = crate::run_snapshot::load(conn)?;
                    let tx = conn.transaction()?;
                    let high = tx.query_row(HIGH, [], |r| r.get(0))?;
                    let version: i64 = tx.query_row("PRAGMA data_version", [], |r| r.get(0))?;
                    if before != version {
                        continue;
                    }
                    let rows = query_all(&tx, EVENTS, [after], event_from_row)?;
                    return Ok((snap, high, rows));
                }
            })
            .await
    }
}

impl HubStore {
    pub async fn execution_leases(
        &self,
        run: &RunId,
        now_ms: i64,
    ) -> Result<Vec<String>, StoreError> {
        let run = run.to_string();
        self.db
            .read(move |conn| {
                query_all(
                    conn,
                    "SELECT resource FROM execution_reservations
                 WHERE run_id=?1 AND expires_at>?2 AND resource NOT GLOB 'execution-request:*' ORDER BY resource",
                    rusqlite::params![run, now_ms],
                    |r| Ok(r.get(0)?),
                )
            })
            .await
    }
}
