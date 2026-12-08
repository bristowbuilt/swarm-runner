use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command as TokioCommand;
use tokio::sync::broadcast;

use crate::adapters::drivers::TurnExecutor;
use crate::adapters::service::restart_service;
use crate::core::update::{SelfUpdateStatus, can_start_self_update, is_build_behind};

use super::SwarmHub;
use super::types::{
    BUILD_GIT_SHA, HubError, HubEvent, SelfUpdateStartResponse, SystemRestartResponse,
};

const RESTART_FLUSH_DELAY: Duration = Duration::from_millis(250);
const MACOS_DESKTOP_APP_PATH: &str = "/Applications/Swarm Runner.app";

struct UpdateInProgressGuard {
    flag: Arc<AtomicBool>,
}

impl Drop for UpdateInProgressGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
    }
}

impl<E: TurnExecutor + 'static> SwarmHub<E> {
    /// Collects the current self-update status asynchronously without blocking the Tokio runtime.
    pub async fn collect_self_update_status(&self) -> SelfUpdateStatus {
        let active_swarms = self.active_swarm_count();
        let update_in_progress = self.is_update_in_progress();
        let repo_paths: Vec<PathBuf> = self
            .repos
            .lock()
            .map(|guard| guard.iter().map(|r| PathBuf::from(&r.path)).collect())
            .unwrap_or_default();

        tokio::task::spawn_blocking(move || {
            build_self_update_status(&repo_paths, active_swarms, update_in_progress)
        })
        .await
        .unwrap_or_else(|_| SelfUpdateStatus {
            running_sha: BUILD_GIT_SHA.to_owned(),
            source_head_sha: None,
            source_dir: None,
            rebuild_available: false,
            update_in_progress,
            active_swarms,
            desktop_app_installed: desktop_app_installed(),
        })
    }

    /// Validates preconditions and launches an asynchronous self-update rebuild + daemon restart.
    pub fn start_self_update(&self) -> Result<SelfUpdateStartResponse, HubError> {
        let active_swarms = self.active_swarm_count();
        let already_updating = self.is_update_in_progress();
        if already_updating {
            return Err(HubError::SelfUpdateConflict(
                "a self-update rebuild is already in progress".to_owned(),
            ));
        }
        if active_swarms > 0 {
            return Err(HubError::SelfUpdateConflict(format!(
                "cannot self-update while {active_swarms} active swarm(s) are running; stop them first"
            )));
        }

        let repo_paths: Vec<PathBuf> = self
            .repos
            .lock()
            .map(|guard| guard.iter().map(|r| PathBuf::from(&r.path)).collect())
            .unwrap_or_default();
        let source_dir = detect_source_dir(&repo_paths);

        can_start_self_update(active_swarms, already_updating, source_dir.is_some())
            .map_err(|err| HubError::SelfUpdateInvalid(err.to_string()))?;

        let Some(source_dir) = source_dir else {
            return Err(HubError::SelfUpdateInvalid(
                "swarm-runner source checkout not found".to_owned(),
            ));
        };

        if self
            .update_in_progress
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(HubError::SelfUpdateConflict(
                "a self-update rebuild is already in progress".to_owned(),
            ));
        }

        // Re-check active swarms after acquiring the atomic flag to close any TOCTOU window.
        let post_claim_swarms = self.active_swarm_count();
        if post_claim_swarms > 0 {
            self.update_in_progress.store(false, Ordering::SeqCst);
            return Err(HubError::SelfUpdateConflict(format!(
                "cannot self-update while {post_claim_swarms} active swarm(s) are running; stop them first"
            )));
        }

        let running_sha = BUILD_GIT_SHA.to_owned();
        let target_sha = git_head_short_sha(&source_dir);
        let guard = UpdateInProgressGuard {
            flag: Arc::clone(&self.update_in_progress),
        };
        let events_tx = self.events_tx.clone();
        let rebuild_desktop = cfg!(target_os = "macos")
            && desktop_app_installed()
            && source_dir.join("scripts/install-app.sh").is_file();

        tokio::spawn(async move {
            run_self_update_job(guard, events_tx, source_dir, rebuild_desktop).await;
        });

        Ok(SelfUpdateStartResponse {
            started: true,
            running_sha,
            target_sha,
        })
    }

    /// Validates active-swarm guards and schedules a launchd daemon restart after flushing responses.
    pub fn request_system_restart(&self, force: bool) -> Result<SystemRestartResponse, HubError> {
        let active_swarms = self.active_swarm_count();
        if active_swarms > 0 && !force {
            return Err(HubError::SelfUpdateConflict(format!(
                "cannot restart daemon while {active_swarms} active swarm(s) are running; stop them first or pass {{\"force\": true}}"
            )));
        }
        if self.is_update_in_progress() && !force {
            return Err(HubError::SelfUpdateConflict(
                "cannot restart while a self-update rebuild is in progress".to_owned(),
            ));
        }

        if force && active_swarms > 0 {
            self.shutdown_all_swarms();
        }

        let events_tx = self.events_tx.clone();
        emit_progress(
            &events_tx,
            "restarting",
            "Restarting swarm-runner daemon...",
            false,
            None,
        );

        tokio::spawn(async move {
            tokio::time::sleep(RESTART_FLUSH_DELAY).await;
            match tokio::task::spawn_blocking(restart_service).await {
                Ok(Ok(_pid)) => emit_progress(
                    &events_tx,
                    "done",
                    "Daemon restart signal sent.",
                    true,
                    None,
                ),
                Ok(Err(err)) => emit_progress(
                    &events_tx,
                    "error",
                    &format!("Daemon restart failed: {err}"),
                    true,
                    Some(err),
                ),
                Err(join_err) => emit_progress(
                    &events_tx,
                    "error",
                    &format!("Daemon restart task failed: {join_err}"),
                    true,
                    Some(join_err.to_string()),
                ),
            }
        });

        Ok(SystemRestartResponse { restarting: true })
    }
}

