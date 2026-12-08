//! `swarm-runner stop`: requests graceful Hub shutdown via the local Hub shutdown endpoint
//! or `<hub_home>/hub.pid`, waits cleanly for exit, and reports clear status when no Hub is
//! running.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{ConnectInfo, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde::Serialize;
use serde_json::json;

use crate::adapters::hub::default_hub_home;
use crate::adapters::hub_web::{PeerIpOverride, check_loopback_host_and_origin};
use crate::adapters::win_job::{
    StalePidDisposition, cleanup_stale_pid_file, format_graceful_stop_url, format_hub_health_url,
    format_pid_stop_command, hub_pid_path, is_swarm_runner_pid, read_hub_pid, remove_hub_pid,
};
use crate::core::remote_auth::is_loopback_ip;

const HEALTH_TIMEOUT: Duration = Duration::from_millis(800);
const SHUTDOWN_POST_TIMEOUT: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(50);
const FORCE_WAIT_TIMEOUT: Duration = Duration::from_secs(3);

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HealthStatus {
    SwarmHub,
    UnrelatedService,
    Unreachable,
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
pub fn hub_shutdown_router(trigger: Arc<tokio::sync::Notify>) -> Router {
    Router::new()
        .route("/api/system/shutdown", post(post_system_shutdown))
        .with_state(trigger)
}

async fn post_system_shutdown(
    State(trigger): State<Arc<tokio::sync::Notify>>,
    req: Request,
) -> Response {
    let peer_ip = req
        .extensions()
        .get::<PeerIpOverride>()
        .map(|ovr| ovr.0.to_string())
        .or_else(|| {
            req.extensions()
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ci| ci.0.ip().to_string())
        });

    let Some(peer_ip) = peer_ip else {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "loopback peer required" })),
        )
            .into_response();
    };
    if !is_loopback_ip(&peer_ip) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "loopback peer required" })),
        )
            .into_response();
    }
    if let Some(rejection) = check_loopback_host_and_origin(req.headers()) {
        return rejection;
    }

    trigger.notify_one();
    (
        StatusCode::ACCEPTED,
        Json(json!({ "status": "shutting_down" })),
    )
        .into_response()
}

async fn probe_health(client: &reqwest::Client, port: u16) -> HealthStatus {
    let url = format_hub_health_url(port);
    let Ok(resp) = client.get(&url).timeout(HEALTH_TIMEOUT).send().await else {
        return HealthStatus::Unreachable;
    };
    if !resp.status().is_success() {
        return HealthStatus::UnrelatedService;
    }
    let Ok(body) = resp.json::<serde_json::Value>().await else {
        return HealthStatus::UnrelatedService;
    };
    if body.get("service").and_then(serde_json::Value::as_str) == Some("swarm-runner-hub") {
        HealthStatus::SwarmHub
    } else {
        HealthStatus::UnrelatedService
    }
}

async fn wait_until_unreachable(client: &reqwest::Client, port: u16, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if probe_health(client, port).await == HealthStatus::Unreachable {
            return true;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return false;
        }
        let step = POLL_INTERVAL.min(deadline.saturating_duration_since(now));
        tokio::time::sleep(step).await;
    }
}

async fn wait_until_pid_exits(pid: u32, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if !is_swarm_runner_pid(pid) {
            return true;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return false;
        }
        let step = POLL_INTERVAL.min(deadline.saturating_duration_since(now));
        tokio::time::sleep(step).await;
    }
}

async fn run_pid_stop_command(pid: u32, force: bool) -> Result<(), String> {
    if !is_swarm_runner_pid(pid) {
        return Ok(());
    }
    let (program, args) =
        format_pid_stop_command(pid, force, cfg!(windows)).map_err(|err| err.to_string())?;
    let status = tokio::process::Command::new(&program)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .map_err(|err| format!("failed to run `{program}` for PID {pid}: {err}"))?;
    if !status.success() && is_swarm_runner_pid(pid) {
        return Err(format!(
            "`{program}` exited with status {status} while stopping PID {pid}"
        ));
    }
    Ok(())
}

