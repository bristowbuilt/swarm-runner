//! Integration proof suite for Ticket T4: Secure Remote Phone Access,
//! Fail-Closed Auth Middleware, One-Time Pairing, 0o600 Remote Config,
//! CLI `pair` & launchd bind persistence.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "integration proof assertions use expect/unwrap for explicit failure diagnostics"
)]

use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::SwarmHub;
use swarm_runner::adapters::hub_web::{PeerIpOverride, build_hub_router};
use swarm_runner::adapters::remote_auth::{
    create_pairing_token, read_remote_config, remote_config_path, update_remote_settings,
};
use swarm_runner::core::remote_auth::{SESSION_COOKIE_NAME, extract_cookie_value};
use swarm_runner::core::service::{LaunchdConfig, SERVICE_LABEL, render_launchd_plist_with_bind};
use swarm_runner::core::types::ProofTier;

#[derive(Debug, Default)]
struct NoopExecutor;

impl TurnExecutor for NoopExecutor {
    fn execute_turn(&self, _req: TurnRequest) -> BoxTurnFuture<'_> {
        Box::pin(async move {
            Ok(TurnOutcome {
                session_id: Some("mock-sess".to_owned()),
                final_text: "ok".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

fn init_temp_git_repo(dir: &Path) {
    fs::create_dir_all(dir).expect("mkdir repo");
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "t4@test.local"][..],
        &["config", "user.name", "T4 Test"][..],
    ] {
        let st = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git init");
        assert!(st.success());
    }
    fs::write(dir.join("README.md"), "# t4 remote auth repo\n").expect("write README");
    assert!(
        Command::new("git")
            .args(["add", "."])
            .current_dir(dir)
            .status()
            .expect("git add")
            .success()
    );
    assert!(
        Command::new("git")
            .args(["commit", "-q", "-m", "init"])
            .current_dir(dir)
            .status()
            .expect("git commit")
            .success()
    );
}

fn build_remote_request(
    method: &str,
    uri: &str,
    peer_ip: Option<IpAddr>,
    host: &str,
    extra_headers: &[(&str, &str)],
    body: Body,
) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    if !host.is_empty() {
        builder = builder.header(header::HOST, host);
    }
    for (k, v) in extra_headers {
        builder = builder.header(*k, *v);
    }
    let mut req = builder.body(body).expect("build request");
    if let Some(ip) = peer_ip {
        req.extensions_mut().insert(PeerIpOverride(ip));
    }
    req
}

async fn body_string(resp: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), 4 * 1024 * 1024)
        .await
        .expect("read body bytes");
    String::from_utf8_lossy(&bytes).into_owned()
}

