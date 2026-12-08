//! PDD Layer 1 proof suite for T2 (`campaign-t2-review-fix-b-3-15-ci-cut-hub`, #15; `Stateful`).
//! - `INV-WJ1`: `install_kill_on_close` idempotence & Windows child `TerminateProcess` -> `ping` kill.
//! - `INV-WJ2`: Pure loopback health/shutdown URLs and `swarm-runner stop` CLI flag parsing.
//! - `INV-WJ3`: HTTP-only `swarm-runner stop` (zero `hub.pid` use, 404 -> `"this Hub has no stop endpoint"`).
//! - `INV-WJ4`: `job_object_doctor_check` surfaces `FailedOpen` in `detail` + `required_for` + `doctor` wiring.
//! - `INV-WJ5`: `hub_shutdown_router` fail-closed loopback peer + Host/Origin guard.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "PDD proof suite assertions use expect/unwrap/panic for explicit counterexamples"
)]

use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;
use std::process::{Command, ExitCode, Output, Stdio};
use std::sync::{Arc, atomic::AtomicBool, atomic::Ordering};
use std::time::Duration;

use axum::http::{Request, StatusCode};
use axum::{Json, Router, body::Body, extract::ConnectInfo, routing::get};
use clap::Parser;
use proptest::{prelude::*, test_runner::RngSeed};
use tempfile::TempDir;
use tokio::sync::Notify;
use tower::ServiceExt;

use swarm_runner::adapters::hub_web::PeerIpOverride;
use swarm_runner::adapters::win_job::{
    HubProcessGroup, ProcessGroupStatus, format_graceful_stop_url, format_hub_health_url,
    job_object_doctor_check,
};
use swarm_runner::cli::stop::{StopArgs, StopOutcome, cmd_stop, hub_shutdown_router, stop_hub};
use swarm_runner::cli::{Cli, Commands};

fn seeded_config(seed: u64, cases: u32) -> ProptestConfig {
    ProptestConfig {
        rng_seed: RngSeed::Fixed(seed),
        cases,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

fn parse_stop_args(raw_argv: &[&str]) -> StopArgs {
    match Cli::try_parse_from(raw_argv).expect("parse stop").command {
        Commands::Stop(stop) => stop,
        other => panic!("expected Commands::Stop, got {other:?}"),
    }
}

fn stop_args_for_port(port: u16, timeout_secs: u64) -> StopArgs {
    let (p, t) = (port.to_string(), timeout_secs.to_string());
    parse_stop_args(&["swarm-runner", "stop", "--port", &p, "--timeout-secs", &t])
}

fn run_cli_bin(hub_home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_swarm-runner"))
        .env("SWARM_HUB_HOME", hub_home)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("run swarm-runner")
}

async fn spawn_mock_hub(
    service: &'static str,
    with_shutdown: bool,
) -> (u16, Arc<AtomicBool>, tokio::task::JoinHandle<()>) {
    let (trigger, fired) = (Arc::new(Notify::new()), Arc::new(AtomicBool::new(false)));
    let mut app = Router::new().route(
        "/health",
        get(move || async move { Json(serde_json::json!({"status": "ok", "service": service})) }),
    );
    if with_shutdown {
        app = app.merge(hub_shutdown_router(Arc::clone(&trigger)));
    }
    let l = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = l.local_addr().expect("addr").port();
    let fired_c = Arc::clone(&fired);
    let srv = tokio::spawn(async move {
        let _ = axum::serve(l, app.into_make_service_with_connect_info::<SocketAddr>())
            .with_graceful_shutdown(async move {
                trigger.notified().await;
                fired_c.store(true, Ordering::SeqCst);
            })
            .await;
    });
    (port, fired, srv)
}

async fn post_shutdown(
    ovr: Option<IpAddr>,
    ci: Option<SocketAddr>,
    headers: &[(&str, &str)],
) -> (StatusCode, bool) {
    let trigger = Arc::new(Notify::new());
    let fut = trigger.notified();
    tokio::pin!(fut);
    fut.as_mut().enable();
    let mut b = Request::builder()
        .method("POST")
        .uri("/api/system/shutdown");
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    let mut req = b.body(Body::empty()).expect("req");
    if let Some(ip) = ovr {
        req.extensions_mut().insert(PeerIpOverride(ip));
    }
    if let Some(addr) = ci {
        req.extensions_mut().insert(ConnectInfo(addr));
    }
    let resp = hub_shutdown_router(Arc::clone(&trigger))
        .oneshot(req)
        .await
        .expect("oneshot");
    let fired = tokio::time::timeout(Duration::from_millis(2), fut)
        .await
        .is_ok();
    (resp.status(), fired)
}

#[cfg(windows)]
fn is_windows_pid_in_tasklist(pid: u32) -> bool {
    let needle = format!(",\"{pid}\",");
    Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
        .stdin(Stdio::null())
        .output()
        .is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).contains(&needle))
}

