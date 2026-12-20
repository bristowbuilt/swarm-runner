//! The production executor routing turns to the four sandboxed drivers.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use swarm_core::ids::{MemberName, RunId};
use swarm_core::ports::{DriverKind, TurnOutcome, TurnRequest, TurnStatus};
use swarm_core::types::UsageMetrics;
use tokio::sync::watch;

use crate::acp::AcpProtocol;
use crate::activity::ActiveTurns;
use crate::concurrency::TurnLimiter;
use crate::error::DriverError;
use crate::pi_rpc::PiProtocol;
use crate::pool::StdioRpcPool;
use crate::stream::{TurnAccumulator, cancelled, ensure_login_shell_path_warm};
use crate::{BoxFuture, DriverExecutor, claude_cli, codex_cli};

/// Extra time past a turn's own deadline (after it acquires a concurrency slot) before the
/// executor's backstop asks the driver to stop, and again before dropping a driver that ignores it.
const DEFAULT_WATCHDOG_GRACE: Duration = Duration::from_secs(30);

/// Routes turns to Claude CLI, Codex CLI, Pi RPC and ACP under a shared [`TurnLimiter`], with
/// warm Pi/ACP pools sized to the limiter's global limit.
#[derive(Debug)]
pub struct LiveDriverExecutor {
    limiter: TurnLimiter,
    pi: Arc<StdioRpcPool<PiProtocol>>,
    acp: Arc<StdioRpcPool<AcpProtocol>>,
    active: ActiveTurns,
    watchdog_grace: Duration,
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
        let active = ActiveTurns::default();
        Self {
            limiter,
            pi: Arc::new(StdioRpcPool::new(PiProtocol, warm).with_active_turns(active.clone())),
            acp: Arc::new(StdioRpcPool::new(AcpProtocol, warm).with_active_turns(active.clone())),
            active,
            watchdog_grace: DEFAULT_WATCHDOG_GRACE,
            claude_cost_seen: Mutex::new(HashMap::new()),
        }
    }

    /// Overrides the post-deadline backstop grace period (default: 30s).
    #[must_use]
    pub const fn with_watchdog_grace(mut self, grace: Duration) -> Self {
        self.watchdog_grace = grace;
        self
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
        ensure_login_shell_path_warm().await;
        let started = Instant::now();
        // The backstop timer starts ONLY after the concurrency slot is acquired, so a queued
        // turn never times out while waiting for a slot.
        let (stop, stopped) = watch::channel(false);
        let mut ext_cancel = cancel;
        let call = async {
            match request.driver {
                DriverKind::ClaudeCli => {
                    claude_cli::run_turn_with_activity(request, timeout, stopped, &self.active)
                        .await
                }
                DriverKind::CodexCli => {
                    codex_cli::run_turn_with_activity(request, timeout, stopped, &self.active).await
                }
                DriverKind::PiRpc => self.pi.run_turn(request, timeout, stopped).await,
                DriverKind::Acp => self.acp.run_turn(request, timeout, stopped).await,
            }
        };
        tokio::pin!(call);
        tokio::select! {
            result = &mut call => {
                let mut outcome = result?;
                drop(permit);
                if request.driver == DriverKind::ClaudeCli {
                    self.dedup_claude_cost(request, &mut outcome);
                }
                outcome.usage.duration_ms =
                    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                return Ok(outcome);
            }
            () = cancelled(&mut ext_cancel) => {
                stop.send_replace(true);
                // External cancellation requested; keep polling `call` until driver settles.
                let mut outcome = call.await?;
                drop(permit);
                if request.driver == DriverKind::ClaudeCli {
                    self.dedup_claude_cost(request, &mut outcome);
                }
                outcome.usage.duration_ms =
                    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                return Ok(outcome);
            }
            () = tokio::time::sleep(timeout.saturating_add(self.watchdog_grace)) => {}
        }
        stop.send_replace(true);
        let mut outcome = match tokio::time::timeout(self.watchdog_grace, call).await {
            Ok(result) => {
                let mut outcome = result?;
                if outcome.status == TurnStatus::Cancelled && !*ext_cancel.borrow() {
                    outcome.status = TurnStatus::TimedOut;
                }
                outcome
            }
            Err(_ignored_stop) => TurnOutcome {
                session_id: request.session_id.clone(),
                final_text: String::new(),
                status: TurnStatus::TimedOut,
                usage: UsageMetrics::default(),
                error: None,
            },
        };
        drop(permit);
        if request.driver == DriverKind::ClaudeCli {
            self.dedup_claude_cost(request, &mut outcome);
        }
        outcome.usage.duration_ms =
            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(outcome)
    }

    fn dedup_claude_cost(&self, request: &TurnRequest, outcome: &mut TurnOutcome) {
        let Some(total) = outcome
            .usage
            .cost_usd
            .filter(|c| c.is_finite() && *c >= 0.0)
        else {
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
        let map_entry =
            sid.and_then(|s| seen.get(&(request.run_id.clone(), s.to_owned())).copied());
        let resumed_same = sid.is_some()
            && sid
                == request
                    .session_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
        let prev = match map_entry {
            Some(val) => val,
            None if resumed_same => prior,
            None => 0.0,
        };
        // If `total < prev`, Claude CLI restarted its session cost counter: charge `total`
        // and store `total` as the new baseline instead of undercharging $0.
        let charged = if total < prev { total } else { total - prev };
        outcome.usage.cost_usd = Some(charged);
        if let Some(sid) = sid {
            seen.insert((request.run_id.clone(), sid.to_owned()), total);
        }
    }
}