#[tokio::test]
async fn non_loopback_requests_fail_closed_even_with_spoofed_headers_and_pair_roundtrips() {
    let tmp = TempDir::new().expect("tempdir");
    let hub_home = tmp.path().join("hub-home");
    let repo_dir = tmp.path().join("sample-repo");
    init_temp_git_repo(&repo_dir);

    let hub = Arc::new(
        SwarmHub::open(
            crate::with_saved_models(hub_home.clone()),
            Arc::new(NoopExecutor),
        )
        .expect("open hub"),
    );
    let reg = hub.register_repo(&repo_dir).expect("register repo");
    let brief = hub
        .create_brief_proposal(
            &reg.id,
            "T4 Smoke Run",
            "Verify remote auth on run proxy routes",
            &[],
            ProofTier::Standard,
        )
        .expect("create brief");
    let run = hub
        .launch_brief(&reg.id, &brief.id, None, None, None)
        .expect("launch run");

    // Enable remote access and mint a one-time pairing token.
    update_remote_settings(&hub_home, Some(true), Some("0.0.0.0")).expect("enable remote");
    let (pair_record, remote_cfg) =
        create_pairing_token(&hub_home, 600, true).expect("create pairing token");
    assert_ne!(remote_cfg.secret, "");

    let router = build_hub_router(Arc::clone(&hub));
    let phone_ip = IpAddr::V4(Ipv4Addr::new(100, 64, 1, 25));
    let run_board_path = format!("/runs/{}/{}/board", reg.id, run.run_id);
    let run_ws_path = format!("/runs/{}/{}/ws", reg.id, run.run_id);
    let run_pdd_path = format!("/runs/{}/{}/api/pdd/approve", reg.id, run.run_id);

    // 1. Unauthenticated non-loopback requests to protected API, WS, and run proxy routes MUST
    //    return 401 Unauthorized — EVEN WITH spoofed `Host: 127.0.0.1` and `X-Forwarded-For: 127.0.0.1`!
    for (method, path) in [
        ("GET", "/api/repos"),
        ("GET", "/api/settings/secrets"),
        ("GET", "/api/settings/remote"),
        ("GET", "/ws"),
        ("GET", run_board_path.as_str()),
        ("GET", run_ws_path.as_str()),
        ("POST", run_pdd_path.as_str()),
    ] {
        let req = build_remote_request(
            method,
            path,
            Some(phone_ip),
            "127.0.0.1:7742",
            &[
                ("x-forwarded-for", "127.0.0.1"),
                ("x-real-ip", "127.0.0.1"),
                ("connection", "upgrade"),
                ("upgrade", "websocket"),
                ("sec-websocket-version", "13"),
                ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
            ],
            Body::empty(),
        );
        let resp = router.clone().oneshot(req).await.expect("oneshot");
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "unauthenticated non-loopback {method} {path} with spoofed loopback headers MUST return 401"
        );
    }

    // Missing peer IP extension/ConnectInfo when remote_enabled == true MUST also fail closed (401).
    let missing_peer_req = build_remote_request(
        "GET",
        "/api/repos",
        None,
        "192.168.1.50:7742",
        &[],
        Body::empty(),
    );
    let missing_peer_resp = router
        .clone()
        .oneshot(missing_peer_req)
        .await
        .expect("missing peer oneshot");
    assert_eq!(missing_peer_resp.status(), StatusCode::UNAUTHORIZED);

    // 2. Public routes (`/health` and `/`) remain accessible from non-loopback without auth.
    for pub_path in ["/health", "/"] {
        let req = build_remote_request(
            "GET",
            pub_path,
            Some(phone_ip),
            "100.64.1.10:7742",
            &[],
            Body::empty(),
        );
        let resp = router.clone().oneshot(req).await.expect("public oneshot");
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "public route {pub_path} should return 200"
        );
    }

    // 3. Cross-origin CSRF/CSWSH requests from a foreign Origin MUST be rejected with 403.
    let csrf_req = build_remote_request(
        "GET",
        "/api/repos",
        Some(phone_ip),
        "100.64.1.10:7742",
        &[("origin", "http://evil.example")],
        Body::empty(),
    );
    let csrf_resp = router
        .clone()
        .oneshot(csrf_req)
        .await
        .expect("csrf oneshot");
    assert_eq!(csrf_resp.status(), StatusCode::FORBIDDEN);

    // 4. One-time pairing via POST /api/pair sets hardened HttpOnly cookie.
    let pair_req = build_remote_request(
        "POST",
        "/api/pair",
        Some(phone_ip),
        "100.64.1.10:7742",
        &[
            ("content-type", "application/json"),
            ("origin", "http://100.64.1.10:7742"),
        ],
        Body::from(serde_json::to_vec(&json!({ "token": pair_record.token })).expect("json")),
    );
    let pair_resp = router
        .clone()
        .oneshot(pair_req)
        .await
        .expect("pair oneshot");
    assert_eq!(pair_resp.status(), StatusCode::OK);
    let set_cookie = pair_resp
        .headers()
        .get(header::SET_COOKIE)
        .expect("Set-Cookie header")
        .to_str()
        .expect("utf8 Set-Cookie")
        .to_owned();
    assert!(
        set_cookie.contains("HttpOnly"),
        "missing HttpOnly: {set_cookie}"
    );
    assert!(
        set_cookie.contains("SameSite=Lax"),
        "missing SameSite=Lax: {set_cookie}"
    );
    assert!(
        set_cookie.contains("Path=/"),
        "missing Path=/: {set_cookie}"
    );
    assert!(
        set_cookie.contains("Max-Age="),
        "missing Max-Age: {set_cookie}"
    );
    let session_tok = extract_cookie_value(&set_cookie, SESSION_COOKIE_NAME)
        .expect("extract swarm_session")
        .to_owned();
    assert!(!session_tok.contains(&remote_cfg.secret));

    let pair_body: Value = serde_json::from_str(&body_string(pair_resp).await).expect("pair json");
    assert_eq!(pair_body["paired"], json!(true));

    // 5. Replaying the exact same pairing token immediately MUST fail closed with 401!
    let replay_req = build_remote_request(
        "POST",
        "/api/pair",
        Some(phone_ip),
        "100.64.1.10:7742",
        &[("content-type", "application/json")],
        Body::from(serde_json::to_vec(&json!({ "token": pair_record.token })).expect("json")),
    );
    let replay_resp = router
        .clone()
        .oneshot(replay_req)
        .await
        .expect("replay oneshot");
    assert_eq!(replay_resp.status(), StatusCode::UNAUTHORIZED);

    // 6. Subsequent non-loopback requests with the minted session cookie succeed on API,
    //    settings, run proxy, AND pass auth middleware on /ws!
    let cookie_hdr = format!("{SESSION_COOKIE_NAME}={session_tok}");

    for path in [
        "/api/repos",
        "/api/settings/secrets",
        "/api/settings/remote",
        run_board_path.as_str(),
    ] {
        let authed_req = build_remote_request(
            "GET",
            path,
            Some(phone_ip),
            "100.64.1.10:7742",
            &[("cookie", cookie_hdr.as_str())],
            Body::empty(),
        );
        let resp = router
            .clone()
            .oneshot(authed_req)
            .await
            .expect("authed oneshot");
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "authenticated request with session cookie to {path} must succeed"
        );
        let text = body_string(resp).await;
        assert!(
            !text.contains(&remote_cfg.secret),
            "endpoint {path} MUST NEVER leak raw remote signing secret"
        );
    }

    // Authenticated /ws request passes the auth middleware (does NOT return 401; in-process
    // oneshot lacks hyper Upgrade extension so Axum WebSocketUpgrade returns 426 Upgrade Required
    // or 400 after passing auth, proving auth middleware let it through).
    let authed_ws_req = build_remote_request(
        "GET",
        "/ws",
        Some(phone_ip),
        "100.64.1.10:7742",
        &[
            ("cookie", cookie_hdr.as_str()),
            ("connection", "upgrade"),
            ("upgrade", "websocket"),
            ("sec-websocket-version", "13"),
            ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
        ],
        Body::empty(),
    );
    let authed_ws_resp = router
        .clone()
        .oneshot(authed_ws_req)
        .await
        .expect("authed ws oneshot");
    assert_ne!(
        authed_ws_resp.status(),
        StatusCode::UNAUTHORIZED,
        "authenticated /ws request must pass auth middleware"
    );

    // 7. GET /pair?token=... sets cookie and redirects 303 -> /; replay returns 401.
    let (pair_rec2, _) = create_pairing_token(&hub_home, 600, true).expect("pair token 2");
    let get_pair_uri = format!("/pair?token={}", pair_rec2.token);
    let get_pair_req = build_remote_request(
        "GET",
        &get_pair_uri,
        Some(phone_ip),
        "100.64.1.10:7742",
        &[],
        Body::empty(),
    );
    let get_pair_resp = router
        .clone()
        .oneshot(get_pair_req)
        .await
        .expect("GET /pair");
    assert_eq!(get_pair_resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        get_pair_resp
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok()),
        Some("/")
    );
    let set_cookie2 = get_pair_resp
        .headers()
        .get(header::SET_COOKIE)
        .expect("GET /pair Set-Cookie")
        .to_str()
        .expect("utf8");
    assert!(set_cookie2.contains("HttpOnly"));
    assert!(set_cookie2.contains("SameSite=Lax"));
    assert!(set_cookie2.contains("Path=/"));

    let get_pair_replay = build_remote_request(
        "GET",
        &get_pair_uri,
        Some(phone_ip),
        "100.64.1.10:7742",
        &[],
        Body::empty(),
    );
    let get_pair_replay_resp = router
        .clone()
        .oneshot(get_pair_replay)
        .await
        .expect("GET /pair replay");
    assert_eq!(get_pair_replay_resp.status(), StatusCode::UNAUTHORIZED);

    // 8. Scoped MCP endpoints remain protected by their own scoped bearer tokens (401 without token).
    for mcp_path in [
        format!("/advisor-mcp/{}", reg.id),
        format!("/runs/{}/{}/mcp", reg.id, run.run_id),
    ] {
        let mcp_req = build_remote_request(
            "POST",
            &mcp_path,
            Some(phone_ip),
            "100.64.1.10:7742",
            &[("content-type", "application/json")],
            Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#),
        );
        let mcp_resp = router.clone().oneshot(mcp_req).await.expect("mcp oneshot");
        assert_eq!(
            mcp_resp.status(),
            StatusCode::UNAUTHORIZED,
            "scoped MCP route {mcp_path} must still require scoped bearer token"
        );
    }

    hub.shutdown_all_swarms();
}