fn build_self_update_status(
    repo_paths: &[PathBuf],
    active_swarms: usize,
    update_in_progress: bool,
) -> SelfUpdateStatus {
    let running_sha = BUILD_GIT_SHA.to_owned();
    let source_dir = detect_source_dir(repo_paths);
    let source_head_sha = source_dir.as_deref().and_then(git_head_short_sha);
    let rebuild_available = source_head_sha
        .as_deref()
        .is_some_and(|head| is_build_behind(&running_sha, head));

    SelfUpdateStatus {
        running_sha,
        source_head_sha,
        source_dir: source_dir.map(|p| p.to_string_lossy().into_owned()),
        rebuild_available,
        update_in_progress,
        active_swarms,
        desktop_app_installed: desktop_app_installed(),
    }
}

/// Auto-detects the `swarm-runner` source checkout directory.
///
/// Order of precedence:
/// 1. Explicit `SWARM_SOURCE_DIR` env var — fail-closed if set to an empty or invalid checkout
///    (never silently falls back when explicitly configured).
/// 2. Any registered Hub repository whose `Cargo.toml` declares `[package] name = "swarm-runner"`.
/// 3. Compile-time `CARGO_MANIFEST_DIR` if present on disk and valid.
fn detect_source_dir(repo_paths: &[PathBuf]) -> Option<PathBuf> {
    if let Some(raw_env) = std::env::var_os("SWARM_SOURCE_DIR") {
        let trimmed = raw_env.to_string_lossy().trim().to_owned();
        if trimmed.is_empty() {
            return None;
        }
        let candidate = PathBuf::from(trimmed);
        return is_swarm_runner_checkout(&candidate)
            .then(|| crate::adapters::platform::canonicalize(&candidate).unwrap_or(candidate));
    }

    for repo_path in repo_paths {
        if is_swarm_runner_checkout(repo_path) {
            return Some(
                crate::adapters::platform::canonicalize(repo_path)
                    .unwrap_or_else(|_| repo_path.clone()),
            );
        }
    }

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    if is_swarm_runner_checkout(&manifest_dir) {
        return Some(
            crate::adapters::platform::canonicalize(&manifest_dir).unwrap_or(manifest_dir),
        );
    }

    None
}

fn is_swarm_runner_checkout(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    let cargo_toml = dir.join("Cargo.toml");
    let Ok(raw) = fs::read_to_string(&cargo_toml) else {
        return false;
    };
    let Ok(parsed) = toml::from_str::<toml::Value>(&raw) else {
        return false;
    };
    parsed
        .get("package")
        .and_then(|pkg| pkg.get("name"))
        .and_then(toml::Value::as_str)
        == Some("swarm-runner")
}

