//! Per-repository SQLite persistence for PR babysitter watcher state (`pr_babysit_state`).

use rusqlite::Connection;

use crate::adapters::hub::types::HubError;
use crate::core::pr_babysit::{PrBabysitState, PrWatcherKey};

use super::AdvisorStore;

pub(super) fn init_pr_babysit_schema(_conn: &Connection) -> Result<(), HubError> {
    Ok(())
}

impl AdvisorStore {
    /// Atomically inserts or updates the persisted PR babysitter state keyed by
    /// canonical `(owner, repo, pr_number)`.
    #[allow(
        clippy::todo,
        reason = "PDD spec outline awaiting builder-t1 implementation"
    )]
    pub fn upsert_pr_babysit_state(&self, _state: &PrBabysitState) -> Result<(), HubError> {
        todo!("GH #58: persist PrBabysitState in AdvisorStore pr_babysit_state")
    }

    /// Loads the persisted PR babysitter state for `key`, if any.
    #[allow(
        clippy::todo,
        reason = "PDD spec outline awaiting builder-t1 implementation"
    )]
    pub fn get_pr_babysit_state(
        &self,
        _key: &PrWatcherKey,
    ) -> Result<Option<PrBabysitState>, HubError> {
        todo!("GH #58: load PrBabysitState by canonical PrWatcherKey")
    }

    /// Lists all persisted PR babysitter states for this repository in deterministic order.
    #[allow(
        clippy::todo,
        reason = "PDD spec outline awaiting builder-t1 implementation"
    )]
    pub fn list_pr_babysit_states(&self) -> Result<Vec<PrBabysitState>, HubError> {
        todo!("GH #58: list all PrBabysitState rows")
    }

    /// Lists only resumable (`Watching` or `Fixing`) PR babysitter states for crash recovery.
    #[allow(
        clippy::todo,
        reason = "PDD spec outline awaiting builder-t1 implementation"
    )]
    pub fn list_active_pr_babysit_states(&self) -> Result<Vec<PrBabysitState>, HubError> {
        todo!("GH #58: list resumable PrBabysitState rows for restart recovery")
    }
}