async fn stop_via_pid(
    hub_home: &Path,
    port: u16,
    pid: u32,
    timeout: Duration,
    force: bool,
) -> Result<StopReport, String> {
    let mut forced = false;
    if let Err(err) = run_pid_stop_command(pid, false).await {
        if !force {
            return Err(err);
        }
        run_pid_stop_command(pid, true).await?;
        forced = true;
    }

    if wait_until_pid_exits(pid, timeout).await {
        let _ = remove_hub_pid(hub_home, Some(pid));
        let outcome = if forced {
            StopOutcome::StoppedForced
        } else {
            StopOutcome::StoppedGracefully
        };
        let verb = if forced { "Force-stopped" } else { "Stopped" };
        return Ok(StopReport {
            outcome,
            port,
            hub_home: hub_home.to_path_buf(),
            pid: Some(pid),
            message: format!("{verb} swarm-runner Hub (PID {pid})."),
        });
    }

    if force && !forced {
        run_pid_stop_command(pid, true).await?;
        if wait_until_pid_exits(pid, FORCE_WAIT_TIMEOUT).await {
            let _ = remove_hub_pid(hub_home, Some(pid));
            return Ok(StopReport {
                outcome: StopOutcome::StoppedForced,
                port,
                hub_home: hub_home.to_path_buf(),
                pid: Some(pid),
                message: format!("Force-stopped swarm-runner Hub (PID {pid}) after timeout."),
            });
        }
    }

    Ok(StopReport {
        outcome: StopOutcome::TimedOut,
        port,
        hub_home: hub_home.to_path_buf(),
        pid: Some(pid),
        message: format!(
            "Timed out waiting for swarm-runner Hub (PID {pid}) to exit after {}s.",
            timeout.as_secs()
        ),
    })
}

