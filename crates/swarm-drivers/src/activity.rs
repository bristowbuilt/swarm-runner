//! Turn inactivity tracking shared by one-shot CLIs, warm RPC pools, and the Hub MCP server.
//!
//! One [`Activity`] per running turn records the last time the agent produced output or made an
//! MCP call, plus how many tool calls are currently in flight. While at least one tool call is
//! running, [`Activity::silent_for`] waits without tripping (the turn's hard timeout still bounds
//! it; no second timer is added).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use swarm_core::ids::{MemberName, RunId};
use tokio::sync::watch;
use tokio::time::Instant;

#[derive(Debug, Clone, Copy)]
struct ActivityState {
    last: Instant,
    in_flight_tools: usize,
}

/// Live activity state of one running turn.
#[derive(Debug, Clone)]
pub struct Activity {
    tx: Arc<watch::Sender<ActivityState>>,
}

impl Default for Activity {
    fn default() -> Self {
        Self::new()
    }
}

impl Activity {
    pub fn new() -> Self {
        let (tx, _rx) = watch::channel(ActivityState {
            last: Instant::now(),
            in_flight_tools: 0,
        });
        Self { tx: Arc::new(tx) }
    }

    /// Marks the turn active right now (stdout line, stderr line, or Hub MCP call).
    pub fn touch(&self) {
        self.tx.send_modify(|st| {
            st.last = Instant::now();
        });
    }

    /// Updates the in-flight tool count and marks the turn active right now.
    pub fn set_tools_in_flight(&self, count: usize) {
        self.tx.send_modify(|st| {
            st.last = Instant::now();
            st.in_flight_tools = count;
        });
    }

    /// Starts a fresh turn on a reused worker: clears any stale tool count and touches `last`.
    pub fn reset_turn(&self) {
        self.set_tools_in_flight(0);
    }

    /// Resolves once no tool call is in flight and nothing has touched activity for `limit`.
    /// Never resolves when `limit` is `None`.
    pub async fn silent_for(&self, limit: Option<Duration>) {
        let Some(limit) = limit else {
            return std::future::pending().await;
        };
        let mut rx = self.tx.subscribe();
        loop {
            let st = *rx.borrow_and_update();
            if st.in_flight_tools > 0 {
                if rx.changed().await.is_err() {
                    return std::future::pending().await;
                }
                continue;
            }
            let due = st.last + limit;
            if Instant::now() >= due {
                return;
            }
            tokio::select! {
                () = tokio::time::sleep_until(due) => {}
                res = rx.changed() => {
                    if res.is_err() {
                        return std::future::pending().await;
                    }
                }
            }
        }
    }
}

type TurnKey = (RunId, MemberName);

/// Registry mapping running `(run_id, member)` turns to their [`Activity`] so external
/// signals (Hub MCP calls) can reset the inactivity watchdog.
#[derive(Debug, Clone, Default)]
pub(crate) struct ActiveTurns {
    inner: Arc<Mutex<HashMap<TurnKey, (u64, Activity)>>>,
    next_gen: Arc<AtomicU64>,
}

impl ActiveTurns {
    /// Registers `activity` for `(run_id, member)` until the returned guard is dropped.
    pub(crate) fn register(
        &self,
        run_id: RunId,
        member: MemberName,
        activity: Activity,
    ) -> ActiveTurnGuard {
        let generation = self.next_gen.fetch_add(1, Ordering::Relaxed);
        let key = (run_id, member);
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.clone(), (generation, activity));
        ActiveTurnGuard {
            inner: Arc::clone(&self.inner),
            key,
            generation,
        }
    }

    /// Touches the running turn of `(run_id, member)`, if one is active.
    pub(crate) fn touch(&self, run_id: &RunId, member: &MemberName) {
        let activity = self
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&(run_id.clone(), member.clone()))
            .map(|(_, a)| a.clone());
        if let Some(activity) = activity {
            activity.touch();
        }
    }
}

/// Removes a turn's entry from [`ActiveTurns`] on drop.
#[derive(Debug)]
pub(crate) struct ActiveTurnGuard {
    inner: Arc<Mutex<HashMap<TurnKey, (u64, Activity)>>>,
    key: TurnKey,
    generation: u64,
}

impl Drop for ActiveTurnGuard {
    fn drop(&mut self) {
        let mut map = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if map
            .get(&self.key)
            .is_some_and(|(g, _)| *g == self.generation)
        {
            map.remove(&self.key);
        }
    }
}
