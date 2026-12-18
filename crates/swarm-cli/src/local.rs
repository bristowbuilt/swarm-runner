//! Commands that always run in this process: the Hub server, the gate override launch, the
//! `launchd` service, a direct jig check and the eval harness.

use std::collections::BTreeSet;
use std::io::{ErrorKind, IsTerminal as _};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use swarm_app::desktop_support::loopback_base_url;
use swarm_app::{
    AppError, AppService, bind_loopback, hub_serves_home, hub_token_path, launchd, serve_loopback,
};
use swarm_checks::{RepoCheckSpec, prepare_repo_check};
use swarm_core::ports::CheckStatus;

use crate::args::{CheckMode, Global, RunArgs, SandboxModeArg, ServiceCommand};
use crate::ops::{launch_request, out, wait_for};
use crate::{Conn, engine_options};

/// Serves a SPA build from this folder instead of the built-in status page.
const UI_DIST_ENV: &str = "SWARM_UI_DIST_DIR";

/// Serves the Hub on `127.0.0.1:<port>` until Ctrl-C or `SIGTERM`, then shuts it down
/// cleanly. When this Hub home is already served on `port` (its lock is held or the port is
/// taken), it says so and exits 0, so `launchd`'s `KeepAlive` never crash-loops. The port is
/// bound before the Hub home opens, so a clash never resumes (and then aborts) live runs. The
/// token's sign-in URL is printed only to a terminal, never to a redirected log (`hub.log`).
pub(crate) async fn hub(g: &Global, port: u16) -> Result<Option<Value>, AppError> {
    let ui = std::env::var_os(UI_DIST_ENV).map(Into::into);
    let opts = engine_options(g)?;
    let home = opts.hub_home.clone();
    if already_serving(port, &home).await {
        return Ok(None);
    }
    let listener = match bind_loopback(port).await {
        Ok(listener) => listener,
        Err(err) => {
            let in_use = matches!(&err, AppError::Io(e) if e.kind() == ErrorKind::AddrInUse);
            if in_use && already_serving(port, &home).await {
                return Ok(None);
            }
            return Err(err);
        }
    };
    let service = match AppService::open_live(opts).await {
        Ok(service) => service,
        Err(err) if err.class().1 == "conflict" && already_serving(port, &home).await => {
            return Ok(None);
        }
        Err(err) => return Err(err),
    };
    let service = Arc::new(service.with_ui_dist_dir(ui));
    let base = loopback_base_url(listener.local_addr()?.port());
    if std::io::stderr().is_terminal() {
        eprintln!("swarm-runner Hub listening on {base}");
        eprintln!("open the web UI: {base}/auth?token={}", service.hub_token());
    } else {
        eprintln!(
            "swarm-runner Hub listening on {base} (token saved in {})",
            hub_token_path(&home).display()
        );
    }
    let served = tokio::select! {
        served = serve_loopback(Arc::clone(&service), listener) => served,
        signal = shutdown_signal() => signal,
    };
    service.shutdown().await;
    served.map(|()| None)
}

/// Whether a healthy Hub of `home` already answers on `port` (logged when it does).
pub(crate) async fn already_serving(port: u16, home: &Path) -> bool {
    let base = loopback_base_url(port);
    let serving = hub_serves_home(&base, home).await;
    if serving {
        eprintln!(
            "a swarm-runner Hub for {} is already serving {base}; nothing to do",
            home.display()
        );
    }
    serving
}

/// Ctrl-C, or `SIGTERM` on Unix (`launchd` restarts and logout).
async fn shutdown_signal() -> Result<(), AppError> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate())?;
        tokio::select! {
            ctrl_c = tokio::signal::ctrl_c() => ctrl_c?,
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    Ok(())
}

/// `run` with `--allow-override-reason` or `--verify-sandbox`: launches in-process so neither
/// local-only override crosses HTTP.
pub(crate) async fn run_in_process(g: &Global, a: &RunArgs) -> Result<Option<Value>, AppError> {
    let override_reason = match a.allow_override_reason.as_deref() {
        Some(raw) => {
            let reason = raw.trim().to_owned();
            if reason.is_empty() {
                return Err(AppError::InvalidInput(
                    "--allow-override-reason needs a non-empty reason".to_owned(),
                ));
            }
            Some(reason)
        }
        None => None,
    };
    if g.hub_url.is_some() {
        if override_reason.is_some() {
            return Err(AppError::InvalidInput(
                "--allow-override-reason applies to in-process runs and cannot be sent over --hub-url"
                    .to_owned(),
            ));
        }
        if a.verify_sandbox.is_some() {
            return Err(AppError::InvalidInput(
                "--verify-sandbox applies to in-process runs and cannot be sent over --hub-url"
                    .to_owned(),
            ));
        }
    }
    let conn = Conn::local_with_verify_sandbox(g, false, a.verify_sandbox.map(Into::into)).await?;
    let result = async {
        let service = conn
            .local
            .as_ref()
            .ok_or_else(|| AppError::Unavailable("no in-process Hub".to_owned()))?;
        let req = launch_request(&conn.target, a).await?;
        let launched = match override_reason {
            Some(reason) => service.launch_run_with_cli_override(req, reason).await?,
            None => {
                service
                    .launch_run(req, swarm_core::controls::Actor::Owner)
                    .await?
            }
        };
        let state = wait_for(&conn.target, &launched.run_id).await?;
        let mut val =
            serde_json::to_value(&launched).map_err(|e| AppError::Io(std::io::Error::other(e)))?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert("state".to_owned(), json!(state));
        }
        Ok(Some(val))
    }
    .await;
    conn.close().await;
    result
}

