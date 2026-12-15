use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::{Parser, Subcommand};

use crate::adapters::broker::SwarmBroker;
use crate::adapters::config::load_or_detect_project_config;
use crate::adapters::drivers::MultiDriverExecutor;
use crate::adapters::drivers::acp::{
    antigravity_auth_ready, antigravity_profile_dir, import_antigravity_token_from_t3,
    run_antigravity_login,
};
use crate::adapters::hub::{SwarmHub, default_hub_home};
use crate::adapters::hub_web::build_hub_router;
use crate::adapters::impact::run_impact_scan;
use crate::adapters::jigs::run_doctor_checks;
use crate::adapters::mcp::build_mcp_router;
use crate::adapters::mcp_stdio::run_mcp_stdio_bridge;
use crate::adapters::packs_loader::PacksLoader;
use crate::adapters::providers::resolve_effective_models_config;
use crate::adapters::remote_auth::{
    DEFAULT_BIND_ADDR, REMOTE_BIND_ADDR, build_pairing_url, create_pairing_token,
    detect_lan_or_tailscale_ip, remote_config_path, update_remote_settings, validate_bind_addr,
};
use crate::adapters::service::{
    install_service_with_bind, read_service_logs, restart_service, service_status,
    uninstall_service,
};
use crate::adapters::supervisor::{ResumeOptions, RunOptions, SwarmSupervisor};
use crate::adapters::visual_qa::{VisualQaOptions, run_visual_qa};
use crate::adapters::win_job::{
    HubProcessGroup, job_object_doctor_check, wait_for_shutdown_signal,
};
use crate::core::packs::{PromptInputs, compose_worker_prompt};
use crate::core::remote_auth::{DEFAULT_PAIR_TTL_SECS, is_loopback_ip};

mod bind;
mod check;
pub mod eval;
pub mod gc;
pub mod hub_mcp;
pub mod pr_babysit;
pub mod stop;
use crate::core::types::{MemberName, ProofTier, RoleId, Seq, WorkflowMode};
use crate::core::visual_qa::VisualQaStatus;

