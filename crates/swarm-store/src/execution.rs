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
use swarm_core::{
    ids::RunId,
    rigour_contract::{ApprovalRef, BoundRigourMetadata, FormalProofSpec, valid_identifier},
    types::Rigour,
};

mod design;
mod leases;
pub use leases::Reservation;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Binding {
    pub claim_key: String,
    pub run_id: RunId,
    pub identity: Value,
    pub policy: Value,
}

impl Binding {
    pub fn set_rigour_binding(&mut self, metadata: &BoundRigourMetadata) -> Result<(), StoreError> {
        self.check_policy(Some(metadata))?;
        self.policy["rigour_binding"] =
            serde_json::to_value(metadata).map_err(|_err| conflict("invalid rigour binding"))?;
        Ok(())
    }

    pub fn rigour_binding(&self) -> Result<Option<BoundRigourMetadata>, StoreError> {
        let bound = self
            .policy
            .get("rigour_binding")
            .map(|raw| {
                serde_json::from_value(raw.clone())
                    .map_err(|_err| conflict("malformed rigour binding"))
            })
            .transpose()?;
        self.check_policy(bound.as_ref())?;
        Ok(bound)
    }

    pub fn rigour_binding_or_legacy(&self) -> Result<BoundRigourMetadata, StoreError> {
        Ok(self.rigour_binding()?.unwrap_or(BoundRigourMetadata {
            minimum_rigour: Rigour::Standard,
            actual_rigour: Rigour::Standard,
            approval_ref: None,
            design_revision: None,
            formal_proof: None,
            delivery_scope: None,
            supersedes_approval_ref: None,
        }))
    }

    fn check_policy(&self, bound: Option<&BoundRigourMetadata>) -> Result<(), StoreError> {
        // Older scoped claims stored only resource or predecessor fields.
        let policy = self
            .policy
            .get("policy")
            .unwrap_or(&self.policy)
            .as_object()
            .ok_or_else(|| conflict("invalid execution policy"))?;
        let Some(bound) = bound else {
            if !self.identity["workspace_id"]
                .as_str()
                .is_some_and(valid_identifier)
                || [
                    "minimum_rigour",
                    "formal_proof",
                    "default_approval_ref",
                    "require_approval_ref",
                ]
                .iter()
                .any(|key| policy.contains_key(*key))
            {
                return Err(conflict("missing rigour binding"));
            }
            return Ok(());
        };
        bound.validate().map_err(|e| conflict(&e.to_string()))?;
        if let Some(scope) = &bound.delivery_scope {
            let declared =
                serde_json::from_value::<std::collections::BTreeMap<String, Vec<String>>>(
                    self.policy["issue_requirements"].clone(),
                )
                .map_err(|_err| conflict("missing approved issue set"))?;
            if self.identity["base_sha"] != scope.base_sha.as_str() {
                return Err(conflict("delivery scope base differs from admission"));
            }
            if self.identity["policy_version"] != scope.policy_version {
                return Err(conflict(
                    "delivery scope policy version differs from admission",
                ));
            }
            if self.identity["brief_revision"] != scope.design_revision {
                return Err(conflict(
                    "delivery scope brief revision differs from admission",
                ));
            }
            if !self.identity["issue_uuid"]
                .as_str()
                .is_some_and(|id| scope.issues.contains_key(id))
            {
                return Err(conflict(
                    "primary issue is not in the approved delivery scope",
                ));
            }
            if !scope.matches(&declared) {
                return Err(conflict(
                    "delivery scope requirements differ from admission",
                ));
            }
        }
        let decode = |key: &str| policy.get(key).cloned();
        let minimum = decode("minimum_rigour")
            .map(serde_json::from_value::<Rigour>)
            .transpose()
            .map_err(|_err| conflict("invalid policy floor"))?;
        let proof = decode("formal_proof")
            .map(serde_json::from_value::<FormalProofSpec>)
            .transpose()
            .map_err(|_err| conflict("invalid policy proof"))?;
        let default = decode("default_approval_ref")
            .map(serde_json::from_value::<ApprovalRef>)
            .transpose()
            .map_err(|_err| conflict("invalid approval default"))?;
        let required = decode("require_approval_ref")
            .map(serde_json::from_value::<bool>)
            .transpose()
            .map_err(|_err| conflict("invalid approval requirement"))?
            .unwrap_or(false);
        if minimum.is_some_and(|floor| floor > bound.minimum_rigour)
            || proof.is_some() && proof != bound.formal_proof
            || (required || default.is_some()) && bound.approval_ref.is_none()
        {
            return Err(conflict("rigour binding contradicts policy"));
        }
        Ok(())
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn legacy_scoped_replacements_without_nested_policy() -> Result<(), Box<dyn std::error::Error>>
    {
        let mut binding = Binding {
            run_id: RunId::parse("next")?,
            claim_key: "next".into(),
            identity: json!({"workspace_id":"ws","repo_id":"repo-a","issue_uuid":"issue"}),
            policy: json!({}),
        };
        for policy in [
            json!({}),
            json!({"resource":"scope"}),
            json!({"predecessor_run_id":"previous"}),
            json!({"resource":"scope","predecessor_run_id":"previous","inferred_predecessor":true}),
            json!({"policy":{}}),
        ] {
            binding.policy = policy;
            assert_eq!(binding.rigour_binding()?, None);
            let legacy = binding.rigour_binding_or_legacy()?;
            assert_eq!(legacy.minimum_rigour, Rigour::Standard);
            assert_eq!(legacy.actual_rigour, Rigour::Standard);
        }
        for invalid in [
            Value::Null,
            json!({"policy":null}),
            json!({"minimum_rigour":"formal"}),
            json!({"resource":"scope","rigour_binding":null}),
        ] {
            binding.policy = invalid;
            assert!(binding.rigour_binding_or_legacy().is_err());
        }
        Ok(())
    }

    #[test]
    fn binding_codec_preserves_policy_and_fails_closed() -> Result<(), Box<dyn std::error::Error>> {
        let mut binding = Binding {
            run_id: RunId::parse("run-1")?,
            claim_key: "claim".into(),
            identity: json!({"workspace_id":"ws"}),
            policy: json!({"policy":{"policy_version":"v1"},"prerequisites":{"slots":1}}),
        };
        let mut unidentified = binding.clone();
        unidentified.identity = json!({});
        assert!(unidentified.rigour_binding_or_legacy().is_err());
        let legacy = binding.rigour_binding_or_legacy()?;
        assert_eq!(legacy.actual_rigour, Rigour::Standard);
        binding.policy["policy"]["minimum_rigour"] = json!("formal");
        assert!(binding.rigour_binding_or_legacy().is_err());
        assert!(binding.set_rigour_binding(&legacy).is_err());
        let before = binding.policy.clone();
        let bound: BoundRigourMetadata = serde_json::from_value(json!({
            "minimum_rigour":"formal","actual_rigour":"formal",
            "approval_ref":"apr-1","design_revision":"r1",
            "formal_proof":{"kind":"base_script","script_path":".swarm/formal/check"}
        }))?;
        binding.set_rigour_binding(&bound)?;
        assert_eq!(binding.rigour_binding_or_legacy()?, bound);
        for key in ["policy", "prerequisites"] {
            assert_eq!(binding.policy[key], before[key]);
        }
        binding.policy["rigour_binding"]["actual_rigour"] = json!("standard");
        assert!(binding.rigour_binding().is_err());
        binding.policy["rigour_binding"] = Value::Null;
        assert!(binding.rigour_binding_or_legacy().is_err());
        Ok(())
    }
}
