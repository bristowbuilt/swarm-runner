//! Tests for the `sccache` daemon guard under enforced OS sandboxes.

use std::collections::BTreeMap;
use std::net::TcpListener;
#[cfg(unix)]
use std::path::PathBuf;

use swarm_core::types::SandboxMode;
use swarm_sandbox::sccache::{
    DEFAULT_SCCACHE_PORT, SccacheEndpoint, is_sccache_wrapper, sanitize_sandboxed_sccache_env,
    sanitize_sandboxed_sccache_env_with, sccache_endpoint_from_env, sccache_server_is_reachable,
};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use swarm_sandbox::{ResolvedSandboxBackend, build_sandboxed_command_with_env, detect_backend};

use crate::support::R;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::support::{path_str, policy, strs};

fn env_map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

fn unused_loopback_port() -> R<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}

#[test]
fn is_sccache_wrapper_matches_bare_full_and_windows_paths() {
    for yes in [
        "sccache",
        " sccache ",
        "/opt/homebrew/bin/sccache",
        "/usr/local/bin/SCCACHE",
        r"C:\tools\SCCACHE.EXE",
        r"C:\tools\sccache.exe",
    ] {
        assert!(is_sccache_wrapper(yes), "expected match for {yes:?}");
    }
    for no in [
        "",
        "   ",
        "/usr/bin/rustc",
        "/usr/bin/ccache",
        "/usr/bin/sccache-wrapper",
        ".exe",
        "sccache.foo.exe",
    ] {
        assert!(!is_sccache_wrapper(no), "expected rejection for {no:?}");
    }
}

#[test]
fn endpoint_resolution_respects_uds_port_default_and_rejects_invalid_port() {
    assert_eq!(
        sccache_endpoint_from_env(&BTreeMap::new()),
        Some(SccacheEndpoint::Tcp(DEFAULT_SCCACHE_PORT))
    );
    assert_eq!(
        sccache_endpoint_from_env(&env_map(&[("SCCACHE_SERVER_PORT", " 5123 ")])),
        Some(SccacheEndpoint::Tcp(5123))
    );
    assert_eq!(
        sccache_endpoint_from_env(&env_map(&[("SCCACHE_SERVER_PORT", "abc")])),
        None
    );
    assert_eq!(
        sccache_endpoint_from_env(&env_map(&[("SCCACHE_SERVER_PORT", "0")])),
        None
    );
    assert_eq!(
        sccache_endpoint_from_env(&env_map(&[("SCCACHE_SERVER_PORT", "  ")])),
        Some(SccacheEndpoint::Tcp(DEFAULT_SCCACHE_PORT))
    );
    #[cfg(unix)]
    assert_eq!(
        sccache_endpoint_from_env(&env_map(&[
            ("SCCACHE_SERVER_UDS", "/tmp/sccache.sock"),
            ("SCCACHE_SERVER_PORT", "5123"),
        ])),
        Some(SccacheEndpoint::UnixSocket(PathBuf::from(
            "/tmp/sccache.sock"
        )))
    );
}