#[derive(Debug, Parser)]
#[command(
    name = "swarm-runner",
    version,
    about = "Standalone swarm runtime: a team of AI coding agents on a shared message board, with PDD and composable Roles/Profiles/Jigs."
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Launch a live multi-agent swarm run with shared MCP board, PDD locks, and stall watchdog.
    Run {
        /// Plain-English goal or specification for the swarm.
        goal: String,
        #[arg(long, default_value = ".")]
        target: PathBuf,
        #[arg(long)]
        run_dir: Option<PathBuf>,
        /// Override worker driver (`claude` or `acp`).
        #[arg(long)]
        driver: Option<String>,
        /// Override coordinator model.
        #[arg(long)]
        model: Option<String>,
        /// Override PDD verification preset (`fast`, `standard`, `formal`; legacy aliases `none`/`contract`/`stateful` accepted).
        #[arg(long)]
        proof_tier: Option<String>,
        /// Require the performance benchmark gate for this run.
        #[arg(long)]
        benchmark: bool,
        /// Require a two-judge review council for this run.
        #[arg(long, conflicts_with = "no_council")]
        council: bool,
        /// Force a single cross-family reviewer instead of a two-judge council.
        #[arg(long, conflicts_with = "council")]
        no_council: bool,
        /// Disable lightweight parallel `/council` spec review on Standard/Formal runs.
        #[arg(long)]
        no_spec_council: bool,
        /// Disable `TypeSafe` Jev classification and use deterministic Rust defaults.
        #[arg(long)]
        no_jev: bool,
        #[arg(long, default_value_t = 0)]
        port: u16,
        #[arg(long, default_value_t = 180)]
        watchdog_secs: u64,
        /// Open a pull request automatically when the swarm completes.
        #[arg(long)]
        open_pr: bool,
        /// Target base branch for the opened pull request (defaults to repo binding or `main`).
        #[arg(long)]
        pr_base: Option<String>,
        /// Explicitly enable built-in PR babysitting (enabled by default whenever `--open-pr` is set).
        #[arg(long, conflicts_with = "no_babysit_pr")]
        babysit_pr: bool,
        /// Opt out of built-in PR babysitting even when `--open-pr` is set.
        #[arg(long, conflicts_with = "babysit_pr")]
        no_babysit_pr: bool,
        /// Maximum autonomous fix rounds during PR babysitting (default: 3, max: 20).
        #[arg(long)]
        babysit_max_fix_rounds: Option<u32>,
    },
    /// Internal stdio-to-HTTP MCP bridge invoked by worker configs.
    McpStdio {
        #[arg(long)]
        url: String,
        #[arg(long)]
        token: String,
    },
    /// Configure or import credentials for isolated standalone provider profiles.
    Auth {
        /// Provider to authenticate (`antigravity`).
        #[arg(default_value = "antigravity")]
        provider: String,
        /// Safely copy an existing OAuth token (read-only) from `~/.t3/userdata/providers/antigravity/`
        /// into `~/.swarm-runner/antigravity/`.
        #[arg(long)]
        import_from_t3: bool,
    },
    /// Inspect toolchain, git, and PDD verifier availability (clippy, etc.; `cargo-mutants` when mutation testing is on).
    Doctor {
        #[arg(long, default_value = ".")]
        target: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Run native static checks (ratchet, anti-deferral, layer boundaries) + active jigs.
    Check {
        #[arg(long, default_value = ".")]
        target: PathBuf,
        #[arg(long)]
        base: Option<String>,
        #[arg(long)]
        static_only: bool,
        /// Check depth: `fast` (quick iteration) or `full` (complete verification, default).
        #[arg(long, default_value = "full")]
        mode: String,
        #[arg(long)]
        json: bool,
    },
    /// Run headless Playwright Chromium Visual QA across desktop/mobile in light and dark modes.
    VisualQa {
        /// Target HTTP(S) URL to capture and grade.
        #[arg(long)]
        url: String,
        /// Directory where PNG captures and report artifacts are saved.
        #[arg(long)]
        out: PathBuf,
        /// Optional project directory used to resolve local `node_modules/playwright` (defaults to current working directory).
        #[arg(long)]
        project: Option<PathBuf>,
        /// Emit structured JSON report to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Scan repository blast-radius impact (reverse importers, dispatch sites, HTTP/IPC/UI/MCP callers).
    Impact {
        #[arg(long, default_value = ".")]
        target: PathBuf,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        max_results: Option<usize>,
        /// Target file paths, modules, symbols, or HTTP routes to scan.
        targets: Vec<String>,
    },
    /// Render the lean composed worker prompt for a role in a target repository.
    RenderPrompt {
        #[arg(long, default_value = ".")]
        target: PathBuf,
        #[arg(long)]
        role: String,
        #[arg(long, default_value = "worker")]
        name: String,
        #[arg(long, default_value = "")]
        brief: String,
        /// Workflow mode (`standard`, `quick_fix`/`quick-fix`, `design_iteration`/`design-iteration`).
        #[arg(long, default_value = "standard")]
        workflow_mode: String,
    },
    /// Start the local MCP 4-tool board + PDD server for a swarm run.
    McpServe {
        #[arg(long, default_value = ".")]
        target: PathBuf,
        #[arg(long)]
        run_dir: PathBuf,
        #[arg(long, default_value_t = 7742)]
        port: u16,
        #[arg(long, default_value_t = 180)]
        watchdog_secs: u64,
    },
    /// Launch the persistent multi-repo Advisor + Live Swarm Command Center web UI.
    Ui {
        #[arg(long, default_value_t = 7742)]
        port: u16,
        /// Optional repository path to register immediately on startup.
        #[arg(long)]
        repo: Option<PathBuf>,
        /// Optional hub home directory override (defaults to `~/.swarm-runner`).
        #[arg(long)]
        hub_home: Option<PathBuf>,
        /// Explicit IP address to bind (defaults strictly to `127.0.0.1`).
        #[arg(long)]
        bind: Option<String>,
        /// Enable secure remote phone/LAN/Tailscale access (binds `0.0.0.0` with fail-closed auth).
        #[arg(long)]
        remote: bool,
    },
    /// Generate a short-lived one-time pairing URL and token for secure remote phone access.
    Pair {
        /// Optional hub home directory override (defaults to `~/.swarm-runner`).
        #[arg(long)]
        hub_home: Option<PathBuf>,
        /// Hub UI port used in the printed pairing URL.
        #[arg(long, default_value_t = 7742)]
        port: u16,
        /// Pairing token lifetime in seconds (default: 600).
        #[arg(long, default_value_t = DEFAULT_PAIR_TTL_SECS)]
        ttl_secs: u64,
        /// Emit structured JSON output to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Serve the local web board UI for a run (same server as `mcp-serve`).
    Board {
        #[arg(long, default_value = ".")]
        target: PathBuf,
        #[arg(long)]
        run_dir: PathBuf,
        #[arg(long, default_value_t = 7742)]
        port: u16,
    },
    /// Inspect a run's board posts, members, stall state, and PDD spec locks.
    Status {
        #[arg(long, default_value = ".")]
        target: PathBuf,
        #[arg(long)]
        run_dir: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Resume an interrupted swarm run from its persisted `run.db` and worktrees.
    Resume {
        #[arg(long, default_value = ".")]
        target: PathBuf,
        #[arg(long)]
        run_dir: PathBuf,
        /// Override worker driver (`claude` or `acp`).
        #[arg(long)]
        driver: Option<String>,
        /// Override coordinator model.
        #[arg(long)]
        model: Option<String>,
        #[arg(long, default_value_t = 0)]
        port: u16,
        #[arg(long, default_value_t = 180)]
        watchdog_secs: u64,
    },
    /// Report `swarm/*` branches, run worktrees and directories left under `.swarm/runs`.
    ///
    /// A report only: it changes nothing. Each item says whether it looks safe to remove and why;
    /// removing anything is left to you.
    Gc(gc::GcArgs),
    /// Roll up zero-cost longitudinal swarm telemetry from local `.swarm/runs/*/run.db` databases.
    Eval(eval::EvalArgs),
    /// Gracefully stop a running local `swarm-runner ui` Hub instance.
    Stop(stop::StopArgs),
    /// Babysit an open Pull Request (CI checks, review threads, rebases, bounded fix rounds).
    PrBabysit(pr_babysit::PrBabysitArgs),
    /// Start an autonomous model-agnostic stdio MCP server (2024-11-05) over the local Hub REST API.
    HubMcp {
        /// Base URL of the local Swarm Runner Hub (defaults to `SWARM_HUB_URL` or `http://127.0.0.1:7742`).
        #[arg(long)]
        hub_url: Option<String>,
        /// Optional default repository ID or canonical path for multi-repo orchestration.
        #[arg(long)]
        repo: Option<String>,
    },
    /// Manage the persistent macOS `LaunchAgent` daemon for `swarm-runner ui`.
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
}

#[derive(Debug, Subcommand)]
pub enum ServiceAction {
    /// Install and start the persistent `launchd` user agent (restarted after crashes).
    Install {
        #[arg(long, default_value_t = 7742)]
        port: u16,
        #[arg(long)]
        hub_home: Option<PathBuf>,
        /// Explicit IP address to persist into the `launchd` plist (defaults to `127.0.0.1`).
        #[arg(long)]
        bind: Option<String>,
        /// Persist `--bind 0.0.0.0` and enable fail-closed remote phone access in the daemon.
        #[arg(long)]
        remote: bool,
    },
    /// Stop and remove the persistent `launchd` user agent.
    Uninstall,
    /// Show whether the persistent daemon is installed, loaded, and healthy.
    Status {
        #[arg(long, default_value_t = 7742)]
        port: u16,
        #[arg(long)]
        hub_home: Option<PathBuf>,
    },
    /// Restart the installed `launchd` daemon cleanly.
    Restart,
    /// Print recent lines from `~/.swarm-runner/hub.log`.
    Logs {
        #[arg(long, default_value_t = 80)]
        lines: usize,
        #[arg(long)]
        hub_home: Option<PathBuf>,
    },
}

/// Initializes `stderr` tracing, parses CLI arguments from the process environment, builds a
/// multi-threaded Tokio runtime, and executes the requested `swarm-runner` subcommand.
///
/// Used by unified binaries (such as `swarm-runner-desktop`) to dispatch headless CLI commands
/// without duplicating `clap` wiring or initializing any GUI runtime.
pub fn run_cli_from_env() -> ExitCode {
    let _ = tracing_subscriber::fmt()
        // Warnings show unless RUST_LOG says otherwise; the bare default hides all but errors.
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .try_init();

    let cli = Cli::parse();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("error: failed to initialize async runtime: {err}");
            return ExitCode::from(2);
        }
    };

    runtime.block_on(run_cli(cli))
}

pub async fn run_cli(cli: Cli) -> ExitCode {
    if matches!(cli.command, Commands::Run { .. }) {
        return dispatch_run_cli(cli).await;
    }

    match cli.command {
        Commands::Run { .. } => ExitCode::from(1),
        Commands::McpStdio { url, token } => cmd_mcp_stdio(&url, &token).await,
        Commands::Auth {
            provider,
            import_from_t3,
        } => cmd_auth(&provider, import_from_t3),
        Commands::Doctor { target, json } => cmd_doctor(&target, json).await,
        Commands::Check {
            target,
            base,
            static_only,
            mode,
            json,
        } => check::cmd_check(&target, base.as_deref(), !static_only, &mode, json),
        Commands::VisualQa {
            url,
            out,
            project,
            json,
        } => cmd_visual_qa(url, out, project, json).await,
        Commands::Impact {
            target,
            json,
            max_results,
            targets,
        } => cmd_impact(&target, &targets, max_results, json),
        Commands::RenderPrompt {
            target,
            role,
            name,
            brief,
            workflow_mode,
        } => cmd_render_prompt(&target, &role, &name, &brief, &workflow_mode),
        Commands::McpServe {
            target,
            run_dir,
            port,
            watchdog_secs,
        } => cmd_mcp_serve(target, run_dir, port, watchdog_secs).await,
        Commands::Ui {
            port,
            repo,
            hub_home,
            bind,
            remote,
        } => cmd_ui(port, repo, hub_home, bind, remote).await,
        Commands::Pair {
            hub_home,
            port,
            ttl_secs,
            json,
        } => cmd_pair(hub_home, port, ttl_secs, json),
        Commands::Board {
            target,
            run_dir,
            port,
        } => cmd_mcp_serve(target, run_dir, port, 180).await,
        Commands::Status {
            target,
            run_dir,
            json,
        } => cmd_status(target, run_dir, json),
        Commands::Resume {
            target,
            run_dir,
            driver,
            model,
            port,
            watchdog_secs,
        } => cmd_resume(target, run_dir, driver, model, port, watchdog_secs).await,
        Commands::Service { action } => cmd_service(action).await,
        Commands::Stop(args) => stop::cmd_stop(&args).await,
        Commands::PrBabysit(args) => pr_babysit::cmd_pr_babysit(&args).await,
        Commands::HubMcp { hub_url, repo } => hub_mcp::run_hub_mcp_cli(hub_url, repo).await,
        Commands::Gc(args) => gc::cmd_gc(&args),
        Commands::Eval(args) => eval::cmd_eval(&args),
    }
}

async fn dispatch_run_cli(cli: Cli) -> ExitCode {
    let launch_overrides = match launch_overrides_from_cli(&cli) {
        Ok(ov) => ov,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(1);
        }
    };
    let Commands::Run {
        goal,
        target,
        run_dir,
        driver,
        model,
        port,
        watchdog_secs,
        open_pr,
        pr_base,
        babysit_pr,
        no_babysit_pr,
        babysit_max_fix_rounds,
        ..
    } = cli.command
    else {
        return ExitCode::from(1);
    };
    cmd_run(
        goal,
        target,
        run_dir,
        driver,
        model,
        launch_overrides,
        port,
        watchdog_secs,
        pr_babysit::RunPrOptions {
            open_pr,
            pr_base,
            babysit_pr,
            no_babysit_pr,
            babysit_max_fix_rounds,
        },
    )
    .await
}

