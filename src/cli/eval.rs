//! `swarm-runner eval`: zero-cost longitudinal telemetry rollup over local `.swarm/runs/*/run.db`.

use std::path::PathBuf;
use std::process::ExitCode;

/// Command-line arguments for `swarm-runner eval`.
#[derive(Debug, Clone, clap::Args)]
pub struct EvalArgs {
    /// Target repository path containing `.swarm/runs/*/run.db`.
    #[arg(long, default_value = ".")]
    pub target: PathBuf,
    /// Group summary cohorts by `swarm_runner_version` (`"unknown"` for unversioned runs).
    #[arg(long)]
    pub by_version: bool,
    /// Filter runs by workflow mode (`standard`, `quick_fix`, `design_iteration`).
    #[arg(long)]
    pub workflow_mode: Option<String>,
    /// Include only runs started within the last N days.
    #[arg(long)]
    pub since_days: Option<u64>,
    /// Keep only the N most recent matching runs.
    #[arg(long)]
    pub last: Option<usize>,
    /// Emit structured JSON (`EvalReport`) to stdout.
    #[arg(long)]
    pub json: bool,
}

/// Entry point for `swarm-runner eval`.
pub fn cmd_eval(_args: &EvalArgs) -> ExitCode {
    eprintln!("error: eval CLI outline pending implementation");
    ExitCode::from(2)
}
