//! Guard against sandboxed `sccache` client processes auto-spawning a poisoned daemon.
//!
//! When `RUSTC_WRAPPER` points to `sccache` inside an enforced OS sandbox with no unsandboxed
//! daemon already listening, `sccache` auto-spawns its server via `setsid()` inside the
//! single-worktree sandbox. That poisoned server then survives process-group teardown and breaks
//! builds in every other worktree with `Operation not permitted`.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use swarm_core::types::SandboxMode;

/// Default loopback TCP port `sccache` listens on when neither `SCCACHE_SERVER_UDS`
/// nor `SCCACHE_SERVER_PORT` is set.
pub const DEFAULT_SCCACHE_PORT: u16 = 4226;

/// Short connect timeout used to probe whether an unsandboxed `sccache` daemon is listening.
const PROBE_TIMEOUT: Duration = Duration::from_millis(50);

/// Bound for best-effort `sccache --start-server` warm-up on Hub startup.
const START_SERVER_TIMEOUT: Duration = Duration::from_secs(3);

/// Bound for `sccache --stop-server` when recycling an unhealthy daemon.
const STOP_SERVER_TIMEOUT: Duration = Duration::from_secs(2);

/// How long to wait for a stopped `sccache` daemon to release its listening socket.
const STOP_WAIT_TIMEOUT: Duration = Duration::from_millis(500);
const STOP_WAIT_POLL: Duration = Duration::from_millis(50);

/// Wrapper environment variables Cargo consults for rustc compiler wrappers.
const WRAPPER_VARS: [&str; 2] = ["RUSTC_WRAPPER", "CARGO_BUILD_RUSTC_WRAPPER"];

/// Resolved client endpoint for a local `sccache` daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SccacheEndpoint {
    Tcp(u16),
    #[cfg(unix)]
    UnixSocket(PathBuf),
}

/// Returns `true` when `wrapper` names an `sccache` executable (bare name or full path,
/// ASCII case-insensitive, stripping trailing `.exe`).
pub fn is_sccache_wrapper(wrapper: &str) -> bool {
    let Some(name) = wrapper
        .trim()
        .split(['/', '\\'])
        .rfind(|seg| !seg.is_empty())
    else {
        return false;
    };
    let stem = name
        .rsplit_once('.')
        .filter(|(_, ext)| ext.eq_ignore_ascii_case("exe"))
        .map_or(name, |(base, _)| base);
    stem.eq_ignore_ascii_case("sccache")
}

/// Resolves the `sccache` daemon endpoint from `env` (`SCCACHE_SERVER_UDS` on Unix, else
/// `SCCACHE_SERVER_PORT`, else `DEFAULT_SCCACHE_PORT`). Returns `None` if `SCCACHE_SERVER_PORT`
/// is set to a non-empty invalid port (fail-closed: cannot prove daemon is reachable).
pub fn sccache_endpoint_from_env(env: &BTreeMap<String, String>) -> Option<SccacheEndpoint> {
    #[cfg(unix)]
    if let Some(path) = env
        .get("SCCACHE_SERVER_UDS")
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(SccacheEndpoint::UnixSocket(PathBuf::from(path)));
    }
    if let Some(raw) = env
        .get("SCCACHE_SERVER_PORT")
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return raw
            .parse::<u16>()
            .ok()
            .filter(|&port| port > 0)
            .map(SccacheEndpoint::Tcp);
    }
    Some(SccacheEndpoint::Tcp(DEFAULT_SCCACHE_PORT))
}

/// Same as [`sccache_endpoint_from_env`], reading `SCCACHE_SERVER_UDS` / `SCCACHE_SERVER_PORT`
/// from the current host process environment.
pub fn sccache_endpoint_from_host_env() -> Option<SccacheEndpoint> {
    let mut env = BTreeMap::new();
    #[cfg(unix)]
    if let Ok(uds) = std::env::var("SCCACHE_SERVER_UDS") {
        env.insert("SCCACHE_SERVER_UDS".to_owned(), uds);
    }
    if let Ok(port) = std::env::var("SCCACHE_SERVER_PORT") {
        env.insert("SCCACHE_SERVER_PORT".to_owned(), port);
    }
    sccache_endpoint_from_env(&env)
}

/// Non-blocking bounded probe (`50ms` timeout) returning `true` iff a daemon is actively
/// accepting connections on `endpoint`.
pub fn probe_sccache_endpoint(endpoint: &SccacheEndpoint) -> bool {
    match endpoint {
        SccacheEndpoint::Tcp(port) => {
            let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, *port));
            TcpStream::connect_timeout(&addr, PROBE_TIMEOUT).is_ok()
        }
        #[cfg(unix)]
        SccacheEndpoint::UnixSocket(path) => {
            use std::os::unix::fs::FileTypeExt;
            let is_socket =
                std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_socket());
            if !is_socket {
                return false;
            }
            let path = path.clone();
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            if std::thread::Builder::new()
                .name("sccache-uds-probe".to_owned())
                .spawn(move || {
                    let ok = std::os::unix::net::UnixStream::connect(&path).is_ok();
                    let _ = tx.send(ok);
                })
                .is_err()
            {
                return false;
            }
            rx.recv_timeout(PROBE_TIMEOUT).unwrap_or(false)
        }
    }
}