#[allow(
    clippy::too_many_arguments,
    reason = "CLI dispatch unpacks clap subcommand arguments directly into RunOptions"
)]
async fn cmd_run(
    goal: String,
    target: PathBuf,
    run_dir: Option<PathBuf>,
    driver_override: Option<String>,
    model_override: Option<String>,
    launch_overrides: crate::core::jev::LaunchOverrides,
    port: u16,
    watchdog_secs: u64,
    run_pr: pr_babysit::RunPrOptions,
) -> ExitCode {
    if let Err(err) = crate::core::pr_babysit::resolve_cli_pr_babysit_plan(
        run_pr.open_pr,
        run_pr.babysit_pr,
        run_pr.no_babysit_pr,
        run_pr.babysit_max_fix_rounds,
    ) {
        eprintln!("error: invalid PR babysit options: {err}");
        return ExitCode::from(2);
    }
    let resolved_run_dir = run_dir.unwrap_or_else(|| {
        let short_id = &uuid::Uuid::new_v4().to_string()[..8];
        target.join(".swarm").join("runs").join(short_id)
    });

    let target_for_pr = target.clone();
    let goal_for_pr = goal.clone();
    let supervisor =
        SwarmSupervisor::new(Arc::new(MultiDriverExecutor::new())).with_background_provider_probe();
    let opts = RunOptions {
        target,
        run_dir: resolved_run_dir.clone(),
        goal,
        port,
        driver_override,
        model_override,
        proof_tier_override: launch_overrides.proof_tier,
        watchdog_interval: Duration::from_secs(watchdog_secs.max(5)),
    };

    eprintln!(
        "[swarm-runner] starting run in {} ...",
        resolved_run_dir.display()
    );
    match supervisor.run_with_overrides(opts, launch_overrides).await {
        Ok(summary) => {
            println!("swarm completed={}", summary.completed);
            println!("total_posts={}", summary.total_posts);
            let final_text = summary
                .final_post
                .as_ref()
                .map_or_else(String::new, |p| p.text.clone());
            if let Some(post) = summary.final_post {
                println!("final_post ({}): {}", post.seq, post.text);
            }
            if let Some(notice) = summary.cleanup_notice {
                println!("cleanup: {notice}");
            }
            if summary.completed {
                if run_pr.open_pr || run_pr.babysit_pr {
                    return run_post_completion_cli_pr(
                        &resolved_run_dir,
                        &target_for_pr,
                        &goal_for_pr,
                        &final_text,
                        &run_pr,
                    )
                    .await;
                }
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
        Err(err) => {
            eprintln!("error: swarm run failed: {err}");
            ExitCode::from(1)
        }
    }
}

async fn run_post_completion_cli_pr(
    resolved_run_dir: &Path,
    target_for_pr: &Path,
    goal_for_pr: &str,
    final_text: &str,
    run_pr: &pr_babysit::RunPrOptions,
) -> ExitCode {
    let run_id = resolved_run_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("cli-run")
        .to_owned();
    let hub_home = default_hub_home();
    let (hub, repo_id) = match SwarmHub::open(hub_home, Arc::new(MultiDriverExecutor::new()))
        .and_then(|hub| {
            let hub = Arc::new(hub);
            let reg = hub.register_repo(target_for_pr)?;
            Ok((hub, reg.id))
        }) {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("error: failed to initialize hub for PR lifecycle: {err}");
            return ExitCode::from(2);
        }
    };

    match pr_babysit::handle_post_run_pr_lifecycle(
        &hub,
        &repo_id,
        &run_id,
        goal_for_pr,
        final_text,
        run_pr,
    )
    .await
    {
        Ok(outcome) => {
            if let Some(pr_num) = outcome.pr_number {
                println!(
                    "pr_opened=#{pr_num} babysit_mode={}",
                    outcome.babysit_mode.as_str()
                );
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: post-run PR lifecycle failed: {err}");
            ExitCode::from(1)
        }
    }
}

async fn cmd_mcp_stdio(url: &str, token: &str) -> ExitCode {
    match run_mcp_stdio_bridge(url, token).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("mcp-stdio bridge error: {err}");
            ExitCode::from(1)
        }
    }
}

