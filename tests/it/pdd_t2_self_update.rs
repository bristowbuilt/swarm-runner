//! PDD Phase 1 executable specification for Ticket T2 (`campaign-t2-1-click-update-restart-restar`).
//!
//! Universal Laws & Proof Obligations:
//! - INV-T2-1 (Pure Self-Update Preconditions): `SelfUpdateStatus` serializes/deserializes all 7
//!   required fields losslessly, and pure `can_start_self_update(active_swarms, update_in_progress,
//!   has_source_dir)` fails closed unless `active_swarms == 0 && !update_in_progress && has_source_dir`
//!   (proven exhaustively + via seeded proptest monotonicity and oracle laws).
//! - INV-T2-2 (Pure Build-Behind SHA Comparison): pure `is_build_behind(running_sha, head_sha)`
//!   returns `false` when either side is empty, whitespace-only, or `"unknown"` (case-insensitive),
//!   returns `false` when equal or one is a case-insensitive prefix of the other, and returns `true`
//!   when both are valid distinct SHAs with neither prefixing the other (unit + seeded proptest).
//! - INV-T2-3 (Health & Diagnostics Fingerprint Exposure): `GET /health` exposes non-empty `version`
//!   and `build_sha`; `GET /api/diagnostics` exposes `self_update` matching `SelfUpdateStatus` with
//!   live `active_swarms` count, `running_sha == health.build_sha`, and `rebuild_available`
//!   consistent with `is_build_behind`.
//! - INV-T2-4 (Safe Self-Update & Restart HTTP Guards): `POST /api/system/update-restart` and
//!   `POST /api/system/restart` fail closed with `401 Unauthorized` for unauthenticated remote peers,
//!   `409 Conflict` when any swarm is actively running (unless restart specifies `{"force": true}`),
//!   and `400 Bad Request` on `update-restart` when `SWARM_SOURCE_DIR` is missing or points to a
//!   directory whose `Cargo.toml` does not declare `name = "swarm-runner"` (tested via isolated
//!   subprocess hubs with zero global env mutation).

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::too_many_lines,
    reason = "PDD proof suite assertions use expect/unwrap for explicit failure diagnostics"
)]

use crate::isolated;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command as TokioCommand};
use tower::ServiceExt;

use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::SwarmHub;
use swarm_runner::adapters::hub_web::build_hub_router;
use swarm_runner::adapters::remote_auth::{create_pairing_token, update_remote_settings};
use swarm_runner::core::remote_auth::{SESSION_COOKIE_NAME, extract_cookie_value};
use swarm_runner::core::types::ProofTier;
use swarm_runner::core::update::{SelfUpdateStatus, can_start_self_update, is_build_behind};

// =========================================================================
// Independent Reference Oracles & Proptest Strategies
// =========================================================================

fn reference_can_start_self_update(
    active_swarms: usize,
    update_in_progress: bool,
    has_source_dir: bool,
) -> bool {
    active_swarms == 0 && !update_in_progress && has_source_dir
}

fn reference_is_build_behind(running_sha: &str, head_sha: &str) -> bool {
    let run = running_sha.trim().to_ascii_lowercase();
    let head = head_sha.trim().to_ascii_lowercase();
    if run.is_empty() || head.is_empty() || run == "unknown" || head == "unknown" {
        return false;
    }
    !(run == head || head.starts_with(&run) || run.starts_with(&head))
}

fn arb_hex_sha(min_len: usize, max_len: usize) -> impl Strategy<Value = String> {
    prop::collection::vec(
        prop::sample::select(vec![
            '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'a', 'b', 'c', 'd', 'e', 'f', 'A',
            'B', 'C', 'D', 'E', 'F',
        ]),
        min_len..=max_len,
    )
    .prop_map(|chars| chars.into_iter().collect())
}

fn arb_active_swarms() -> impl Strategy<Value = usize> {
    prop_oneof![
        3 => Just(0usize),
        2 => Just(1usize),
        1 => Just(2usize),
        1 => Just(usize::MAX),
        3 => 0usize..=10_000usize,
    ]
}

fn arb_sentinel() -> impl Strategy<Value = &'static str> {
    prop::sample::select(vec![
        "",
        " ",
        "   \t\n ",
        "unknown",
        "UNKNOWN",
        "Unknown",
        "  UnKnOwN \n",
    ])
}

