//! Host-level engine settings (owner-trusted; never read from a repository).

use std::path::PathBuf;
use std::time::Duration;

use swarm_core::ports::DriverKind;
use swarm_drivers::recovery::RecoveryPolicy;
use swarm_git::WorkspaceRoot;

use crate::error::EngineError;

/// Default stall watchdog for one agent turn.
pub(crate) const DEFAULT_TURN_TIMEOUT: Duration = Duration::from_secs(45 * 60);

/// Engine configuration.
#[derive(Debug, Clone)]
pub struct EngineOptions {
    /// `~/.swarm-runner`: `hub.db`, `runs/<run-id>/run.db`, `runtime-scratch/`.
    pub hub_home: PathBuf,
    /// Where run worktrees live (`~/.swarm-runner/workspaces`).
    pub workspace_root: WorkspaceRoot,
    /// Owner config layer; `None` means `~/.swarm-runner/config.toml`.
    pub global_config_path: Option<PathBuf>,
    /// Drivers with a healthy binary; `None` probes the host at each launch.
    pub available_drivers: Option<Vec<DriverKind>>,
    /// Stall watchdog per agent turn.
    pub turn_timeout: Duration,
    /// Per check command limit (`Duration::ZERO` = the `CheckRunner` default).
    pub check_timeout: Duration,
    pub recovery: RecoveryPolicy,
    /// Spec test command for red tests and locked spec runs; `None` derives it from the jigs.
    pub spec_test_command: Option<Vec<String>>,
    /// Program + args agent CLIs launch as their stdio MCP server; `None` is
    /// `<current exe> mcp-bridge`.
    pub mcp_bridge_command: Option<Vec<String>>,
    /// Resume every unfinished run on open (`true`). Commands that only read or settle state
    /// open with `false`, so they never start (and then kill) agent turns.
    pub resume_runs: bool,
}

impl EngineOptions {
    /// Options rooted at `hub_home` (workspaces in `<hub_home>/workspaces`).
    pub fn new(hub_home: impl Into<PathBuf>) -> Self {
        let hub_home = hub_home.into();
        Self {
            workspace_root: WorkspaceRoot::from_path(hub_home.join("workspaces")),
            hub_home,
            global_config_path: None,
            available_drivers: None,
            turn_timeout: DEFAULT_TURN_TIMEOUT,
            check_timeout: Duration::ZERO,
            recovery: RecoveryPolicy::default(),
            spec_test_command: None,
            mcp_bridge_command: None,
            resume_runs: true,
        }
    }

    /// Options for the owner's real Hub home (`~/.swarm-runner`).
    pub fn default_home() -> Result<Self, EngineError> {
        let home = swarm_sandbox::platform::user_home_dir()
            .ok_or_else(|| EngineError::Preflight("cannot resolve home directory".to_owned()))?;
        Ok(Self::new(home.join(".swarm-runner")))
    }

    pub(crate) fn bridge_command(&self) -> Result<Vec<String>, EngineError> {
        if let Some(cmd) = &self.mcp_bridge_command {
            return Ok(cmd.clone());
        }
        let exe = std::env::current_exe()?;
        Ok(vec![
            exe.to_string_lossy().into_owned(),
            "mcp-bridge".to_owned(),
        ])
    }
}

const PYTHON_TESTS: &str = "if python3 -c \"import pytest\" 2>/dev/null; then exec python3 -m pytest -q; else exec python3 -B -m unittest discover -s . -v; fi";

/// The spec test command implied by the run's jigs (first jig with a known runner).
pub(crate) fn default_test_command(jig_ids: &[String]) -> Option<Vec<String>> {
    let argv: &[&str] = jig_ids.iter().find_map(|id| match id.as_str() {
        "rust" => Some(&["cargo", "test", "--quiet", "--color", "never"][..]),
        // Same fallback as `packs/jigs/python/check`: pytest when installed, else unittest.
        "python" => Some(&["sh", "-c", PYTHON_TESTS][..]),
        "typescript" => Some(&["npm", "test", "--silent"][..]),
        _ => None,
    })?;
    Some(argv.iter().map(|s| (*s).to_owned()).collect())
}