fn cmd_auth(provider: &str, import_from_t3: bool) -> ExitCode {
    if !provider.eq_ignore_ascii_case("antigravity") {
        eprintln!("error: unsupported auth provider '{provider}' (supported: antigravity)");
        return ExitCode::from(1);
    }
    if import_from_t3 {
        match import_antigravity_token_from_t3() {
            Ok(dst) => {
                println!(
                    "Imported Antigravity OAuth token (read-only copy) into isolated profile: {}",
                    dst.display()
                );
                return ExitCode::SUCCESS;
            }
            Err(err) => {
                eprintln!("error: {err}");
                return ExitCode::from(1);
            }
        }
    }
    if antigravity_auth_ready() {
        let dir = antigravity_profile_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        println!("Antigravity isolated profile is already authenticated ({dir}).");
        return ExitCode::SUCCESS;
    }
    match run_antigravity_login() {
        Ok(()) => {
            println!("Antigravity sign-in succeeded.");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::from(1)
        }
    }
}

async fn cmd_doctor(target: &Path, as_json: bool) -> ExitCode {
    let Ok(config) = load_or_detect_project_config(target) else {
        eprintln!("error: failed to load config for {}", target.display());
        return ExitCode::from(2);
    };
    let mut checks = run_doctor_checks(&config);
    let process_group = HubProcessGroup::install_kill_on_close();
    if let Some(job_check) = job_object_doctor_check(process_group.status()) {
        checks.push(job_check);
    }
    let (models, models_source) =
        match resolve_effective_models_config(Some(target), &default_hub_home()).await {
            Ok(pair) => pair,
            Err(err) => {
                eprintln!("error: invalid models config: {err}");
                return ExitCode::from(2);
            }
        };

    if as_json {
        let payload = serde_json::json!({
            "project": config.project,
            "tools": checks,
            "default_model": models.defaults,
            "models_source": models_source,
        });
        if let Ok(text) = serde_json::to_string_pretty(&payload) {
            println!("{text}");
        }
    } else {
        println!(
            "swarm-runner doctor (target: {}, jigs: {:?}, proof_tier: {:?})",
            target.display(),
            config.project.jigs,
            config.project.proof_tier
        );
        for item in &checks {
            let mark = if item.available { "OK" } else { "MISSING" };
            println!("  [{mark:7}] {:14} — {}", item.tool, item.required_for);
        }
    }

    let missing_required = checks
        .iter()
        .any(|c| !c.available && (c.tool == "git" || c.tool == "cargo"));
    if missing_required {
        ExitCode::from(2)
    } else {
        ExitCode::SUCCESS
    }
}

