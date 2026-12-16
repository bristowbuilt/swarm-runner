//! The production executor routing turns to the four sandboxed drivers.

use std::sync::Arc;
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
        outcome.usage.duration_ms =
            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(outcome)
    }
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

    /// Closes the warm Pi/ACP workers of one run.
    fn release_run<'a>(&'a self, run_id: &'a RunId) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.pi.release_run(run_id).await;
            self.acp.release_run(run_id).await;
        })
    }

    /// Closes every warm worker.
    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.pi.shutdown().await;
            self.acp.shutdown().await;
        })
    }
}