// =========================================================================
// INV-T2-1: Pure Self-Update Preconditions (Exhaustive Unit + Seeded Proptest)
// =========================================================================

#[test]
fn inv_t2_1_can_start_self_update_exhaustive_truth_table() {
    for active_swarms in [0usize, 1, 2, 17, usize::MAX] {
        for update_in_progress in [false, true] {
            for has_source_dir in [false, true] {
                let res = can_start_self_update(active_swarms, update_in_progress, has_source_dir);
                let expected_ok = reference_can_start_self_update(
                    active_swarms,
                    update_in_progress,
                    has_source_dir,
                );
                assert_eq!(
                    res.is_ok(),
                    expected_ok,
                    "can_start_self_update({active_swarms}, {update_in_progress}, {has_source_dir}) returned {res:?}, expected ok={expected_ok}"
                );
                if let Err(err) = res {
                    assert!(
                        !err.to_string().trim().is_empty(),
                        "CoreError for rejected self-update must have non-empty Display message"
                    );
                }
            }
        }
    }
}

#[test]
fn inv_t2_1_self_update_status_serde_roundtrip_and_schema() {
    let populated = SelfUpdateStatus {
        running_sha: "9e47a24".to_owned(),
        source_head_sha: Some("f4347eb1234567890abcdef1234567890abcdef1".to_owned()),
        source_dir: Some("/tmp/swarm-runner".to_owned()),
        rebuild_available: true,
        update_in_progress: false,
        active_swarms: 0,
        desktop_app_installed: true,
    };

    let encoded = serde_json::to_value(&populated).expect("serialize SelfUpdateStatus");
    let obj = encoded
        .as_object()
        .expect("SelfUpdateStatus must serialize to JSON object");
    for key in [
        "running_sha",
        "source_head_sha",
        "source_dir",
        "rebuild_available",
        "update_in_progress",
        "active_swarms",
        "desktop_app_installed",
    ] {
        assert!(
            obj.contains_key(key),
            "SelfUpdateStatus JSON missing required key '{key}': {encoded}"
        );
    }

    let decoded: SelfUpdateStatus =
        serde_json::from_value(encoded).expect("deserialize SelfUpdateStatus");
    assert_eq!(decoded, populated);

    let minimal = SelfUpdateStatus {
        running_sha: "unknown".to_owned(),
        source_head_sha: None,
        source_dir: None,
        rebuild_available: false,
        update_in_progress: true,
        active_swarms: 3,
        desktop_app_installed: false,
    };
    let min_json = serde_json::to_string(&minimal).expect("serialize minimal SelfUpdateStatus");
    let min_decoded: SelfUpdateStatus =
        serde_json::from_str(&min_json).expect("deserialize minimal SelfUpdateStatus");
    assert_eq!(min_decoded, minimal);
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 512,
        rng_seed: RngSeed::Fixed(0x5432_5550_4441_5445),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn inv_t2_1_can_start_self_update_and_status_seeded_proptest(
        active_swarms in arb_active_swarms(),
        update_in_progress in any::<bool>(),
        has_source_dir in any::<bool>(),
        running_sha in arb_hex_sha(7, 40),
        source_head_sha in prop::option::of(arb_hex_sha(7, 40)),
        source_dir in prop::option::of("[a-zA-Z0-9_./-]{1,40}"),
        rebuild_available in any::<bool>(),
        desktop_app_installed in any::<bool>(),
    ) {
        let res = can_start_self_update(active_swarms, update_in_progress, has_source_dir);
        let expected_ok = reference_can_start_self_update(
            active_swarms,
            update_in_progress,
            has_source_dir,
        );
        prop_assert_eq!(res.is_ok(), expected_ok);

        // Determinism law: repeated invocations with identical inputs agree.
        prop_assert_eq!(
            can_start_self_update(active_swarms, update_in_progress, has_source_dir).is_ok(),
            res.is_ok()
        );

        // Fail-closed dominance & monotonicity laws:
        // 1. Any positive active_swarms count rejects fail-closed.
        let nonzero_swarms = active_swarms.saturating_add(1).max(1);
        prop_assert!(can_start_self_update(nonzero_swarms, update_in_progress, has_source_dir).is_err());
        // 2. Concurrent update in progress always rejects fail-closed.
        prop_assert!(can_start_self_update(active_swarms, true, has_source_dir).is_err());
        // 3. Missing source dir always rejects fail-closed.
        prop_assert!(can_start_self_update(active_swarms, update_in_progress, false).is_err());

        // SelfUpdateStatus JSON roundtrip law.
        let status = SelfUpdateStatus {
            running_sha,
            source_head_sha,
            source_dir,
            rebuild_available,
            update_in_progress,
            active_swarms,
            desktop_app_installed,
        };
        let encoded = serde_json::to_string(&status).expect("serialize");
        let decoded: SelfUpdateStatus = serde_json::from_str(&encoded).expect("deserialize");
        prop_assert_eq!(decoded, status);
    }
}