async fn cmd_visual_qa(
    url: String,
    out: PathBuf,
    project: Option<PathBuf>,
    as_json: bool,
) -> ExitCode {
    let mut options = VisualQaOptions::new(url, out);
    options.cwd = project.or_else(|| std::env::current_dir().ok());
    let report = match run_visual_qa(options).await {
        Ok(rep) => rep,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(2);
        }
    };

    if as_json {
        match serde_json::to_string_pretty(&report) {
            Ok(text) => println!("{text}"),
            Err(err) => {
                eprintln!("error: failed to serialize visual-qa report: {err}");
                return ExitCode::from(2);
            }
        }
    } else {
        println!(
            "swarm-runner visual-qa: {:?} ({})",
            report.status, report.url
        );
        for failure in &report.failures {
            let tag = if report.status == VisualQaStatus::MissingTool {
                "MISSING_TOOL"
            } else {
                "FAIL"
            };
            println!("  [{tag}] {failure}");
        }
        for flag in &report.screenshot_flags {
            println!("{flag}");
        }
    }

    match report.status {
        VisualQaStatus::Pass => ExitCode::SUCCESS,
        VisualQaStatus::Fail => ExitCode::from(1),
        VisualQaStatus::MissingTool => ExitCode::from(2),
    }
}

fn cmd_impact(
    target: &Path,
    targets: &[String],
    max_results: Option<usize>,
    as_json: bool,
) -> ExitCode {
    if !target.is_dir() {
        eprintln!(
            "error: target directory '{}' does not exist or is not a directory",
            target.display()
        );
        return ExitCode::from(2);
    }
    let config = match load_or_detect_project_config(target) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(2);
        }
    };

    let report = run_impact_scan(target, &config, targets, max_results);

    if as_json {
        match serde_json::to_string_pretty(&report) {
            Ok(text) => println!("{text}"),
            Err(err) => {
                eprintln!("error: failed to serialize impact report: {err}");
                return ExitCode::from(2);
            }
        }
        return ExitCode::SUCCESS;
    }

    let trunc_note = if report.truncated { " (truncated)" } else { "" };
    println!(
        "swarm-runner impact: {} hit(s) across {} file(s){trunc_note}",
        report.hits.len(),
        report.total_files_matched
    );
    if !report.targets.is_empty() {
        println!("  targets: {}", report.targets.join(", "));
    }
    if report.checklist.is_empty() {
        println!("  no impact hits found.");
        return ExitCode::SUCCESS;
    }

    println!("\nSurface Checklist:");
    for group in &report.checklist {
        println!(
            "  [{}] {} file(s), {} hit(s)",
            group.surface,
            group.files.len(),
            group.hit_count
        );
        for file in &group.files {
            println!("    - {file}");
        }
    }

    println!("\nHits:");
    for hit in &report.hits {
        println!(
            "  [{:?}] {}:{} ({}) — {}",
            hit.kind, hit.path, hit.line, hit.surface, hit.snippet
        );
    }

    ExitCode::SUCCESS
}

