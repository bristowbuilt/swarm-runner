//! Integration & packaging contract suite for Ticket T3:
//! Signed macOS `.dmg` packager dry run and cached fail-open `GET /api/update-check`.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::too_many_lines,
    reason = "Integration test assertions fail explicitly with clear diagnostic messages"
)]

use std::fs;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::Mutex;

use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::SwarmHub;
use swarm_runner::adapters::hub_web::build_hub_router_with_updater;
use swarm_runner::adapters::update::UpdateChecker;
use swarm_runner::core::update::{UpdateCheckResult, UpdateStatus};

#[derive(Debug, Default)]
struct NoopExecutor;

impl TurnExecutor for NoopExecutor {
    fn execute_turn(&self, _req: TurnRequest) -> BoxTurnFuture<'_> {
        Box::pin(async move {
            Ok(TurnOutcome {
                session_id: None,
                final_text: String::new(),
                quota_exhausted: false,
            })
        })
    }
}

struct MockReleaseState {
    hits: AtomicUsize,
    status: Mutex<StatusCode>,
    payload: Mutex<Value>,
    delay: Mutex<Duration>,
}

impl MockReleaseState {
    fn new(status: StatusCode, payload: Value) -> Self {
        Self {
            hits: AtomicUsize::new(0),
            status: Mutex::new(status),
            payload: Mutex::new(payload),
            delay: Mutex::new(Duration::ZERO),
        }
    }

    fn hit_count(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    async fn set_response(&self, status: StatusCode, payload: Value) {
        *self.status.lock().await = status;
        *self.payload.lock().await = payload;
    }

    async fn set_delay(&self, delay: Duration) {
        *self.delay.lock().await = delay;
    }
}

async fn mock_latest_release(State(state): State<Arc<MockReleaseState>>) -> impl IntoResponse {
    state.hits.fetch_add(1, Ordering::SeqCst);
    let delay = *state.delay.lock().await;
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    let status = *state.status.lock().await;
    let payload = state.payload.lock().await.clone();
    (status, Json(payload))
}

struct MockReleaseServer {
    state: Arc<MockReleaseState>,
    url: String,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for MockReleaseServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl MockReleaseServer {
    async fn start(status: StatusCode, payload: Value) -> Self {
        let state = Arc::new(MockReleaseState::new(status, payload));
        let app = Router::new()
            .route("/releases/latest", get(mock_latest_release))
            .with_state(Arc::clone(&state));
        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("bind mock release server");
        let addr = listener.local_addr().expect("mock local_addr");
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            state,
            url: format!("http://{addr}/releases/latest"),
            handle,
        }
    }
}

struct HubTestServer {
    _tmp: TempDir,
    base_url: String,
    client: reqwest::Client,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for HubTestServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl HubTestServer {
    async fn start(updater: Arc<UpdateChecker>) -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let hub = Arc::new(
            SwarmHub::open(tmp.path().join("hub-home"), Arc::new(NoopExecutor)).expect("open hub"),
        );
        let app = build_hub_router_with_updater(hub, updater);
        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("bind hub server");
        let addr = listener.local_addr().expect("hub local_addr");
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            _tmp: tmp,
            base_url: format!("http://{addr}"),
            client: reqwest::Client::new(),
            handle,
        }
    }