// =========================================================================
// INV-T2-2: Pure Build-Behind SHA Comparison (Unit + Seeded Proptest)
// =========================================================================

#[test]
fn inv_t2_2_is_build_behind_boundary_cases() {
    // 1. Empty, whitespace-only, or "unknown" (case-insensitive) on either side -> false.
    for sentinel in [
        "",
        " ",
        "\t\n",
        "unknown",
        "UNKNOWN",
        "Unknown",
        "  unknown \n",
    ] {
        assert!(
            !is_build_behind(sentinel, "9e47a24f1c2b3d4e5f6a7b8c9d0e1f2a3b4c5d6e"),
            "sentinel running_sha {sentinel:?} must return false"
        );
        assert!(
            !is_build_behind("9e47a24f1c2b3d4e5f6a7b8c9d0e1f2a3b4c5d6e", sentinel),
            "sentinel head_sha {sentinel:?} must return false"
        );
        assert!(
            !is_build_behind(sentinel, sentinel),
            "both sentinel {sentinel:?} must return false"
        );
    }

    // 2. Identical or case-insensitive prefix in either direction -> false.
    assert!(!is_build_behind("9e47a24", "9e47a24"));
    assert!(!is_build_behind("9e47a24", "9E47A24"));
    assert!(!is_build_behind(
        "9e47a24",
        "9e47a24f1c2b3d4e5f6a7b8c9d0e1f2a3b4c5d6e"
    ));
    assert!(!is_build_behind(
        "9E47A24F1C2B3D4E5F6A7B8C9D0E1F2A3B4C5D6E",
        "9e47a24"
    ));
    assert!(!is_build_behind(
        "  9e47a24\n",
        "9e47a24f1c2b3d4e5f6a7b8c9d0e1f2a3b4c5d6e\n"
    ));

    // 3. Distinct valid SHAs with neither prefixing the other -> true.
    assert!(is_build_behind("9e47a24", "f4347eb"));
    assert!(is_build_behind("abcdef1", "abcdef2"));
    assert!(is_build_behind("9e47a24f1c2b3d4e", "9e47a24000000000"));
    assert!(is_build_behind(
        "9e47a24f1c2b3d4e5f6a7b8c9d0e1f2a3b4c5d6e",
        "f4347eb"
    ));
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 512,
        rng_seed: RngSeed::Fixed(0x5432_5348_4143_4d50),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn inv_t2_2_is_build_behind_seeded_proptest(
        sha_a in arb_hex_sha(7, 40),
        sha_b in arb_hex_sha(7, 40),
        prefix_ratio in 1usize..=40usize,
        sentinel in arb_sentinel(),
    ) {
        // 1. Exact agreement with reference oracle.
        let actual = is_build_behind(&sha_a, &sha_b);
        let expected = reference_is_build_behind(&sha_a, &sha_b);
        prop_assert_eq!(actual, expected, "diverged on ({:?}, {:?})", sha_a, sha_b);

        // 2. Irreflexivity (including case-flipped identity).
        prop_assert!(!is_build_behind(&sha_a, &sha_a));
        prop_assert!(!is_build_behind(&sha_a.to_lowercase(), &sha_a.to_uppercase()));

        // 3. Symmetry.
        prop_assert_eq!(is_build_behind(&sha_a, &sha_b), is_build_behind(&sha_b, &sha_a));

        // 4. Case invariance.
        prop_assert_eq!(
            is_build_behind(&sha_a.to_uppercase(), &sha_b.to_lowercase()),
            actual
        );

        // 5. Bidirectional prefix invariance (short vs full, full vs short).
        let prefix_len = (prefix_ratio % sha_a.len()).max(1);
        let prefix = &sha_a[..prefix_len];
        prop_assert!(!is_build_behind(prefix, &sha_a));
        prop_assert!(!is_build_behind(&sha_a, prefix));
        prop_assert!(!is_build_behind(&prefix.to_uppercase(), &sha_a.to_lowercase()));
        prop_assert!(!is_build_behind(&sha_a.to_uppercase(), &prefix.to_lowercase()));

        // 6. Sentinel absorption on either side.
        prop_assert!(!is_build_behind(sentinel, &sha_a));
        prop_assert!(!is_build_behind(&sha_a, sentinel));

        // 7. Guaranteed distinctness detection: mutating the final hex digit creates
        //    two equal-length distinct SHAs where neither prefixes the other -> true.
        let mut mutated = sha_a.to_ascii_lowercase();
        let last = mutated.pop().expect("non-empty sha");
        let replacement = if last == '0' { '1' } else { '0' };
        mutated.push(replacement);
        prop_assert!(
            is_build_behind(&sha_a, &mutated),
            "equal-length distinct SHAs ({:?}, {:?}) must report behind=true",
            sha_a,
            mutated
        );
        prop_assert!(
            is_build_behind(&mutated, &sha_a),
            "equal-length distinct SHAs ({:?}, {:?}) must report behind=true",
            mutated,
            sha_a
        );
    }
}

