//! Sandboxed agent drivers for `swarm-runner` v2: Claude CLI and Codex CLI (one process per
//! turn), Pi RPC and ACP (warm processes on a generic [`pool::StdioRpcPool`]), a host-wide
//! [`TurnLimiter`], provider discovery, failure recovery decisions, and a deterministic
//! [`MockDriverExecutor`].
//!
//! Every agent process runs through `swarm_sandbox::build_sandboxed_command` under the turn's
//! `SandboxPolicy`, as a `ManagedChild` whose process tree dies with it.

#![forbid(unsafe_code)]

pub mod accumulator;
pub mod acp;
pub mod acp_wire;
pub mod activity;
pub mod claude_cli;
pub mod codex_cli;
pub mod concurrency;
pub mod error;
pub mod executor;
pub mod mcp;
pub mod mock;
pub mod pi_rpc;
pub mod pi_wire;
pub mod pool;
pub mod providers;
pub mod recovery;
pub mod stream;

use std::time::Duration;

use swarm_core::ids::{MemberName, RunId};
use swarm_core::ports::{TurnOutcome, TurnRequest};
use tokio::sync::watch;

pub use activity::Activity;
pub use concurrency::{TurnLimiter, TurnPermit};
pub use error::DriverError;
pub use executor::LiveDriverExecutor;
pub use mock::MockDriverExecutor;
pub use pool::{PoolKey, StdioRpcPool, WireProtocol, WorkerIo};
pub use stream::TurnAccumulator;

/// A boxed, sendable future.
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// Executes one agent turn. Object safe, so engines can hold `Arc<dyn DriverExecutor>`.
///
/// A turn that hits `timeout`, writes nothing for `request.inactivity_timeout`, or sees
/// `cancel` turn `true` ends with `TurnStatus::TimedOut` / `Stalled` / `Cancelled`; one whose
/// agent crashes or breaks its protocol mid-turn ends `Failed`. Each keeps the session id, text
/// and usage seen so far. `Err` is reserved for turns that could not start.
pub trait DriverExecutor: Send + Sync {
    fn execute_turn<'a>(
        &'a self,
        request: &'a TurnRequest,
        timeout: Duration,
        cancel: watch::Receiver<bool>,
    ) -> BoxFuture<'a, Result<TurnOutcome, DriverError>>;

    /// Records external activity (such as a Hub MCP call) for the running turn of
    /// `(run_id, member)` so its inactivity watchdog resets.
    fn touch_activity(&self, _run_id: &RunId, _member: &MemberName) {}

    /// Closes whatever the executor keeps warm for `run_id` (called when a run loop exits).
    fn release_run<'a>(&'a self, _run_id: &'a RunId) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    /// Closes whatever the executor keeps warm for `(run_id, member)` (called before a worktree
    /// reset).
    fn release_member<'a>(
        &'a self,
        _run_id: &'a RunId,
        _member: &'a MemberName,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    /// Closes everything the executor keeps warm (called on engine shutdown).
    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}