fn find_job_object_tool(payload: &serde_json::Value) -> Option<&serde_json::Value> {
    payload
        .get("tools")
        .and_then(serde_json::Value::as_array)
        .and_then(|tools| {
            tools.iter().find(|item| {
                item.get("tool")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|t| t.to_ascii_lowercase().contains("job"))
            })
        })
}

// --- INV-WJ1: HubProcessGroup cross-OS & real Windows process-tree kill-on-close ---
#[test]
fn inv_wj1_process_group_cross_os_lifecycle() {
    let (first, second) = (
        HubProcessGroup::install_kill_on_close(),
        HubProcessGroup::install_kill_on_close(),
    );
    assert_eq!(first.status(), second.status());
    #[cfg(not(windows))]
    assert!(*first.status() == ProcessGroupStatus::NotApplicable && !first.is_active());
    #[cfg(windows)]
    {
        assert!(matches!(
            first.status(),
            ProcessGroupStatus::Active | ProcessGroupStatus::FailedOpen(_)
        ));
        assert_eq!(
            first.is_active(),
            matches!(first.status(), ProcessGroupStatus::Active)
        );
    }
    drop((second, first));
}

#[cfg(windows)]
#[test]
fn inv_wj1_windows_kill_on_close_helper() {
    use std::io::Write;
    if std::env::var_os("SWARM_WIN_JOB_HELPER").is_none() {
        return;
    }
    let group = HubProcessGroup::install_kill_on_close();
    assert!(group.is_active(), "got {:?}", group.status());
    let mut gc = Command::new("ping")
        .args(["-n", "60", "127.0.0.1"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn ping");
    println!("GRANDCHILD_PID={}", gc.id());
    let _ = std::io::stdout().flush();
    let _ = gc.wait();
}

#[cfg(windows)]
#[test]
fn inv_wj1_windows_install_kill_on_close_kills_grandchild_on_terminate() {
    use std::io::{BufRead, BufReader};
    use std::{sync::mpsc, time::Instant};

    let exe = std::env::current_exe().expect("current_exe");
    let mut child = Command::new(exe)
        .args([
            "--exact",
            "inv_wj1_windows_kill_on_close_helper",
            "--nocapture",
        ])
        .env("SWARM_WIN_JOB_HELPER", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn helper");

    let stdout = child.stdout.take().expect("helper stdout");
    let (tx, rx) = mpsc::channel::<u32>();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some(pid) = line
                .trim()
                .strip_prefix("GRANDCHILD_PID=")
                .and_then(|s| s.parse().ok())
            {
                let _ = tx.send(pid);
                break;
            }
        }
    });

    let gc_pid = rx
        .recv_timeout(Duration::from_secs(10))
        .unwrap_or_else(|e| {
            let _ = (child.kill(), child.wait());
            panic!("helper did not report GRANDCHILD_PID: {e}");
        });
    assert!(is_windows_pid_in_tasklist(gc_pid), "ping {gc_pid} missing");

    child.kill().expect("TerminateProcess child");
    let _ = child.wait();

    let deadline = Instant::now() + Duration::from_secs(5);
    let gone = loop {
        if !is_windows_pid_in_tasklist(gc_pid) {
            break true;
        }
        if Instant::now() >= deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    if !gone {
        let _ = Command::new("taskkill")
            .args(["/PID", &gc_pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    assert!(gone, "Job Object must kill ping {gc_pid} after child exit");
}

// --- INV-WJ2, INV-WJ4 (pure seam) & INV-WJ5 (property proofs) ---
proptest! {
    #![proptest_config(seeded_config(0x574A_0002_0000_0003, 128))]

    #[test]
    fn inv_wj2_loopback_urls_and_cli_stop_flags(
        port in 1u16..=u16::MAX,
        timeout_secs in 1u64..=300u64,
        json in any::<bool>(),
    ) {
        prop_assert_eq!(format_hub_health_url(port), format!("http://127.0.0.1:{port}/health"));
        prop_assert_eq!(format_graceful_stop_url(port), format!("http://127.0.0.1:{port}/api/system/shutdown"));
        let (p, t) = (format!("--port={port}"), format!("--timeout-secs={timeout_secs}"));
        let mut argv = vec!["swarm-runner", "stop", &p, &t];
        if json {
            argv.push("--json");
        }
        let parsed = parse_stop_args(&argv);
        prop_assert_eq!((parsed.port, parsed.timeout_secs, parsed.json), (port, timeout_secs, json));
        let def = parse_stop_args(&["swarm-runner", "stop"]);
        prop_assert_eq!((def.port, def.timeout_secs, def.json), (7742, 10, false));
        prop_assert!(Cli::try_parse_from(["swarm-runner", "stop", "--unknown-flag"]).is_err());
    }

    #[test]
    fn inv_wj4_job_object_doctor_check_surfaces_arbitrary_failed_open_reasons(
        reason in "[a-zA-Z0-9][a-zA-Z0-9_ .:()/-]{3,48}",
    ) {
        let check = job_object_doctor_check(&ProcessGroupStatus::FailedOpen(reason.clone()))
            .expect("FailedOpen must emit a doctor ToolCheck row");
        prop_assert!(!check.available, "FailedOpen must set available == false");
        prop_assert!(check.tool.to_ascii_lowercase().contains("job"), "tool={:?}", check.tool);
        prop_assert!(
            check.detail.as_deref().is_some_and(|d| d.contains(&reason)),
            "doctor JSON detail must include reason {reason:?}, got {:?}",
            check.detail
        );
        prop_assert!(
            check.required_for.contains(&reason),
            "human doctor required_for line must include reason {reason:?}, got {:?}",
            check.required_for
        );
    }

    #[test]
    fn inv_wj5_rejects_arbitrary_non_loopback_ipv4_peers(
        a in (0u8..=255u8).prop_filter("non-loopback", |&o| o != 127),
        b in any::<u8>(),
        c in any::<u8>(),
        d in any::<u8>(),
    ) {
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().expect("rt");
        let (status, fired) = rt.block_on(post_shutdown(Some(IpAddr::V4(Ipv4Addr::new(a, b, c, d))), None, &[]));
        prop_assert_eq!((status, fired), (StatusCode::FORBIDDEN, false));
    }
}

// --- INV-WJ3: HTTP-only `swarm-runner stop` (no hub.pid machinery; explicit 404 message) ---
#[tokio::test]
async fn inv_wj3_stop_ignores_hub_pid_and_never_uses_pid_machinery() {
    let tmp = TempDir::new().expect("tempdir");
    let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let unused_port = l.local_addr().expect("addr").port();
    drop(l);

    let run_stop_json = |port: u16| -> serde_json::Value {
        let p = port.to_string();
        let args = ["stop", "--port", &p, "--timeout-secs", "2", "--json"];
        let out = run_cli_bin(tmp.path(), &args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).expect("valid JSON stop report")
    };

    let rep_absent = run_stop_json(unused_port);
    assert_eq!(rep_absent["outcome"].as_str(), Some("not_running"));
    assert_eq!(rep_absent["port"].as_u64(), Some(u64::from(unused_port)));
    let msg = rep_absent["message"].as_str().unwrap_or("").trim();
    assert_ne!(msg, "");
    let low = msg.to_ascii_lowercase();
    assert!(
        !low.contains("hub.pid") && !low.contains("pid file"),
        "{msg:?}"
    );

    let stray_pid = tmp.path().join("hub.pid");
    fs::write(&stray_pid, "corrupt-pid\n").expect("write stray hub.pid");
    let rep_stray = run_stop_json(unused_port);
    assert_eq!(
        rep_stray["outcome"].as_str(),
        Some("not_running"),
        "{rep_stray}"
    );
    assert_eq!(
        fs::read_to_string(&stray_pid).ok().as_deref(),
        Some("corrupt-pid\n")
    );

    let (other_port, other_fired, other_srv) = spawn_mock_hub("other-app", true).await;
    let rep_other = run_stop_json(other_port);
    other_srv.abort();
    assert_eq!(rep_other["outcome"].as_str(), Some("not_running"));
    assert!(!other_fired.load(Ordering::SeqCst) && stray_pid.exists());
}

#[tokio::test]
async fn inv_wj3_stop_live_hub_graceful_and_404_reports_no_stop_endpoint() {
    let (hub_port, hub_fired, hub_srv) = spawn_mock_hub("swarm-runner-hub", true).await;
    let rep = stop_hub(&stop_args_for_port(hub_port, 5))
        .await
        .expect("live stop");
    let _ = tokio::time::timeout(Duration::from_secs(3), hub_srv)
        .await
        .expect("hub exited");
    assert_eq!(
        (rep.outcome, hub_fired.load(Ordering::SeqCst)),
        (StopOutcome::StoppedGracefully, true)
    );

    let (legacy_port, _, legacy_srv) = spawn_mock_hub("swarm-runner-hub", false).await;
    let legacy_args = stop_args_for_port(legacy_port, 2);
    let msg = match stop_hub(&legacy_args).await {
        Ok(rep) => {
            assert_ne!(rep.outcome, StopOutcome::StoppedGracefully);
            assert_ne!(
                rep.outcome,
                StopOutcome::TimedOut,
                "404 timed out: {:?}",
                rep.message
            );
            rep.message
        }
        Err(err) => err,
    };
    let lower = msg.to_ascii_lowercase();
    assert!(
        lower.contains("this hub has no stop endpoint"),
        "got: {msg:?}"
    );
    assert!(!lower.contains("timed out"), "got: {msg:?}");
    assert_ne!(cmd_stop(&legacy_args).await, ExitCode::SUCCESS);
    legacy_srv.abort();
}

// --- INV-WJ4: `job_object_doctor_check` pure seam + `swarm-runner doctor` binary wiring ---
#[test]
fn inv_wj4_doctor_job_object_check_and_binary_wiring() {
    let reason = "assign current process to Job Object (access denied)";
    let failed = job_object_doctor_check(&ProcessGroupStatus::FailedOpen(reason.to_owned()))
        .expect("FailedOpen must produce a doctor check");
    assert!(!failed.available && failed.tool.to_ascii_lowercase().contains("job"));
    assert!(failed.detail.as_deref().is_some_and(|d| d.contains(reason)));
    assert!(failed.required_for.contains(reason));

    let active = job_object_doctor_check(&ProcessGroupStatus::Active)
        .expect("Active must produce an available Windows doctor check");
    assert!(active.available && active.tool.to_ascii_lowercase().contains("job"));
    assert!(job_object_doctor_check(&ProcessGroupStatus::NotApplicable).is_none());

    let (target_tmp, hub_tmp) = (
        TempDir::new().expect("target"),
        TempDir::new().expect("hub"),
    );
    let target_s = target_tmp.path().to_string_lossy().into_owned();
    let out = run_cli_bin(hub_tmp.path(), &["doctor", "--target", &target_s, "--json"]);
    assert!(
        !out.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload: serde_json::Value = serde_json::from_slice(&out.stdout).expect("doctor JSON");
    let job_row = find_job_object_tool(&payload);

    #[cfg(not(windows))]
    assert!(job_row.is_none(), "non-Windows doctor noise: {job_row:?}");

    #[cfg(windows)]
    {
        let row = job_row.unwrap_or_else(|| panic!("Windows doctor missing job row: {payload}"));
        match HubProcessGroup::install_kill_on_close().status() {
            ProcessGroupStatus::Active => assert_eq!(row["available"].as_bool(), Some(true)),
            ProcessGroupStatus::FailedOpen(host_reason) => {
                assert_eq!(row["available"].as_bool(), Some(false));
                assert!(row.to_string().contains(host_reason));
                let text = run_cli_bin(hub_tmp.path(), &["doctor", "--target", &target_s]);
                assert!(String::from_utf8_lossy(&text.stdout).contains(host_reason));
            }
            ProcessGroupStatus::NotApplicable => unreachable!("Windows is not NotApplicable"),
        }
    }
}

// --- INV-WJ5: `hub_shutdown_router` loopback peer + Host/Origin guard ---
#[tokio::test]
async fn inv_wj5_shutdown_router_enforces_loopback_only_fail_closed() {
    let denied = (StatusCode::FORBIDDEN, false);
    assert_eq!(post_shutdown(None, None, &[]).await, denied);
    for raw in ["192.168.1.50", "100.64.0.10", "203.0.113.5", "2001:db8::1"] {
        let ip = Some(raw.parse().expect("ip"));
        assert_eq!(post_shutdown(ip, None, &[]).await, denied);
    }
    let remote = Some(SocketAddr::from(([192, 168, 1, 99], 54321)));
    assert_eq!(post_shutdown(None, remote, &[]).await, denied);

    let local = Some(SocketAddr::from(([127, 0, 0, 1], 54321)));
    for bad in [
        &[("origin", "https://evil.example")][..],
        &[("origin", "null")][..],
        &[("host", "evil.example:7742")][..],
    ] {
        assert_eq!(post_shutdown(None, local, bad).await, denied);
    }
    let ok = [
        ("host", "127.0.0.1:7742"),
        ("origin", "http://127.0.0.1:7742"),
    ];
    for (st, fired) in [
        post_shutdown(None, local, &[]).await,
        post_shutdown(None, local, &ok).await,
        post_shutdown(Some(IpAddr::V6(Ipv6Addr::LOCALHOST)), None, &[]).await,
    ] {
        assert!(st.is_success() && fired);
    }
}