fn cmd_render_prompt(
    target: &Path,
    role_raw: &str,
    name_raw: &str,
    brief: &str,
    workflow_mode_raw: &str,
) -> ExitCode {
    let Some(role) = RoleId::parse(role_raw) else {
        eprintln!("error: unknown role '{role_raw}'");
        return ExitCode::from(1);
    };
    let Some(workflow_mode) = WorkflowMode::parse(workflow_mode_raw) else {
        eprintln!(
            "error: unknown --workflow-mode '{workflow_mode_raw}' (expected standard|quick_fix|design_iteration)"
        );
        return ExitCode::from(1);
    };
    let member_name = match MemberName::parse_any(name_raw) {
        Ok(m) => m,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(1);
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
    let proof_tier = config.project.proof_tier;
    let role_persona = packs.load_role_persona(target, role);
    let profile_hints = packs.load_profile_hints(
        target,
        &config.project.domains,
        config.project.architecture.as_deref(),
    );
    let principles = packs.load_principles_for_role(target, role, workflow_mode, proof_tier);
    let jig_hints = packs.load_jig_hints(target, &config.project.jigs);
    let rendered = compose_worker_prompt(&PromptInputs {
        member_name: &member_name,
        role,
        proof_tier,
        workflow_mode,
        role_persona: &role_persona,
        profile_hints: &profile_hints,
        principles: &principles,
        jig_hints: &jig_hints,
        brief,
    });
    println!("{rendered}");
    ExitCode::SUCCESS
}

async fn cmd_mcp_serve(
    target: PathBuf,
    run_dir: PathBuf,
    port: u16,
    watchdog_secs: u64,
) -> ExitCode {
    let (models_config, _) =
        match resolve_effective_models_config(Some(&target), &default_hub_home()).await {
            Ok(pair) => pair,
            Err(err) => {
                eprintln!("error: invalid models config: {err}");
                return ExitCode::from(2);
            }
        };
    let (broker, coord_token) =
        match SwarmBroker::open_with_models_config(target, run_dir, models_config) {
            Ok(pair) => pair,
            Err(err) => {
                eprintln!("error: failed to open swarm run: {err}");
                return ExitCode::from(1);
            }
        };
    let broker = Arc::new(broker);
    let _watchdog = broker.spawn_stall_watchdog(Duration::from_secs(watchdog_secs.max(5)));
    // Which providers are ready is probed in the background; worker model selection uses the
    // result once it is recorded.
    let probe_broker = Arc::clone(&broker);
    tokio::task::spawn_blocking(move || {
        probe_broker.refresh_known_healthy_providers();
    });
    let app = build_mcp_router(Arc::clone(&broker));

    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(err) => {
            eprintln!("error: failed to bind {addr}: {err}");
            return ExitCode::from(1);
        }
    };

    println!("swarm-runner MCP board listening on http://{addr}/mcp");
    println!("board snapshot: http://{addr}/board");
    println!("web UI: http://{addr}/");
    if !coord_token.is_empty() {
        println!("coordinator_token: {coord_token}");
    }

    if let Err(err) = axum::serve(listener, app).await {
        eprintln!("server error: {err}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

fn resolve_bind_ip(bind: Option<String>, remote: bool) -> Result<(IpAddr, bool), String> {
    if let Some(raw) = bind {
        let canonical = validate_bind_addr(&raw).map_err(|err| err.to_string())?;
        let ip = canonical
            .parse::<IpAddr>()
            .map_err(|err| format!("invalid bind IP '{raw}': {err}"))?;
        let remote_mode = remote || !is_loopback_ip(&canonical);
        return Ok((ip, remote_mode));
    }
    if remote {
        return Ok((IpAddr::V4(Ipv4Addr::UNSPECIFIED), true));
    }
    Ok((IpAddr::V4(Ipv4Addr::LOCALHOST), false))
}

fn format_local_base_url(bound: SocketAddr) -> String {
    let port = bound.port();
    match bound.ip() {
        IpAddr::V4(v4) if v4.is_unspecified() => format!("http://127.0.0.1:{port}"),
        IpAddr::V4(v4) => format!("http://{v4}:{port}"),
        IpAddr::V6(v6) if v6.is_unspecified() => format!("http://[::1]:{port}"),
        IpAddr::V6(v6) => format!("http://[{v6}]:{port}"),
    }
}

async fn cmd_ui(
    port: u16,
    repo: Option<PathBuf>,
    hub_home: Option<PathBuf>,
    bind: Option<String>,
    remote: bool,
) -> ExitCode {
    let (bind_ip, remote_mode) = match resolve_bind_ip(bind, remote) {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(1);
        }
    };

    // Bind before opening the hub: opening it marks every `running` run as interrupted, which
    // must not happen when another hub already owns the port and is driving those runs.
    let addr = SocketAddr::new(bind_ip, port);
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(err) => return bind::exit_after_bind_failure(addr, &err).await,
    };

    let _process_group = HubProcessGroup::install_kill_on_close();

    let home = hub_home.unwrap_or_else(default_hub_home);
    let executor = Arc::new(MultiDriverExecutor::new());
    let hub = match SwarmHub::open(home.clone(), executor) {
        Ok(h) => Arc::new(h),
        Err(err) => {
            eprintln!("error: failed to open swarm hub: {err}");
            return ExitCode::from(1);
        }
    };
    let probe_hub = Arc::clone(&hub);
    tokio::spawn(async move {
        let _ = probe_hub.discover_providers().await;
    });
    if remote_mode {
        if let Err(err) = update_remote_settings(&home, Some(true), Some(&bind_ip.to_string())) {
            eprintln!("error: failed to initialize remote access config: {err}");
            return ExitCode::from(1);
        }
    }

    if let Some(repo_path) = repo {
        if let Err(err) = hub.register_repo(&repo_path) {
            eprintln!(
                "warning: failed to register '{}': {err}",
                repo_path.display()
            );
        }
    } else if hub.list_repos().is_ok_and(|r| r.is_empty()) {
        if let Ok(cwd) = std::env::current_dir() {
            if cwd.join(".git").exists() {
                let _ = hub.register_repo(&cwd);
            }
        }
    }

    let bound = listener.local_addr().unwrap_or(addr);
    let base_url = format_local_base_url(bound);
    hub.set_base_url(base_url.clone());

    let shutdown_trigger = Arc::new(tokio::sync::Notify::new());
    let app = build_hub_router(Arc::clone(&hub))
        .merge(stop::hub_shutdown_router(Arc::clone(&shutdown_trigger)));
    println!("swarm-runner Hub UI live at {base_url}/ (bound {bound})");
    if remote_mode {
        let lan_ip = detect_lan_or_tailscale_ip();
        println!(
            "Remote phone access: ENABLED (fail-closed auth; LAN/Tailscale host: {lan_ip}:{})",
            bound.port()
        );
        println!(
            "Run `swarm-runner pair --port {}` to mint a one-time phone pairing link.",
            bound.port()
        );
    }
    println!("Hub home: {}", home.display());
    println!("Global memory: {}", home.join("user.md").display());

    let shutdown_hub = Arc::clone(&hub);
    let server = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        tokio::select! {
            () = wait_for_shutdown_signal() => {
                eprintln!("[swarm-runner] shutdown signal received; preserving active runs...");
            }
            () = shutdown_trigger.notified() => {
                eprintln!("[swarm-runner] graceful shutdown requested; preserving active runs...");
            }
        }
        shutdown_hub.shutdown_all_swarms();
    });
    if let Err(err) = server.await {
        eprintln!("server error: {err}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

fn cmd_pair(hub_home: Option<PathBuf>, port: u16, ttl_secs: u64, as_json: bool) -> ExitCode {
    let home = hub_home.unwrap_or_else(default_hub_home);
    let (record, cfg) = match create_pairing_token(&home, ttl_secs, true) {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("error: failed to generate pairing token: {err}");
            return ExitCode::from(1);
        }
    };

    let host = detect_lan_or_tailscale_ip();
    let url = build_pairing_url(&host, port, &record.token);
    let actual_ttl = record
        .expires_at_epoch_secs
        .saturating_sub(record.created_at_epoch_secs);

    if as_json {
        let payload = serde_json::json!({
            "url": url,
            "token": record.token,
            "host": host,
            "port": port,
            "ttl_secs": actual_ttl,
            "expires_at_epoch_secs": record.expires_at_epoch_secs,
            "remote_enabled": cfg.enabled,
            "bind_addr": cfg.bind_addr,
            "config_path": remote_config_path(&home),
        });
        match serde_json::to_string_pretty(&payload) {
            Ok(text) => println!("{text}"),
            Err(err) => {
                eprintln!("error: failed to serialize pairing JSON: {err}");
                return ExitCode::from(1);
            }
        }
        return ExitCode::SUCCESS;
    }

    println!("One-time phone pairing link (expires in {actual_ttl}s):");
    println!("  URL:    {url}");
    println!("  Token:  {}", record.token);
    println!("  Config: {} (0600)", remote_config_path(&home).display());
    if is_loopback_ip(&cfg.bind_addr) {
        println!(
            "  Note:   Start or reinstall hub with remote binding: `swarm-runner ui --remote --port {port}`"
        );
    } else {
        println!("  Bind:   {}:{port}", cfg.bind_addr);
    }
    println!(
        "  Warn:   Bind your LAN/Tailscale IP directly (`--remote` or `--bind <ip>`); do not use a localhost reverse proxy (e.g. tailscale serve, Caddy, ngrok), which appears as loopback and bypasses pairing auth."
    );
    ExitCode::SUCCESS
}

async fn cmd_resume(
    target: PathBuf,
    run_dir: PathBuf,
    driver_override: Option<String>,
    model_override: Option<String>,
    port: u16,
    watchdog_secs: u64,
) -> ExitCode {
    let supervisor =
        SwarmSupervisor::new(Arc::new(MultiDriverExecutor::new())).with_background_provider_probe();
    let opts = ResumeOptions {
        target,
        run_dir: run_dir.clone(),
        port,
        driver_override,
        model_override,
        watchdog_interval: Duration::from_secs(watchdog_secs.max(5)),
    };
    eprintln!("[swarm-runner] resuming run in {} ...", run_dir.display());
    match supervisor.resume(opts).await {
        Ok(summary) => {
            println!("swarm completed={}", summary.completed);
            println!("total_posts={}", summary.total_posts);
            if let Some(post) = summary.final_post {
                println!("final_post ({}): {}", post.seq, post.text);
            }
            if let Some(notice) = summary.cleanup_notice {
                println!("cleanup: {notice}");
            }
            if summary.completed {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
        Err(err) => {
            eprintln!("error: failed to resume swarm run: {err}");
            ExitCode::from(1)
        }
    }
}

fn cmd_service_install(
    port: u16,
    hub_home: Option<PathBuf>,
    bind: Option<String>,
    remote: bool,
) -> ExitCode {
    let bind_override = match (bind, remote) {
        (Some(raw), _) => match validate_bind_addr(&raw) {
            Ok(valid) => Some(valid),
            Err(err) => {
                eprintln!("error: {err}");
                return ExitCode::from(1);
            }
        },
        (None, true) => Some(REMOTE_BIND_ADDR.to_owned()),
        (None, false) => None,
    };
    let display_bind = bind_override
        .as_deref()
        .unwrap_or(DEFAULT_BIND_ADDR)
        .to_owned();
    match install_service_with_bind(port, hub_home, bind_override) {
        Ok(report) => {
            println!("Installed persistent service: {}", report.label);
            println!("  URL:    http://127.0.0.1:{}/", report.port);
            println!("  Bind:   {display_bind}:{}", report.port);
            println!("  Binary: {}", report.binary_path.display());
            println!("  Plist:  {}", report.plist_path.display());
            println!("  Logs:   {}", report.log_path.display());
            if let Some(pid) = report.pid {
                println!("  PID:    {pid}");
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::from(1)
        }
    }
}

async fn cmd_service(action: ServiceAction) -> ExitCode {
    match action {
        ServiceAction::Install {
            port,
            hub_home,
            bind,
            remote,
        } => cmd_service_install(port, hub_home, bind, remote),
        ServiceAction::Uninstall => match uninstall_service() {
            Ok(plist) => {
                println!("Uninstalled persistent service ({}).", plist.display());
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::from(1)
            }
        },
        ServiceAction::Status { port, hub_home } => match service_status(port, hub_home).await {
            Ok(st) => {
                println!("Service: {}", st.label);
                println!(
                    "  Installed: {} ({})",
                    st.plist_installed,
                    st.plist_path.display()
                );
                println!("  Loaded:    {}", st.launchd_loaded);
                if let Some(pid) = st.pid {
                    println!("  PID:       {pid}");
                }
                println!(
                    "  Health:    {} (http://127.0.0.1:{}/health)",
                    st.health_ok, st.port
                );
                println!("  Logs:      {}", st.log_path.display());
                if st.health_ok {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(1)
                }
            }
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::from(1)
            }
        },
        ServiceAction::Restart => match restart_service() {
            Ok(pid) => {
                match pid {
                    Some(p) => println!("Restarted persistent service (PID {p})."),
                    None => println!("Restarted persistent service."),
                }
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::from(1)
            }
        },
        ServiceAction::Logs { lines, hub_home } => match read_service_logs(hub_home, lines) {
            Ok((path, content)) => {
                if content.is_empty() {
                    println!("(no logs yet at {})", path.display());
                } else {
                    println!("{content}");
                }
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::from(1)
            }
        },
    }
}

fn cmd_status(target: PathBuf, run_dir: PathBuf, as_json: bool) -> ExitCode {
    let (broker, _) = match SwarmBroker::open(target, run_dir) {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(1);
        }
    };
    let members = broker.list_members().unwrap_or_default();
    let posts = broker
        .read_board(&MemberName::coordinator(), Seq::ZERO, Some("*"), 50)
        .unwrap_or_default();
    let specs = broker.list_pdd_specs().unwrap_or_default();
    let stall = broker.check_stall().ok();

    if as_json {
        let payload = serde_json::json!({
            "members": members,
            "stall": stall,
            "pdd_specs": specs,
            "recent_posts": posts,
        });
        if let Ok(text) = serde_json::to_string_pretty(&payload) {
            println!("{text}");
        }
    } else {
        println!("Members ({}):", members.len());
        for m in &members {
            println!(
                "  @{:<16} role={:<14} state={:?} model={} read={} post={}",
                m.name,
                m.role.as_str(),
                m.state,
                m.model,
                m.last_read_seq,
                m.last_post_seq
            );
        }
        println!("Stall check: {stall:?}");
        println!("PDD specs ({}):", specs.len());
        for s in &specs {
            println!(
                "  {} tier={:?} locked={} signoff={}",
                s.spec_id,
                s.tier,
                s.is_locked(),
                s.sign_off.is_some()
            );
        }
    }
    ExitCode::SUCCESS
}

/// Extracts explicit [`crate::core::jev::LaunchOverrides`] from a parsed [`Commands::Run`]
/// invocation (`--no-jev`, `--benchmark`, `--council`, `--no-council`, `--proof-tier`).
pub fn launch_overrides_from_cli(
    cli: &Cli,
) -> Result<crate::core::jev::LaunchOverrides, crate::core::error::CoreError> {
    match &cli.command {
        Commands::Run {
            proof_tier,
            benchmark,
            council,
            no_council,
            no_spec_council,
            no_jev,
            ..
        } => {
            let parsed_tier = match proof_tier.as_deref() {
                Some(raw) => Some(ProofTier::parse(raw).ok_or_else(|| {
                    crate::core::error::CoreError::InvalidConfig(format!(
                        "unknown --proof-tier '{raw}' (expected fast|standard|formal)"
                    ))
                })?),
                None => None,
            };
            let parsed_council = if *council {
                Some(true)
            } else if *no_council {
                Some(false)
            } else {
                None
            };
            Ok(crate::core::jev::LaunchOverrides {
                proof_tier: parsed_tier,
                benchmark: (*benchmark).then_some(true),
                council: parsed_council,
                spec_council: (*no_spec_council).then_some(false),
                no_jev: *no_jev,
                ..crate::core::jev::LaunchOverrides::default()
            })
        }
        _ => Ok(crate::core::jev::LaunchOverrides::default()),
    }
}
