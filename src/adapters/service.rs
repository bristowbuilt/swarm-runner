//! OS daemon lifecycle adapter (`swarm-runner service install|uninstall|status|restart|logs`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde::Serialize;
use tracing::warn;

use crate::adapters::config::default_hub_home;
use crate::adapters::remote_auth::{DEFAULT_BIND_ADDR, update_remote_settings, validate_bind_addr};
use crate::core::remote_auth::is_loopback_ip;
use crate::core::service::{
    BOOTOUT_POLL_INTERVAL_MS, BOOTOUT_WAIT_TIMEOUT_MS, BOOTSTRAP_RETRY_BACKOFF_MS, LaunchdConfig,
    MAX_BOOTSTRAP_ATTEMPTS, SERVICE_LABEL, augment_daemon_path, parse_launchctl_pid,
    render_launchd_plist_with_bind, should_retry_launchctl_bootstrap,
};

/// Captured result of a single `launchctl` subprocess invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchctlOutput {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl LaunchctlOutput {
    /// Returns `true` when `launchctl` exited with status code `0`.
    pub const fn success(&self) -> bool {
        matches!(self.exit_code, Some(0))
    }
}

/// Abstraction over `launchctl` subprocess execution and backoff sleep so teardown polling and
/// bootstrap retries are deterministically testable without mutating host `launchd` state.
pub trait LaunchctlRunner {
    fn run(&mut self, args: &[&str]) -> Result<LaunchctlOutput, String>;
    fn sleep(&mut self, duration: Duration);
}

#[derive(Debug, Default)]
struct SystemLaunchctlRunner;

