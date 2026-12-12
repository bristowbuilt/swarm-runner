use std::time::{Duration, Instant};

use thiserror::Error;

use crate::adapters::jigs::CheckSuiteReport;
use crate::core::types::MemberName;

/// Maximum number of completed check jobs retained in memory for `job_id` lookup.
pub const MAX_RETAINED_COMPLETED_JOBS: usize = 128;

/// Cloneable error outcome for a shared check job, preserving `CoreError::InvalidConfig`
/// classification without double-prefixing `"invalid configuration: "`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CheckJobError {
    #[error("invalid configuration: {0}")]
    InvalidConfig(String),
    #[error("{0}")]
    Other(String),
}

/// Shared outcome produced by an in-flight check job and observed by all async and blocking waiters.
pub type CheckJobOutcome = Result<CheckSuiteReport, CheckJobError>;

/// Wait handle for a check job supporting both async (`tokio::sync::watch`) and
/// blocking (`Condvar`) callers.
#[derive(Debug, Clone)]
pub struct CheckJobWaiter {
    _private: (),
}

impl CheckJobWaiter {
    /// Awaits completion up to `timeout` asynchronously. Returns `None` if still running.
    pub async fn wait_async(&mut self, timeout: Duration) -> Option<CheckJobOutcome> {
        let _ = timeout;
        todo!("implement async watch waiter")
    }

    /// Blocks the current thread on a `Condvar` until the job completes or terminates.
    pub fn wait_blocking(&self) -> CheckJobOutcome {
        todo!("implement blocking Condvar waiter")
    }

    /// Blocks the current thread on a `Condvar` up to `timeout`. Returns `None` if still running.
    pub fn wait_blocking_timeout(&self, timeout: Duration) -> Option<CheckJobOutcome> {
        let _ = timeout;
        todo!("implement bounded blocking Condvar waiter")
    }
}

/// Result of looking up an existing `job_id` in [`CheckJobRegistry`].
#[derive(Debug)]
pub struct CheckJobLookup {
    pub effective_member: MemberName,
    pub is_participant: bool,
    pub started_at: Instant,
    pub waiter: CheckJobWaiter,
}

/// Result of [`CheckJobRegistry::join_or_start`].
#[derive(Debug)]
pub enum CheckJobClaim {
    Joined {
        job_id: String,
        started_at: Instant,
        waiter: CheckJobWaiter,
    },
    Started {
        job_id: String,
        started_at: Instant,
        waiter: CheckJobWaiter,
        guard: CheckJobGuard,
    },
}

/// Panic- and drop-safe RAII guard owning an in-flight check job.
///
/// Dropping the guard without calling [`Self::complete`] clears the job's `in_flight` key,
/// marks the job completed (enforcing [`MAX_RETAINED_COMPLETED_JOBS`] eviction), and then
/// wakes all async (`watch`) and blocking (`Condvar`) waiters with a termination error.
#[derive(Debug)]
pub struct CheckJobGuard {
    _private: (),
}

impl CheckJobGuard {
    /// Returns the unique identifier of the owned check job.
    pub fn job_id(&self) -> &str {
        todo!("return check job id")
    }

    /// Removes the job from `in_flight` (if still active) and returns all distinct joined
    /// actors (`!= origin_actor`) so callers can record proof attribution before waking waiters.
    pub fn finish_in_flight(&mut self) -> Vec<MemberName> {
        todo!("clear in_flight and return joined actors")
    }

    /// Finalizes the job: ensures `in_flight` is cleared, marks completion and enforces
    /// completed-job retention eviction, and then wakes all async and blocking waiters.
    pub fn complete(self, outcome: CheckJobOutcome) {
        let _ = outcome;
        todo!("finalize check job and wake waiters")
    }
}

impl Drop for CheckJobGuard {
    fn drop(&mut self) {
        // Outline: implementation clears in_flight, marks completed, evicts >128 completed jobs,
        // and wakes all async/blocking waiters before returning.
    }
}

/// Broker-owned registry of in-flight and recently completed check jobs supporting
/// both async (`tokio::sync::watch`) and blocking (`Condvar`) waiters.
#[derive(Debug, Default)]
pub struct CheckJobRegistry {
    _private: (),
}

impl CheckJobRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn lookup_job(&self, job_id: &str, actor: &MemberName) -> Result<CheckJobLookup, String> {
        let _ = (job_id, actor);
        todo!("lookup check job by id")
    }

    pub fn join_or_start(
        &self,
        actor: &MemberName,
        effective_member: MemberName,
        join_key: Option<&str>,
    ) -> Result<CheckJobClaim, String> {
        let _ = (actor, effective_member, join_key);
        todo!("join in-flight check job or start a new one")
    }

    pub fn in_flight_count(&self) -> usize {
        todo!("count active in-flight join keys")
    }

    pub fn completed_count(&self) -> usize {
        todo!("count retained completed check jobs")
    }

    pub fn retained_job_count(&self) -> usize {
        todo!("count total retained check jobs")
    }
}
