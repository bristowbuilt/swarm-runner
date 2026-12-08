//! `swarm-runner stop`: requests graceful Hub shutdown via the local Hub shutdown endpoint
//! or `<hub_home>/hub.pid`, waits cleanly for exit, and reports clear status when no Hub is
//! running.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use serde::Serialize;

/// Command-line arguments for `swarm-runner stop`.
#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub struct StopArgs {
    /// Local Hub UI port to inspect and stop (default: 7742).
    #[arg(long, default_value_t = 7742)]
    pub port: u16,
    /// Optional hub home directory override (defaults to `~/.swarm-runner`).
    #[arg(long)]
    pub hub_home: Option<PathBuf>,
    /// Maximum seconds to wait for the Hub to exit cleanly before timing out (default: 10).
    #[arg(long, default_value_t = 10)]
    pub timeout_secs: u64,
    /// Force-terminate the Hub process if graceful shutdown does not complete.
    #[arg(long)]
    pub force: bool,
    /// Emit structured JSON output to stdout.
    #[arg(long)]
    pub json: bool,
}

/// High-level outcome of executing `swarm-runner stop`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StopOutcome {
    /// No Hub was listening and no live PID was found.
    NotRunning,
    /// A stale or malformed `hub.pid` file was found and cleaned up; no live Hub was running.
    CleanedStalePid,
    /// A running Hub stopped cleanly after a graceful shutdown request.
    StoppedGracefully,
    /// A running Hub was force-terminated (via `--force` or after graceful timeout).
    StoppedForced,
    /// The Hub did not exit within the configured timeout.
    TimedOut,
}

/// Structured report returned by [`stop_hub`] and rendered by [`cmd_stop`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StopReport {
    pub outcome: StopOutcome,
    pub port: u16,
    pub hub_home: PathBuf,
    pub pid: Option<u32>,
    pub message: String,
}

/// Builds the loopback-only `POST /api/system/shutdown` router merged by `swarm-runner ui`
/// (`src/cli/mod.rs`) and the desktop embedded Hub (`desktop/src/lib.rs`), feeding `trigger` into
/// the server's graceful-shutdown future.
///
/// Security invariant (`INV-WJ6`): because this router is merged alongside `build_hub_router`,
/// it enforces its own fail-closed loopback peer check (`PeerIpOverride` or `ConnectInfo<SocketAddr>`
/// with `crate::core::remote_auth::is_loopback_ip`) AND the same loopback `Host`/`Origin` rule as
/// `hub_web::check_loopback_host_and_origin`:
/// - Missing peer metadata, any non-loopback peer (LAN, Tailscale, public IP), any non-loopback
///   `Host` (DNS rebinding), or any non-loopback/`null` `Origin` (browser CSRF) MUST return
///   `403 Forbidden` without firing `trigger`.
/// - A loopback peer (`127.0.0.1` / `::1`) with absent or loopback `Host`/`Origin` headers fires
///   `trigger` and returns `2xx` JSON.
pub fn hub_shutdown_router(_trigger: Arc<tokio::sync::Notify>) -> axum::Router {
    todo!("implement hub_shutdown_router")
}

/// Executes the Hub stop workflow against `args` and returns a structured [`StopReport`].
///
/// 1. Checks `http://127.0.0.1:<port>/health` to confirm whether a `swarm-runner-hub` is live
///    (refusing to send shutdown requests to unrelated services).
/// 2. If a Hub is live, sends a graceful shutdown request (`POST /api/system/shutdown`, falling
///    back to signaling the validated PID from `<hub_home>/hub.pid`) and waits cleanly until the
///    Hub exits or `timeout_secs` elapses.
/// 3. If no Hub is listening, inspects `<hub_home>/hub.pid`: cleans up stale/malformed PID files
///    (`CleanedStalePid`), signals a live PID if present, or reports `NotRunning` with a clear
///    human-readable message.
pub async fn stop_hub(_args: &StopArgs) -> Result<StopReport, String> {
    todo!("implement stop_hub")
}

/// Entry point for `swarm-runner stop`.
///
/// Returns `ExitCode::SUCCESS` for `NotRunning`, `CleanedStalePid`, `StoppedGracefully`, and
/// `StoppedForced`; returns `ExitCode::from(1)` for `TimedOut` or errors. When `--json` is set,
/// emits structured JSON exclusively to `stdout`.
pub async fn cmd_stop(_args: &StopArgs) -> ExitCode {
    todo!("implement cmd_stop")
}
