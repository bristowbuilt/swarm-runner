//! A scoped lease covers the entire resource bundle. Keep the physical slot
//! occupied through expiry and pause. Only the CAS below changes generation.
use crate::{
    HubStore, StoreError,
    codec::json,
    execution::{Binding, Reservation},
};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use swarm_core::ids::RunId;

fn held() -> StoreError {
    StoreError::ConstraintViolation("held: stale resource owner".into())
}

// The generic writer can reclaim expired reservations via UPDATE OF run_id.
// Scoped ownership must survive that path, including same-run takeover.
// Reconciliation changes only the fence. Terminal cleanup deletes the bundle
// first in the same transaction, so a failed release rolls both changes back.
const BUNDLE_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS execution_bundles(
        run_id TEXT PRIMARY KEY REFERENCES execution_claims(run_id),
        bundle TEXT NOT NULL, deadline INTEGER NOT NULL) STRICT;
    CREATE TRIGGER IF NOT EXISTS protect_scoped_owner
    BEFORE UPDATE OF run_id ON execution_reservations
    WHEN OLD.resource='scope:'||OLD.run_id AND EXISTS(
        SELECT 1 FROM execution_bundles WHERE run_id=OLD.run_id)
    BEGIN
        SELECT RAISE(ABORT,'held: scoped reservation requires reconciliation');
    END;
    CREATE TRIGGER IF NOT EXISTS sync_scoped_expiry
    AFTER UPDATE OF deadline ON execution_bundles
    BEGIN
        UPDATE execution_reservations SET expires_at=NEW.deadline
        WHERE run_id=NEW.run_id AND resource='scope:'||NEW.run_id;
    END;";

