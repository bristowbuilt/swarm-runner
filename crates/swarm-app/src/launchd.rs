//! The Hub as a macOS `launchd` user agent (`swarm-runner service ...`): it runs
//! `swarm-runner hub --port <port>`, which only ever binds `127.0.0.1`. Every `launchctl` call
//! goes through [`LaunchctlRunner`] so the install sequence is testable without touching
//! `launchd`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::client::{HubHttpClient, PROBE_TIMEOUT};
use crate::desktop_support::loopback_base_url;
use crate::error::AppError;

pub const SERVICE_LABEL: &str = "com.swarmrunner.hub";
/// `launchctl bootstrap` attempts before giving up (it races its own teardown).
pub const MAX_BOOTSTRAP_ATTEMPTS: usize = 3;
pub const BOOTSTRAP_RETRY_BACKOFF: Duration = Duration::from_millis(250);
pub const BOOTOUT_POLL_INTERVAL: Duration = Duration::from_millis(100);
pub const BOOTOUT_WAIT_TIMEOUT: Duration = Duration::from_secs(3);

/// What the agent plist says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchdConfig {
    pub label: String,
    pub binary_path: String,
    pub port: u16,
    pub hub_home: String,
    pub log_path: String,
    pub path_env: String,
    pub home_env: String,
}

/// One `launchctl` invocation's result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchctlOutput {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl LaunchctlOutput {
    pub const fn success(&self) -> bool {
        matches!(self.exit_code, Some(0))
    }
}

/// Runs `launchctl` (and sleeps between retries); tests substitute a script.
pub trait LaunchctlRunner {
    fn run(&mut self, args: &[&str]) -> std::io::Result<LaunchctlOutput>;
    fn sleep(&mut self, duration: Duration);
}

/// The real `launchctl`, stdin closed.
#[derive(Debug, Default)]
pub struct SystemLaunchctlRunner;

