//! PDD Layer 1 proof suite for T3: Windows Job Object Kill-On-Close & Graceful Hub Stop
//! (`campaign-t3-batch-3-5-15-windows-job-obje`, GitHub #15; Proof Tier: `Stateful`).
//! - `INV-WJ1`: `HubProcessGroup` cross-OS & Windows kill-on-close lifecycle.
//! - `INV-WJ2`: PID path, formatting, strict parsing (`1..=MAX_VALID_PID`), malformed rejection.
//! - `INV-WJ3`: PID file disk lifecycle, `HubPidGuard` ownership protection & stale cleanup.
//! - `INV-WJ4`: Loopback stop URLs & platform OS stop commands (`taskkill` / `kill`).
//! - `INV-WJ5`: `swarm-runner stop` CLI parsing, offline/stale cleanup, unrelated-service guard & real shutdown router.
//! - `INV-WJ6`: `hub_shutdown_router` fail-closed loopback peer + Host/Origin check (`403` non-loopback/CSRF/rebinding; `2xx` loopback).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "PDD proof suite assertions use expect/unwrap/panic for explicit counterexamples"
)]

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::{fs, sync::Arc, time::Duration};

use axum::http::{Request, StatusCode};
use axum::{Json, Router, body::Body, extract::ConnectInfo, routing::get};
use clap::Parser;
use proptest::{prelude::*, test_runner::RngSeed};
use tempfile::TempDir;
use tokio::sync::Notify;
use tower::ServiceExt;