impl LaunchctlRunner for SystemLaunchctlRunner {
    fn run(&mut self, args: &[&str]) -> Result<LaunchctlOutput, String> {
        let out = Command::new("launchctl")
            .args(args)
            .output()
            .map_err(|err| format!("failed to invoke `launchctl {}`: {err}", args.join(" ")))?;
        Ok(LaunchctlOutput {
            exit_code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }

    fn sleep(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ServiceInstallReport {
    pub label: String,
    pub plist_path: PathBuf,
    pub log_path: PathBuf,
    pub binary_path: PathBuf,
    pub port: u16,
    pub pid: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServiceStatusReport {
    pub label: String,
    pub plist_path: PathBuf,
    pub plist_installed: bool,
    pub launchd_loaded: bool,
    pub pid: Option<u32>,
    pub port: u16,
    pub health_ok: bool,
    pub log_path: PathBuf,
}

pub fn plist_path() -> Result<PathBuf, String> {
    let home = std::env::var("HOME")
        .map_err(|err| format!("HOME environment variable is not set: {err}"))?;
    Ok(PathBuf::from(home)
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{SERVICE_LABEL}.plist")))
}

pub fn service_log_path(hub_home: &Path) -> PathBuf {
    hub_home.join("hub.log")
}

const CLI_BINARY_NAME: &str = "swarm-runner";
const DESKTOP_BINARY_NAME: &str = "swarm-runner-desktop";

const VALID_SERVICE_BINARY_NAMES: &[&str] = &[
    CLI_BINARY_NAME,
    "swarm-runner.exe",
    DESKTOP_BINARY_NAME,
    "swarm-runner-desktop.exe",
];

pub fn is_swarm_runner_cli_binary(path: &Path) -> bool {
    let raw_bytes = path.as_os_str().as_encoded_bytes();
    if matches!(raw_bytes.last(), None | Some(b'/' | b'\\')) {
        return false;
    }
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| VALID_SERVICE_BINARY_NAMES.contains(&name))
}

pub fn validate_service_binary_candidate(path: PathBuf) -> Result<PathBuf, String> {
    if is_swarm_runner_cli_binary(&path) {
        Ok(path)
    } else {
        Err(format!(
            "swarm-runner service binary not found (current executable '{}' is neither `{CLI_BINARY_NAME}` nor `{DESKTOP_BINARY_NAME}`); install Swarm Runner.app or run `cargo install --path .`",
            path.display()
        ))
    }
}

fn resolve_service_binary() -> Result<PathBuf, String> {
    if let Ok(home) = std::env::var("HOME") {
        let cargo_bin = PathBuf::from(home)
            .join(".cargo")
            .join("bin")
            .join(CLI_BINARY_NAME);
        if cargo_bin.is_file() {
            return Ok(cargo_bin);
        }
    }
    if let Some(path_os) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_os) {
            let candidate = dir.join(CLI_BINARY_NAME);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    let current = std::env::current_exe()
        .map_err(|err| format!("failed to resolve current binary path: {err}"))?;
    validate_service_binary_candidate(current)
}

fn current_uid() -> Result<String, String> {
    let out = Command::new("id")
        .arg("-u")
        .output()
        .map_err(|err| format!("failed to run `id -u`: {err}"))?;
    if !out.status.success() {
        return Err("`id -u` returned non-zero status".to_owned());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn launchd_domain() -> Result<String, String> {
    let uid = current_uid()?;
    Ok(format!("gui/{uid}"))
}

fn launchd_target() -> Result<String, String> {
    Ok(format!("{}/{SERVICE_LABEL}", launchd_domain()?))
}

pub fn install_service(
    port: u16,
    hub_home_override: Option<PathBuf>,
) -> Result<ServiceInstallReport, String> {
    install_service_with_bind(port, hub_home_override, None)
}

pub fn install_service_with_bind(
    port: u16,
    hub_home_override: Option<PathBuf>,
    bind_addr_override: Option<String>,
) -> Result<ServiceInstallReport, String> {
    if !cfg!(target_os = "macos") {
        return Err(
            "persistent `swarm-runner service` install is currently implemented for macOS launchd"
                .to_owned(),
        );
    }

    let validated_bind = match bind_addr_override {
        Some(raw) => Some(validate_bind_addr(&raw).map_err(|err| err.to_string())?),
        None => None,
    };

    let home_env = std::env::var("HOME")
        .map_err(|err| format!("HOME environment variable is not set: {err}"))?;
    let hub_home = hub_home_override.unwrap_or_else(default_hub_home);
    fs::create_dir_all(&hub_home)
        .map_err(|err| format!("failed to create hub home '{}': {err}", hub_home.display()))?;

    let effective_bind = validated_bind.as_deref().unwrap_or(DEFAULT_BIND_ADDR);
    if !is_loopback_ip(effective_bind) {
        update_remote_settings(&hub_home, Some(true), Some(effective_bind))
            .map_err(|err| format!("failed to persist remote config: {err}"))?;
    } else if validated_bind.is_some() {
        update_remote_settings(&hub_home, Some(false), Some(effective_bind))
            .map_err(|err| format!("failed to persist remote config: {err}"))?;
    }

    let plist = plist_path()?;
    if let Some(parent) = plist.parent() {
        fs::create_dir_all(parent).map_err(|err| {
            format!(
                "failed to create LaunchAgents directory '{}': {err}",
                parent.display()
            )
        })?;
    }

    let binary_path = resolve_service_binary()?;
    let log_path = service_log_path(&hub_home);
    let current_path = std::env::var("PATH").unwrap_or_default();
    let path_env = augment_daemon_path(&current_path, &home_env);

    let xml = render_launchd_plist_with_bind(
        &LaunchdConfig {
            label: SERVICE_LABEL.to_owned(),
            binary_path: binary_path.to_string_lossy().into_owned(),
            port,
            hub_home: hub_home.to_string_lossy().into_owned(),
            log_path: log_path.to_string_lossy().into_owned(),
            path_env,
            home_env,
        },
        validated_bind.as_deref(),
    );
    fs::write(&plist, xml)
        .map_err(|err| format!("failed to write plist '{}': {err}", plist.display()))?;

    let domain = launchd_domain()?;
    let target = launchd_target()?;
    let mut runner = SystemLaunchctlRunner;
    let pid = install_launchd_with_runner(&mut runner, &domain, &target, &plist)?;
    Ok(ServiceInstallReport {
        label: SERVICE_LABEL.to_owned(),
        plist_path: plist,
        log_path,
        binary_path,
        port,
        pid,
    })
}

/// Polls `launchctl print <target>` every [`BOOTOUT_POLL_INTERVAL_MS`] up to
/// [`BOOTOUT_WAIT_TIMEOUT_MS`] until `launchd` reports the service is unloaded (non-zero status).
///
/// Returns `true` when the service is observed unloaded before the timeout expires, or `false` if
/// it remained loaded through the full timeout window.
pub fn wait_for_launchd_bootout(runner: &mut impl LaunchctlRunner, target: &str) -> bool {
    let poll_interval = Duration::from_millis(BOOTOUT_POLL_INTERVAL_MS);
    let timeout = Duration::from_millis(BOOTOUT_WAIT_TIMEOUT_MS);
    let start = Instant::now();
    let mut simulated_waited = Duration::ZERO;

    loop {
        match runner.run(&["print", target]) {
            Ok(out) if !out.success() => return true,
            Ok(_) => {}
            Err(err) => {
                warn!(%target, "launchctl print probe failed while waiting for bootout: {err}");
                return false;
            }
        }

        let elapsed = start.elapsed().max(simulated_waited);
        if elapsed >= timeout {
            warn!(
                %target,
                timeout_ms = BOOTOUT_WAIT_TIMEOUT_MS,
                "timed out waiting for launchctl bootout to unload service; continuing"
            );
            return false;
        }

        let remaining = timeout.saturating_sub(elapsed);
        let sleep_for = poll_interval.min(remaining);
        runner.sleep(sleep_for);
        simulated_waited = simulated_waited.saturating_add(sleep_for);
    }
}

/// Runs `launchctl enable <target>` followed by `launchctl bootstrap <domain> <plist>` with
/// bounded retries for transient macOS exit code `5` (`Input/output error`) races.
pub fn bootstrap_launchd_with_retry(
    runner: &mut impl LaunchctlRunner,
    domain: &str,
    target: &str,
    plist: &Path,
) -> Result<(), String> {
    let _ = runner.run(&["enable", target]);
    let plist_str = plist.to_string_lossy();
    let backoff = Duration::from_millis(BOOTSTRAP_RETRY_BACKOFF_MS);

    for attempt in 1..=MAX_BOOTSTRAP_ATTEMPTS {
        let boot = runner.run(&["bootstrap", domain, plist_str.as_ref()])?;
        if boot.success() {
            return Ok(());
        }

        let stderr_trimmed = boot.stderr.trim();
        if should_retry_launchctl_bootstrap(
            boot.exit_code,
            stderr_trimmed,
            attempt,
            MAX_BOOTSTRAP_ATTEMPTS,
        ) {
            warn!(
                %domain,
                %target,
                attempt,
                max_attempts = MAX_BOOTSTRAP_ATTEMPTS,
                exit_code = ?boot.exit_code,
                stderr = %stderr_trimmed,
                "transient launchctl bootstrap failure; backing off before retry"
            );
            runner.sleep(backoff);
            continue;
        }

        return Err(format!(
            "launchctl bootstrap failed after {attempt} attempt(s) (exit {:?}): {stderr_trimmed}",
            boot.exit_code
        ));
    }

    Err(format!(
        "launchctl bootstrap failed after {MAX_BOOTSTRAP_ATTEMPTS} attempts"
    ))
}

/// Executes the full macOS `launchd` install sequence (`bootout` -> settle poll -> `enable` ->
/// retryable `bootstrap` -> `kickstart -k` -> PID query) through `runner`.
pub fn install_launchd_with_runner(
    runner: &mut impl LaunchctlRunner,
    domain: &str,
    target: &str,
    plist: &Path,
) -> Result<Option<u32>, String> {
    // Unload any previous definition cleanly and wait for launchd teardown to settle.
    let _ = runner.run(&["bootout", target]);
    let _ = wait_for_launchd_bootout(runner, target);

    bootstrap_launchd_with_retry(runner, domain, target, plist)?;

    if let Ok(kick) = runner.run(&["kickstart", "-k", target])
        && !kick.success()
    {
        warn!(
            %target,
            exit_code = ?kick.exit_code,
            stderr = %kick.stderr.trim(),
            "launchctl kickstart -k returned non-zero status after bootstrap"
        );
    }

    Ok(query_launchd_pid_with_runner(runner, target).ok().flatten())
}

pub fn uninstall_service() -> Result<PathBuf, String> {
    if !cfg!(target_os = "macos") {
        return Err("`swarm-runner service` is currently implemented for macOS launchd".to_owned());
    }
    let target = launchd_target()?;
    let mut runner = SystemLaunchctlRunner;
    let _ = runner.run(&["bootout", &target]);
    let _ = wait_for_launchd_bootout(&mut runner, &target);
    let plist = plist_path()?;
    if plist.is_file() {
        fs::remove_file(&plist)
            .map_err(|err| format!("failed to remove plist '{}': {err}", plist.display()))?;
    }
    Ok(plist)
}

pub fn restart_service() -> Result<Option<u32>, String> {
    if !cfg!(target_os = "macos") {
        return Err("`swarm-runner service` is currently implemented for macOS launchd".to_owned());
    }
    let plist = plist_path()?;
    if !plist.is_file() {
        return Err(format!(
            "service is not installed ({} not found); run `swarm-runner service install` first",
            plist.display()
        ));
    }
    let domain = launchd_domain()?;
    let target = launchd_target()?;
    let mut runner = SystemLaunchctlRunner;
    let kick = runner.run(&["kickstart", "-k", &target])?;
    if !kick.success() {
        bootstrap_launchd_with_retry(&mut runner, &domain, &target, &plist)
            .map_err(|err| format!("launchctl restart failed: {err}"))?;
    }
    Ok(query_launchd_pid_with_runner(&mut runner, &target)
        .ok()
        .flatten())
}

pub async fn service_status(
    port: u16,
    hub_home_override: Option<PathBuf>,
) -> Result<ServiceStatusReport, String> {
    let plist = plist_path()?;
    let plist_installed = plist.is_file();
    let hub_home = hub_home_override.unwrap_or_else(default_hub_home);
    let log_path = service_log_path(&hub_home);

    let (launchd_loaded, pid) = if cfg!(target_os = "macos") {
        let target = launchd_target()?;
        match query_launchd_pid(&target) {
            Ok(maybe_pid) => (true, maybe_pid),
            Err(_) => (false, None),
        }
    } else {
        (false, None)
    };

    let health_ok = probe_health(port).await;
    Ok(ServiceStatusReport {
        label: SERVICE_LABEL.to_owned(),
        plist_path: plist,
        plist_installed,
        launchd_loaded,
        pid,
        port,
        health_ok,
        log_path,
    })
}

pub fn read_service_logs(
    hub_home_override: Option<PathBuf>,
    lines: usize,
) -> Result<(PathBuf, String), String> {
    let hub_home = hub_home_override.unwrap_or_else(default_hub_home);
    let log_path = service_log_path(&hub_home);
    if !log_path.is_file() {
        return Ok((log_path, String::new()));
    }
    let raw = fs::read_to_string(&log_path)
        .map_err(|err| format!("failed to read '{}': {err}", log_path.display()))?;
    let all: Vec<&str> = raw.lines().collect();
    let start = all.len().saturating_sub(lines.max(1));
    Ok((log_path, all[start..].join("\n")))
}

fn query_launchd_pid_with_runner(
    runner: &mut impl LaunchctlRunner,
    target: &str,
) -> Result<Option<u32>, String> {
    let out = runner.run(&["print", target])?;
    if !out.success() {
        return Err("service not loaded".to_owned());
    }
    Ok(parse_launchctl_pid(&out.stdout))
}

fn query_launchd_pid(target: &str) -> Result<Option<u32>, String> {
    let mut runner = SystemLaunchctlRunner;
    query_launchd_pid_with_runner(&mut runner, target)
}

async fn probe_health(port: u16) -> bool {
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
    else {
        return false;
    };
    let url = format!("http://127.0.0.1:{port}/health");
    client
        .get(url)
        .send()
        .await
        .is_ok_and(|resp| resp.status().is_success())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{is_swarm_runner_cli_binary, validate_service_binary_candidate};

    #[test]
    fn service_binary_validation_accepts_cli_and_desktop_binaries() {
        for raw in [
            "/Users/dev/.cargo/bin/swarm-runner",
            "/Users/dev/.cargo/bin/swarm-runner.exe",
            "/Applications/Swarm Runner.app/Contents/MacOS/swarm-runner-desktop",
            "C:/Program Files/Swarm Runner/swarm-runner-desktop.exe",
            "swarm-runner",
            "swarm-runner-desktop",
        ] {
            let candidate = PathBuf::from(raw);
            assert!(
                is_swarm_runner_cli_binary(&candidate),
                "expected '{raw}' to be accepted"
            );
            assert_eq!(
                validate_service_binary_candidate(candidate.clone()),
                Ok(candidate)
            );
        }
    }

    #[test]
    fn service_binary_validation_rejects_unrelated_and_malformed_candidates() {
        for raw in [
            "/bin/sh",
            "/bin/echo",
            "foo-gui",
            "/usr/local/bin/swarm-runner-gui",
            "/tmp/swarm-runner.sh",
            "/tmp/swarm-runner.bak",
            "/tmp/swarm-runner-desktop.sh",
            "/tmp/my-swarm-runner",
            "",
            "/",
            ".",
            "..",
            "/tmp/swarm-runner/",
            "/tmp/swarm-runner-desktop/",
            "C:\\tmp\\swarm-runner\\",
        ] {
            let candidate = PathBuf::from(raw);
            assert!(
                !is_swarm_runner_cli_binary(&candidate),
                "expected '{raw}' to be rejected"
            );
            let err = validate_service_binary_candidate(candidate);
            assert!(err.is_err(), "expected Err for '{raw}'");
            if let Err(msg) = err {
                assert!(msg.contains("swarm-runner"));
                assert!(msg.contains("swarm-runner-desktop"));
            }
        }
    }
}
