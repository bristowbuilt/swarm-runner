//! `swarm-runner eval`: zero-cost longitudinal telemetry rollup over local `.swarm/runs/*/run.db`.

use std::path::PathBuf;
use std::process::ExitCode;

use chrono::Utc;

use crate::adapters::eval::scan_repo_eval_snapshots_with_warnings;
use crate::core::eval::{
    EvalReportOptions, build_eval_report, format_eval_report_table, normalize_workflow_mode_filter,
};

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
pub fn cmd_eval(args: &EvalArgs) -> ExitCode {
    let workflow_mode = match args.workflow_mode.as_deref() {
        Some(raw) => match normalize_workflow_mode_filter(raw) {
            Ok(norm) => Some(norm.to_owned()),
            Err(err) => {
                eprintln!("error: {err}");
                return ExitCode::from(2);
            }
        },
        None => None,
    };

    let (snapshots, warnings) = match scan_repo_eval_snapshots_with_warnings(&args.target) {
        Ok(res) => res,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(2);
        }
    };

    for warning in &warnings {
        eprintln!("warning: {warning}");
    }

    let options = EvalReportOptions {
        by_version: args.by_version,
        workflow_mode,
        since_days: args.since_days,
        last: args.last,
        now_utc: args.since_days.map(|_| Utc::now().to_rfc3339()),
    };
    let report = build_eval_report(&snapshots, options);

    if args.json {
        match serde_json::to_string_pretty(&report) {
            Ok(encoded) => println!("{encoded}"),
            Err(err) => {
                eprintln!("error: failed to serialize eval report: {err}");
                return ExitCode::from(1);
            }
        }
    } else {
        print!("{}", format_eval_report_table(&report));
    }

    ExitCode::SUCCESS
}