#[test]
fn enforced_sandbox_strips_unreachable_sccache_and_keeps_reachable_and_non_sccache() -> R {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let live_port = listener.local_addr()?.port().to_string();
    let mut reachable_env = env_map(&[
        ("RUSTC_WRAPPER", "/opt/homebrew/bin/sccache"),
        ("CARGO_BUILD_RUSTC_WRAPPER", "sccache"),
        ("SCCACHE_SERVER_PORT", &live_port),
    ]);
    assert!(sccache_server_is_reachable(&reachable_env));
    assert!(!sanitize_sandboxed_sccache_env(
        &mut reachable_env,
        SandboxMode::Enforced
    ));
    assert!(reachable_env.contains_key("RUSTC_WRAPPER"));
    assert!(reachable_env.contains_key("CARGO_BUILD_RUSTC_WRAPPER"));

    drop(listener);
    let dead_port = unused_loopback_port()?.to_string();
    let mut dead_enforced = env_map(&[
        ("RUSTC_WRAPPER", "/opt/homebrew/bin/sccache"),
        ("CARGO_BUILD_RUSTC_WRAPPER", "sccache"),
        ("SCCACHE_SERVER_PORT", &dead_port),
    ]);
    assert!(!sccache_server_is_reachable(&dead_enforced));
    assert!(sanitize_sandboxed_sccache_env(
        &mut dead_enforced,
        SandboxMode::Enforced
    ));
    assert!(!dead_enforced.contains_key("RUSTC_WRAPPER"));
    assert!(!dead_enforced.contains_key("CARGO_BUILD_RUSTC_WRAPPER"));

    let mut dead_off = env_map(&[
        ("RUSTC_WRAPPER", "/opt/homebrew/bin/sccache"),
        ("CARGO_BUILD_RUSTC_WRAPPER", "sccache"),
        ("SCCACHE_SERVER_PORT", &dead_port),
    ]);
    assert!(!sanitize_sandboxed_sccache_env(
        &mut dead_off,
        SandboxMode::Off
    ));
    assert!(dead_off.contains_key("RUSTC_WRAPPER"));
    assert!(dead_off.contains_key("CARGO_BUILD_RUSTC_WRAPPER"));

    let mut custom_wrapper = env_map(&[("RUSTC_WRAPPER", "/usr/bin/custom-wrapper")]);
    let mut probed = false;
    assert!(!sanitize_sandboxed_sccache_env_with(
        &mut custom_wrapper,
        SandboxMode::Enforced,
        |_| {
            probed = true;
            false
        }
    ));
    assert!(!probed, "non-sccache wrapper must not trigger probe");
    assert_eq!(
        custom_wrapper.get("RUSTC_WRAPPER").map(String::as_str),
        Some("/usr/bin/custom-wrapper")
    );
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn build_sandboxed_command_with_env_strips_unreachable_sccache_in_enforced_mode() -> R {
    if detect_backend() == ResolvedSandboxBackend::Off {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let wt = path_str(dir.path())?;
    let p = policy(SandboxMode::Enforced, &wt, false);
    let args = strs(&["-c", "true"]);

    let dead_port = unused_loopback_port()?.to_string();
    let dead_env = env_map(&[
        ("RUSTC_WRAPPER", "/opt/homebrew/bin/sccache"),
        ("CARGO_BUILD_RUSTC_WRAPPER", "sccache"),
        ("SCCACHE_SERVER_PORT", &dead_port),
    ]);
    let prepared_dead =
        build_sandboxed_command_with_env(&p, "/bin/sh", &args, dir.path(), &dead_env)?;
    assert!(!prepared_dead.env_keys.iter().any(|k| k == "RUSTC_WRAPPER"));
    assert!(
        !prepared_dead
            .env_keys
            .iter()
            .any(|k| k == "CARGO_BUILD_RUSTC_WRAPPER")
    );

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let live_port = listener.local_addr()?.port().to_string();
    let live_env = env_map(&[
        ("RUSTC_WRAPPER", "/opt/homebrew/bin/sccache"),
        ("CARGO_BUILD_RUSTC_WRAPPER", "sccache"),
        ("SCCACHE_SERVER_PORT", &live_port),
    ]);
    let prepared_live =
        build_sandboxed_command_with_env(&p, "/bin/sh", &args, dir.path(), &live_env)?;
    assert!(prepared_live.env_keys.iter().any(|k| k == "RUSTC_WRAPPER"));
    assert!(
        prepared_live
            .env_keys
            .iter()
            .any(|k| k == "CARGO_BUILD_RUSTC_WRAPPER")
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn unix_socket_probe_accepts_live_listener_and_rejects_missing_or_regular_file() -> R {
    use std::os::unix::net::UnixListener;
    use swarm_sandbox::sccache::probe_sccache_endpoint;

    let dir = tempfile::tempdir()?;
    let sock_path = dir.path().join("sccache.sock");
    let listener = UnixListener::bind(&sock_path)?;
    assert!(probe_sccache_endpoint(&SccacheEndpoint::UnixSocket(
        sock_path.clone()
    )));
    drop(listener);
    let _ = std::fs::remove_file(&sock_path);
    assert!(!probe_sccache_endpoint(&SccacheEndpoint::UnixSocket(
        sock_path
    )));

    let regular = dir.path().join("not-a-socket");
    std::fs::write(&regular, b"hello")?;
    assert!(!probe_sccache_endpoint(&SccacheEndpoint::UnixSocket(
        regular
    )));
    Ok(())
}

#[test]
fn start_server_command_sets_zero_idle_timeout_unless_preset() {
    use std::ffi::OsStr;
    use std::path::Path;
    use swarm_sandbox::sccache::start_server_command;

    let bin = Path::new("/usr/local/bin/sccache");
    let default_cmd = start_server_command(bin, false);
    assert!(
        default_cmd
            .get_envs()
            .any(|(k, v)| k == OsStr::new("SCCACHE_IDLE_TIMEOUT") && v == Some(OsStr::new("0"))),
        "expected SCCACHE_IDLE_TIMEOUT=0 when not preset"
    );
    #[cfg(unix)]
    {
        let tmpdir = default_cmd
            .get_envs()
            .find_map(|(k, v)| (k == OsStr::new("TMPDIR")).then_some(v))
            .flatten()
            .and_then(OsStr::to_str);
        assert!(
            tmpdir.is_some_and(|p| !swarm_sandbox::platform::is_transient_temp_dir(p)),
            "expected durable TMPDIR on start_server_command, got {tmpdir:?}"
        );
        for removed in ["TEMP", "TMP"] {
            assert!(
                default_cmd
                    .get_envs()
                    .any(|(k, v)| k == OsStr::new(removed) && v.is_none()),
                "expected {removed} to be cleared on start_server_command"
            );
        }
    }

    let preset_cmd = start_server_command(bin, true);
    assert!(
        !preset_cmd
            .get_envs()
            .any(|(k, _)| k == OsStr::new("SCCACHE_IDLE_TIMEOUT")),
        "expected SCCACHE_IDLE_TIMEOUT to remain unset when preset"
    );
}

#[test]
fn linux_bwrap_treats_tmp_uds_as_hidden_in_enforced_sandbox() {
    use std::path::Path;
    use swarm_sandbox::sccache::is_sandbox_hidden_uds_path;

    for hidden in ["/tmp", "/tmp/sccache.sock", "/tmp/nested/s.sock"] {
        assert!(
            is_sandbox_hidden_uds_path(Path::new(hidden), true),
            "expected {hidden} hidden under linux bwrap"
        );
        assert!(
            !is_sandbox_hidden_uds_path(Path::new(hidden), false),
            "expected {hidden} visible outside linux bwrap"
        );
    }
    for visible in ["/tmp2/sccache.sock", "/run/user/1000/sccache.sock"] {
        assert!(
            !is_sandbox_hidden_uds_path(Path::new(visible), true),
            "expected {visible} visible under linux bwrap"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn linux_enforced_sandbox_rejects_live_tmp_uds_listener() -> R {
    use std::os::unix::net::UnixListener;
    use swarm_sandbox::sccache::{endpoint_reachable_in_enforced_sandbox, probe_sccache_endpoint};

    let dir = tempfile::tempdir()?;
    let sock_path = dir.path().join("sccache.sock");
    let _listener = UnixListener::bind(&sock_path)?;
    let ep = SccacheEndpoint::UnixSocket(sock_path);
    assert!(probe_sccache_endpoint(&ep));
    assert!(!endpoint_reachable_in_enforced_sandbox(&ep));
    Ok(())
}
