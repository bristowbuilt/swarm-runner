use std::path::Path;
use std::process::ExitCode;

use crate::adapters::config::load_or_detect_project_config;
use crate::adapters::jigs::{CheckStatus, run_check_suite_with_mode};
use crate::adapters::packs_loader::PacksLoader;
use crate::core::check_mode::CheckMode;

pub(super) fn cmd_check(
    target: &Path,
    base: Option<&str>,
    run_jigs: bool,
    mode_raw: &str,
    as_json: bool,
) -> ExitCode {
    let mode = match CheckMode::parse(mode_raw) {
        Ok(m) => m,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(2);
        }
    };
    let config = match load_or_detect_project_config(target) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(2);
        }
    };
    let packs = PacksLoader::default_from_env_or_cwd();
    let report = run_check_suite_with_mode(target, &config, &packs, base, &[], run_jigs, mode);

    if as_json {
        if let Ok(text) = serde_json::to_string_pretty(&report) {
            println!("{text}");
        }
    } else {
        println!(
            "swarm-runner check ({}): {:?}",
            report.mode.as_str(),
            report.status
        );
        for finding in &report.static_findings {
            println!(
                "  [{:?}] {}:{} — {}",
                finding.kind, finding.path, finding.line, finding.message
            );
        }
        for g in &report.blast_radius.oversized_files_grown {
            println!(
                "  [advisory] {} grew from {} to {} lines (max_file_lines = {})",
                g.path, g.before_lines, g.after_lines, g.max_file_lines
            );
        }
        for lock_err in &report.locked_spec_violations {
            println!("  [LOCKED_SPEC] {lock_err}");
        }
        for step in &report.jig_steps {
            println!(
                "  [{}] {:?} (exit {})",
                step.name, step.status, step.exit_code
            );
            if step.status != CheckStatus::Pass && !step.output.is_empty() {
                for line in step.output.lines() {
                    println!("    {line}");
                }
            }
        }
    }

    match report.status {
        CheckStatus::Pass => ExitCode::SUCCESS,
        CheckStatus::CodeFailure => ExitCode::from(1),
        CheckStatus::MissingTool => ExitCode::from(2),
    }
}
