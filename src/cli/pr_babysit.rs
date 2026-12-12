//! `swarm-runner pr-babysit` and `run --open-pr` post-run PR lifecycle wiring:
//! runs the shared PR babysit state machine (bounded isolated-worktree fix/rebase rounds,
//! T1 Jev PR-comment triage with deterministic fallback, and ready-to-merge summary or
//! escalation on blocker).

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::adapters::config::default_hub_home;
use crate::adapters::drivers::{MultiDriverExecutor, TurnExecutor};
use crate::adapters::hub::lifecycle::github_pr::open_pr_for_cli_run;
use crate::adapters::hub::lifecycle::pr_babysit::{
    PrBabysitLoopOptions, ensure_cli_pr_babysit_session, run_pr_babysit_loop,
    start_pr_babysitter_with_plan,
};
use crate::adapters::hub::{HubError, SwarmHub};
use crate::adapters::jev::{JevDecisionClient, load_repo_jev_config};
use crate::core::error::CoreError;
use crate::core::pr_babysit::{
    MAX_BABYSIT_FIX_ROUNDS, PrBabysitMode, PrBabysitStatus, resolve_cli_pr_babysit_plan,
};

/// Command-line arguments for `swarm-runner pr-babysit`.
#[derive(Debug, clap::Args)]
pub struct PrBabysitArgs {
    /// Target repository path (defaults to current directory).
    #[arg(long, default_value = ".")]
    pub target: PathBuf,
    /// Pull Request number to babysit.
    #[arg(long)]
    pub pr: u64,
    /// Optional target base branch override (defaults to repo binding or `main`).
    #[arg(long)]
    pub pr_base: Option<String>,
    /// Maximum autonomous fix rounds (defaults to 3, max 20).
    #[arg(long)]
    pub max_fix_rounds: Option<u32>,
    /// Disable Jev PR-comment triage and rely strictly on deterministic rules.
    #[arg(long)]
    pub no_jev: bool,
    /// Optional hub home directory override (defaults to `~/.swarm-runner`).
    #[arg(long)]
    pub hub_home: Option<PathBuf>,
    /// Optional poll interval override in milliseconds (defaults to 20000).
    #[arg(long)]
    pub poll_interval_ms: Option<u64>,
    /// Optional maximum poll iterations before returning cleanly (defaults to 30).
    #[arg(long)]
    pub max_polls: Option<u32>,
    /// Emit structured JSON summary to stdout (diagnostics go to stderr).
    #[arg(long)]
    pub json: bool,
}

/// PR-open and babysitting flags forwarded from `swarm-runner run` into the post-run lifecycle.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunPrOptions {
    pub open_pr: bool,
    pub pr_base: Option<String>,
    pub babysit_pr: bool,
    pub no_babysit_pr: bool,
    pub babysit_max_fix_rounds: Option<u32>,
}

/// Outcome of the post-run PR open + default babysitter registration hook invoked by `cmd_run`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunPrOutcome {
    pub pr_number: Option<u64>,
    pub pr_url: Option<String>,
    pub babysit_mode: PrBabysitMode,
    pub auto_merge_enabled: bool,
    pub babysitter_registered: bool,
}

/// Post-run PR open + default babysit lifecycle called by `cmd_run` after a swarm run completes.
///
/// - When `!run_pr.open_pr && !run_pr.babysit_pr`: makes zero GitHub requests and returns
///   `pr_number: None`, `babysit_mode: PrBabysitMode::Off`, `babysitter_registered: false`.
/// - When `run_pr.open_pr`: pushes the run's swarm branch and opens a PR targeting `run_pr.pr_base`
///   (falling back to the repo binding's `base_branch` or `"main"`).
/// - Unless `run_pr.no_babysit_pr` is set, registers a PR babysitter in safe
///   `PrBabysitMode::UntilReady` mode (`auto_merge_enabled == false`).
/// - When `run_pr.no_babysit_pr` is set, opens the PR with zero babysitter rows registered.
pub async fn handle_post_run_pr_lifecycle<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    run_id: &str,
    title: &str,
    summary: &str,
    run_pr: &RunPrOptions,
) -> Result<RunPrOutcome, HubError> {
    let plan = resolve_cli_pr_babysit_plan(
        run_pr.open_pr,
        run_pr.babysit_pr,
        run_pr.no_babysit_pr,
        run_pr.babysit_max_fix_rounds,
    )?;

    if !run_pr.open_pr {
        return Ok(RunPrOutcome {
            pr_number: None,
            pr_url: None,
            babysit_mode: plan.mode,
            auto_merge_enabled: false,
            babysitter_registered: false,
        });
    }

    let opened = open_pr_for_cli_run(
        hub,
        repo_id,
        run_id,
        title,
        summary,
        run_pr.pr_base.as_deref(),
    )
    .await?;

    let babysitter_registered = if plan.mode.is_enabled() {
        start_pr_babysitter_with_plan(
            hub,
            repo_id,
            run_id,
            &opened.branch,
            opened.pr_number,
            &opened.head_sha,
            plan.mode,
            plan.auto_merge_enabled,
            plan.max_fix_rounds,
        )
        .await?
    } else {
        false
    };

    Ok(RunPrOutcome {
        pr_number: Some(opened.pr_number),
        pr_url: opened.pr_url,
        babysit_mode: plan.mode,
        auto_merge_enabled: plan.auto_merge_enabled,
        babysitter_registered,
    })
}