/// Returns `true` when `path` sits under `/tmp` on Linux (`bwrap` mounts a fresh `/tmp`
/// inside the sandbox, hiding any host Unix socket placed there).
pub fn is_sandbox_hidden_uds_path(path: &Path, is_linux_bwrap: bool) -> bool {
    is_linux_bwrap && (path == Path::new("/tmp") || path.starts_with("/tmp"))
}

/// Like [`probe_sccache_endpoint`], treating `/tmp` Unix sockets on Linux (`bwrap`) as
/// unreachable from inside an enforced sandbox.
pub fn endpoint_reachable_in_enforced_sandbox(endpoint: &SccacheEndpoint) -> bool {
    #[cfg(unix)]
    if let SccacheEndpoint::UnixSocket(path) = endpoint
        && is_sandbox_hidden_uds_path(path, cfg!(target_os = "linux"))
    {
        return false;
    }
    probe_sccache_endpoint(endpoint)
}

/// Returns `true` iff an `sccache` daemon is reachable using `env`'s endpoint variables.
pub fn sccache_server_is_reachable(env: &BTreeMap<String, String>) -> bool {
    sccache_endpoint_from_env(env).is_some_and(|endpoint| probe_sccache_endpoint(&endpoint))
}

/// Returns `true` iff an `sccache` daemon is reachable from inside an enforced sandbox using
/// `env`'s endpoint variables.
pub fn sccache_server_is_reachable_in_enforced_sandbox(env: &BTreeMap<String, String>) -> bool {
    sccache_endpoint_from_env(env)
        .is_some_and(|endpoint| endpoint_reachable_in_enforced_sandbox(&endpoint))
}

/// Returns `true` iff an `sccache` daemon is reachable using the host process's endpoint vars.
pub fn sccache_server_is_reachable_host() -> bool {
    sccache_endpoint_from_host_env().is_some_and(|endpoint| probe_sccache_endpoint(&endpoint))
}

/// Returns `true` iff an `sccache` daemon is reachable from inside an enforced sandbox using
/// the host process's endpoint variables.
pub fn sccache_server_is_reachable_host_in_enforced_sandbox() -> bool {
    sccache_endpoint_from_host_env()
        .is_some_and(|endpoint| endpoint_reachable_in_enforced_sandbox(&endpoint))
}

/// Pure, deterministic sanitizer for `RUSTC_WRAPPER` / `CARGO_BUILD_RUSTC_WRAPPER` under
/// `sandbox_mode`. Returns `true` if any `sccache` wrapper variable was removed.
///
/// Rules:
/// - If `sandbox_mode != SandboxMode::Enforced`: returns `false` (no-op).
/// - Inspects `"RUSTC_WRAPPER"` and `"CARGO_BUILD_RUSTC_WRAPPER"`: if neither points to
///   `sccache` (per `is_sccache_wrapper`), returns `false` (never strips non-sccache wrappers
///   and never invokes `probe`).
/// - Otherwise calls `probe(env)`. If `true`, keeps the variables and returns `false`.
/// - If `false`, removes every `sccache`-pointing key among `"RUSTC_WRAPPER"` and
///   `"CARGO_BUILD_RUSTC_WRAPPER"` and returns `true`.
pub fn sanitize_sandboxed_sccache_env_with<F>(
    env: &mut BTreeMap<String, String>,
    sandbox_mode: SandboxMode,
    probe: F,
) -> bool
where
    F: FnOnce(&BTreeMap<String, String>) -> bool,
{
    if sandbox_mode != SandboxMode::Enforced {
        return false;
    }
    let matched: Vec<&str> = WRAPPER_VARS
        .into_iter()
        .filter(|key| env.get(*key).is_some_and(|val| is_sccache_wrapper(val)))
        .collect();
    if matched.is_empty() || probe(env) {
        return false;
    }
    for key in matched {
        env.remove(key);
    }
    true
}

/// Production wrapper over [`sanitize_sandboxed_sccache_env_with`] using
/// [`sccache_server_is_reachable_in_enforced_sandbox`].
pub fn sanitize_sandboxed_sccache_env(
    env: &mut BTreeMap<String, String>,
    sandbox_mode: SandboxMode,
) -> bool {
    sanitize_sandboxed_sccache_env_with(
        env,
        sandbox_mode,
        sccache_server_is_reachable_in_enforced_sandbox,
    )
}

