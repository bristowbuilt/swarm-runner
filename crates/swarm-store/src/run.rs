//! `RunStore`: the per-run `run.db` (snapshot tables + operational logs).

use std::path::Path;

use swarm_core::council::CouncilRound;
use swarm_core::gates::ProofRecord;
use swarm_core::scheduler::RunSnapshot;

use crate::db::{DEFAULT_READ_POOL_SIZE, Db};
use crate::error::StoreError;
use crate::migrations::RUN_SCHEMA_SPEC;
use crate::{run_council, run_snapshot};

/// Async handle to one run's `run.db`; clones share one writer thread and read pool.
#[derive(Debug, Clone)]
pub struct RunStore {
    pub(crate) db: Db,
}

impl RunStore {
    /// Opens (creating parent dirs and the file if needed) and migrates `run.db`.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        Self::open_with_readers(path, DEFAULT_READ_POOL_SIZE).await
    }

    /// Like `open`, with an explicit read-only WAL pool size (minimum 1).
    pub async fn open_with_readers(
        path: impl AsRef<Path>,
        read_pool_size: usize,
    ) -> Result<Self, StoreError> {
        let db = Db::open(path.as_ref(), RUN_SCHEMA_SPEC, read_pool_size).await?;
        Ok(Self { db })
    }

    /// Atomically replaces the persisted snapshot. Member rows (session ids,
    /// auth tokens) are not part of `RunSnapshot` and are left untouched; a
    /// ticket dropped from the snapshot only clears `members.ticket_id`.
    pub async fn save_snapshot(&self, snapshot: &RunSnapshot) -> Result<(), StoreError> {
        let snapshot = snapshot.clone();
        self.db
            .write(move |conn| run_snapshot::save(conn, &snapshot))
            .await
    }

    /// Loads the snapshot from one consistent WAL read; `None` before the first save.
    pub async fn load_snapshot(&self) -> Result<Option<RunSnapshot>, StoreError> {
        self.db.read(run_snapshot::load).await
    }

    /// A v15/v16 row predates commitment metadata. The first replacement
    /// of that row consumes the migration marker in the same transaction.
    pub async fn pending_rigour_upgrade(&self) -> Result<bool, StoreError> {
        self.db.read(|conn| {
            Ok(conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM run_meta WHERE rigour_upgrade_pending=1 AND minimum_rigour IS NULL)",
                [], |row| row.get(0),
            )?)
        }).await
    }

    /// Every proof in order with its row id (step `proof-<id>`); without `with_output`
    /// the outputs are never read.
    pub async fn list_proofs(
        &self,
        with_output: bool,
    ) -> Result<Vec<(i64, ProofRecord)>, StoreError> {
        self.db
            .read(move |conn| run_snapshot::list_proofs(conn, with_output, None))
            .await
    }

    /// One proof's full record (`proof-<id>`), output included.
    pub async fn get_proof(&self, id: i64) -> Result<Option<ProofRecord>, StoreError> {
        let rows = self
            .db
            .read(move |conn| run_snapshot::list_proofs(conn, true, Some(id)))
            .await?;
        Ok(rows.into_iter().next().map(|(_, proof)| proof))
    }

    /// Every council round ever saved (active and superseded), oldest first.
    pub async fn list_council_rounds(&self) -> Result<Vec<CouncilRound>, StoreError> {
        self.db.read(run_council::load_all_rounds).await
    }
}
