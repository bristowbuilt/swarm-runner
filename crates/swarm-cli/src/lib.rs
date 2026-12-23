//! `swarm-runner`, the command line of swarm-runner v2.
//!
//! Hub commands go to a running loopback Hub when one answers (it holds `hub.lock`; the CLI
//! sends its `hub.token`), else they open the Hub home in-process and shut it down cleanly
//! before returning. In-process, only commands that drive a run (`resume`, `decisions
//! approve|reject`, `ticket`, `hub-mcp`) resume unfinished runs, and they wait for them to
//! settle; everything else never starts an agent turn. An explicit `--hub-url` that does not
//! answer, or serves another Hub home, is an error, never a silent fallback; `hub.token` is
//! only sent to a Hub whose `/health` reports this Hub home. `hub`,
//! `mcp-bridge`, `check`, `eval`, `service` and `run --allow-override-reason` always run in
//! this process: the gate override never crosses HTTP.
#![forbid(unsafe_code)]

mod args;
mod local;
mod ops;
mod ops_run;

use std::ffi::OsString;
use std::sync::Arc;

use clap::Parser;
use serde_json::Value;
use swarm_app::desktop_support::{DEFAULT_HUB_PORT, loopback_base_url};
use swarm_app::{AppError, AppService, HubHttpClient, HubMcpTarget};
use swarm_core::types::SandboxMode;
use swarm_engine::EngineOptions;

pub use args::{Cli, Command, DecisionsCommand, Global, SandboxModeArg};

/// Parses `args` (program name first), runs the command and prints its result.
pub async fn run_cli(args: impl IntoIterator<Item = OsString>) -> Result<(), String> {
    let args: Vec<OsString> = args.into_iter().collect();
    // This process serves one Hub home: root the runtime scratch there.
    if let Ok(cli) = Cli::try_parse_from(&args)
        && let Ok(opts) = engine_options(&cli.global)
    {
        opts.root_runtime_scratch();
    }
    if let Some(text) = run_cli_output(args).await? {
        println!("{text}");
    }
    Ok(())
}

/// Like [`run_cli`], but returns what it would print (JSON, or help text).
pub async fn run_cli_output(
    args: impl IntoIterator<Item = OsString>,
) -> Result<Option<String>, String> {
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(err) if err.use_stderr() => return Err(err.render().to_string()),
        Err(help) => return Ok(Some(help.render().to_string())),
    };
    let value = dispatch(&cli).await.map_err(|e| e.to_string())?;
    Ok(value.map(|v| {
        if cli.global.json {
            v.to_string()
        } else {
            serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string())
        }
    }))
}

async fn dispatch(cli: &Cli) -> Result<Option<Value>, AppError> {
    let g = &cli.global;
    match &cli.command {
        Command::Hub { port } => local::hub(g, *port).await,
        Command::McpBridge => {
            swarm_engine::run_stdio_bridge_from_env().await?;
            Ok(None)
        }
        Command::Service(cmd) => local::service(g, cmd).await,
        Command::Check {
            repo,
            mode,
            base,
            head,
            verify_sandbox,
        } => {
            local::check(
                g,
                repo,
                *mode,
                base.as_deref(),
                head.as_deref(),
                *verify_sandbox,
            )
            .await
        }
        Command::Eval { args } => local::eval(args).await,
        Command::Run(run)
            if run.allow_override_reason.is_some() || run.verify_sandbox.is_some() =>
        {
            local::run_in_process(g, run).await
        }
        command => {
            let scoped =
                matches!(command, Command::HubMcp) && HubMcpTarget::execution_session()?.is_some();
            let conn = Conn::open(g, drives_runs(command), scoped).await?;
            let result = match command {
                Command::HubMcp => swarm_app::run_hub_mcp_stdio(conn.target.clone())
                    .await
                    .map(|()| None),
                other => ops::execute(&conn.target, other, conn.local.is_some()).await,
            };
            conn.close().await;
            result
        }
    }
}

/// Whether an in-process `command` needs the run loops of unfinished runs.
fn drives_runs(command: &Command) -> bool {
    matches!(
        command,
        Command::Resume { .. }
            | Command::Rerun { .. }
            | Command::Ticket(_)
            | Command::HubMcp
            | Command::Decisions(
                DecisionsCommand::Approve { .. } | DecisionsCommand::Reject { .. }
            )
    )
}

/// Engine options for `--hub-home` (default `~/.swarm-runner`).
pub(crate) fn engine_options(g: &Global) -> Result<EngineOptions, AppError> {
    Ok(match &g.hub_home {
        Some(home) => EngineOptions::new(home),
        None => EngineOptions::default_home()?,
    })
}

/// The Hub a command talks to.
pub(crate) struct Conn {
    pub(crate) target: HubMcpTarget,
    /// Set when this process opened the Hub home (and must shut it down).
    pub(crate) local: Option<Arc<AppService>>,
}

impl Conn {
    /// A running Hub at `--hub-url` (default `127.0.0.1:7742` unless only `--hub-home` is
    /// given), else the Hub home opened in-process (resuming unfinished runs only when
    /// `resume_runs`).
    pub(crate) async fn open(
        g: &Global,
        resume_runs: bool,
        scoped: bool,
    ) -> Result<Self, AppError> {
        let url = match (&g.hub_url, &g.hub_home) {
            (Some(url), _) => Some(url.clone()),
            (None, None) => Some(loopback_base_url(DEFAULT_HUB_PORT)),
            (None, Some(_)) => None,
        };
        if let Some(url) = url {
            let home = engine_options(g)?.hub_home;
            let connected = if scoped {
                HubHttpClient::connect_scoped(&url, &home).await?
            } else {
                HubHttpClient::connect_for_home(&url, &home).await?
            };
            if let Some(client) = connected {
                return Ok(Self {
                    target: HubMcpTarget::Http(client),
                    local: None,
                });
            }
            if g.hub_url.is_some() {
                return Err(AppError::Unavailable(format!(
                    "no swarm-runner Hub for {} answers at {url} (none answers, or it serves \
                     another Hub home)",
                    home.display()
                )));
            }
        }
        Self::local(g, resume_runs).await
    }

    /// Always the Hub home in-process (fails while a running Hub holds `hub.lock`).
    pub(crate) async fn local(g: &Global, resume_runs: bool) -> Result<Self, AppError> {
        Self::local_with_verify_sandbox(g, resume_runs, None).await
    }

    pub(crate) async fn local_with_verify_sandbox(
        g: &Global,
        resume_runs: bool,
        verify_sandbox_override: Option<SandboxMode>,
    ) -> Result<Self, AppError> {
        let mut opts = engine_options(g)?;
        opts.resume_runs = resume_runs;
        opts.verify_sandbox_override = verify_sandbox_override;
        if resume_runs {
            let _ = swarm_app::warm_unsandboxed_sccache_daemon().await;
        }
        let service = Arc::new(AppService::open_live(opts).await?);
        Ok(Self {
            target: HubMcpTarget::Local(Arc::clone(&service)),
            local: Some(service),
        })
    }

    pub(crate) async fn close(self) {
        if let Some(service) = self.local {
            service.shutdown().await;
        }
    }
}
