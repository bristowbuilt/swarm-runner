use super::{Binding, ExecutionWriter, StoreError, conflict};
use rusqlite::{OptionalExtension, params};
use swarm_core::ids::RunId;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reservation {
    pub resource: String,
    pub run_id: RunId,
    pub fence: u64,
    pub expires_at: i64,
}

impl ExecutionWriter<'_> {
    /// Times are UTC milliseconds. Expired owners cannot release a successor.
    pub fn reserve(
        &self,
        binding: &Binding,
        resource: &str,
        now: i64,
        expires_at: i64,
    ) -> Result<Reservation, StoreError> {
        self.reader().checked(binding)?;
        if expires_at <= now {
            return Err(conflict("invalid lease interval"));
        }
        let sql = "INSERT INTO execution_reservations(resource,run_id,fence,expires_at)
                   VALUES(?1,?2,1,?3)
                   ON CONFLICT(resource) DO UPDATE SET run_id=excluded.run_id,
                       fence=fence+1,expires_at=excluded.expires_at
                   WHERE run_id IS NULL OR expires_at<=?4 RETURNING fence";
        let fence = self
            .conn()
            .query_row(
                sql,
                params![resource, binding.run_id.as_str(), expires_at, now],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| conflict("resource busy"))?;
        Ok(Reservation {
            resource: resource.into(),
            run_id: binding.run_id.clone(),
            fence,
            expires_at,
        })
    }
    pub fn revalidate(&self, lease: &Reservation, now: i64) -> Result<(), StoreError> {
        let sql = "SELECT EXISTS(SELECT 1 FROM execution_reservations
                   WHERE resource=?1 AND run_id=?2 AND fence=?3 AND expires_at=?4 AND expires_at>?5)";
        let valid: bool = self.conn().query_row(
            sql,
            params![
                lease.resource,
                lease.run_id.as_str(),
                lease.fence,
                lease.expires_at,
                now
            ],
            |r| r.get(0),
        )?;
        if valid {
            Ok(())
        } else {
            Err(conflict("stale reservation"))
        }
    }
    pub fn release(&self, lease: &Reservation) -> Result<(), StoreError> {
        let sql = "UPDATE execution_reservations SET run_id=NULL
                   WHERE resource=?1 AND run_id=?2 AND fence=?3";
        let changed = self.conn().execute(
            sql,
            params![lease.resource, lease.run_id.as_str(), lease.fence],
        )?;
        if changed != 1 {
            return Err(conflict("stale reservation"));
        }
        Ok(())
    }
}