// =========================================================================
// Shared Test Helpers for Hub Router & Subprocess Isolation
// =========================================================================

#[derive(Debug, Default)]
struct NoopExecutor;

impl TurnExecutor for NoopExecutor {
    fn execute_turn(&self, _req: TurnRequest) -> BoxTurnFuture<'_> {
        Box::pin(async move {
            Ok(TurnOutcome {
                session_id: Some("t2-mock-sess".to_owned()),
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
        &["config", "user.email", "pdd-t2@test.local"][..],
        &["config", "user.name", "PDD T2 Test"][..],
    ] {
        let st = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git init");
        assert!(st.success());
    }
    fs::write(dir.join("README.md"), "# t2 self-update test repo\n").expect("write README");
    for args in [&["add", "."][..], &["commit", "-q", "-m", "initial"][..]] {
        let st = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git commit");
        assert!(st.success());
    }
}

fn build_request_with_connect_info(
    method: &str,
    uri: &str,
    peer_addr: Option<SocketAddr>,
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
    if let Some(addr) = peer_addr {
        req.extensions_mut().insert(ConnectInfo(addr));
    }
    req
}

async fn response_text(resp: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), 8 * 1024 * 1024)
        .await
        .expect("read body bytes");
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Isolated `swarm-runner ui --port 0` child process guard for safe env-var testing
/// without mutating global host process environment variables.
struct IsolatedHubProcess {
    _tmp: TempDir,
    child: Child,
    base_url: String,
    client: reqwest::Client,
}

impl Drop for IsolatedHubProcess {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

impl IsolatedHubProcess {
    async fn start_with_source_dir(source_dir_value: &Path) -> Self {
        let tmp = TempDir::new().expect("tempdir for isolated hub");
        let hub_home = tmp.path().join("hub-home");
        let isolated_cwd = tmp.path().join("cwd");
        let isolated_home = tmp.path().join("home");
        fs::create_dir_all(&hub_home).expect("mkdir hub_home");
        fs::create_dir_all(&isolated_cwd).expect("mkdir cwd");
        fs::create_dir_all(&isolated_home).expect("mkdir home");

        let bin = env!("CARGO_BIN_EXE_swarm-runner");
        let mut cmd = TokioCommand::new(bin);
        cmd.args([
            "ui",
            "--port",
            "0",
            "--hub-home",
            hub_home.to_str().expect("utf8 hub_home"),
        ])
        .current_dir(&isolated_cwd)
        // Nothing of this machine: its diagnostics run `launchctl` and look for agent tools.
        .env_clear()
        .envs(isolated::environment(&isolated_home))
        .env("SWARM_SOURCE_DIR", source_dir_value)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);

        let mut child = cmd.spawn().expect("spawn isolated swarm-runner ui");
        let stdout = child.stdout.take().expect("piped stdout");
        let mut lines = BufReader::new(stdout).lines();

        let base_url = tokio::time::timeout(Duration::from_secs(15), async {
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(after) = line.split("Hub UI live at ").nth(1) {
                    if let Some(url_part) = after.split_whitespace().next() {
                        return Some(url_part.trim_end_matches('/').to_owned());
                    }
                }
            }
            None
        })
        .await
        .expect("timed out waiting for isolated swarm-runner ui startup banner")
        .expect("isolated swarm-runner ui exited before announcing Hub UI URL");

        // Keep draining stdout so the child never blocks on a full pipe.
        tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .expect("build reqwest client");

        // Wait until /health accepts HTTP requests.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(resp) = client.get(format!("{base_url}/health")).send().await {
                if resp.status().is_success() {
                    break;
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "isolated hub at {base_url} did not become healthy in time"
            );
            tokio::time::sleep(Duration::from_millis(30)).await;
        }

        Self {
            _tmp: tmp,
            child,
            base_url,
            client,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }
}

// =========================================================================
// INV-T2-3: Health & Diagnostics Fingerprint Exposure
// =========================================================================

#[tokio::test]
async fn inv_t2_3_health_and_diagnostics_expose_build_fingerprint_and_self_update_status() {
    if !isolated::rerun(
        "pdd_t2_self_update::inv_t2_3_health_and_diagnostics_expose_build_fingerprint_and_self_update_status",
    ) {
        return;
    }
    let tmp = TempDir::new().expect("tempdir");
    let hub_home = tmp.path().join("hub-home");
    let repo_dir = tmp.path().join("sample-repo");
    init_temp_git_repo(&repo_dir);

    let hub = Arc::new(
        SwarmHub::open(crate::with_saved_models(hub_home), Arc::new(NoopExecutor))
            .expect("open SwarmHub"),
    );
    let router = build_hub_router(Arc::clone(&hub));
    let loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51200);

