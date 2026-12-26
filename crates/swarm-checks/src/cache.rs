//! Host-wide build-job limiting and the tree-OID keyed, singleflight check cache.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, PoisonError};

use swarm_core::gates::ProofKind;
use swarm_core::ids::TreeOid;
use swarm_core::ports::{CheckOutcome, CheckStatus};
use tokio::sync::{OnceCell, OwnedSemaphorePermit, Semaphore};

use crate::error::CheckError;

/// `(available CPUs / 4).clamp(1, 4)`: each Cargo/nextest build job is itself parallel, so
/// quartering the cores keeps concurrent checks from oversubscribing RAM and CPU (e.g. `2` on
/// 8 cores, `3` on 12 cores, `4` on 16+ cores).
pub fn default_max_build_jobs() -> usize {
    let cpus = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    (cpus / 4).clamp(1, 4)
}

/// Caps concurrent build/test jobs host-wide (`budget.max_concurrent_build_jobs`).
#[derive(Debug, Clone)]
pub struct BuildJobLimiter {
    semaphore: Arc<Semaphore>,
    max: usize,
}

impl BuildJobLimiter {
    /// A limiter admitting `max` concurrent jobs; `max` must be `>= 1`.
    pub fn new(max: usize) -> Result<Self, CheckError> {
        if max == 0 {
            return Err(CheckError::InvalidInput(
                "max_concurrent_build_jobs must be >= 1".to_owned(),
            ));
        }
        Ok(Self {
            semaphore: Arc::new(Semaphore::new(max)),
            max,
        })
    }

    /// Waits for a job slot; the slot frees when the permit drops.
    pub async fn acquire(&self) -> Result<OwnedSemaphorePermit, CheckError> {
        Arc::clone(&self.semaphore)
            .acquire_owned()
            .await
            .map_err(|e| CheckError::InvalidInput(format!("build job limiter closed: {e}")))
    }

    pub fn max_permits(&self) -> usize {
        self.max
    }

    pub fn available_permits(&self) -> usize {
        self.semaphore.available_permits()
    }

    /// Pure per-job thread cap: divides `cpus` across `max_build_jobs`, clamped to `1..=4`.
    pub fn per_job_parallelism_for(cpus: usize, max_build_jobs: usize) -> usize {
        (cpus.max(1) / max_build_jobs.max(1)).clamp(1, 4)
    }

    /// Per-job thread cap computed from this host's available parallelism and `self.max`.
    pub fn per_job_parallelism(&self) -> usize {
        let cpus = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        Self::per_job_parallelism_for(cpus, self.max)
    }

    /// Populates `CARGO_BUILD_JOBS`, `NEXTEST_TEST_THREADS`, and `RUST_TEST_THREADS` unless
    /// already explicitly set in `env`.
    pub fn apply_parallelism_env(&self, env: &mut BTreeMap<String, String>) {
        let threads = self.per_job_parallelism().to_string();
        for key in [
            "CARGO_BUILD_JOBS",
            "NEXTEST_TEST_THREADS",
            "RUST_TEST_THREADS",
        ] {
            env.entry(key.to_owned()).or_insert_with(|| threads.clone());
        }
    }
}

/// Identity of a cacheable check result.
///
/// `code_tree_oid` comes from `swarm_git::tree::compute_code_tree_oid`, which ignores
/// `.swarm/formal/**` and `.swarm/bench/**`, so committing proof artifacts keeps hits.
/// `extra_key` separates otherwise-identical runs (jig selection, `--base`, test command).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CheckCacheKey {
    pub code_tree_oid: TreeOid,
    pub kind: ProofKind,
    pub extra_key: String,
}

/// In-memory check cache with singleflight: concurrent callers for one key run the check once
/// and all receive its outcome. Only a `Passed` outcome without an `artifact_commit` stays
/// cached; any other outcome (a `Failed` run may be flaky, an artifact commit is tied to the
/// commit it was made on) is handed to the waiting callers, then forgotten, and so is a cell
/// whose run errored or was cancelled.
#[derive(Debug, Default)]
pub struct CheckCache {
    require_commit: bool,
    // ponytail: unbounded; add LRU eviction if a long-lived hub accumulates too many trees.
    cells: Mutex<HashMap<CheckCacheKey, Arc<OnceCell<CheckOutcome>>>>,
}

impl CheckCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Per-run evidence mode. A verification outcome may only be reused on
    /// the commit that actually ran it, including formal-only commits.
    pub fn per_commit() -> Self {
        Self {
            require_commit: true,
            ..Self::default()
        }
    }

    pub(crate) const fn requires_commit(&self) -> bool {
        self.require_commit
    }

    /// The completed outcome cached for `key`, if any.
    pub fn get(&self, key: &CheckCacheKey) -> Option<CheckOutcome> {
        self.lock().get(key).and_then(|cell| cell.get().cloned())
    }

    /// Number of keys with a completed or in-flight run.
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Drops cached outcomes for `(code_tree_oid, kind)` so an explicit re-run executes fresh
    /// through the same `CheckRunner` and check definition.
    pub fn invalidate(&self, code_tree_oid: &TreeOid, kind: &ProofKind) {
        self.lock()
            .retain(|k, _| !(&k.code_tree_oid == code_tree_oid && &k.kind == kind));
    }

    /// Returns the cached outcome for `key`, or runs `run` (once across concurrent callers).
    /// If `run` errors or is cancelled, the next waiter runs it instead.
    pub async fn get_or_run<F, Fut>(
        &self,
        key: CheckCacheKey,
        run: F,
    ) -> Result<CheckOutcome, CheckError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<CheckOutcome, CheckError>>,
    {
        let cell = Arc::clone(self.lock().entry(key.clone()).or_default());
        let result = cell.get_or_try_init(run).await.cloned();
        let keep = result
            .as_ref()
            .is_ok_and(|o| o.status == CheckStatus::Passed && o.artifact_commit.is_none());
        if !keep {
            let mut cells = self.lock();
            if cells.get(&key).is_some_and(|c| Arc::ptr_eq(c, &cell)) {
                cells.remove(&key);
            }
        }
        result
    }

    fn lock(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<CheckCacheKey, Arc<OnceCell<CheckOutcome>>>> {
        self.cells.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
