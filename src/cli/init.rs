//! `swarm-runner init`: safely initializes a brand-new greenfield git repository and optionally
//! registers it in the local Swarm Runner Hub.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use serde::Serialize;

use crate::adapters::drivers::MultiDriverExecutor;
use crate::adapters::hub::{RegisteredRepo, SwarmHub, default_hub_home};
use crate::adapters::project_init::{
    InitializedProject, ProjectInitError, init_greenfield_project,
};

/// Command-line arguments for `swarm-runner init`.
#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub struct InitArgs {
    /// Target directory path for the new greenfield git repository.
    pub path: PathBuf,
    /// Optional project name (defaults to the target directory basename).
    #[arg(long)]
    pub name: Option<String>,
    /// Register the newly initialized repository in the local Swarm Runner Hub.
    #[arg(long)]
    pub register: bool,
    /// Optional Hub home directory override (defaults to `~/.swarm-runner`).
    #[arg(long)]
    pub hub_home: Option<PathBuf>,
    /// Emit structured JSON output to stdout.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Serialize)]
struct InitReport {
    project: InitializedProject,
    #[serde(skip_serializing_if = "Option::is_none")]
    registered: Option<RegisteredRepo>,
}

/// Entry point for `swarm-runner init`.
///
/// Exit codes:
/// - `0`: repository initialized (and registered if `--register` was passed).
/// - `1`: domain/input failure (invalid name, non-empty directory, existing git repo).
/// - `2`: environment, git tool, or filesystem/Hub error.
pub fn cmd_init(args: &InitArgs) -> ExitCode {
    let project = match init_greenfield_project(&args.path, args.name.as_deref()) {
        Ok(proj) => proj,
        Err(err) => {
            eprintln!("error: {err}");
            return match err {
                ProjectInitError::InvalidName(_)
                | ProjectInitError::DirectoryNotEmpty(_)
                | ProjectInitError::AlreadyGitRepo(_)
                | ProjectInitError::NotADirectory(_) => ExitCode::from(1),
                ProjectInitError::GitFailed(_) | ProjectInitError::Io(_) => ExitCode::from(2),
            };
        }
    };

    let registered = if args.register {
        let hub_home = args.hub_home.clone().unwrap_or_else(default_hub_home);
        match SwarmHub::open(hub_home, Arc::new(MultiDriverExecutor::new()))
            .and_then(|hub| hub.register_repo_with_name(&project.path, Some(&project.name)))
        {
            Ok(repo) => Some(repo),
            Err(err) => {
                eprintln!("error: initialized project but failed to register in Hub: {err}");
                return ExitCode::from(2);
            }
        }
    } else {
        None
    };

    if args.json {
        let report = InitReport {
            project,
            registered,
        };
        match serde_json::to_string_pretty(&report) {
            Ok(rendered) => println!("{rendered}"),
            Err(err) => {
                eprintln!("error: failed to serialize init report: {err}");
                return ExitCode::from(2);
            }
        }
    } else {
        println!(
            "Initialized greenfield repository '{}' at {} (branch: {}, commit: {})",
            project.name,
            project.path.display(),
            project.branch,
            &project.initial_commit[..project.initial_commit.len().min(8)]
        );
        if let Some(repo) = registered {
            println!(
                "Registered in Swarm Hub as '{}' (id: {})",
                repo.name, repo.id
            );
        }
    }

    ExitCode::SUCCESS
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::panic,
    reason = "unit test assertions fail loudly"
)]
mod tests {
    use std::fs;

    use clap::Parser;
    use tempfile::TempDir;

    use super::*;
    use crate::cli::{Cli, Commands};

    #[test]
    fn cli_init_parses_flags_initializes_registers_and_rejects_non_empty() {
        let tmp = TempDir::new().expect("tempdir");
        let repo_dir = tmp.path().join("folder-init-cli");
        let hub_home = tmp.path().join("hub");

        let parsed = Cli::try_parse_from([
            "swarm-runner",
            "init",
            repo_dir.to_str().expect("utf8"),
            "--name",
            "display-init-name",
            "--register",
            "--hub-home",
            hub_home.to_str().expect("utf8"),
            "--json",
        ])
        .expect("parse cli init");

        let Commands::Init(args) = parsed.command else {
            panic!("expected Init subcommand");
        };
        assert_eq!(cmd_init(&args), ExitCode::SUCCESS);
        assert!(repo_dir.join(".git").exists());
        assert!(repo_dir.join(".swarm/advisor.md").is_file());
        let repos_json = fs::read_to_string(hub_home.join("repos.json")).expect("read repos.json");
        let registered: Vec<RegisteredRepo> =
            serde_json::from_str(&repos_json).expect("parse repos.json");
        assert_eq!(registered.len(), 1);
        assert_eq!(registered[0].name, "display-init-name");

        // Re-running init on an existing repo returns domain exit code 1.
        assert_eq!(cmd_init(&args), ExitCode::from(1));

        // Non-empty directory returns domain exit code 1 without touching contents.
        let busy = tmp.path().join("busy-dir");
        fs::create_dir_all(&busy).expect("mkdir");
        fs::write(busy.join("a.txt"), "keep").expect("write");
        let busy_args = InitArgs {
            path: busy.clone(),
            name: None,
            register: false,
            hub_home: None,
            json: false,
        };
        assert_eq!(cmd_init(&busy_args), ExitCode::from(1));
        assert_eq!(
            fs::read_to_string(busy.join("a.txt")).expect("read"),
            "keep"
        );
    }
}