    async fn get_update_check(&self, query: &str) -> (StatusCode, UpdateCheckResult) {
        let url = format!("{}/api/update-check{query}", self.base_url);
        let resp = self.client.get(url).send().await.expect("GET update-check");
        let status = resp.status();
        let body: UpdateCheckResult = resp.json().await.expect("decode UpdateCheckResult");
        (status, body)
    }
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

// =========================================================================
// HTTP Contract: GET /api/update-check (UpdateAvailable, UpToDate, TTL, Refresh, Fail-Open)
// =========================================================================

#[tokio::test]
async fn hub_update_check_detects_newer_release_caches_until_refresh_and_handles_up_to_date() {
    let mock = MockReleaseServer::start(
        StatusCode::OK,
        json!({
            "tag_name": "v0.2.0",
            "html_url": "https://github.com/bristowbuilt/swarm-runner/releases/tag/v0.2.0",
            "draft": false
        }),
    )
    .await;

    let updater = Arc::new(UpdateChecker::with_config(
        "0.1.0",
        &mock.url,
        Duration::from_secs(6 * 60 * 60),
        Duration::from_secs(3),
    ));
    let hub = HubTestServer::start(updater).await;

    // 1. First request hits upstream mock and reports UpdateAvailable.
    let (status1, body1) = hub.get_update_check("").await;
    assert_eq!(status1, StatusCode::OK);
    assert_eq!(body1.status, UpdateStatus::UpdateAvailable);
    assert!(body1.update_available);
    assert_eq!(body1.current_version, "0.1.0");
    assert_eq!(body1.latest_version.as_deref(), Some("v0.2.0"));
    assert_eq!(
        body1.release_url.as_deref(),
        Some("https://github.com/bristowbuilt/swarm-runner/releases/tag/v0.2.0")
    );
    assert_eq!(mock.state.hit_count(), 1);

    // 2. Second request within TTL is served from cache (mock hit count stays 1).
    let (status2, body2) = hub.get_update_check("").await;
    assert_eq!(status2, StatusCode::OK);
    assert_eq!(body2, body1);
    assert_eq!(
        mock.state.hit_count(),
        1,
        "cached /api/update-check must not re-hit upstream within TTL"
    );

    // 3. Upstream updates to v0.1.0; `?refresh=1` bypasses TTL cache and reports UpToDate.
    mock.state
        .set_response(
            StatusCode::OK,
            json!({
                "tag_name": "v0.1.0",
                "html_url": "https://github.com/bristowbuilt/swarm-runner/releases/tag/v0.1.0",
                "draft": false
            }),
        )
        .await;

    let (status3, body3) = hub.get_update_check("?refresh=1").await;
    assert_eq!(status3, StatusCode::OK);
    assert_eq!(body3.status, UpdateStatus::UpToDate);
    assert!(!body3.update_available);
    assert_eq!(body3.current_version, "0.1.0");
    assert_eq!(body3.latest_version.as_deref(), Some("v0.1.0"));
    assert_eq!(mock.state.hit_count(), 2);

    // 4. Subsequent unforced request reflects refreshed cache without hitting upstream again.
    let (status4, body4) = hub.get_update_check("").await;
    assert_eq!(status4, StatusCode::OK);
    assert_eq!(body4, body3);
    assert_eq!(mock.state.hit_count(), 2);
}

#[tokio::test]
async fn hub_update_check_fails_open_when_offline_rate_limited_timed_out_or_draft() {
    // Case A: Unreachable local port (offline / connection refused).
    let unused_listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .expect("bind ephemeral port");
    let closed_addr = unused_listener.local_addr().expect("closed local_addr");
    drop(unused_listener);

    let offline_updater = Arc::new(UpdateChecker::with_config(
        "0.1.0",
        format!("http://{closed_addr}/releases/latest"),
        Duration::from_secs(60),
        Duration::from_secs(1),
    ));
    let offline_hub = HubTestServer::start(offline_updater).await;
    let (status, body) = offline_hub.get_update_check("").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "offline update-check must never 500"
    );
    assert_eq!(body.status, UpdateStatus::Offline);
    assert!(!body.update_available);
    assert_eq!(body.current_version, "0.1.0");
    assert_eq!(body.latest_version, None);
    assert_eq!(body.release_url, None);

    // Case B: Rate-limited (403 Forbidden), Draft release, and HTTP timeout all fail open.
    let mock = MockReleaseServer::start(
        StatusCode::FORBIDDEN,
        json!({ "message": "API rate limit exceeded" }),
    )
    .await;
    let updater = Arc::new(UpdateChecker::with_config(
        "0.1.0",
        &mock.url,
        Duration::from_secs(60),
        Duration::from_millis(150),
    ));
    let hub = HubTestServer::start(updater).await;

    let (st_rate, res_rate) = hub.get_update_check("").await;
    assert_eq!(st_rate, StatusCode::OK);
    assert_eq!(res_rate.status, UpdateStatus::Offline);
    assert!(!res_rate.update_available);

    // Draft release must also fail open rather than advertise an unpublished draft.
    mock.state
        .set_response(
            StatusCode::OK,
            json!({
                "tag_name": "v9.9.9",
                "html_url": "https://github.com/bristowbuilt/swarm-runner/releases/tag/v9.9.9",
                "draft": true
            }),
        )
        .await;
    let (st_draft, res_draft) = hub.get_update_check("?refresh=1").await;
    assert_eq!(st_draft, StatusCode::OK);
    assert_eq!(res_draft.status, UpdateStatus::Offline);
    assert!(!res_draft.update_available);