use swarm_runner::adapters::hub_web::PeerIpOverride;
use swarm_runner::adapters::win_job::{
    HUB_PID_FILENAME, HubPidGuard, HubProcessGroup, MAX_VALID_PID, ProcessGroupStatus,
    StalePidDisposition, WinJobError, cleanup_stale_pid_file, format_graceful_stop_url,
    format_hub_health_url, format_pid_file_content, format_pid_stop_command, hub_pid_path,
    parse_pid_file_content, read_hub_pid, remove_hub_pid, write_hub_pid,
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

fn stop_args(port: u16, hub_home: &Path, timeout_secs: u64) -> StopArgs {
    StopArgs {
        port,
        hub_home: Some(hub_home.to_path_buf()),
        timeout_secs,
        force: false,
        json: false,
    }
}

fn spawn_null(prog: &str, args: &[&str]) -> std::process::Child {
    Command::new(prog)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn")
}

fn spawn_and_reap_dead_pid() -> u32 {
    let (p, a): (&str, &[&str]) = if cfg!(windows) {
        ("cmd.exe", &["/C", "exit 0"])
    } else {
        ("sh", &["-c", "exit 0"])
    };
    let mut c = spawn_null(p, a);
    let pid = c.id();
    assert!(c.wait().expect("reap").success());
    pid
}

async fn spawn_hub_with_shutdown_router(
    service: &'static str,
) -> (u16, Arc<AtomicBool>, tokio::task::JoinHandle<()>) {
    let trigger = Arc::new(Notify::new());
    let fired = Arc::new(AtomicBool::new(false));
    let app =
        Router::new()
            .route(
                "/health",
                get(move || async move {
                    Json(serde_json::json!({"status": "ok", "service": service}))
                }),
            )
            .merge(hub_shutdown_router(Arc::clone(&trigger)));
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

// --- INV-WJ1: HubProcessGroup cross-OS & Windows kill-on-close lifecycle ---
#[test]
fn inv_wj1_process_group_cross_os_lifecycle() {
    let first = HubProcessGroup::install_kill_on_close();
    let second = HubProcessGroup::install_kill_on_close();
    assert_eq!(first.status(), second.status());

    #[cfg(not(windows))]
    {
        assert_eq!(first.status(), &ProcessGroupStatus::NotApplicable);
        assert!(!first.is_active());
        let detached = HubProcessGroup::create_detached_kill_on_close().expect("detached no-op");
        assert_eq!(detached.status(), &ProcessGroupStatus::NotApplicable);
        assert!(!detached.is_active());
        let mut child = spawn_null("sh", &["-c", "exit 0"]);
        detached.assign_child(&child).expect("assign_child no-op");
        let _ = child.wait();
        drop(detached);
    }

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

    // Dropping install_kill_on_close guards must never prematurely terminate the caller.
    drop(second);
    drop(first);
}

#[cfg(windows)]
#[test]
fn inv_wj1_windows_job_object_terminates_assigned_child_on_drop() {
    use std::time::Instant;

    let group = HubProcessGroup::create_detached_kill_on_close().expect("create Windows Job");
    assert!(group.is_active());
    assert_eq!(group.status(), &ProcessGroupStatus::Active);

    let mut child = spawn_null("ping", &["-n", "60", "127.0.0.1"]);
    group.assign_child(&child).expect("assign child to Job");
    assert!(child.try_wait().expect("try_wait before close").is_none());

    // Closing the last handle simulates OS cleanup after `taskkill /F`.
    drop(group);

    let deadline = Instant::now() + Duration::from_secs(5);
    let exited = loop {
        match child.try_wait().expect("try_wait after close") {
            Some(status) => break Some(status),
            None if Instant::now() >= deadline => break None,
            None => std::thread::sleep(Duration::from_millis(25)),
        }
    };
    if exited.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    assert!(exited.is_some(), "Windows must kill child on Job close");
}

// --- INV-WJ2 & INV-WJ4: Pure PID parsing/formatting & stop URL/command invariants ---
proptest! {
    #![proptest_config(seeded_config(0x574A_0002_0000_0001, 128))]

    #[test]
    fn inv_wj2_pid_path_and_valid_pid_round_trip(
        dir_seg in "[a-zA-Z0-9_-]{1,20}",
        pid in 1u32..=MAX_VALID_PID,
        lead_ws in prop_oneof![Just(""), Just(" "), Just("\t"), Just("\r\n")],
        trail_ws in prop_oneof![Just(""), Just("\n"), Just("\r\n"), Just("  \t\n")],
    ) {
        let home = PathBuf::from("/tmp").join(&dir_seg);
        let pid_path = hub_pid_path(&home);
        prop_assert_eq!(pid_path.parent(), Some(home.as_path()));
        prop_assert_eq!(pid_path.file_name().and_then(|n| n.to_str()), Some(HUB_PID_FILENAME));
        let formatted = format_pid_file_content(pid).expect("format valid PID");
        prop_assert_eq!(parse_pid_file_content(&formatted).expect("parse formatted"), pid);
        prop_assert_eq!(parse_pid_file_content(&format!("{lead_ws}{pid}{trail_ws}")).expect("parse"), pid);
    }

    #[test]
    fn inv_wj2_out_of_range_pids_are_rejected(high_pid in (MAX_VALID_PID + 1)..=u32::MAX) {
        prop_assert!(matches!(format_pid_file_content(0), Err(WinJobError::InvalidPidFile(_))));
        prop_assert!(matches!(format_pid_file_content(high_pid), Err(WinJobError::InvalidPidFile(_))));
        prop_assert!(matches!(parse_pid_file_content(&high_pid.to_string()), Err(WinJobError::InvalidPidFile(_))));
    }

    #[test]
    fn inv_wj4_loopback_urls_and_platform_stop_commands(
        port in 1u16..=u16::MAX,
        pid in 1u32..=MAX_VALID_PID,
        force in any::<bool>(),
    ) {
        prop_assert_eq!(format_hub_health_url(port), format!("http://127.0.0.1:{port}/health"));
        prop_assert_eq!(format_graceful_stop_url(port), format!("http://127.0.0.1:{port}/api/system/shutdown"));

        let (wp, wa) = format_pid_stop_command(pid, force, true).expect("win cmd");
        prop_assert_eq!(wp, "taskkill");
        prop_assert!(wa.windows(2).any(|w| w[0] == "/PID" && w[1] == pid.to_string()));
        prop_assert!(wa.iter().any(|a| a == "/T"));
        prop_assert_eq!(wa.iter().any(|a| a == "/F"), force);

        let (up, ua) = format_pid_stop_command(pid, force, false).expect("unix cmd");
        prop_assert_eq!(up, "kill");
        prop_assert_eq!(ua, vec![if force { "-KILL" } else { "-TERM" }.to_owned(), pid.to_string()]);
    }

    #[test]
    fn inv_wj6_rejects_arbitrary_non_loopback_ipv4_peers(
        a in (0u8..=255u8).prop_filter("non-loopback", |&o| o != 127),
        b in any::<u8>(),
        c in any::<u8>(),
        d in any::<u8>(),
    ) {
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().expect("rt");
        let ip = IpAddr::V4(Ipv4Addr::new(a, b, c, d));
        let (status, fired) = rt.block_on(post_shutdown(Some(ip), None, &[]));
        prop_assert_eq!(status, StatusCode::FORBIDDEN);
        prop_assert!(!fired);
    }
}

#[test]
fn inv_wj2_and_wj4_reject_invalid_pids() {
    let bad = "||   |\n\t\r\n|0|0\n|000|-1|-42|+123|abc|123abc|123 456|123\n456|123; rm -rf /|99999999999999999999";
    for raw in bad.split('|') {
        assert!(parse_pid_file_content(raw).is_err(), "{raw:?}");
    }
    for invalid in [0, MAX_VALID_PID + 1, u32::MAX] {
        for (is_win, force) in [(false, false), (false, true), (true, false), (true, true)] {
            let res = format_pid_stop_command(invalid, force, is_win);
            assert!(matches!(res, Err(WinJobError::InvalidPidFile(_))));
        }
    }
}

// --- INV-WJ3: PID file disk lifecycle, guard ownership & stale cleanup ---
#[derive(Debug, Clone)]
enum PidOp {
    Write(u32),
    Corrupt(String),
    Cleanup { alive: bool },
    RemoveMatching(u32),
    RemoveAny,
}

fn pid_op_strategy() -> impl Strategy<Value = PidOp> {
    prop_oneof![
        (1u32..=100_000u32).prop_map(PidOp::Write),
        prop_oneof![Just(""), Just("0\n"), Just("not-a-pid"), Just("-99")]
            .prop_map(|s| PidOp::Corrupt(s.to_owned())),
        any::<bool>().prop_map(|alive| PidOp::Cleanup { alive }),
        (1u32..=100_000u32).prop_map(PidOp::RemoveMatching),
        Just(PidOp::RemoveAny),
    ]
}

proptest! {
    #![proptest_config(seeded_config(0x574A_0003_0000_0001, 64))]

    #[test]
    fn inv_wj3_pid_file_state_machine_matches_reference_model(
        ops in prop::collection::vec(pid_op_strategy(), 1..24),
    ) {
        #[derive(Debug, Clone, PartialEq, Eq)]
        enum Model { Absent, Valid(u32), Malformed }

        let tmp = TempDir::new().expect("tempdir");
        let home = tmp.path().join("nested-hub");
        let mut model = Model::Absent;

        for op in ops {
            match op {
                PidOp::Write(pid) => {
                    prop_assert_eq!(write_hub_pid(&home, pid).expect("write"), hub_pid_path(&home));
                    model = Model::Valid(pid);
                }
                PidOp::Corrupt(raw) => {
                    fs::create_dir_all(&home).expect("mkdir");
                    fs::write(hub_pid_path(&home), raw).expect("corrupt");
                    model = Model::Malformed;
                }
                PidOp::Cleanup { alive } => {
                    let disp = cleanup_stale_pid_file(&home, |_| alive).expect("cleanup");
                    match (&model, alive) {
                        (Model::Absent, _) => prop_assert_eq!(disp, StalePidDisposition::Absent),
                        (Model::Valid(p), true) => prop_assert_eq!(disp, StalePidDisposition::Alive(*p)),
                        (Model::Valid(p), false) => {
                            prop_assert_eq!(disp, StalePidDisposition::RemovedStale(*p));
                            model = Model::Absent;
                        }
                        (Model::Malformed, _) => {
                            prop_assert!(matches!(disp, StalePidDisposition::RemovedMalformed(_)));
                            model = Model::Absent;
                        }
                    }
                }
                PidOp::RemoveMatching(exp) => {
                    let removed = remove_hub_pid(&home, Some(exp)).expect("remove matching");
                    match model {
                        Model::Valid(p) if p == exp => {
                            prop_assert!(removed);
                            model = Model::Absent;
                        }
                        Model::Absent | Model::Valid(_) | Model::Malformed => prop_assert!(!removed),
                    }
                }
                PidOp::RemoveAny => {
                    prop_assert_eq!(remove_hub_pid(&home, None).expect("remove"), model != Model::Absent);
                    model = Model::Absent;
                }
            }
            match model {
                Model::Absent => prop_assert_eq!(read_hub_pid(&home).expect("read"), None),
                Model::Valid(p) => prop_assert_eq!(read_hub_pid(&home).expect("read"), Some(p)),
                Model::Malformed => prop_assert!(matches!(read_hub_pid(&home), Err(WinJobError::InvalidPidFile(_)))),
            }
        }
    }
}

#[test]
fn inv_wj3_pid_guard_lifecycle_and_ownership_protection() {
    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("hub-home");
    assert!(write_hub_pid(&home, 0).is_err());
    assert!(!hub_pid_path(&home).exists());
    {
        let g = HubPidGuard::create(&home, 4242).expect("guard");
        assert_eq!((g.pid(), g.path()), (4242, hub_pid_path(&home).as_path()));
        assert_eq!(read_hub_pid(&home).expect("read"), Some(4242));
    }
    assert_eq!(read_hub_pid(&home).expect("after drop"), None);
    let old = HubPidGuard::create(&home, 1001).expect("old guard");
    write_hub_pid(&home, 2002).expect("newer hub pid");
    drop(old);
    assert_eq!(read_hub_pid(&home).expect("newer preserved"), Some(2002));
}

// --- INV-WJ5: `swarm-runner stop` CLI parsing, offline & real shutdown stop ---
#[test]
fn inv_wj5_cli_stop_parses_defaults_and_flags() {
    let parse = |argv: &[&str]| match Cli::try_parse_from(argv).expect("parse stop").command {
        Commands::Stop(args) => args,
        other => panic!("expected Commands::Stop, got {other:?}"),
    };
    let def = parse(&["swarm-runner", "stop"]);
    assert_eq!((def.port, def.hub_home, def.timeout_secs), (7742, None, 10));
    assert!(!def.force && !def.json);
    let raw = "swarm-runner stop --port=9123 --hub-home=/tmp/hub --timeout-secs=4 --force --json";
    let c = parse(&raw.split(' ').collect::<Vec<_>>());
    assert_eq!((c.port, c.timeout_secs), (9123, 4));
    assert_eq!((c.force, c.json), (true, true));
    assert_eq!(c.hub_home, Some(PathBuf::from("/tmp/hub")));
    assert!(Cli::try_parse_from(["swarm-runner", "stop", "--unknown-flag"]).is_err());
}

#[tokio::test]
async fn inv_wj5_stop_offline_stale_unrelated_and_real_shutdown_router() {
    let tmp = TempDir::new().expect("tempdir");
    let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = l.local_addr().expect("addr").port();
    drop(l);
    let args = stop_args(port, tmp.path(), 2);

    let rep = stop_hub(&args).await.expect("offline");
    assert_eq!(
        (rep.outcome, rep.port, rep.pid),
        (StopOutcome::NotRunning, port, None)
    );
    assert_ne!(rep.message.trim(), "");
    assert_eq!(cmd_stop(&args).await, ExitCode::SUCCESS);

    fs::write(hub_pid_path(tmp.path()), "corrupt-pid\n").expect("corrupt");
    assert_eq!(
        stop_hub(&args).await.expect("corrupt").outcome,
        StopOutcome::CleanedStalePid
    );
    assert!(!hub_pid_path(tmp.path()).exists());

    write_hub_pid(tmp.path(), spawn_and_reap_dead_pid()).expect("dead pid");
    assert_eq!(
        stop_hub(&args).await.expect("dead").outcome,
        StopOutcome::CleanedStalePid
    );
    assert!(!hub_pid_path(tmp.path()).exists());

    let (op, of, os) = spawn_hub_with_shutdown_router("other-app").await;
    let or = stop_hub(&stop_args(op, tmp.path(), 2))
        .await
        .expect("non-hub");
    assert_eq!(
        (or.outcome, of.load(Ordering::SeqCst)),
        (StopOutcome::NotRunning, false)
    );
    os.abort();

    let (hp, hf, hs) = spawn_hub_with_shutdown_router("swarm-runner-hub").await;
    let hr = stop_hub(&stop_args(hp, tmp.path(), 5))
        .await
        .expect("live hub");
    let _ = tokio::time::timeout(Duration::from_secs(3), hs)
        .await
        .expect("hub exited");
    assert_eq!(
        (hr.outcome, hf.load(Ordering::SeqCst)),
        (StopOutcome::StoppedGracefully, true)
    );
}

// --- INV-WJ6: `hub_shutdown_router` loopback peer + Host/Origin guard ---
#[tokio::test]
async fn inv_wj6_shutdown_router_enforces_loopback_only_fail_closed() {
    let denied = (StatusCode::FORBIDDEN, false);
    assert_eq!(post_shutdown(None, None, &[]).await, denied);
    for raw in ["192.168.1.50", "100.64.0.10", "203.0.113.5", "2001:db8::1"] {
        let ip = Some(raw.parse().expect("ip"));
        assert_eq!(post_shutdown(ip, None, &[]).await, denied);
    }
    let remote = SocketAddr::from(([192, 168, 1, 99], 54321));
    assert_eq!(post_shutdown(None, Some(remote), &[]).await, denied);

    let local = SocketAddr::from(([127, 0, 0, 1], 54321));
    for bad_hdrs in [
        &[("origin", "https://evil.example")][..],
        &[("origin", "null")][..],
        &[("host", "evil.example:7742")][..],
    ] {
        assert_eq!(post_shutdown(None, Some(local), bad_hdrs).await, denied);
    }

    let ok_hdrs = [
        ("host", "127.0.0.1:7742"),
        ("origin", "http://127.0.0.1:7742"),
    ];
    for (st, fired) in [
        post_shutdown(None, Some(local), &[]).await,
        post_shutdown(None, Some(local), &ok_hdrs).await,
        post_shutdown(Some(IpAddr::V6(Ipv6Addr::LOCALHOST)), None, &[]).await,
    ] {
        assert!(st.is_success() && fired);
    }
}
