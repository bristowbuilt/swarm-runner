use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use thiserror::Error;
use tokio::sync::watch;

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

#[derive(Debug, Default)]
struct BlockingSignal {
    outcome: Mutex<Option<CheckJobOutcome>>,
    cv: Condvar,
}

impl BlockingSignal {
    fn set_outcome(&self, outcome: CheckJobOutcome) {
        let mut guard = self.outcome.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.is_none() {
            *guard = Some(outcome);
        }
        self.cv.notify_all();
    }
}

/// Wait handle for a check job supporting both async (`tokio::sync::watch`) and
/// blocking (`Condvar`) callers.
#[derive(Debug, Clone)]
pub struct CheckJobWaiter {
    rx: watch::Receiver<Option<CheckJobOutcome>>,
    blocking: Arc<BlockingSignal>,
}

impl CheckJobWaiter {
    /// Awaits completion up to `timeout` asynchronously. Returns `None` if still running.
    pub async fn wait_async(&mut self, timeout: Duration) -> Option<CheckJobOutcome> {
        if let Some(outcome) = self.rx.borrow().clone() {
            return Some(outcome);
        }
        let waited = tokio::time::timeout(timeout, self.rx.wait_for(Option::is_some))
            .await
            .map(|res| res.map(|outcome_ref| outcome_ref.clone()));
        match waited {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(_closed)) => {
                if let Some(outcome) = self.rx.borrow().clone() {
                    return Some(outcome);
                }
                let existing = self
                    .blocking
                    .outcome
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                Some(existing.unwrap_or_else(|| {
                    Err(CheckJobError::Other(
                        "background run_check job terminated unexpectedly".to_owned(),
                    ))
                }))
            }
            Err(_elapsed) => None,
        }
    }

    /// Blocks the current thread on a `Condvar` until the job completes or terminates.
    pub fn wait_blocking(&self) -> CheckJobOutcome {
        let mut guard = self
            .blocking
            .outcome
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(outcome) = guard.as_ref() {
                return outcome.clone();
            }
            guard = self
                .blocking
                .cv
                .wait(guard)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Blocks the current thread on a `Condvar` up to `timeout`. Returns `None` if still running.
    #[must_use]
    pub fn wait_blocking_timeout(&self, timeout: Duration) -> Option<CheckJobOutcome> {
        let deadline = Instant::now() + timeout;
        let mut guard = self
            .blocking
            .outcome
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(outcome) = guard.as_ref() {
                return Some(outcome.clone());
            }
            let remaining = deadline.checked_duration_since(Instant::now())?;
            if remaining.is_zero() {
                return None;
            }
            let (next_guard, wait_res) = self
                .blocking
                .cv
                .wait_timeout(guard, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            guard = next_guard;
            if let Some(outcome) = guard.as_ref() {
                return Some(outcome.clone());
            }
            if wait_res.timed_out() {
                return None;
            }
        }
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
    inner: Arc<Mutex<CheckJobRegistryInner>>,
    job_id: String,
    join_key: Option<String>,
    tx: Option<watch::Sender<Option<CheckJobOutcome>>>,
    blocking: Arc<BlockingSignal>,
    completed: bool,
}

impl CheckJobGuard {
    /// Returns the unique identifier of the owned check job.
    #[must_use]
    pub fn job_id(&self) -> &str {
        &self.job_id
    }

    /// Removes the job from `in_flight` (if still active) and returns all distinct joined
    /// actors (`!= origin_actor`) so callers can record proof attribution before waking waiters.
    pub fn finish_in_flight(&mut self) -> Vec<MemberName> {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(key) = self.join_key.as_deref()
            && guard.in_flight.get(key).map(String::as_str) == Some(self.job_id.as_str())
        {
            guard.in_flight.remove(key);
        }
        let Some(entry) = guard.jobs.get(&self.job_id) else {
            return Vec::new();
        };
        entry
            .participants
            .iter()
            .filter(|member| *member != &entry.origin_actor)
            .cloned()
            .collect()
    }

    /// Finalizes the job: ensures `in_flight` is cleared, marks completion and enforces
    /// completed-job retention eviction, and then wakes all async and blocking waiters.
    pub fn complete(mut self, outcome: CheckJobOutcome) {
        self.finalize(outcome);
    }

    fn finalize(&mut self, outcome: CheckJobOutcome) {
        if self.completed {
            return;
        }
        self.completed = true;
        {
            let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(key) = self.join_key.as_deref()
                && guard.in_flight.get(key).map(String::as_str) == Some(self.job_id.as_str())
            {
                guard.in_flight.remove(key);
            }
            if let Some(entry) = guard.jobs.get_mut(&self.job_id)
                && !entry.completed
            {
                entry.completed = true;
                guard.completed_order.push_back(self.job_id.clone());
            }
            while guard.completed_order.len() > MAX_RETAINED_COMPLETED_JOBS {
                let Some(evict_id) = guard.completed_order.pop_front() else {
                    break;
                };
                if evict_id != self.job_id {
                    guard.jobs.remove(&evict_id);
                }
            }
        }
        // Wake blocking and async waiters only AFTER registry cleanup and completion state
        // are visible to any thread/task that wakes immediately.
        self.blocking.set_outcome(outcome.clone());
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Some(outcome));
        }
    }
}

