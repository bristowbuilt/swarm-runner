//! Agent CLI discovery and health probes.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use swarm_core::ports::DriverKind;
use swarm_core::types::{ModelFamily, classify_model_family};
use swarm_sandbox::platform::{resolve_executable, std_command_with_path};

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// What discovery found for one driver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderHealth {
    pub driver: DriverKind,
    /// Program probed (default binary or custom override).
    pub binary: String,
    /// Resolved executable, `None` when not found.
    pub path: Option<PathBuf>,
    /// First line of `<binary> --version`, when it answered.
    pub version: Option<String>,
    /// Found and answered `--version` successfully.
    pub available: bool,
    /// Model family the provider serves, for cross-family review independence.
    pub family: ModelFamily,
    /// Human-readable status.
    pub detail: String,
}

/// Default program and provider label for each driver.
pub const fn default_binary(driver: DriverKind) -> (&'static str, &'static str) {
    match driver {
        DriverKind::ClaudeCli => ("claude", "claude"),
        DriverKind::CodexCli => ("codex", "codex"),
        DriverKind::PiRpc => ("pi", "pi"),
        DriverKind::Acp => ("agy", "antigravity"),
    }
}

/// Probes `custom_bin` (or the driver's default binary): resolves it on the login `PATH` and runs
/// `--version` with a 5 s limit and stdin closed.
pub fn discover_provider(driver: DriverKind, custom_bin: Option<&str>) -> ProviderHealth {
    let (default_bin, default_label) = default_binary(driver);
    let custom = custom_bin.map(str::trim).filter(|b| !b.is_empty());
    let binary = custom.unwrap_or(default_bin).to_owned();
    let label = custom.map_or(default_label.to_owned(), |bin| {
        Path::new(bin)
            .file_stem()
            .map_or_else(|| bin.to_owned(), |s| s.to_string_lossy().into_owned())
    });
    let family = classify_model_family(&label, "");
    let Some(path) = resolve_executable(&binary) else {
        return ProviderHealth {
            driver,
            detail: format!("`{binary}` not found on PATH"),
            binary,
            path: None,
            version: None,
            available: false,
            family,
        };
    };
    let (version, detail) = match probe_version(&path) {
        Ok(version) => (Some(version), "ok".to_owned()),
        Err(reason) => (None, reason),
    };
    ProviderHealth {
        driver,
        available: version.is_some(),
        binary,
        path: Some(path),
        version,
        family,
        detail,
    }
}

/// Probes the default binary of every driver.
pub fn discover_providers() -> Vec<ProviderHealth> {
    [
        DriverKind::ClaudeCli,
        DriverKind::CodexCli,
        DriverKind::PiRpc,
        DriverKind::Acp,
    ]
    .into_iter()
    .map(|driver| discover_provider(driver, None))
    .collect()
}

fn probe_version(path: &Path) -> Result<String, String> {
    let program = path.to_string_lossy();
    let mut child = std_command_with_path(&program)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| format!("`{program} --version` failed to start: {err}"))?;
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            other => {
                if let Err(err) = child.kill() {
                    tracing::debug!(%err, "version probe already exited");
                }
                let _ = child.wait();
                return Err(match other {
                    Err(err) => format!("`{program} --version` failed: {err}"),
                    Ok(_) => format!("`{program} --version` timed out"),
                });
            }
        }
    };
    let mut out = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        stdout
            .read_to_string(&mut out)
            .map_err(|err| format!("`{program} --version` output unreadable: {err}"))?;
    }
    if !status.success() {
        return Err(format!("`{program} --version` exited with {status}"));
    }
    Ok(out.lines().next().unwrap_or("").trim().to_owned())
}