impl HubStore {
    /// Called under the exclusive Hub lock before any admission or runtime starts.
    pub async fn reclaim_stopped_resources(&self) -> Result<(), StoreError> {
        self.db
            .write(|conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                tx.execute_batch(BUNDLE_SCHEMA)?;
                tx.execute_batch(
                    "DELETE FROM execution_bundles WHERE NOT EXISTS (
                    SELECT 1 FROM runs WHERE id=execution_bundles.run_id
                    AND state NOT IN ('completed','cancelled'));
                UPDATE execution_reservations SET run_id=NULL
                WHERE resource='scope:'||run_id AND NOT EXISTS (
                    SELECT 1 FROM runs WHERE id=execution_reservations.run_id
                    AND state NOT IN ('completed','cancelled'));",
                )?;
                tx.commit()?;
                Ok(())
            })
            .await
    }

    /// None acquires, Some renews the exact generation. A reconciled renewal
    /// rotates the fence even when the previous heartbeat is still fresh.
    pub async fn guard_resources(
        &self,
        binding: Binding,
        previous: Option<Reservation>,
        reconciled: bool,
        bundle: String,
        validate: impl FnOnce(Vec<String>) -> Result<(), StoreError> + Send + 'static,
    ) -> Result<Reservation, StoreError> {
        self.db
            .write(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                tx.execute_batch(BUNDLE_SCHEMA)?;
                let id = binding.run_id.as_str();
                let resource = format!("scope:{id}");
                let valid: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM execution_claims
                     WHERE run_id=? AND claim_key=? AND binding_json=? AND policy_json=?
                     AND COALESCE(json_extract(state_json,'$.projection.state'),'')
                         NOT IN ('completed','cancelled')
                     AND NOT EXISTS(SELECT 1 FROM runs WHERE id=execution_claims.run_id AND
                         (state IN ('completed','cancelled') OR finished_at IS NOT NULL
                          OR unreported_cost_turns>0 OR max_turns_per_worker=0
                          OR COALESCE(total_cost_usd,0)>=max_cost_usd
                          OR COALESCE(total_cost_usd,0)>=json_extract(?,'$.max_cost_usd'))))",
                    params![
                        id,
                        binding.claim_key,
                        json(&binding.identity)?,
                        json(&binding.policy)?,
                        bundle
                    ],
                    |r| r.get(0),
                )?;
                if !valid {
                    return Err(held());
                }
                let others = tx
                    .prepare("SELECT bundle FROM execution_bundles WHERE run_id<>?")?
                    .query_map([id], |r| r.get(0))?
                    .collect::<Result<Vec<String>, _>>()?;
                validate(others)?;
                let now = chrono::Utc::now().timestamp_millis();
                let expires_at = now + 60_000;
                let (fence, expires_at) = if let Some(old) = previous {
                    if old.resource != resource || old.run_id != binding.run_id {
                        return Err(held());
                    }
                    let changed = tx.execute(
                        "UPDATE execution_bundles SET deadline=MAX(deadline,?1)
                         WHERE run_id=?2 AND bundle=?3 AND (deadline>?4 OR ?5)",
                        params![expires_at, id, bundle, now, reconciled],
                    )?;
                    if changed != 1 {
                        return Err(held());
                    }
                    tx.query_row(
                        "UPDATE execution_reservations SET fence=fence+?
                         WHERE resource=? AND run_id=? AND fence=? RETURNING fence,expires_at",
                        params![reconciled, resource, id, old.fence],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?
                    .ok_or_else(held)?
                } else {
                    tx.execute(
                        "INSERT INTO execution_bundles VALUES(?,?,?)",
                        params![id, bundle, expires_at],
                    )?;
                    tx.query_row(
                        "INSERT INTO execution_reservations VALUES(?1,?2,1,?3)
                         ON CONFLICT(resource) DO UPDATE SET run_id=?2,fence=fence+1,expires_at=?3
                         WHERE run_id IS NULL RETURNING fence,expires_at",
                        params![resource, id, expires_at],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?
                    .ok_or_else(held)?
                };
                tx.commit()?;
                Ok(Reservation {
                    resource,
                    run_id: binding.run_id,
                    fence,
                    expires_at,
                })
            })
            .await
    }

    /// Read the current token for restart reconciliation.
    pub async fn scoped_owner(&self, id: RunId) -> Result<Option<Reservation>, StoreError> {
        self.db
            .read(move |c| {
                let resource = format!("scope:{id}");
                let active:bool = c.query_row(
                "SELECT EXISTS(SELECT 1 FROM execution_reservations WHERE resource=? AND run_id=?)",
                params![resource,id.as_str()], |r|r.get(0),
            )?;
                if !active {
                    return Ok(None);
                }
                let (fence, expires_at) = c.query_row(
                    "SELECT fence,deadline FROM execution_reservations
                 JOIN execution_bundles USING(run_id) WHERE resource=? AND run_id=?",
                    params![resource, id.as_str()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                Ok(Some(Reservation {
                    resource,
                    run_id: id,
                    fence,
                    expires_at,
                }))
            })
            .await
    }

    /// Extend a parked run without granting dispatch or reviving an expired owner.
    pub async fn retain_paused_resources(&self, lease: Reservation) -> Result<(), StoreError> {
        self.db
            .write(move |conn| {
                let now = chrono::Utc::now().timestamp_millis();
                let changed = conn.execute(
                    "UPDATE execution_bundles SET deadline=MAX(deadline,?1)
                 WHERE run_id=?2 AND deadline>?3 AND EXISTS(
                    SELECT 1 FROM execution_reservations l JOIN runs r ON r.id=l.run_id
                    WHERE l.run_id=?2 AND l.resource=?4 AND l.resource='scope:'||l.run_id AND l.fence=?5 AND r.state='paused')",
                    params![
                        now + 60_000,
                        lease.run_id.as_str(),
                        now,
                        lease.resource,
                        lease.fence
                    ],
                )?;
                if changed != 1 {
                    return Err(held());
                }
                Ok(())
            })
            .await
    }

    /// Called by the stopped observer after termination, never by a timeout.
    pub async fn finish_resources(&self, lease: Reservation) -> Result<(), StoreError> {
        self.release_bundle(lease, false).await
    }

    /// Only the admitting writer can abandon a failed launch before a run exists.
    pub async fn abandon_resources(&self, lease: Reservation) -> Result<(), StoreError> {
        self.release_bundle(lease, true).await
    }

    async fn release_bundle(&self, lease: Reservation, abandoned: bool) -> Result<(), StoreError> {
        self.db
            .write(move |c| {
                let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let id = lease.run_id.as_str();
                if lease.resource != format!("scope:{id}")
                    || tx.execute("DELETE FROM execution_bundles WHERE run_id=?", [id])? != 1
                {
                    return Err(held());
                }
                let changed = tx.execute(
                    "UPDATE execution_reservations SET run_id=NULL
                 WHERE resource=? AND run_id=? AND fence=? AND EXISTS(
                    SELECT 1 FROM execution_claims LEFT JOIN runs ON runs.id=execution_claims.run_id
                    WHERE run_id=? AND ((? AND runs.id IS NULL) OR runs.state IN ('completed','cancelled') OR
                    (runs.id IS NULL AND json_extract(state_json,'$.projection.state')
                        IN ('completed','cancelled'))))",
                    params![lease.resource, id, lease.fence, id,abandoned],
                )?;
                if changed != 1 {
                    return Err(held());
                }
                tx.commit()?;
                Ok(())
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn expiry_requires_reconciliation_and_fences_old_owner()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let hub = HubStore::open(dir.path().join("hub.db")).await?;
        let b = Binding {
            claim_key: "key".into(),
            run_id: RunId::parse("run")?,
            identity: json!("scope"),
            policy: json!("policy"),
        };
        let copy = b.clone();
        hub.execution_write(move |w| w.claim(&copy, &crate::execution::ExecutionState::default()))
            .await?;
        let guard = |old, reconciled| {
            hub.guard_resources(
                b.clone(),
                old,
                reconciled,
                json!({"max_cost_usd":10}).to_string(),
                |_| Ok(()),
            )
        };
        let check = |token: Reservation| {
            hub.execution_write(move |w| {
                w.revalidate(&token, chrono::Utc::now().timestamp_millis())
            })
        };
        let initial = guard(None, false).await?;
        check(initial.clone()).await?;
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let renewed = guard(Some(initial.clone()), false).await?;
        check(renewed.clone()).await?;
        assert!(check(initial.clone()).await.is_err());
        assert!(renewed.expires_at > initial.expires_at);
        assert_eq!(initial.fence, renewed.fence);
        hub.db
            .write(|c| {
                c.execute("UPDATE execution_bundles SET deadline=0", [])?;
                Ok(())
            })
            .await?;
        assert!(check(renewed.clone()).await.is_err());
        let copy = b.clone();
        let resource = renewed.resource.clone();
        assert!(
            hub.execution_write(move |w| w.reserve(&copy, &resource, 1, 100))
                .await
                .is_err()
        );
        assert!(guard(None, false).await.is_err());
        assert!(guard(Some(renewed.clone()), false).await.is_err());
        let next = guard(Some(renewed.clone()), true).await?;
        check(next.clone()).await?;
        assert!(next.fence > initial.fence);
        assert!(guard(Some(renewed.clone()), false).await.is_err());
        assert!(guard(Some(renewed.clone()), true).await.is_err());
        let copy = b.clone();
        hub.execution_write(move |w| {
            w.update(&copy, |s| {
                s.projection = json!({"state":"cancelled"});
                Ok(())
            })
        })
        .await?;
        assert!(hub.finish_resources(renewed).await.is_err());
        assert_eq!(
            hub.scoped_owner(b.run_id.clone()).await?,
            Some(next.clone())
        );
        hub.finish_resources(next).await?;
        assert_eq!(hub.scoped_owner(b.run_id).await?, None);
        Ok(())
    }
}