    // 1. GET /health exposes version and build_sha while preserving existing fields.
    let health_req = build_request_with_connect_info(
        "GET",
        "/health",
        Some(loopback),
        "127.0.0.1:7742",
        &[],
        Body::empty(),
    );
    let health_resp = router
        .clone()
        .oneshot(health_req)
        .await
        .expect("GET /health");
    assert_eq!(health_resp.status(), StatusCode::OK);
    let health: Value =
        serde_json::from_str(&response_text(health_resp).await).expect("parse /health JSON");
    assert_eq!(health["status"], json!("ok"));
    assert_eq!(health["service"], json!("swarm-runner-hub"));

    let health_version = health["version"]
        .as_str()
        .expect("GET /health must expose string field `version`");
    assert!(
        !health_version.trim().is_empty(),
        "GET /health `version` must be non-empty"
    );
    assert_eq!(
        health_version,
        env!("CARGO_PKG_VERSION"),
        "GET /health `version` must match crate version"
    );

    let health_build_sha = health["build_sha"]
        .as_str()
        .expect("GET /health must expose string field `build_sha`");
    assert!(
        !health_build_sha.trim().is_empty(),
        "GET /health `build_sha` must be non-empty"
    );

    // 2. GET /api/diagnostics exposes `self_update` object matching `SelfUpdateStatus`.
    let diag_req = build_request_with_connect_info(
        "GET",
        "/api/diagnostics",
        Some(loopback),
        "127.0.0.1:7742",
        &[],
        Body::empty(),
    );
    let diag_resp = router
        .clone()
        .oneshot(diag_req)
        .await
        .expect("GET /api/diagnostics");
    assert_eq!(diag_resp.status(), StatusCode::OK);
    let diag: Value =
        serde_json::from_str(&response_text(diag_resp).await).expect("parse /api/diagnostics JSON");

    let self_update_val = diag
        .get("self_update")
        .expect("GET /api/diagnostics must contain `self_update` object");
    let self_update_obj = self_update_val
        .as_object()
        .expect("`self_update` must be a JSON object");
    for required_field in [
        "running_sha",
        "source_head_sha",
        "rebuild_available",
        "update_in_progress",
        "active_swarms",
        "desktop_app_installed",
    ] {
        assert!(
            self_update_obj.contains_key(required_field),
            "GET /api/diagnostics `self_update` missing required field '{required_field}': {self_update_val}"
        );
    }