impl LaunchctlRunner for SystemLaunchctlRunner {
    fn run(&mut self, args: &[&str]) -> std::io::Result<LaunchctlOutput> {
        let out = Command::new("launchctl")
            .args(args)
            .stdin(Stdio::null())
            .output()?;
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

fn unavailable(msg: impl Into<String>) -> AppError {
    AppError::Unavailable(msg.into())
}

fn home_dir() -> Result<PathBuf, AppError> {
    swarm_sandbox::platform::user_home_dir()
        .ok_or_else(|| unavailable("cannot resolve the home directory"))
}

/// `~/Library/LaunchAgents/com.swarmrunner.hub.plist`.
pub fn plist_path() -> Result<PathBuf, AppError> {
    Ok(home_dir()?
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{SERVICE_LABEL}.plist")))
}

/// `<hub_home>/hub.log` (stdout and stderr of the agent).
pub fn service_log_path(hub_home: &Path) -> PathBuf {
    hub_home.join("hub.log")
}

/// Transient folders (temp dirs, T3 sandboxes) that must not end up in a daemon's `PATH`.
pub fn is_transient_daemon_path_entry(entry: &str) -> bool {
    let e = entry.trim();
    e.contains(".t3/userdata")
        || e == "/tmp"
        || e.starts_with("/tmp/")
        || e == "/private/tmp"
        || e.starts_with("/private/tmp/")
        || e.starts_with("/var/folders/")
}

/// The caller's durable `PATH` entries plus the usual user/Homebrew/system bins, de-duplicated,
/// so agent CLIs installed there are found by the daemon.
pub fn augment_daemon_path(current_path: &str, home_dir: &str) -> String {
    let mut entries: Vec<String> = Vec::new();
    let extras = [
        format!("{home_dir}/.bun/bin"),
        format!("{home_dir}/.cargo/bin"),
        format!("{home_dir}/.local/bin"),
        "/opt/homebrew/bin".to_owned(),
        "/opt/homebrew/sbin".to_owned(),
        "/usr/local/bin".to_owned(),
        "/usr/bin".to_owned(),
        "/bin".to_owned(),
    ];
    let current = current_path
        .split(':')
        .map(str::trim)
        .filter(|s| !s.is_empty() && !is_transient_daemon_path_entry(s))
        .map(str::to_owned);
    for entry in current.chain(extras) {
        if !entries.contains(&entry) {
            entries.push(entry);
        }
    }
    entries.join(":")
}

pub fn xml_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

/// The agent plist: run at load, restart only after a crash (a clean exit, such as another
/// healthy Hub already owning the port, is not respawned), 2 s crash throttle.
pub fn render_launchd_plist(cfg: &LaunchdConfig) -> String {
    let label = xml_escape(&cfg.label);
    let binary = xml_escape(&cfg.binary_path);
    let port = cfg.port;
    let hub_home = xml_escape(&cfg.hub_home);
    let log = xml_escape(&cfg.log_path);
    let path_env = xml_escape(&cfg.path_env);
    let home_env = xml_escape(&cfg.home_env);
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{binary}</string>
    <string>hub</string>
    <string>--port</string>
    <string>{port}</string>
    <string>--hub-home</string>
    <string>{hub_home}</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key>
    <string>{path_env}</string>
    <key>HOME</key>
    <string>{home_env}</string>
  </dict>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>
  <key>ThrottleInterval</key>
  <integer>2</integer>
  <key>StandardOutPath</key>
  <string>{log}</string>
  <key>StandardErrorPath</key>
  <string>{log}</string>
</dict>
</plist>
"#
    )
}

/// The `pid = 123` line of `launchctl print gui/<uid>/<label>`.
pub fn parse_launchctl_pid(output: &str) -> Option<u32> {
    output
        .lines()
        .find_map(|line| line.trim().strip_prefix("pid = ")?.trim().parse().ok())
}

/// Transient `launchctl bootstrap` failure (exit 5 / `Input/output error`) worth retrying.
pub fn should_retry_launchctl_bootstrap(
    exit_code: Option<i32>,
    stderr: &str,
    attempt: usize,
    max_attempts: usize,
) -> bool {
    if attempt >= max_attempts || exit_code == Some(0) {
        return false;
    }
    exit_code == Some(5) || stderr.to_ascii_lowercase().contains("input/output error")
}

/// Polls `launchctl print <target>` until the service is unloaded; `false` on timeout.
pub fn wait_for_launchd_bootout(runner: &mut impl LaunchctlRunner, target: &str) -> bool {
    let start = Instant::now();
    let mut waited = Duration::ZERO;
    loop {
        match runner.run(&["print", target]) {
            Ok(out) if !out.success() => return true,
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(%target, %err, "launchctl print failed while waiting for bootout");
                return false;
            }
        }
        let elapsed = start.elapsed().max(waited);
        if elapsed >= BOOTOUT_WAIT_TIMEOUT {
            tracing::warn!(%target, "service still loaded after bootout; continuing");
            return false;
        }
        let pause = BOOTOUT_POLL_INTERVAL.min(BOOTOUT_WAIT_TIMEOUT.saturating_sub(elapsed));
        runner.sleep(pause);
        waited = waited.saturating_add(pause);
    }
}

/// `launchctl enable` then `bootstrap`, retrying the transient exit-5 race.
pub fn bootstrap_launchd_with_retry(
    runner: &mut impl LaunchctlRunner,
    domain: &str,
    target: &str,
    plist: &Path,
) -> Result<(), AppError> {
    if let Err(err) = runner.run(&["enable", target]) {
        tracing::warn!(%target, %err, "launchctl enable failed");
    }
    let plist = plist.to_string_lossy();
    for attempt in 1..=MAX_BOOTSTRAP_ATTEMPTS {
        let boot = runner.run(&["bootstrap", domain, plist.as_ref()])?;
        if boot.success() {
            return Ok(());
        }
        let stderr = boot.stderr.trim();
        if should_retry_launchctl_bootstrap(boot.exit_code, stderr, attempt, MAX_BOOTSTRAP_ATTEMPTS)
        {
            tracing::warn!(attempt, exit = ?boot.exit_code, stderr, "launchctl bootstrap race; retrying");
            runner.sleep(BOOTSTRAP_RETRY_BACKOFF);
            continue;
        }
        return Err(unavailable(format!(
            "launchctl bootstrap failed after {attempt} attempt(s) (exit {:?}): {stderr}",
            boot.exit_code
        )));
    }
    Err(unavailable(format!(
        "launchctl bootstrap failed after {MAX_BOOTSTRAP_ATTEMPTS} attempts"
    )))
}

/// `bootout` -> wait -> `enable` + `bootstrap` -> `kickstart -k` -> pid.
pub fn install_launchd_with_runner(
    runner: &mut impl LaunchctlRunner,
    domain: &str,
    target: &str,
    plist: &Path,
) -> Result<Option<u32>, AppError> {
    if let Err(err) = runner.run(&["bootout", target]) {
        tracing::warn!(%target, %err, "launchctl bootout failed");
    }
    wait_for_launchd_bootout(runner, target);
    bootstrap_launchd_with_retry(runner, domain, target, plist)?;
    match runner.run(&["kickstart", "-k", target]) {
        Ok(kick) if !kick.success() => {
            tracing::warn!(%target, stderr = %kick.stderr.trim(), "launchctl kickstart failed");
        }
        Ok(_) => {}
        Err(err) => tracing::warn!(%target, %err, "launchctl kickstart failed"),
    }
    Ok(query_pid(runner, target))
}

fn query_pid(runner: &mut impl LaunchctlRunner, target: &str) -> Option<u32> {
    let out = runner.run(&["print", target]).ok()?;
    if out.success() {
        parse_launchctl_pid(&out.stdout)
    } else {
        None
    }
}

fn require_macos() -> Result<(), AppError> {
    if cfg!(target_os = "macos") {
        Ok(())
    } else {
        Err(unavailable(
            "`swarm-runner service` is implemented for macOS launchd only",
        ))
    }
}

fn launchd_domain() -> Result<String, AppError> {
    let out = Command::new("id").arg("-u").stdin(Stdio::null()).output()?;
    if !out.status.success() {
        return Err(unavailable("`id -u` failed"));
    }
    Ok(format!(
        "gui/{}",
        String::from_utf8_lossy(&out.stdout).trim()
    ))
}

/// This executable when it is `swarm-runner` / `swarm-runner-desktop`, else `swarm-runner` on
/// `PATH`.
fn service_binary() -> Result<PathBuf, AppError> {
    let names = ["swarm-runner", "swarm-runner-desktop"];
    let current = std::env::current_exe()?;
    let is_ours = current
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| names.contains(&n));
    if is_ours {
        return Ok(current);
    }
    swarm_sandbox::platform::resolve_executable("swarm-runner").ok_or_else(|| {
        unavailable("no `swarm-runner` binary found; install it (cargo install) or the app")
    })
}