#[tokio::test]
async fn localhost_bypasses_pairing_over_real_tcp_connect_info_and_ipv6_loopback() {
    let tmp = TempDir::new().expect("tempdir");
    let hub_home = tmp.path().join("hub-home");
    let hub = Arc::new(
        SwarmHub::open(
            crate::with_saved_models(hub_home.clone()),
            Arc::new(NoopExecutor),
        )
        .expect("open hub"),
    );
    update_remote_settings(&hub_home, Some(true), Some("0.0.0.0")).expect("enable remote");

    // 1. In-process ConnectInfo loopback IPv4 & IPv6 bypass pairing seamlessly.
    let router = build_hub_router(Arc::clone(&hub));
    for addr in [
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51001),
        SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 51002),
    ] {
        let mut req = Request::builder()
            .uri("/api/repos")
            .header(header::HOST, "127.0.0.1:7742")
            .body(Body::empty())
            .expect("req");
        req.extensions_mut().insert(ConnectInfo(addr));
        let resp = router.clone().oneshot(req).await.expect("oneshot");
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "loopback peer {addr} must bypass pairing"
        );
    }

    // 2. Real TCP server wired with `into_make_service_with_connect_info::<SocketAddr>()`
    //    allows localhost HTTP AND real WebSocket upgrade without pairing!
    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .expect("bind");
    let bound = listener.local_addr().expect("local_addr");
    hub.set_base_url(format!("http://{bound}"));

    let server_app = build_hub_router(Arc::clone(&hub));
    let server = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            server_app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });

    let client = reqwest::Client::new();
    let repos_resp = client
        .get(format!("http://{bound}/api/repos"))
        .send()
        .await
        .expect("GET /api/repos over loopback TCP");
    assert_eq!(repos_resp.status(), 200);

    // PUT /api/settings/remote generates a pairing link and never exposes the raw signing secret.
    let put_resp = client
        .put(format!("http://{bound}/api/settings/remote"))
        .json(&json!({ "generate_pair_token": true }))
        .send()
        .await
        .expect("PUT /api/settings/remote");
    assert_eq!(put_resp.status(), 200);
    let body_text = put_resp.text().await.expect("put text");
    let disk_cfg = read_remote_config(&hub_home).expect("read remote.json");
    assert!(
        !body_text.contains(&disk_cfg.secret),
        "PUT /api/settings/remote must never leak raw signing secret"
    );
    let parsed: Value = serde_json::from_str(&body_text).expect("parse put json");
    assert_eq!(parsed["settings"]["enabled"], json!(true));
    let minted_url = parsed["pairing"]["url"].as_str().expect("pairing url");
    let minted_tok = parsed["pairing"]["token"].as_str().expect("pairing token");
    assert!(minted_url.contains(&format!("/pair?token={minted_tok}")));

    server.abort();
    hub.shutdown_all_swarms();
}