    // Slow upstream exceeding client timeout must fail open cleanly with 200 OK.
    mock.state
        .set_response(
            StatusCode::OK,
            json!({
                "tag_name": "v9.9.9",
                "html_url": "https://github.com/bristowbuilt/swarm-runner/releases/tag/v9.9.9",
                "draft": false
            }),
        )
        .await;
    mock.state.set_delay(Duration::from_millis(400)).await;
    let (st_timeout, res_timeout) = hub.get_update_check("?refresh=1").await;
    assert_eq!(st_timeout, StatusCode::OK);
    assert_eq!(res_timeout.status, UpdateStatus::Offline);
    assert!(!res_timeout.update_available);

    // Case C: Shorter offline TTL allows automatic recovery once connectivity returns
    // without waiting the full 6-hour online cache TTL or needing `?refresh=1`.
    let recovery_mock = MockReleaseServer::start(
        StatusCode::SERVICE_UNAVAILABLE,
        json!({ "message": "temporary outage" }),
    )
    .await;
    let recovery_updater = Arc::new(UpdateChecker::with_ttls(
        "0.1.0",
        &recovery_mock.url,
        Duration::from_secs(6 * 60 * 60),
        Duration::from_millis(50),
        Duration::from_secs(1),
    ));
    let recovery_hub = HubTestServer::start(recovery_updater).await;

    let (st_down, res_down) = recovery_hub.get_update_check("").await;
    assert_eq!(st_down, StatusCode::OK);
    assert_eq!(res_down.status, UpdateStatus::Offline);
    assert_eq!(recovery_mock.state.hit_count(), 1);

    recovery_mock
        .state
        .set_response(
            StatusCode::OK,
            json!({
                "tag_name": "v0.3.0",
                "html_url": "https://github.com/bristowbuilt/swarm-runner/releases/tag/v0.3.0",
                "draft": false
            }),
        )
        .await;
    tokio::time::sleep(Duration::from_millis(80)).await;

    let (st_recovered, res_recovered) = recovery_hub.get_update_check("").await;
    assert_eq!(st_recovered, StatusCode::OK);
    assert_eq!(res_recovered.status, UpdateStatus::UpdateAvailable);
    assert!(res_recovered.update_available);
    assert_eq!(res_recovered.latest_version.as_deref(), Some("v0.3.0"));
    assert_eq!(recovery_mock.state.hit_count(), 2);
}

// =========================================================================
// Packaging, Workflow, Homebrew Cask, Docs & UI Contract Verification
// =========================================================================

#[test]
fn macos_release_script_is_executable_posix_valid_and_supports_dry_run() {
    let root = repo_root();
    let script = root.join("scripts/release-macos.sh");
    assert!(script.is_file(), "scripts/release-macos.sh must exist");

    let mode = fs::metadata(&script)
        .expect("stat release-macos.sh")
        .permissions()
        .mode();
    assert_ne!(
        mode & 0o111,
        0,
        "scripts/release-macos.sh must be executable (chmod 755)"
    );

    let syntax = Command::new("sh")
        .arg("-n")
        .arg(&script)
        .output()
        .expect("run sh -n");
    assert!(
        syntax.status.success(),
        "sh -n scripts/release-macos.sh failed: {}",
        String::from_utf8_lossy(&syntax.stderr)
    );

    let dry_run = Command::new("sh")
        .arg(&script)
        .args(["--dry-run", "--arch", "arm64", "--version", "v0.2.0"])
        .output()
        .expect("run release-macos.sh --dry-run");
    assert!(
        dry_run.status.success(),
        "release-macos.sh --dry-run failed: {}",
        String::from_utf8_lossy(&dry_run.stderr)
    );
    let stdout = String::from_utf8_lossy(&dry_run.stdout);
    assert!(
        stdout.contains("Swarm-Runner-0.2.0-arm64.dmg"),
        "dry-run output must include versioned DMG name; got:\n{stdout}"
    );
    assert!(
        stdout.contains("SHA256SUMS.txt"),
        "dry-run output must include SHA256SUMS.txt; got:\n{stdout}"
    );
    assert!(
        stdout.contains("/Applications"),
        "dry-run output must mention /Applications symlink in DMG; got:\n{stdout}"
    );
}