/// Writes the agent plist for a Hub on `127.0.0.1:<port>` over `hub_home` and (re)loads it.
pub fn install_service(port: u16, hub_home: &Path) -> Result<ServiceInstallReport, AppError> {
    require_macos()?;
    let home = home_dir()?;
    std::fs::create_dir_all(hub_home)?;
    let plist = plist_path()?;
    if let Some(parent) = plist.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let binary_path = service_binary()?;
    let log_path = service_log_path(hub_home);
    let home_env = home.to_string_lossy().into_owned();
    let path_env = augment_daemon_path(&swarm_sandbox::platform::login_shell_path(), &home_env);
    let xml = render_launchd_plist(&LaunchdConfig {
        label: SERVICE_LABEL.to_owned(),
        binary_path: binary_path.to_string_lossy().into_owned(),
        port,
        hub_home: hub_home.to_string_lossy().into_owned(),
        log_path: log_path.to_string_lossy().into_owned(),
        path_env,
        home_env,
    });
    std::fs::write(&plist, xml)?;
    let domain = launchd_domain()?;
    let target = format!("{domain}/{SERVICE_LABEL}");
    let pid = install_launchd_with_runner(&mut SystemLaunchctlRunner, &domain, &target, &plist)?;
    Ok(ServiceInstallReport {
        label: SERVICE_LABEL.to_owned(),
        plist_path: plist,
        log_path,
        binary_path,
        port,
        pid,
    })
}

/// Unloads the agent and removes its plist; returns the plist path.
pub fn uninstall_service() -> Result<PathBuf, AppError> {
    require_macos()?;
    let target = format!("{}/{SERVICE_LABEL}", launchd_domain()?);
    let mut runner = SystemLaunchctlRunner;
    if let Err(err) = runner.run(&["bootout", &target]) {
        tracing::warn!(%err, "launchctl bootout failed");
    }
    wait_for_launchd_bootout(&mut runner, &target);
    let plist = plist_path()?;
    if plist.is_file() {
        std::fs::remove_file(&plist)?;
    }
    Ok(plist)
}

/// Restarts the agent; with `port`, rewrites the plist for that port first.
pub fn restart_service(port: Option<u16>, hub_home: &Path) -> Result<Option<u32>, AppError> {
    require_macos()?;
    if let Some(port) = port {
        return Ok(install_service(port, hub_home)?.pid);
    }
    let plist = plist_path()?;
    if !plist.is_file() {
        return Err(unavailable(format!(
            "the service is not installed ({} not found); run `swarm-runner service install`",
            plist.display()
        )));
    }
    let domain = launchd_domain()?;
    let target = format!("{domain}/{SERVICE_LABEL}");
    let mut runner = SystemLaunchctlRunner;
    if !runner.run(&["kickstart", "-k", &target])?.success() {
        bootstrap_launchd_with_retry(&mut runner, &domain, &target, &plist)?;
    }
    Ok(query_pid(&mut runner, &target))
}

/// Whether the agent is installed and loaded, and whether a Hub answers on `port`.
pub async fn service_status(port: u16, hub_home: &Path) -> Result<ServiceStatusReport, AppError> {
    let plist = plist_path()?;
    let (launchd_loaded, pid) = if cfg!(target_os = "macos") {
        let target = format!("{}/{SERVICE_LABEL}", launchd_domain()?);
        let out = SystemLaunchctlRunner.run(&["print", &target])?;
        (out.success(), parse_launchctl_pid(&out.stdout))
    } else {
        (false, None)
    };
    let client = HubHttpClient::new(&loopback_base_url(port))?;
    let health_ok = client.probe_health(PROBE_TIMEOUT).await.is_ok();
    Ok(ServiceStatusReport {
        label: SERVICE_LABEL.to_owned(),
        plist_installed: plist.is_file(),
        plist_path: plist,
        launchd_loaded,
        pid,
        port,
        health_ok,
        log_path: service_log_path(hub_home),
    })
}