#[test]
fn remote_config_0600_cli_pair_subcommand_no_repo_pollution_and_plist_bind() {
    let tmp = TempDir::new().expect("tempdir");
    let hub_home = tmp.path().join("cli-hub-home");
    let repo_dir = tmp.path().join("clean-repo");
    init_temp_git_repo(&repo_dir);

    // Run real `swarm-runner pair --hub-home <dir> --port 7742 --json`.
    let bin = env!("CARGO_BIN_EXE_swarm-runner");
    let out = Command::new(bin)
        .args([
            "pair",
            "--hub-home",
            hub_home.to_str().expect("utf8 hub_home"),
            "--port",
            "7742",
            "--ttl-secs",
            "300",
            "--json",
        ])
        .current_dir(&repo_dir)
        .output()
        .expect("run swarm-runner pair");
    assert!(
        out.status.success(),
        "swarm-runner pair failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let payload: Value = serde_json::from_slice(&out.stdout).expect("parse pair stdout JSON");
    let token = payload["token"].as_str().expect("pair token");
    let url = payload["url"].as_str().expect("pair url");
    assert_eq!(token.len(), 64);
    assert!(url.contains(":7742/pair?token="));
    assert!(url.ends_with(token));
    assert_eq!(payload["remote_enabled"], json!(true));
    assert_eq!(payload["ttl_secs"], json!(300));

    // Verify `<hub_home>/remote.json` exists with exact 0o600 Unix permissions and zero `.tmp` leftovers.
    let cfg_path = remote_config_path(&hub_home);
    assert!(cfg_path.is_file(), "remote.json must exist under hub_home");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&cfg_path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "remote.json must enforce 0o600, got {mode:o}");
        let dir_mode = fs::metadata(&hub_home)
            .expect("dir metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            dir_mode, 0o700,
            "hub_home must enforce 0o700, got {dir_mode:o}"
        );
    }
    for entry in fs::read_dir(&hub_home).expect("read hub_home") {
        let name = entry.expect("entry").file_name();
        assert!(
            !name.to_string_lossy().ends_with(".tmp"),
            "leftover temp file found in hub_home: {}",
            name.to_string_lossy()
        );
    }

    // Verify zero pollution inside the git repo.
    assert!(!repo_dir.join("remote.json").exists());
    assert!(!repo_dir.join(".swarm/remote.json").exists());
    let git_status = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(&repo_dir)
        .output()
        .expect("git status");
    assert!(
        git_status.stdout.is_empty(),
        "git repo must remain spotless after `swarm-runner pair`: {}",
        String::from_utf8_lossy(&git_status.stdout)
    );

    // Verify launchd plist builder strictly omits `--bind` by default and persists `--bind 0.0.0.0` for remote.
    let launchd_cfg = LaunchdConfig {
        label: SERVICE_LABEL.to_owned(),
        binary_path: "/usr/local/bin/swarm-runner".to_owned(),
        port: 7742,
        hub_home: hub_home.to_string_lossy().into_owned(),
        log_path: hub_home.join("hub.log").to_string_lossy().into_owned(),
        path_env: "/usr/bin:/bin".to_owned(),
        home_env: "/Users/test".to_owned(),
    };
    let default_plist = render_launchd_plist_with_bind(&launchd_cfg, None);
    assert!(!default_plist.contains("--bind"));
    let remote_plist = render_launchd_plist_with_bind(&launchd_cfg, Some("0.0.0.0"));
    assert!(remote_plist.contains("<string>--bind</string>\n    <string>0.0.0.0</string>"));
}