    let status: SelfUpdateStatus = serde_json::from_value(self_update_val.clone())
        .expect("`self_update` payload must deserialize into SelfUpdateStatus");
    assert!(
        !status.running_sha.trim().is_empty(),
        "self_update.running_sha must be non-empty"
    );
    assert_eq!(
        status.running_sha, health_build_sha,
        "diagnostics self_update.running_sha must agree with /health build_sha"
    );
    assert!(!status.update_in_progress);
    assert_eq!(
        status.active_swarms, 0,
        "fresh idle hub must report active_swarms == 0"
    );
    let expected_behind = status
        .source_head_sha
        .as_deref()
        .is_some_and(|head| is_build_behind(&status.running_sha, head));
    assert_eq!(
        status.rebuild_available, expected_behind,
        "self_update.rebuild_available must agree with pure is_build_behind(running_sha, source_head_sha)"
    );

    // 3. Stateful consistency: launching an active swarm increments `self_update.active_swarms`
    //    and shutting it down returns `active_swarms` to 0.
    let reg = hub.register_repo(&repo_dir).expect("register repo");
    let diag_brief = hub
        .create_brief_proposal(
            &reg.id,
            "T2 Diagnostics Active Swarm",
            "Verify self_update.active_swarms reflects live swarms",
            &[],
            ProofTier::Contract,
        )
        .expect("create brief");
    let _run = hub
        .launch_brief(&reg.id, &diag_brief.id, None, None, None)
        .expect("launch active swarm");

    let diag_active_resp = router
        .clone()
        .oneshot(build_request_with_connect_info(
            "GET",
            "/api/diagnostics",
            Some(loopback),
            "127.0.0.1:7742",
            &[],
            Body::empty(),
        ))
        .await
        .expect("GET /api/diagnostics while active");
    assert_eq!(diag_active_resp.status(), StatusCode::OK);
    let diag_active: Value =
        serde_json::from_str(&response_text(diag_active_resp).await).expect("parse active diag");
    let active_status: SelfUpdateStatus =
        serde_json::from_value(diag_active["self_update"].clone())
            .expect("deserialize active SelfUpdateStatus");
    assert_eq!(
        active_status.active_swarms, 1,
        "active running swarm must increment self_update.active_swarms to 1"
    );

    hub.shutdown_all_swarms();

    let diag_after_resp = router
        .clone()
        .oneshot(build_request_with_connect_info(
            "GET",
            "/api/diagnostics",
            Some(loopback),
            "127.0.0.1:7742",
            &[],
            Body::empty(),
        ))
        .await
        .expect("GET /api/diagnostics after shutdown");
    assert_eq!(diag_after_resp.status(), StatusCode::OK);
    let diag_after: Value =
        serde_json::from_str(&response_text(diag_after_resp).await).expect("parse post-stop diag");
    let after_status: SelfUpdateStatus = serde_json::from_value(diag_after["self_update"].clone())
        .expect("deserialize post-stop SelfUpdateStatus");
    assert_eq!(
        after_status.active_swarms, 0,
        "shutting down all swarms must return self_update.active_swarms to 0"
    );
}

// =========================================================================
// INV-T2-4: Safe Self-Update & Restart HTTP Guards (401 / 409 / 400)
// =========================================================================