fn git_head_short_sha(dir: &Path) -> Option<String> {
    let out = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .current_dir(dir)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if sha.is_empty() { None } else { Some(sha) }
}

fn desktop_app_installed() -> bool {
    cfg!(target_os = "macos") && Path::new(MACOS_DESKTOP_APP_PATH).is_dir()
}

fn emit_progress(
    events_tx: &broadcast::Sender<HubEvent>,
    phase: &str,
    line: &str,
    done: bool,
    error: Option<String>,
) {
    let _ = events_tx.send(HubEvent::SystemUpdateProgress {
        phase: phase.to_owned(),
        line: line.to_owned(),
        done,
        error,
    });
}

async fn run_self_update_job(
    _guard: UpdateInProgressGuard,
    events_tx: broadcast::Sender<HubEvent>,
    source_dir: PathBuf,
    rebuild_desktop: bool,
) {
    emit_progress(
        &events_tx,
        "building_cli",
        &format!("Running `cargo install --path {}`...", source_dir.display()),
        false,
        None,
    );

    let mut cli_cmd = TokioCommand::new("cargo");
    cli_cmd
        .args(["install", "--path"])
        .arg(&source_dir)
        .current_dir(&source_dir);
    if let Err(err) = stream_command_output(&mut cli_cmd, "building_cli", &events_tx).await {
        emit_progress(
            &events_tx,
            "error",
            &format!("CLI rebuild failed: {err}"),
            true,
            Some(err),
        );
        return;
    }

    if rebuild_desktop {
        emit_progress(
            &events_tx,
            "building_app",
            "Rebuilding macOS Swarm Runner.app via scripts/install-app.sh...",
            false,
            None,
        );
        let mut app_cmd = TokioCommand::new("bash");
        app_cmd
            .arg(source_dir.join("scripts/install-app.sh"))
            .arg("--no-service-refresh")
            .current_dir(&source_dir);
        if let Err(err) = stream_command_output(&mut app_cmd, "building_app", &events_tx).await {
            emit_progress(
                &events_tx,
                "error",
                &format!("Desktop app rebuild failed: {err}"),
                true,
                Some(err),
            );
            return;
        }
    }

    emit_progress(
        &events_tx,
        "restarting",
        "Build complete. Restarting swarm-runner daemon...",
        false,
        None,
    );
    tokio::time::sleep(RESTART_FLUSH_DELAY).await;

    match tokio::task::spawn_blocking(restart_service).await {
        Ok(Ok(_pid)) => emit_progress(
            &events_tx,
            "done",
            "Update installed and daemon restart triggered.",
            true,
            None,
        ),
        Ok(Err(err)) => emit_progress(
            &events_tx,
            "error",
            &format!("Build succeeded, but daemon restart failed: {err}"),
            true,
            Some(err),
        ),
        Err(join_err) => emit_progress(
            &events_tx,
            "error",
            &format!("Daemon restart task panicked: {join_err}"),
            true,
            Some(join_err.to_string()),
        ),
    }
}

async fn stream_command_output(
    cmd: &mut TokioCommand,
    phase: &str,
    events_tx: &broadcast::Sender<HubEvent>,
) -> Result<(), String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|err| format!("failed to spawn command: {err}"))?;

    let stdout_task = child.stdout.take().map(|out| {
        let tx = events_tx.clone();
        let phase_owned = phase.to_owned();
        tokio::spawn(async move {
            let mut lines = BufReader::new(out).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if !line.trim().is_empty() {
                    emit_progress(&tx, &phase_owned, &line, false, None);
                }
            }
        })
    });

    let stderr_task = child.stderr.take().map(|err_io| {
        let tx = events_tx.clone();
        let phase_owned = phase.to_owned();
        tokio::spawn(async move {
            let mut lines = BufReader::new(err_io).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if !line.trim().is_empty() {
                    emit_progress(&tx, &phase_owned, &line, false, None);
                }
            }
        })
    });

    let status = child
        .wait()
        .await
        .map_err(|err| format!("failed waiting for command: {err}"))?;
    if let Some(task) = stdout_task {
        let _ = task.await;
    }
    if let Some(task) = stderr_task {
        let _ = task.await;
    }

    if status.success() {
        Ok(())
    } else {
        Err(format!("command exited with status {status}"))
    }
}
