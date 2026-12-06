//! Decides how `swarm-runner ui` exits when its port cannot be bound.
//!
//! The `launchd` job restarts the hub only after a non-zero exit (`KeepAlive.SuccessfulExit =
//! false`). When the port is already served by a healthy swarm-runner hub there is nothing to
//! recover, so the process exits `0` and `launchd` leaves it alone instead of respawning it every
//! two seconds. Any other bind failure is a genuine error and exits non-zero so `launchd` retries.

use std::net::SocketAddr;
use std::process::ExitCode;
use std::time::Duration;

/// Service name reported by the Hub's `/health` endpoint (`hub_system::health_handler`).
const HUB_SERVICE_NAME: &str = "swarm-runner-hub";

/// Handles a failed listener bind for the Hub UI and returns the process exit code.
pub(super) async fn exit_after_bind_failure(addr: SocketAddr, err: &std::io::Error) -> ExitCode {
    if err.kind() == std::io::ErrorKind::AddrInUse && healthy_hub_serves(addr).await {
        println!(
            "swarm-runner hub is already running on {addr}; this instance is exiting cleanly."
        );
        return ExitCode::SUCCESS;
    }
    eprintln!("error: failed to bind {addr}: {err}");
    ExitCode::from(1)
}

/// Returns `true` when `addr` answers `/health` as a swarm-runner Hub.
pub(super) async fn healthy_hub_serves(addr: SocketAddr) -> bool {
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
    else {
        return false;
    };
    let url = format!("{}/health", super::format_local_base_url(addr));
    let Ok(resp) = client.get(url).send().await else {
        return false;
    };
    if !resp.status().is_success() {
        return false;
    }
    resp.json::<serde_json::Value>()
        .await
        .is_ok_and(|body| body["service"] == HUB_SERVICE_NAME)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests assert invariants directly")]
mod tests {
    use super::*;
    use axum::{Json, Router, routing::get};

    async fn serve(app: Router) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    }

    fn addr_in_use() -> std::io::Error {
        std::io::Error::from(std::io::ErrorKind::AddrInUse)
    }

    #[tokio::test]
    async fn port_held_by_healthy_hub_exits_cleanly() {
        let app = Router::new().route(
            "/health",
            get(|| async {
                Json(serde_json::json!({"status": "ok", "service": HUB_SERVICE_NAME}))
            }),
        );
        let addr = serve(app).await;
        assert_eq!(
            exit_after_bind_failure(addr, &addr_in_use()).await,
            ExitCode::SUCCESS
        );
    }

    #[tokio::test]
    async fn ui_exits_before_opening_hub_when_healthy_hub_holds_port() {
        let app = Router::new().route(
            "/health",
            get(|| async { Json(serde_json::json!({"service": HUB_SERVICE_NAME})) }),
        );
        let addr = serve(app).await;
        let tmp = tempfile::TempDir::new().unwrap();
        let hub_home = tmp.path().join("hub-home");

        let code =
            super::super::cmd_ui(addr.port(), None, Some(hub_home.clone()), None, false).await;

        assert_eq!(code, ExitCode::SUCCESS);
        // Opening the hub would have reconciled (interrupted) the live hub's running runs.
        assert!(!hub_home.exists(), "hub home must not be opened");
    }

    #[tokio::test]
    async fn port_held_by_something_else_takes_crash_path() {
        // Another service answers /health, but it is not a swarm-runner hub.
        let app = Router::new().route(
            "/health",
            get(|| async { Json(serde_json::json!({"status": "ok", "service": "other"})) }),
        );
        let other = serve(app).await;
        assert_eq!(
            exit_after_bind_failure(other, &addr_in_use()).await,
            ExitCode::from(1)
        );

        // A raw TCP holder with no HTTP at all.
        let raw = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let raw_addr = raw.local_addr().unwrap();
        assert_eq!(
            exit_after_bind_failure(raw_addr, &addr_in_use()).await,
            ExitCode::from(1)
        );
    }

    #[tokio::test]
    async fn non_addr_in_use_failure_takes_crash_path_even_if_hub_is_healthy() {
        let app = Router::new().route(
            "/health",
            get(|| async { Json(serde_json::json!({"service": HUB_SERVICE_NAME})) }),
        );
        let addr = serve(app).await;
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert_eq!(
            exit_after_bind_failure(addr, &denied).await,
            ExitCode::from(1)
        );
    }
}