pub(crate) async fn service(g: &Global, cmd: &ServiceCommand) -> Result<Option<Value>, AppError> {
    let home = engine_options(g)?.hub_home;
    match cmd {
        ServiceCommand::Install { port } => out(launchd::install_service(*port, &home)?),
        ServiceCommand::Uninstall => out(json!({ "plist_path": launchd::uninstall_service()? })),
        ServiceCommand::Restart { port } => {
            out(json!({ "pid": launchd::restart_service(*port, &home)? }))
        }
        ServiceCommand::Status { port } => out(launchd::service_status(*port, &home).await?),
    }
}

/// Runs the repo's jigs and configured `[checks]` through the same check definition the Hub
/// uses (`--base` and `--head` default to `HEAD`, always in a clean detached worktree at
/// `head_sha` so uncommitted working-tree edits never pollute the check or its reported tree).
pub(crate) async fn check(
    g: &Global,
    repo: &Path,
    mode: CheckMode,
    base: Option<&str>,
    head: Option<&str>,
    verify_sandbox: Option<SandboxModeArg>,
) -> Result<Option<Value>, AppError> {
    let opts = engine_options(g)?;
    let repo = tokio::fs::canonicalize(repo).await?;
    let head_sha = match head {
        Some(rev) => swarm_git::tree::rev_parse(&repo, rev).await?,
        None => swarm_git::tree::rev_parse_head(&repo).await?,
    };
    let base_sha = match base {
        Some(rev) => swarm_git::tree::rev_parse(&repo, rev).await?,
        None => head_sha.clone(),
    };
    let dir =
        swarm_sandbox::platform::create_private_dir(&std::env::temp_dir(), "swarm-cli-check-wt")?;
    let add = swarm_sandbox::platform::command_with_path("git")
        .current_dir(&repo)
        .args(["worktree", "add", "--detach"])
        .arg(&dir)
        .arg(head_sha.as_str())
        .stdin(Stdio::null())
        .output()
        .await?;
    if !add.status.success() {
        let _ = tokio::fs::remove_dir_all(&dir).await;
        return Err(AppError::Preflight(format!(
            "git worktree add failed for {head_sha}: {}",
            String::from_utf8_lossy(&add.stderr).trim()
        )));
    }
    let worktree = tokio::fs::canonicalize(&dir)
        .await
        .unwrap_or_else(|_| dir.clone());
    let _ = swarm_git::cache::warm_worktree_caches(&repo, &worktree).await;
    let global = opts
        .global_config_path
        .clone()
        .unwrap_or_else(|| opts.hub_home.join("config.toml"));
    let run_result = async {
        let prepared = prepare_repo_check(RepoCheckSpec {
            global_config_path: Some(&global),
            repo_path: &repo,
            worktree_path: &worktree,
            base_sha,
            head_sha,
            verify_sandbox_override: verify_sandbox.map(Into::into),
            hub_home: Some(&opts.hub_home),
            workspaces_root: Some(opts.workspace_root.path()),
            keep_workspace_paths: &[worktree.as_path()],
            opt_in_flags: BTreeSet::new(),
            timeout: Duration::ZERO,
            limiter: None,
            cache: None,
        })
        .await?;
        let outcome = match mode {
            CheckMode::Fast => prepared.runner.run_fast_check(&prepared.ctx).await?,
            CheckMode::Full => prepared.runner.run_full_check(&prepared.ctx).await?,
        };
        Ok::<_, AppError>(outcome)
    }
    .await;
    let _ = swarm_sandbox::platform::command_with_path("git")
        .current_dir(&repo)
        .args(["worktree", "remove", "--force"])
        .arg(&worktree)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    let _ = tokio::fs::remove_dir_all(&dir).await;
    let outcome = run_result?;
    if outcome.status != CheckStatus::Passed {
        return Err(AppError::Preflight(format!(
            "check {:?}: {}\n{}",
            outcome.status,
            outcome.summary,
            outcome.output_excerpt.unwrap_or_default()
        )));
    }
    out(outcome)
}

/// `python3 -B evals/run_eval.py <args>` with stdin closed.
pub(crate) async fn eval(args: &[String]) -> Result<Option<Value>, AppError> {
    let status = tokio::process::Command::new("python3")
        .arg("-B")
        .arg("evals/run_eval.py")
        .args(args)
        .stdin(Stdio::null())
        .status()
        .await?;
    if !status.success() {
        return Err(AppError::Unavailable(format!("eval exited with {status}")));
    }
    Ok(None)
}
