//! Agent CLI discovery and health probes.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use swarm_core::config::EnvConfig;
use swarm_core::ports::DriverKind;
use swarm_sandbox::platform::{resolve_executable_in_path, std_command_with_path};
use swarm_sandbox::{ChildEnvKind, declared_env, declared_path};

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
///
/// Model families are not guessed from binary names here: they come only from the resolved
/// `(provider, model)` config pairs via `swarm_core::types::classify_model_family`.
pub fn discover_provider(driver: DriverKind, custom_bin: Option<&str>) -> ProviderHealth {
    discover_provider_with_env(driver, custom_bin, &EnvConfig::default())
}

/// Like [`discover_provider`], resolving the binary on `declared_path(&env_cfg.path)` and
/// running `--version` in the declared agent environment (`[env].path` + `[env].passthrough`).
pub fn discover_provider_with_env(
    driver: DriverKind,
    custom_bin: Option<&str>,
    env_cfg: &EnvConfig,
) -> ProviderHealth {
    let (default_bin, _label) = default_binary(driver);
    let custom = custom_bin.map(str::trim).filter(|b| !b.is_empty());
    let binary = custom.unwrap_or(default_bin).to_owned();
    let env = declared_env(ChildEnvKind::Agent, env_cfg, &BTreeMap::new());
    let search_path = env
        .get("PATH")
        .cloned()
        .unwrap_or_else(|| declared_path(&env_cfg.path));
    let Some(path) = resolve_executable_in_path(&binary, &search_path) else {
        return ProviderHealth {
            driver,
            detail: format!("`{binary}` not found on PATH"),
            binary,
            path: None,
            version: None,
            available: false,
        };
    };
    let (version, detail) = match probe_version(&path, &env) {
        Ok(version) => (Some(version), "ok".to_owned()),
        Err(reason) => (None, reason),
    };
    ProviderHealth {
        driver,
        available: version.is_some(),
        binary,
        path: Some(path),
        version,
        detail,
    }
}

/// Probes the default binary of every driver.
pub fn discover_providers() -> Vec<ProviderHealth> {
    discover_providers_with_env(&EnvConfig::default())
}

/// Probes the default binary of every driver using owner `[env].path` and `[env].passthrough`.
pub fn discover_providers_with_env(env_cfg: &EnvConfig) -> Vec<ProviderHealth> {
    [
        DriverKind::ClaudeCli,
        DriverKind::CodexCli,
        DriverKind::PiRpc,
        DriverKind::Acp,
    ]
    .into_iter()
    .map(|driver| discover_provider_with_env(driver, None, env_cfg))
    .collect()
}

fn probe_version(path: &Path, env: &BTreeMap<String, String>) -> Result<String, String> {
    let program = path.to_string_lossy();
    let mut cmd = std_command_with_path(&program);
    cmd.env_clear().envs(env);
    let mut child = cmd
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
