//! The production executor routing turns to the four sandboxed drivers.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use swarm_core::ids::RunId;
use swarm_core::ports::{DriverKind, TurnOutcome, TurnRequest, TurnStatus};
use tokio::sync::watch;

use crate::acp::AcpProtocol;
use crate::concurrency::TurnLimiter;
use crate::error::DriverError;
use crate::pi_rpc::PiProtocol;
use crate::pool::StdioRpcPool;
use crate::stream::{TurnAccumulator, cancelled};
use crate::{BoxFuture, DriverExecutor, claude_cli, codex_cli};

/// Routes turns to Claude CLI, Codex CLI, Pi RPC and ACP under a shared [`TurnLimiter`], with
/// warm Pi/ACP pools sized to the limiter's global limit.
#[derive(Debug)]
pub struct LiveDriverExecutor {
    limiter: TurnLimiter,
    pi: Arc<StdioRpcPool<PiProtocol>>,
    acp: Arc<StdioRpcPool<AcpProtocol>>,
    /// High-water cumulative session cost already charged per `(run_id, session_id)` for
    /// `claude_cli` (`claude -p --resume` reports running session `total_cost_usd`).
    claude_cost_seen: Mutex<HashMap<(RunId, String), f64>>,
}

impl Default for LiveDriverExecutor {
    fn default() -> Self {
        Self::new(TurnLimiter::default())
    }
}

impl LiveDriverExecutor {
    pub fn new(limiter: TurnLimiter) -> Self {
        let warm = limiter.max_turns();
        Self {
            limiter,
            pi: Arc::new(StdioRpcPool::new(PiProtocol, warm)),
            acp: Arc::new(StdioRpcPool::new(AcpProtocol, warm)),
            claude_cost_seen: Mutex::new(HashMap::new()),
        }
    }

    pub const fn limiter(&self) -> &TurnLimiter {
        &self.limiter
    }

    pub fn pi_pool(&self) -> Arc<StdioRpcPool<PiProtocol>> {
        Arc::clone(&self.pi)
    }

    pub fn acp_pool(&self) -> Arc<StdioRpcPool<AcpProtocol>> {
        Arc::clone(&self.acp)
    }

    async fn run(
        &self,
        request: &TurnRequest,
        timeout: Duration,
        mut cancel: watch::Receiver<bool>,
    ) -> Result<TurnOutcome, DriverError> {
        // Waiting for a slot does not count against the turn timeout, but cancellation ends it.
        let permit = tokio::select! {
            permit = self.limiter.acquire(&request.provider) => permit?,
            () = cancelled(&mut cancel) => {
                return Ok(TurnAccumulator::resuming(request.session_id.as_deref())
                    .into_outcome(TurnStatus::Cancelled));
            }
        };
        let started = Instant::now();
        let mut outcome = match request.driver {
            DriverKind::ClaudeCli => claude_cli::run_turn(request, timeout, cancel).await,
            DriverKind::CodexCli => codex_cli::run_turn(request, timeout, cancel).await,
            DriverKind::PiRpc => self.pi.run_turn(request, timeout, cancel).await,
            DriverKind::Acp => self.acp.run_turn(request, timeout, cancel).await,
        }?;
        drop(permit);
        if request.driver == DriverKind::ClaudeCli {
            self.dedup_claude_cost(request, &mut outcome);
        }
        outcome.usage.duration_ms =
            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(outcome)
    }

    fn dedup_claude_cost(&self, request: &TurnRequest, outcome: &mut TurnOutcome) {
        let Some(total) = outcome.usage.cost_usd.filter(|c| c.is_finite()) else {
            return;
        };
        let sid = outcome
            .session_id
            .as_deref()
            .or(request.session_id.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let prior = request.prior_session_cost_micros.map_or(0.0, micros_to_usd);
        let mut seen = self
            .claude_cost_seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let map_val = sid
            .and_then(|s| seen.get(&(request.run_id.clone(), s.to_owned())).copied())
            .unwrap_or(0.0);
        let resumed_same = sid.is_some()
            && sid
                == request
                    .session_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
        let prev = if resumed_same {
            map_val.max(prior)
        } else {
            map_val
        };
        outcome.usage.cost_usd = Some((total - prev).max(0.0));
        if let Some(sid) = sid {
            seen.insert((request.run_id.clone(), sid.to_owned()), prev.max(total));
        }
    }
}

fn micros_to_usd(micros: u64) -> f64 {
    let hi = u32::try_from(micros >> 32).unwrap_or(u32::MAX);
    let lo = u32::try_from(micros & 0xffff_ffff).unwrap_or(0);
    (f64::from(hi) * 4_294_967_296.0 + f64::from(lo)) / 1_000_000.0
}

impl DriverExecutor for LiveDriverExecutor {
    fn execute_turn<'a>(
        &'a self,
        request: &'a TurnRequest,
        timeout: Duration,
        cancel: watch::Receiver<bool>,
    ) -> BoxFuture<'a, Result<TurnOutcome, DriverError>> {
        Box::pin(self.run(request, timeout, cancel))
    }

    /// Closes the warm Pi/ACP workers and forgets session cost state of one run.
    fn release_run<'a>(&'a self, run_id: &'a RunId) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.claude_cost_seen
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .retain(|(r, _), _| r != run_id);
            self.pi.release_run(run_id).await;
            self.acp.release_run(run_id).await;
        })
    }

    /// Closes every warm worker.
    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.claude_cost_seen
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
            self.pi.shutdown().await;
            self.acp.shutdown().await;
        })
    }
}
