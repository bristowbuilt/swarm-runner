//! Execution v1 persistence. Claims bind an immutable identity and policy to a
//! preallocated run id. Small run-local maps share one atomic state document.
//! Replay is paged separately so updates never rewrite the event history.
use crate::{
    HubStore, StoreError,
    codec::{Cols, json, query_all, query_opt},
};
use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use swarm_core::ids::RunId;

mod leases;
pub use leases::Reservation;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Binding {
    pub claim_key: String,
    pub run_id: RunId,
    pub identity: Value,
    pub policy: Value,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ExecutionState {
    pub pending: BTreeMap<String, Value>,
    pub outcomes: BTreeMap<String, Value>,
    pub retries: BTreeMap<String, u32>,
    pub projection: Value,
    pub source_offsets: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExecutionRecord {
    pub binding: Binding,
    pub state: ExecutionState,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReplayEvent {
    pub seq: u64,
    pub event: Value,
}

#[derive(Debug)]
pub struct ExecutionReader<'a>(&'a Connection);
#[derive(Debug)]
pub struct ExecutionWriter<'a>(ExecutionReader<'a>);

fn conflict(reason: &str) -> StoreError {
    StoreError::ConstraintViolation(reason.into())
}

impl HubStore {
    /// A consistent read-only WAL snapshot, including multi-query pages.
    pub async fn execution_read<T: Send + 'static>(
        &self,
        read: impl FnOnce(&ExecutionReader<'_>) -> Result<T, StoreError> + Send + 'static,
    ) -> Result<T, StoreError> {
        self.db
            .read(move |conn| {
                let tx = conn.transaction()?;
                read(&ExecutionReader(&tx))
            })
            .await
    }

    /// All changes (including events and reservations) roll back on Err.
    pub async fn execution_write<T: Send + 'static>(
        &self,
        write: impl FnOnce(&ExecutionWriter<'_>) -> Result<T, StoreError> + Send + 'static,
    ) -> Result<T, StoreError> {
        self.db
            .write(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let result = write(&ExecutionWriter(ExecutionReader(&tx)))?;
                tx.commit()?;
                Ok(result)
            })
            .await
    }
}

impl ExecutionReader<'_> {
    fn find(&self, column: &str, key: &str) -> Result<Option<ExecutionRecord>, StoreError> {
        query_opt(
            self.0,
            &format!("SELECT * FROM execution_claims WHERE {column}=?1"),
            [key],
            |row| {
                let c = Cols::new(row, "execution_claims");
                Ok(ExecutionRecord {
                    binding: Binding {
                        claim_key: c.text("claim_key")?,
                        run_id: c.id("run_id")?,
                        identity: c.json("binding_json")?,
                        policy: c.json("policy_json")?,
                    },
                    state: c.json("state_json")?,
                })
            },
        )
    }

    pub fn by_key(&self, key: &str) -> Result<Option<ExecutionRecord>, StoreError> {
        self.find("claim_key", key)
    }
    pub fn by_run(&self, id: &RunId) -> Result<Option<ExecutionRecord>, StoreError> {
        self.find("run_id", id.as_str())
    }
    pub fn checked(&self, binding: &Binding) -> Result<ExecutionState, StoreError> {
        let record = self
            .by_run(&binding.run_id)?
            .ok_or_else(|| StoreError::not_found("execution", binding.run_id.to_string()))?;
        if &record.binding != binding {
            return Err(conflict("execution binding mismatch"));
        }
        Ok(record.state)
    }
    pub fn head(&self, binding: &Binding) -> Result<u64, StoreError> {
        self.checked(binding)?;
        Ok(self.0.query_row(
            "SELECT COALESCE(MAX(seq),0) FROM execution_events WHERE run_id=?1",
            [binding.run_id.as_str()],
            |row| row.get(0),
        )?)
    }

    pub fn replay(
        &self,
        binding: &Binding,
        after: u64,
        limit: u8,
    ) -> Result<Vec<ReplayEvent>, StoreError> {
        self.checked(binding)?;
        if !(1..=100).contains(&limit) {
            return Err(conflict("invalid page size"));
        }
        query_all(
            self.0,
            "SELECT seq,event_json FROM execution_events WHERE run_id=?1 AND seq>?2 ORDER BY seq LIMIT ?3",
            params![
                binding.run_id.as_str(),
                crate::codec::int(after, "after")?,
                limit
            ],
            |row| {
                let c = Cols::new(row, "execution_events");
                Ok(ReplayEvent {
                    seq: c.uint("seq")?,
                    event: c.json("event_json")?,
                })
            },
        )
    }
}

impl<'a> ExecutionWriter<'a> {
    #[must_use]
    pub fn reader(&self) -> &ExecutionReader<'a> {
        &self.0
    }
    pub(crate) fn conn(&self) -> &Connection {
        self.reader().0
    }

    pub fn claim(&self, binding: &Binding, state: &ExecutionState) -> Result<(), StoreError> {
        if binding.identity.is_null() || binding.policy.is_null() {
            return Err(conflict("missing binding or policy"));
        }
        let changed = self.conn().execute(
            "INSERT INTO execution_claims(claim_key,run_id,binding_json,policy_json,state_json)
        SELECT ?1,?2,?3,?4,?5 WHERE NOT EXISTS(SELECT 1 FROM runs WHERE id=?2)",
            params![
                binding.claim_key,
                binding.run_id.as_str(),
                json(&binding.identity)?,
                json(&binding.policy)?,
                json(state)?
            ],
        )?;
        if changed != 1 {
            return Err(conflict("run already exists"));
        }
        Ok(())
    }

    pub fn update<T>(
        &self,
        binding: &Binding,
        change: impl FnOnce(&mut ExecutionState) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let mut state = self.reader().checked(binding)?;
        let offsets = state.source_offsets.clone();
        let result = change(&mut state)?;
        if offsets
            .iter()
            .any(|(key, n)| state.source_offsets.get(key) < Some(n))
        {
            return Err(conflict("source offset regression"));
        }
        self.conn().execute(
            "UPDATE execution_claims SET state_json=?1 WHERE run_id=?2",
            params![json(&state)?, binding.run_id.as_str()],
        )?;
        Ok(result)
    }
    pub fn append(&self, binding: &Binding, event: &Value) -> Result<u64, StoreError> {
        self.reader().checked(binding)?;
        Ok(self.conn().query_row(
            "INSERT INTO execution_events(run_id,seq,event_json)
        SELECT ?1,COALESCE(MAX(seq),0)+1,?2 FROM execution_events WHERE run_id=?1 RETURNING seq",
            params![binding.run_id.as_str(), json(event)?],
            |row| row.get(0),
        )?)
    }
}