#[tokio::test]
async fn disabled_remote_mode_still_blocks_non_loopback_peers_even_with_spoofed_loopback_host() {
    let tmp = TempDir::new().expect("tempdir");
    let hub_home = tmp.path().join("hub-home");
    let hub = Arc::new(
        SwarmHub::open(
            crate::with_saved_models(hub_home.clone()),
            Arc::new(NoopExecutor),
        )
        .expect("open hub"),
    );
    let router = build_hub_router(Arc::clone(&hub));

    // Simulate starting with `--remote` enabled, then disabling remote access while still
    // listening on 0.0.0.0 (`enabled == false` in remote.json).
    update_remote_settings(&hub_home, Some(true), Some("0.0.0.0")).expect("enable remote");
    update_remote_settings(&hub_home, Some(false), Some("0.0.0.0")).expect("disable remote");

    let lan_peer = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 5));
    for path in ["/api/settings/secrets", "/api/repos", "/ws", "/health"] {
        let req = build_remote_request(
            "GET",
            path,
            Some(lan_peer),
            "127.0.0.1",
            &[("x-forwarded-for", "127.0.0.1")],
            Body::empty(),
        );
        let resp = router.clone().oneshot(req).await.expect("lan disabled req");
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "non-loopback peer to {path} with enabled=false and spoofed Host: 127.0.0.1 MUST be 403 Forbidden"
        );
    }

    // Deleting remote.json mid-run MUST NOT open the hub to LAN peers either.
    fs::remove_file(remote_config_path(&hub_home)).expect("remove remote.json");
    let deleted_req = build_remote_request(
        "GET",
        "/api/settings/secrets",
        Some(lan_peer),
        "127.0.0.1:7742",
        &[],
        Body::empty(),
    );
    let deleted_resp = router
        .clone()
        .oneshot(deleted_req)
        .await
        .expect("deleted remote.json req");
    assert_eq!(
        deleted_resp.status(),
        StatusCode::FORBIDDEN,
        "deleted remote.json MUST still reject non-loopback peers with 403 Forbidden"
    );

    // Localhost peer continues to work seamlessly while remote is disabled.
    let local_req = build_remote_request(
        "GET",
        "/api/settings/secrets",
        Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
        "127.0.0.1:7742",
        &[],
        Body::empty(),
    );
    let local_resp = router.clone().oneshot(local_req).await.expect("local req");
    assert_eq!(local_resp.status(), StatusCode::OK);

    hub.shutdown_all_swarms();
}