#[cfg(unix)]
fn with_durable_temp_env(mut cmd: std::process::Command) -> std::process::Command {
    cmd.env("TMPDIR", crate::platform::durable_temp_dir())
        .env_remove("TEMP")
        .env_remove("TMP");
    cmd
}

#[cfg(not(unix))]
const fn with_durable_temp_env(cmd: std::process::Command) -> std::process::Command {
    cmd
}

/// Builds the unsandboxed `<bin> --start-server` command, setting `SCCACHE_IDLE_TIMEOUT=0`
/// unless already preset so the warmed daemon stays alive across quiet periods, and pinning
/// `TMPDIR` to a durable directory on Unix so the daemon never binds to a transient temp dir.
pub fn start_server_command(bin: &Path, idle_timeout_preset: bool) -> std::process::Command {
    let mut std_cmd = with_durable_temp_env(crate::platform::std_command_for(bin));
    std_cmd
        .arg("--start-server")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if !idle_timeout_preset {
        std_cmd.env("SCCACHE_IDLE_TIMEOUT", "0");
    }
    std_cmd
}

/// Builds the unsandboxed `<bin> --stop-server` command with null stdio and durable temp env.
pub fn stop_server_command(bin: &Path) -> std::process::Command {
    let mut std_cmd = with_durable_temp_env(crate::platform::std_command_for(bin));
    std_cmd
        .arg("--stop-server")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    std_cmd
}

struct ProbeDirGuard(PathBuf);

impl Drop for ProbeDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn run_probe_cmd(std_cmd: std::process::Command, timeout: Duration) -> bool {
    let mut std_cmd = with_durable_temp_env(std_cmd);
    std_cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut cmd = tokio::process::Command::from(std_cmd);
    cmd.kill_on_drop(true);
    matches!(
        tokio::time::timeout(timeout, cmd.status()).await,
        Ok(Ok(status)) if status.success()
    )
}

async fn probe_sccache_daemon_healthy(bin: &Path, path_env: &str) -> bool {
    let mut stats_cmd = crate::platform::std_command_for(bin);
    stats_cmd.arg("--show-stats");
    if !run_probe_cmd(stats_cmd, START_SERVER_TIMEOUT).await {
        return false;
    }
    let Some(rustc) = crate::platform::resolve_executable_in_path("rustc", path_env) else {
        return true;
    };
    let Ok(dir) =
        crate::platform::create_private_dir(&crate::platform::durable_temp_dir(), "sccache-probe")
    else {
        return false;
    };
    let _guard = ProbeDirGuard(dir.clone());
    let src = dir.join("probe.rs");
    let out = dir.join("libprobe.rmeta");
    if std::fs::write(&src, "pub fn _p() {}\n").is_err() {
        return false;
    }
    let mut compile_cmd = crate::platform::std_command_for(bin);
    compile_cmd
        .arg(&rustc)
        .args([
            "--crate-name",
            "sccache_probe",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata",
            "-o",
        ])
        .arg(&out)
        .arg(&src);
    run_probe_cmd(compile_cmd, START_SERVER_TIMEOUT).await
}

/// Best-effort unsandboxed warm-up called at Hub startup: verifies any already-listening
/// `sccache` daemon is actually healthy (restarting it if it fails stats or a tiny rustc probe,
/// e.g. from a dead `TMPDIR` or sandboxed daemon), and otherwise runs `<sccache> --start-server`
/// unsandboxed (bounded by 3s) so subsequent sandboxed turns can reuse the unsandboxed daemon
/// safely. Returns `true` if an unsandboxed daemon is reachable afterward. Never fails the caller.
pub async fn ensure_unsandboxed_sccache_daemon(path_env: &str) -> bool {
    let Some(bin) = crate::platform::resolve_executable_in_path("sccache", path_env) else {
        return sccache_server_is_reachable_host();
    };
    if sccache_server_is_reachable_host() {
        if probe_sccache_daemon_healthy(&bin, path_env).await {
            return true;
        }
        tracing::warn!(
            "existing sccache daemon failed health probe; restarting unsandboxed daemon"
        );
        let mut stop_cmd = tokio::process::Command::from(stop_server_command(&bin));
        stop_cmd.kill_on_drop(true);
        let _ = tokio::time::timeout(STOP_SERVER_TIMEOUT, stop_cmd.status()).await;
        let deadline = tokio::time::Instant::now() + STOP_WAIT_TIMEOUT;
        while sccache_server_is_reachable_host() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(STOP_WAIT_POLL).await;
        }
    }
    let idle_preset = std::env::var_os("SCCACHE_IDLE_TIMEOUT").is_some_and(|v| !v.is_empty());
    let std_cmd = start_server_command(&bin, idle_preset);
    let mut cmd = tokio::process::Command::from(std_cmd);
    cmd.kill_on_drop(true);
    let _ = tokio::time::timeout(START_SERVER_TIMEOUT, cmd.status()).await;
    sccache_server_is_reachable_host()
}
