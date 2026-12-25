//! SQLite WAL persistence for `swarm-runner` v2.
//!
//! * `HubStore` — the global `hub.db`: repos, run summaries, decision cards, PR babysitters.
//! * `RunStore` — one `run.db` per run: the full `RunSnapshot` in normalized tables plus
//!   members (session ids, auth tokens), turn usage, board messages, and domain events.
//!
//! Each store owns one writer thread and a pool of read-only WAL connections, so
//! reads never block writes. Every read decodes into the canonical `swarm-core`
//! types and fails loudly (`StoreError::CorruptRow`) on any value it cannot decode.

mod codec;
mod db;
mod error;
pub mod execution;
mod hub;
mod hub_ops;
mod migrations;
mod models;
mod run;
mod run_council;
mod run_ops;
mod run_snapshot;
mod run_snapshot_tickets;

pub use db::DEFAULT_READ_POOL_SIZE;
pub use error::StoreError;
pub use hub::HubStore;
pub use models::{
    BoardMessage, HubDecisionEntry, HubRepoEntry, HubRunEntry, MemberSessionRow,
    PrBabysitterRecord, PrBabysitterState, StoredEvent, TurnUsageRow,
};
pub use run::RunStore;

/// Schema version written by this build for `hub.db` (`PRAGMA user_version`).
pub const HUB_SCHEMA_VERSION: usize = migrations::HUB_MIGRATIONS.len();
/// Schema version written by this build for `run.db` (`PRAGMA user_version`).
pub const RUN_SCHEMA_VERSION: usize = migrations::RUN_SCHEMA_VERSION;