async fn stop_live_hub(
    client: &reqwest::Client,
    args: &StopArgs,
    hub_home: &Path,
) -> Result<StopReport, String> {
    let pid = read_hub_pid(hub_home).ok().flatten();
    let timeout = Duration::from_secs(args.timeout_secs);
    let shutdown_url = format_graceful_stop_url(args.port);

    let post_accepted = client
        .post(&shutdown_url)
        .timeout(SHUTDOWN_POST_TIMEOUT)
        .send()
        .await
        .is_ok_and(|resp| resp.status().is_success());

    if post_accepted && wait_until_unreachable(client, args.port, timeout).await {
        if let Some(p) = pid
            && !is_swarm_runner_pid(p)
        {
            let _ = remove_hub_pid(hub_home, Some(p));
        }
        return Ok(StopReport {
            outcome: StopOutcome::StoppedGracefully,
            port: args.port,
            hub_home: hub_home.to_path_buf(),
            pid,
            message: format!("Stopped swarm-runner Hub on port {} gracefully.", args.port),
        });
    }

    if !post_accepted
        && let Some(p) = pid
        && is_swarm_runner_pid(p)
    {
        return stop_via_pid(hub_home, args.port, p, timeout, args.force).await;
    }

    if args.force
        && let Some(p) = pid
        && is_swarm_runner_pid(p)
    {
        run_pid_stop_command(p, true).await?;
        if wait_until_pid_exits(p, FORCE_WAIT_TIMEOUT).await {
            let _ = remove_hub_pid(hub_home, Some(p));
            return Ok(StopReport {
                outcome: StopOutcome::StoppedForced,
                port: args.port,
                hub_home: hub_home.to_path_buf(),
                pid: Some(p),
                message: format!(
                    "Force-stopped swarm-runner Hub on port {} (PID {p}) after graceful shutdown timed out.",
                    args.port
                ),
            });
        }
    }

    Ok(StopReport {
        outcome: StopOutcome::TimedOut,
        port: args.port,
        hub_home: hub_home.to_path_buf(),
        pid,
        message: format!(
            "Timed out waiting for swarm-runner Hub on port {} to stop after {}s.",
            args.port, args.timeout_secs
        ),
    })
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
pub async fn stop_hub(args: &StopArgs) -> Result<StopReport, String> {
    let hub_home = args.hub_home.clone().unwrap_or_else(default_hub_home);
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .map_err(|err| format!("failed to build HTTP client: {err}"))?;

    let health = probe_health(&client, args.port).await;
    if health == HealthStatus::SwarmHub {
        return stop_live_hub(&client, args, &hub_home).await;
    }

    let disposition = cleanup_stale_pid_file(&hub_home, is_swarm_runner_pid).map_err(|err| {
        format!(
            "failed to inspect {}: {err}",
            hub_pid_path(&hub_home).display()
        )
    })?;

    match disposition {
        StalePidDisposition::Absent => {
            let message = if health == HealthStatus::UnrelatedService {
                format!(
                    "No swarm-runner Hub is running on port {} (another service is listening on that port).",
                    args.port
                )
            } else {
                format!(
                    "No swarm-runner Hub is running on port {} (no PID file at {}).",
                    args.port,
                    hub_pid_path(&hub_home).display()
                )
            };
            Ok(StopReport {
                outcome: StopOutcome::NotRunning,
                port: args.port,
                hub_home,
                pid: None,
                message,
            })
        }
        StalePidDisposition::RemovedStale(stale_pid) => Ok(StopReport {
            outcome: StopOutcome::CleanedStalePid,
            port: args.port,
            hub_home,
            pid: Some(stale_pid),
            message: format!(
                "No swarm-runner Hub is running; removed stale hub.pid (PID {stale_pid})."
            ),
        }),
        StalePidDisposition::RemovedMalformed(reason) => Ok(StopReport {
            outcome: StopOutcome::CleanedStalePid,
            port: args.port,
            hub_home,
            pid: None,
            message: format!(
                "No swarm-runner Hub is running; removed malformed hub.pid ({reason})."
            ),
        }),
        StalePidDisposition::Alive(pid) => {
            stop_via_pid(
                &hub_home,
                args.port,
                pid,
                Duration::from_secs(args.timeout_secs),
                args.force,
            )
            .await
        }
    }
}

/// Entry point for `swarm-runner stop`.
///
/// Returns `ExitCode::SUCCESS` for `NotRunning`, `CleanedStalePid`, `StoppedGracefully`, and
/// `StoppedForced`; returns `ExitCode::from(1)` for `TimedOut` or errors. When `--json` is set,
/// emits structured JSON exclusively to `stdout`.
pub async fn cmd_stop(args: &StopArgs) -> ExitCode {
    match stop_hub(args).await {
        Ok(report) => {
            if args.json {
                match serde_json::to_string_pretty(&report) {
                    Ok(rendered) => println!("{rendered}"),
                    Err(err) => {
                        eprintln!("error: failed to serialize stop report: {err}");
                        return ExitCode::from(1);
                    }
                }
            } else {
                println!("{}", report.message);
            }
            match report.outcome {
                StopOutcome::NotRunning
                | StopOutcome::CleanedStalePid
                | StopOutcome::StoppedGracefully
                | StopOutcome::StoppedForced => ExitCode::SUCCESS,
                StopOutcome::TimedOut => ExitCode::from(1),
            }
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::win_job::write_hub_pid;

    struct ChildGuard(std::process::Child);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[tokio::test]
    async fn stop_treats_reused_unrelated_pid_as_stale_without_signalling()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        drop(listener);

        let (prog, args): (&str, &[&str]) = if cfg!(windows) {
            ("ping", &["-n", "60", "127.0.0.1"])
        } else {
            ("sleep", &["60"])
        };
        let child = std::process::Command::new(prog)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let mut guard = ChildGuard(child);
        let decoy_pid = guard.0.id();

        write_hub_pid(tmp.path(), decoy_pid)?;

        let report = stop_hub(&StopArgs {
            port,
            hub_home: Some(tmp.path().to_path_buf()),
            timeout_secs: 2,
            force: true,
            json: false,
        })
        .await
        .map_err(std::io::Error::other)?;

        assert_eq!(report.outcome, StopOutcome::CleanedStalePid);
        assert_eq!(report.pid, Some(decoy_pid));
        assert!(
            !hub_pid_path(tmp.path()).exists(),
            "stale hub.pid pointing to an unrelated process must be removed"
        );
        assert!(
            guard.0.try_wait()?.is_none(),
            "unrelated decoy process (PID {decoy_pid}) must NOT be signalled or terminated"
        );
        Ok(())
    }
}
