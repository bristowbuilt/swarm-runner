//! `swarm-runner stop`: requests graceful Hub shutdown via the local loopback HTTP endpoint
//! (`GET /health` -> `POST /api/system/shutdown` -> wait for shutdown).

use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{ConnectInfo, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde::Serialize;
use serde_json::json;

use crate::adapters::hub_web::{PeerIpOverride, check_loopback_host_and_origin};
use crate::adapters::win_job::{format_graceful_stop_url, format_hub_health_url};
use crate::core::remote_auth::is_loopback_ip;

const HEALTH_TIMEOUT: Duration = Duration::from_millis(800);
const SHUTDOWN_POST_TIMEOUT: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Command-line arguments for `swarm-runner stop`.
#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub struct StopArgs {
    /// Local Hub UI port to inspect and stop (default: 7742).
    #[arg(long, default_value_t = 7742)]
    pub port: u16,
    /// Maximum seconds to wait for the Hub to exit cleanly before timing out (default: 10).
    #[arg(long, default_value_t = 10)]
    pub timeout_secs: u64,
    /// Emit structured JSON output to stdout.
    #[arg(long)]
    pub json: bool,
}

/// High-level outcome of executing `swarm-runner stop`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StopOutcome {
    /// No `swarm-runner-hub` instance was listening on the requested loopback port.
    NotRunning,
    /// A running Hub stopped cleanly after `POST /api/system/shutdown`.
    StoppedGracefully,
    /// The Hub did not exit within the configured timeout.
    TimedOut,
}

/// Structured report returned by [`stop_hub`] and rendered by [`cmd_stop`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StopReport {
    pub outcome: StopOutcome,
    pub port: u16,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HealthStatus {
    SwarmHub,
    UnrelatedService,
    Unreachable,
}

/// Builds the loopback-only `POST /api/system/shutdown` router merged by `swarm-runner ui`
/// (`src/cli/mod.rs`), feeding `trigger` into the server's graceful-shutdown future.
///
/// Security invariant (`INV-WJ5`): because this router is merged alongside `build_hub_router`,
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

/// Executes the HTTP-only Hub stop workflow against `args` and returns a structured [`StopReport`].
///
/// 1. Checks `GET http://127.0.0.1:<port>/health` to confirm a `swarm-runner-hub` is listening
///    (never sending shutdown requests to unrelated services).
/// 2. Sends `POST http://127.0.0.1:<port>/api/system/shutdown`. Returns a clear error on HTTP 404
///    (`"this Hub has no stop endpoint"`).
/// 3. Polls `GET /health` until the Hub stops listening or `timeout_secs` elapses.
pub async fn stop_hub(args: &StopArgs) -> Result<StopReport, String> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .map_err(|err| format!("failed to build HTTP client: {err}"))?;

    match probe_health(&client, args.port).await {
        HealthStatus::Unreachable => {
            return Ok(StopReport {
                outcome: StopOutcome::NotRunning,
                port: args.port,
                message: format!("No swarm-runner Hub is running on port {}.", args.port),
            });
        }
        HealthStatus::UnrelatedService => {
            return Ok(StopReport {
                outcome: StopOutcome::NotRunning,
                port: args.port,
                message: format!(
                    "No swarm-runner Hub is running on port {} (another service is listening on that port).",
                    args.port
                ),
            });
        }
        HealthStatus::SwarmHub => {}
    }

    let shutdown_url = format_graceful_stop_url(args.port);
    let resp = client
        .post(&shutdown_url)
        .timeout(SHUTDOWN_POST_TIMEOUT)
        .send()
        .await
        .map_err(|err| {
            format!(
                "failed to send shutdown request to port {}: {err}",
                args.port
            )
        })?;

    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(format!(
            "cannot stop Hub on port {}: this Hub has no stop endpoint",
            args.port
        ));
    }
    if !resp.status().is_success() {
        return Err(format!(
            "Hub on port {} rejected shutdown request with HTTP {}",
            args.port,
            resp.status()
        ));
    }

    let timeout = Duration::from_secs(args.timeout_secs);
    if wait_until_unreachable(&client, args.port, timeout).await {
        return Ok(StopReport {
            outcome: StopOutcome::StoppedGracefully,
            port: args.port,
            message: format!("Stopped swarm-runner Hub on port {} gracefully.", args.port),
        });
    }

    Ok(StopReport {
        outcome: StopOutcome::TimedOut,
        port: args.port,
        message: format!(
            "Timed out waiting for swarm-runner Hub on port {} to stop after {}s.",
            args.port, args.timeout_secs
        ),
    })
}

/// Entry point for `swarm-runner stop`.
///
/// Returns `ExitCode::SUCCESS` for `NotRunning` and `StoppedGracefully`; returns
/// `ExitCode::from(1)` for `TimedOut` or errors (including 404 when the Hub has no stop endpoint).
/// When `--json` is set, emits structured JSON exclusively to `stdout`.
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
                StopOutcome::NotRunning | StopOutcome::StoppedGracefully => ExitCode::SUCCESS,
                StopOutcome::TimedOut => ExitCode::from(1),
            }
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::from(1)
        }
    }
}