fn validate_pr_babysit_args(args: &PrBabysitArgs) -> Result<(), &'static str> {
    if args.pr == 0 {
        eprintln!("error: --pr must be a positive pull request number");
        return Err("invalid --pr");
    }
    if let Some(rounds) = args.max_fix_rounds
        && rounds > MAX_BABYSIT_FIX_ROUNDS
    {
        eprintln!(
            "error: --max-fix-rounds ({rounds}) exceeds maximum allowed ({MAX_BABYSIT_FIX_ROUNDS})"
        );
        return Err("invalid --max-fix-rounds");
    }
    if let Some(base) = args.pr_base.as_deref()
        && base.trim().is_empty()
    {
        eprintln!("error: --pr-base must not be empty");
        return Err("invalid --pr-base");
    }
    Ok(())
}

fn print_pr_babysit_summary(
    summary: &crate::adapters::hub::lifecycle::pr_babysit::PrBabysitLoopSummary,
    json: bool,
) -> Result<(), ()> {
    if json {
        match serde_json::to_string_pretty(summary) {
            Ok(rendered) => {
                println!("{rendered}");
                Ok(())
            }
            Err(err) => {
                eprintln!("error: failed to serialize PR babysit summary: {err}");
                Err(())
            }
        }
    } else {
        println!(
            "PR #{} ({}) status={:?} ready_to_merge={} escalated={} fix_rounds={}/{} polls={}",
            summary.pr_number,
            summary.branch,
            summary.status,
            summary.ready_to_merge,
            summary.escalated,
            summary.fix_rounds_used,
            summary.max_fix_rounds,
            summary.polls_executed,
        );
        if !summary.jev_dismissed_threads.is_empty() {
            println!(
                "jev_dismissed_threads={}",
                summary.jev_dismissed_threads.join(",")
            );
        }
        if let Some(reason) = &summary.escalation_reason {
            eprintln!("escalation: {reason}");
        }
        Ok(())
    }
}

/// Runs standalone PR babysitting against the configured GitHub repository binding.
///
/// Exit codes:
/// - `0`: PR reached `Ready` or `Merged`.
/// - `1`: PR was `Blocked`/escalated or stopped without becoming ready.
/// - `2`: Invalid configuration, missing repository/binding, or missing GitHub token.
pub async fn cmd_pr_babysit(args: &PrBabysitArgs) -> ExitCode {
    if validate_pr_babysit_args(args).is_err() {
        return ExitCode::from(2);
    }

    let hub_home = args.hub_home.clone().unwrap_or_else(default_hub_home);
    let hub = match SwarmHub::open(hub_home.clone(), Arc::new(MultiDriverExecutor::new())) {
        Ok(h) => Arc::new(h),
        Err(err) => {
            eprintln!("error: failed to open swarm hub: {err}");
            return ExitCode::from(2);
        }
    };
    let reg = match hub.register_repo(&args.target) {
        Ok(r) => r,
        Err(err) => {
            eprintln!(
                "error: failed to register repository '{}': {err}",
                args.target.display()
            );
            return ExitCode::from(2);
        }
    };

    let key = match ensure_cli_pr_babysit_session(&hub, &reg.id, args.pr, args.max_fix_rounds).await
    {
        Ok(k) => k,
        Err(err) => {
            eprintln!("error: failed to initialize PR babysit session: {err}");
            return ExitCode::from(2);
        }
    };

    let jev_client = if args.no_jev {
        None
    } else {
        let (policy, _) = load_repo_jev_config(&args.target);
        Some(JevDecisionClient::from_hub_home(&hub_home, policy))
    };

    let default_opts = PrBabysitLoopOptions::default();
    let loop_opts = PrBabysitLoopOptions {
        poll_interval: args
            .poll_interval_ms
            .map_or(default_opts.poll_interval, Duration::from_millis),
        max_polls: args.max_polls.unwrap_or(default_opts.max_polls),
        jev_client,
    };

    let summary = match run_pr_babysit_loop(&hub, &reg.id, &key, &loop_opts).await {
        Ok(s) => s,
        Err(err @ HubError::Core(CoreError::InvalidConfig(_))) => {
            eprintln!("error: PR babysit configuration error: {err}");
            return ExitCode::from(2);
        }
        Err(err) => {
            eprintln!("error: PR babysit loop failed: {err}");
            return ExitCode::from(1);
        }
    };

    if print_pr_babysit_summary(&summary, args.json).is_err() {
        return ExitCode::from(1);
    }

    match summary.status {
        PrBabysitStatus::Ready | PrBabysitStatus::Merged => ExitCode::SUCCESS,
        PrBabysitStatus::Blocked
        | PrBabysitStatus::Stopped
        | PrBabysitStatus::Watching
        | PrBabysitStatus::Fixing => ExitCode::from(1),
    }
}
