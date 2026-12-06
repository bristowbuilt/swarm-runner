//! T5: the Hub page (and the single-file board page) can be served from an on-disk UI
//! directory via `SWARM_RUNNER_UI_DIR`, falling back to the embedded copy when it is unusable.
//!
//! The env var itself cannot be set in-process (`unsafe_code` is forbidden and tests run in
//! parallel), so most override tests mount the same `*_page_route` the hub mounts, passing the
//! directory explicitly. The no-override test goes through the full `build_hub_router`, and
//! `real_binary_reads_override_from_environment` runs the built binary with the variable set.

#![allow(clippy::unwrap_used, reason = "test assertions")]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use tempfile::TempDir;
use tower::ServiceExt;

use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::SwarmHub;
use swarm_runner::adapters::hub_web::{HUB_HTML, PeerIpOverride, build_hub_router};
use swarm_runner::adapters::ui_override::{board_page_route, hub_page_route};

#[derive(Debug)]
struct NoopExec;
impl TurnExecutor for NoopExec {
    fn execute_turn(&self, _r: TurnRequest) -> BoxTurnFuture<'_> {
        let o = TurnOutcome {
            session_id: None,
            final_text: String::new(),
            quota_exhausted: false,
        };
        Box::pin(async move { Ok(o) })
    }
}

fn repo_ui_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("ui")
}

fn copy_dir(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let path = entry.unwrap().path();
        let target = dst.join(path.file_name().unwrap());
        if path.is_dir() {
            copy_dir(&path, &target);
        } else {
            fs::copy(&path, &target).unwrap();
        }
    }
}

async fn get_page(app: &Router) -> String {
    let mut req = Request::builder()
        .uri("/")
        .header(header::HOST, "127.0.0.1")
        .body(Body::empty())
        .unwrap();
    req.extensions_mut()
        .insert(PeerIpOverride(IpAddr::V4(Ipv4Addr::LOCALHOST)));
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = to_bytes(resp.into_body(), 1 << 24).await.unwrap();
    String::from_utf8(body.to_vec()).unwrap()
}

fn hub_app(ui_dir: Option<PathBuf>) -> Router {
    Router::new().route("/", hub_page_route(ui_dir, HUB_HTML))
}

#[tokio::test]
async fn no_override_serves_embedded_page_unchanged() {
    // Assumes SWARM_RUNNER_UI_DIR is not set in the environment running the tests.
    let tmp = TempDir::new().unwrap();
    let hub = Arc::new(SwarmHub::open(tmp.path().join("hub"), Arc::new(NoopExec)).unwrap());
    let app = build_hub_router(hub);
    assert_eq!(get_page(&app).await, HUB_HTML);
}

#[tokio::test]
async fn runtime_assembly_of_repo_ui_matches_embedded_build() {
    // Same assembler as build.rs: pointing the override at the repo's own `ui/` must reproduce
    // the embedded page byte for byte. The fallback is a different string, so a match proves the
    // page was assembled from disk and not served from the fallback.
    let app = Router::new().route("/", hub_page_route(Some(repo_ui_dir()), "assembly failed"));
    assert_eq!(get_page(&app).await, HUB_HTML);
}

#[tokio::test]
async fn edits_on_disk_show_on_next_load() {
    let tmp = TempDir::new().unwrap();
    copy_dir(&repo_ui_dir(), tmp.path());
    let js = tmp.path().join("hub/js/01_state_utils.js");
    let original = fs::read_to_string(&js).unwrap();

    fs::write(&js, format!("{original}\n// T5_MARKER_ONE\n")).unwrap();
    let app = hub_app(Some(tmp.path().to_path_buf()));
    let first = get_page(&app).await;
    assert!(first.contains("T5_MARKER_ONE"));

    fs::write(&js, format!("{original}\n// T5_MARKER_TWO\n")).unwrap();
    let second = get_page(&app).await;
    assert!(second.contains("T5_MARKER_TWO"));
    assert!(!second.contains("T5_MARKER_ONE"));
}