pub(crate) fn micros_to_usd(micros: u64) -> f64 {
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

    fn touch_activity(&self, run_id: &RunId, member: &MemberName) {
        self.active.touch(run_id, member);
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

    /// Closes the warm Pi/ACP workers of one member within a run.
    fn release_member<'a>(
        &'a self,
        run_id: &'a RunId,
        member: &'a MemberName,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.pi.release_member(run_id, member).await;
            self.acp.release_member(run_id, member).await;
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use swarm_core::ids::{MemberName, RunId};
    use swarm_core::ports::{DriverKind, TurnOutcome, TurnRequest, TurnStatus};
    use swarm_core::types::{RoleId, SandboxPolicy, UsageMetrics};

    use super::LiveDriverExecutor;

    fn req(session_id: Option<&str>, prior_micros: Option<u64>) -> Result<TurnRequest, String> {
        Ok(TurnRequest {
            run_id: RunId::parse("run-cost").map_err(|e| e.to_string())?,
            member: MemberName::parse("builder-1").map_err(|e| e.to_string())?,
            role: RoleId::Builder,
            lens: None,
            blinded: false,
            driver: DriverKind::ClaudeCli,
            provider: "anthropic".to_owned(),
            model: "sonnet".to_owned(),
            workspace_path: "/tmp".to_owned(),
            command: None,
            env: BTreeMap::new(),
            prompt: "hi".to_owned(),
            session_id: session_id.map(str::to_owned),
            prior_session_cost_micros: prior_micros,
            sandbox: SandboxPolicy::off("/tmp"),
            inactivity_timeout: None,
        })
    }

    fn outcome(sid: &str, cost: f64) -> TurnOutcome {
        TurnOutcome {
            session_id: Some(sid.to_owned()),
            final_text: "ok".to_owned(),
            status: TurnStatus::Completed,
            usage: UsageMetrics {
                cost_usd: Some(cost),
                ..UsageMetrics::default()
            },
            error: None,
        }
    }

    #[test]
    fn claude_cost_dedup_handles_counter_restart_and_prefers_in_memory_map() -> Result<(), String> {
        let exec = LiveDriverExecutor::default();
        let approx = |got: Option<f64>, want: f64| {
            assert!(
                got.is_some_and(|v| (v - want).abs() < 1e-9),
                "got {got:?}, want {want}"
            );
        };

        // Turn 1: initial session total $0.60.
        let mut o1 = outcome("sess-1", 0.60);
        exec.dedup_claude_cost(&req(None, None)?, &mut o1);
        approx(o1.usage.cost_usd, 0.60);

        // Turn 2: session counter restarts (`0.20 < 0.60`) -> charge $0.20 and store $0.20.
        let mut o2 = outcome("sess-1", 0.20);
        exec.dedup_claude_cost(&req(Some("sess-1"), Some(600_000))?, &mut o2);
        approx(o2.usage.cost_usd, 0.20);

        // Turn 3: RunStore accumulated $0.80 (`prior = 800_000`), while in-memory map holds
        // the restarted baseline $0.20. In-memory map wins -> `$0.35 - $0.20 = $0.15`.
        let mut o3 = outcome("sess-1", 0.35);
        exec.dedup_claude_cost(&req(Some("sess-1"), Some(800_000))?, &mut o3);
        approx(o3.usage.cost_usd, 0.15);
        Ok(())
    }
}