impl Drop for CheckJobGuard {
    fn drop(&mut self) {
        if !self.completed {
            let msg = format!(
                "background run_check job '{}' terminated unexpectedly before completing",
                self.job_id
            );
            self.finalize(Err(CheckJobError::Other(msg)));
        }
    }
}

#[derive(Debug)]
struct CheckJobEntry {
    effective_member: MemberName,
    origin_actor: MemberName,
    participants: BTreeSet<MemberName>,
    started_at: Instant,
    completed: bool,
    waiter: CheckJobWaiter,
}

#[derive(Debug, Default)]
struct CheckJobRegistryInner {
    next_id: u64,
    jobs: HashMap<String, CheckJobEntry>,
    in_flight: HashMap<String, String>,
    completed_order: VecDeque<String>,
}

/// Broker-owned registry of in-flight and recently completed check jobs supporting
/// both async (`tokio::sync::watch`) and blocking (`Condvar`) waiters.
#[derive(Debug, Default)]
pub struct CheckJobRegistry {
    inner: Arc<Mutex<CheckJobRegistryInner>>,
}

impl CheckJobRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock_inner(&self) -> Result<MutexGuard<'_, CheckJobRegistryInner>, String> {
        self.inner
            .lock()
            .map_err(|err| format!("check job registry lock poisoned: {err}"))
    }

    pub fn lookup_job(&self, job_id: &str, actor: &MemberName) -> Result<CheckJobLookup, String> {
        let guard = self.lock_inner()?;
        let entry = guard.jobs.get(job_id).ok_or_else(|| {
            format!("unknown check job_id '{job_id}'; start a new run_check without job_id")
        })?;
        Ok(CheckJobLookup {
            effective_member: entry.effective_member.clone(),
            is_participant: entry.participants.contains(actor),
            started_at: entry.started_at,
            waiter: entry.waiter.clone(),
        })
    }

    pub fn join_or_start(
        &self,
        actor: &MemberName,
        effective_member: MemberName,
        join_key: Option<&str>,
    ) -> Result<CheckJobClaim, String> {
        let mut guard = self.lock_inner()?;
        if let Some(key) = join_key
            && let Some(existing_id) = guard.in_flight.get(key).cloned()
            && let Some(entry) = guard.jobs.get_mut(&existing_id)
        {
            entry.participants.insert(actor.clone());
            return Ok(CheckJobClaim::Joined {
                job_id: existing_id,
                started_at: entry.started_at,
                waiter: entry.waiter.clone(),
            });
        }

        guard.next_id += 1;
        let job_id = format!("check-{}", guard.next_id);
        let (tx, rx) = watch::channel(None);
        let blocking = Arc::new(BlockingSignal::default());
        let waiter = CheckJobWaiter {
            rx,
            blocking: Arc::clone(&blocking),
        };
        let started_at = Instant::now();
        let mut participants = BTreeSet::new();
        participants.insert(actor.clone());

        guard.jobs.insert(
            job_id.clone(),
            CheckJobEntry {
                effective_member,
                origin_actor: actor.clone(),
                participants,
                started_at,
                completed: false,
                waiter: waiter.clone(),
            },
        );
        if let Some(key) = join_key {
            guard.in_flight.insert(key.to_owned(), job_id.clone());
        }
        let job_guard = CheckJobGuard {
            inner: Arc::clone(&self.inner),
            job_id: job_id.clone(),
            join_key: join_key.map(ToOwned::to_owned),
            tx: Some(tx),
            blocking,
            completed: false,
        };
        Ok(CheckJobClaim::Started {
            job_id,
            started_at,
            waiter,
            guard: job_guard,
        })
    }

    #[must_use]
    pub fn in_flight_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .in_flight
            .len()
    }

    #[must_use]
    pub fn completed_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .completed_order
            .len()
    }

    #[must_use]
    pub fn retained_job_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .jobs
            .len()
    }
}