#[tokio::test]
async fn broken_override_falls_back_to_embedded_page() {
    let tmp = TempDir::new().unwrap();

    let missing = tmp.path().join("does-not-exist");
    assert_eq!(get_page(&hub_app(Some(missing))).await, HUB_HTML);

    let no_template = tmp.path().join("ui");
    copy_dir(&repo_ui_dir(), &no_template);
    fs::remove_file(no_template.join("hub/index.tmpl.html")).unwrap();
    assert_eq!(get_page(&hub_app(Some(no_template))).await, HUB_HTML);
}

#[tokio::test]
async fn board_page_uses_same_override() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("index.html"), "<p>T5_BOARD_MARKER</p>").unwrap();
    let app = |dir: PathBuf| Router::new().route("/", board_page_route(Some(dir), "EMBEDDED"));

    assert_eq!(
        get_page(&app(tmp.path().to_path_buf())).await,
        "<p>T5_BOARD_MARKER</p>"
    );
    assert_eq!(get_page(&app(tmp.path().join("missing"))).await, "EMBEDDED");

    // An empty file (for example one caught mid-save) must not be served as a blank page.
    fs::write(tmp.path().join("index.html"), " \n").unwrap();
    assert_eq!(get_page(&app(tmp.path().to_path_buf())).await, "EMBEDDED");
}

#[cfg(unix)]
#[tokio::test]
async fn symlinks_in_override_fall_back_instead_of_looping_or_dropping_files() {
    use std::os::unix::fs::symlink;
    let tmp = TempDir::new().unwrap();

    let looped = tmp.path().join("looped");
    copy_dir(&repo_ui_dir(), &looped);
    symlink(".", looped.join("hub/loop")).unwrap();
    assert_eq!(get_page(&hub_app(Some(looped))).await, HUB_HTML);

    let dangling = tmp.path().join("dangling");
    copy_dir(&repo_ui_dir(), &dangling);
    let js = dangling.join("hub/js/01_state_utils.js");
    fs::remove_file(&js).unwrap();
    symlink("/nonexistent/target.js", &js).unwrap();
    assert_eq!(get_page(&hub_app(Some(dangling))).await, HUB_HTML);
}

/// Stops the spawned hub even when an assertion fails.
struct KillOnDrop(Child);
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn real_binary_reads_override_from_environment() {
    let tmp = TempDir::new().unwrap();
    let ui = tmp.path().join("ui");
    copy_dir(&repo_ui_dir(), &ui);
    let js = ui.join("hub/js/01_state_utils.js");
    let original = fs::read_to_string(&js).unwrap();
    fs::write(&js, format!("{original}\n// T5_ENV_MARKER\n")).unwrap();

    let mut hub = KillOnDrop(
        Command::new(env!("CARGO_BIN_EXE_swarm-runner"))
            .args(["ui", "--port", "0", "--hub-home"])
            .arg(tmp.path().join("home"))
            .env("SWARM_RUNNER_UI_DIR", &ui)
            .current_dir(tmp.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    // First line: "swarm-runner Hub UI live at http://127.0.0.1:PORT/ (bound 127.0.0.1:PORT)".
    // Keep the reader alive for the whole test: closing the pipe would kill the hub on its
    // next `println!`.
    let mut stdout = BufReader::new(hub.0.stdout.take().unwrap());
    let mut first_line = String::new();
    stdout.read_line(&mut first_line).unwrap();
    let port: u16 = first_line
        .trim()
        .trim_end_matches(')')
        .rsplit_once(':')
        .unwrap()
        .1
        .parse()
        .unwrap();

    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    write!(
        stream,
        "GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).unwrap();
    let response = String::from_utf8_lossy(&response);
    assert!(response.starts_with("HTTP/1.1 200"), "{first_line}");
    assert!(response.contains("T5_ENV_MARKER"));
}