#[tokio::test]
async fn inv_t2_4_remote_auth_and_active_swarm_guards_on_system_endpoints() {
    let tmp = TempDir::new().expect("tempdir");
    let hub_home = tmp.path().join("hub-home");
    let repo_dir = tmp.path().join("guard-repo");
    init_temp_git_repo(&repo_dir);

    let hub = Arc::new(
        SwarmHub::open(
            crate::with_saved_models(hub_home.clone()),
            Arc::new(NoopExecutor),
        )
        .expect("open SwarmHub"),
    );
    let reg = hub.register_repo(&repo_dir).expect("register repo");
    let guard_brief = hub
        .create_brief_proposal(
            &reg.id,
            "T2 Guard Swarm",
            "Keep a live swarm active to verify fail-closed 409/401 guards",
            &[],
            ProofTier::Contract,
        )
        .expect("create brief");
    let _run = hub
        .launch_brief(&reg.id, &guard_brief.id, None, None, None)
        .expect("launch active swarm");

    let router = build_hub_router(Arc::clone(&hub));
    let loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51301);
    let remote_peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(100, 64, 1, 25)), 55301);

    // 1. Default loopback mode with an active swarm:
    //    - POST /api/system/update-restart MUST return 409 Conflict.
    //    - POST /api/system/restart without {"force": true} MUST return 409 Conflict.
    for (path, payload) in [
        ("/api/system/update-restart", "{}"),
        ("/api/system/restart", "{}"),
        ("/api/system/restart", r#"{"force":false}"#),
    ] {
        let req = build_request_with_connect_info(
            "POST",
            path,
            Some(loopback),
            "127.0.0.1:7742",
            &[("content-type", "application/json")],
            Body::from(payload),
        );
        let resp = router.clone().oneshot(req).await.expect("loopback guard");
        assert_eq!(
            resp.status(),
            StatusCode::CONFLICT,
            "loopback POST {path} with body {payload} while swarm is active MUST return 409 Conflict"
        );
        let body = response_text(resp).await;
        assert!(
            !body.trim().is_empty(),
            "409 Conflict response from POST {path} must include an error explanation"
        );
    }

    // 2. Default (remote disabled) mode with a non-loopback peer MUST reject fail-closed (never 200/404).
    for path in ["/api/system/update-restart", "/api/system/restart"] {
        let req = build_request_with_connect_info(
            "POST",
            path,
            Some(remote_peer),
            "127.0.0.1:7742",
            &[
                ("content-type", "application/json"),
                ("x-forwarded-for", "127.0.0.1"),
            ],
            Body::from("{}"),
        );
        let resp = router
            .clone()
            .oneshot(req)
            .await
            .expect("disabled remote peer");
        assert!(
            matches!(
                resp.status(),
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
            ),
            "non-loopback POST {path} with remote disabled MUST fail closed (401/403), got {}",
            resp.status()
        );
    }

    // 3. Remote auth enabled: unauthenticated non-loopback peer (even with spoofed loopback headers)
    //    and missing ConnectInfo MUST receive 401 Unauthorized!
    update_remote_settings(&hub_home, Some(true), Some("0.0.0.0")).expect("enable remote auth");
    let (pair_record, _) = create_pairing_token(&hub_home, 600, true).expect("mint pair token");

    for (path, payload) in [
        ("/api/system/update-restart", "{}"),
        ("/api/system/restart", "{}"),
        ("/api/system/restart", r#"{"force":true}"#),
    ] {
        let spoofed_req = build_request_with_connect_info(
            "POST",
            path,
            Some(remote_peer),
            "127.0.0.1:7742",
            &[
                ("content-type", "application/json"),
                ("x-forwarded-for", "127.0.0.1"),
                ("x-real-ip", "127.0.0.1"),
            ],
            Body::from(payload),
        );
        let resp = router
            .clone()
            .oneshot(spoofed_req)
            .await
            .expect("unauthed remote POST");
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "unauthenticated non-loopback POST {path} ({payload}) MUST return 401 Unauthorized"
        );

        let missing_peer_req = build_request_with_connect_info(
            "POST",
            path,
            None,
            "100.64.1.10:7742",
            &[("content-type", "application/json")],
            Body::from(payload),
        );
        let missing_resp = router
            .clone()
            .oneshot(missing_peer_req)
            .await
            .expect("missing peer POST");
        assert_eq!(
            missing_resp.status(),
            StatusCode::UNAUTHORIZED,
            "missing ConnectInfo POST {path} with remote auth enabled MUST return 401 Unauthorized"
        );
    }

    // 4. Authenticated remote peer (paired via /api/pair) passes auth and hits the active-swarm
    //    409 Conflict guard (proving routes are mounted behind auth, not vacuously 404).
    let pair_req = build_request_with_connect_info(
        "POST",
        "/api/pair",
        Some(remote_peer),
        "100.64.1.10:7742",
        &[
            ("content-type", "application/json"),
            ("origin", "http://100.64.1.10:7742"),
        ],
        Body::from(serde_json::to_vec(&json!({ "token": pair_record.token })).expect("pair json")),
    );
    let pair_resp = router
        .clone()
        .oneshot(pair_req)
        .await
        .expect("POST /api/pair");
    assert_eq!(pair_resp.status(), StatusCode::OK);
    let set_cookie = pair_resp
        .headers()
        .get(header::SET_COOKIE)
        .expect("Set-Cookie header")
        .to_str()
        .expect("utf8 Set-Cookie")
        .to_owned();
    let session_tok = extract_cookie_value(&set_cookie, SESSION_COOKIE_NAME)
        .expect("extract session cookie")
        .to_owned();
    let cookie_hdr = format!("{SESSION_COOKIE_NAME}={session_tok}");

    for (path, payload) in [
        ("/api/system/update-restart", "{}"),
        ("/api/system/restart", "{}"),
        ("/api/system/restart", r#"{"force":false}"#),
    ] {
        let authed_req = build_request_with_connect_info(
            "POST",
            path,
            Some(remote_peer),
            "100.64.1.10:7742",
            &[
                ("content-type", "application/json"),
                ("cookie", cookie_hdr.as_str()),
            ],
            Body::from(payload),
        );
        let resp = router
            .clone()
            .oneshot(authed_req)
            .await
            .expect("authed remote POST");
        assert_eq!(
            resp.status(),
            StatusCode::CONFLICT,
            "authenticated remote POST {path} while swarm is active MUST reach handler and return 409 Conflict"
        );
    }

    hub.shutdown_all_swarms();
}

#[tokio::test]
async fn inv_t2_4_update_restart_rejects_missing_or_invalid_source_dir_with_400() {
    let fixture = TempDir::new().expect("tempdir for source dir fixtures");

    // Fixture 1: Nonexistent checkout path.
    let missing_dir = fixture.path().join("definitely-missing-checkout");

    // Fixture 2: Existing directory with no Cargo.toml.
    let empty_dir = fixture.path().join("empty-dir");
    fs::create_dir_all(&empty_dir).expect("mkdir empty_dir");

    // Fixture 3: Existing directory whose Cargo.toml declares a different package name.
    let wrong_crate_dir = fixture.path().join("wrong-crate");
    fs::create_dir_all(&wrong_crate_dir).expect("mkdir wrong_crate_dir");
    fs::write(
        wrong_crate_dir.join("Cargo.toml"),
        "[package]\nname = \"not-swarm-runner\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .expect("write wrong Cargo.toml");

    let (hub_missing, hub_empty, hub_wrong) = tokio::join!(
        IsolatedHubProcess::start_with_source_dir(&missing_dir),
        IsolatedHubProcess::start_with_source_dir(&empty_dir),
        IsolatedHubProcess::start_with_source_dir(&wrong_crate_dir),
    );

    for (label, hub_proc) in [
        ("missing SWARM_SOURCE_DIR path", &hub_missing),
        ("SWARM_SOURCE_DIR without Cargo.toml", &hub_empty),
        (
            "SWARM_SOURCE_DIR with Cargo.toml name != \"swarm-runner\"",
            &hub_wrong,
        ),
    ] {
        // Diagnostics must report no valid source_dir and rebuild_available == false.
        let diag_resp = hub_proc
            .client
            .get(hub_proc.url("/api/diagnostics"))
            .send()
            .await
            .expect("GET /api/diagnostics on isolated hub");
        assert_eq!(diag_resp.status(), 200, "{label}: /api/diagnostics failed");
        let diag: Value = diag_resp.json().await.expect("parse isolated diagnostics");
        let su: SelfUpdateStatus = serde_json::from_value(diag["self_update"].clone())
            .expect("deserialize isolated self_update");
        assert!(
            su.source_dir.is_none(),
            "{label}: self_update.source_dir must be None, got {:?}",
            su.source_dir
        );
        assert!(
            !su.rebuild_available,
            "{label}: self_update.rebuild_available must be false when source checkout is invalid"
        );
        assert_eq!(su.active_swarms, 0);

        // POST /api/system/update-restart MUST fail closed with 400 Bad Request!
        let update_resp = hub_proc
            .client
            .post(hub_proc.url("/api/system/update-restart"))
            .json(&json!({}))
            .send()
            .await
            .expect("POST /api/system/update-restart on isolated hub");
        let status = update_resp.status();
        let body = update_resp.text().await.unwrap_or_default();
        assert_eq!(
            status, 400,
            "{label}: POST /api/system/update-restart MUST return 400 Bad Request, got {status} (body: {body})"
        );
        assert!(
            !body.trim().is_empty(),
            "{label}: 400 Bad Request response must contain a non-empty explanation"
        );
    }
}
