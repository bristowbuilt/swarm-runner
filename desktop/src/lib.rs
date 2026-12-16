//! Native Tauri v2 desktop shell for the swarm-runner Hub.
//!
//! - Probes `http://127.0.0.1:7742/health` at startup: attaches to a healthy Hub of the
//!   owner's Hub home, or serves one in-process (`swarm_app`), on an ephemeral loopback port
//!   when 7742 is taken. When neither works (a CLI holds `hub.lock`, say), the splash shows
//!   why and it retries every 3s.
//! - The window shows the Hub's own web UI, entered through `/auth?token=` so the Hub's
//!   `HttpOnly` cookie is set; `dist/index.html` is only the splash shown until then.
//! - Closing the window hides it; Tray → Quit and Cmd+Q stop the embedded Hub first.
//! - Tray status, Open Window, Jump to Latest Alert, Start at Login (`launchd`), Restart
//!   Daemon and Quit; native notifications from `NotificationTracker`; the
//!   `pick_repo_folder` command; deep links via `swarm:navigate` and
//!   `window.__swarmDesktopNavigate`.
#![forbid(unsafe_code)]

mod hub;
mod monitor;
pub mod platform;
pub mod state;
mod tray;

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use swarm_app::desktop_support::{DEFAULT_HUB_PORT, DaemonMode, DeepLinkTarget, loopback_base_url};
use tauri::{AppHandle, Emitter, Manager, WebviewWindow, WindowEvent};
use tauri_plugin_dialog::DialogExt;
use tracing::{error, info, warn};

use crate::hub::{EmbeddedHub, current_token, engine_options, hub_answers};
use crate::state::{DesktopRuntimeState, build_navigate_js_script};
use crate::tray::{TrayHandles, apply_tray_and_notifications, build_tray, sync_start_at_login};

/// Main window label in `tauri.conf.json`.
pub const MAIN_WINDOW_LABEL: &str = "main";
/// Event that tells the web UI to show a repo / run.
pub const NAVIGATE_EVENT: &str = "swarm:navigate";

pub(crate) const EMBEDDED_SHUTDOWN_GRACE: Duration = Duration::from_secs(1);
/// How often startup retries when it can neither attach to nor serve a Hub.
const STARTUP_RETRY: Duration = Duration::from_secs(3);

/// App-wide state managed by Tauri.
#[derive(Debug)]
pub(crate) struct SharedDesktopState {
    runtime: Mutex<DesktopRuntimeState>,
    /// Held across startup and the `launchd` handoff, so they never interleave.
    lifecycle: tokio::sync::Mutex<()>,
    /// Set while this app serves the Hub itself.
    embedded: tokio::sync::Mutex<Option<EmbeddedHub>>,
}

/// Runs `f` on the runtime state (a poisoned lock still holds usable state).
pub(crate) fn with_runtime<T>(app: &AppHandle, f: impl FnOnce(&mut DesktopRuntimeState) -> T) -> T {
    let shared = app.state::<SharedDesktopState>();
    let mut rt = shared
        .runtime
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    f(&mut rt)
}

pub(crate) fn runtime_base_url(app: &AppHandle) -> String {
    with_runtime(app, |rt| rt.base_url().to_owned())
}

/// Points the tray and the window at another Hub.
pub(crate) fn switch_endpoint(
    app: &AppHandle,
    handles: &TrayHandles,
    mode: DaemonMode,
    base_url: &str,
) {
    let summary = with_runtime(app, |rt| rt.set_endpoint(mode, base_url.to_owned()));
    apply_tray_and_notifications(app, handles, &summary, &[], None);
    if let Err(err) = navigate_main_window(app, base_url) {
        warn!("could not load the Hub UI: {err}");
    }
    info!(%base_url, mode = mode.as_str(), "desktop shell connected to the Hub");
}

/// Stops the in-process Hub, if any (runs stay resumable).
pub(crate) async fn shutdown_embedded(app: &AppHandle) {
    let hub = app
        .state::<SharedDesktopState>()
        .embedded
        .lock()
        .await
        .take();
    if let Some(hub) = hub {
        hub.shutdown(EMBEDDED_SHUTDOWN_GRACE).await;
    }
}

pub(crate) fn show_and_focus_main_window(app: &AppHandle) -> Result<WebviewWindow, String> {
    let window = app
        .get_webview_window(MAIN_WINDOW_LABEL)
        .ok_or_else(|| format!("main window '{MAIN_WINDOW_LABEL}' not found"))?;
    let _ = window.unminimize();
    window
        .show()
        .map_err(|err| format!("cannot show the main window: {err}"))?;
    let _ = window.set_focus();
    Ok(window)
}

/// Shows the window and takes the web UI to `target`.
pub(crate) fn focus_and_navigate(app: &AppHandle, target: &DeepLinkTarget) -> Result<(), String> {
    let window = show_and_focus_main_window(app)?;
    if let Err(err) = app.emit(NAVIGATE_EVENT, target) {
        warn!("cannot emit {NAVIGATE_EVENT}: {err}");
    }
    let script = build_navigate_js_script(target)
        .map_err(|err| format!("cannot encode the deep link: {err}"))?;
    window
        .eval(&script)
        .map_err(|err| format!("cannot run the deep-link script: {err}"))
}

/// Shows the window and loads the Hub UI at `base_url`, through `/auth?token=` when the Hub
/// token is known (the Hub sets its session cookie and redirects to `/`).
pub(crate) fn navigate_main_window(app: &AppHandle, base_url: &str) -> Result<(), String> {
    let window = show_and_focus_main_window(app)?;
    let mut url = tauri::Url::parse(base_url)
        .map_err(|err| format!("invalid Hub URL '{base_url}': {err}"))?;
    if let Some(token) = current_token() {
        url.set_path("/auth");
        url.query_pairs_mut().clear().append_pair("token", &token);
    }
    window
        .navigate(url)
        .map_err(|err| format!("cannot load '{base_url}': {err}"))
}

/// Web pages only, never `file:` or other schemes.
fn is_web_link(url: &tauri::Url) -> bool {
    matches!(url.scheme(), "https" | "http")
}

/// Opens a `target="_blank"` link from the Hub UI in the default browser.
fn open_in_browser(url: &tauri::Url) {
    if !is_web_link(url) {
        warn!("not opening non-web link {url}");
        return;
    }
    #[cfg(target_os = "macos")]
    let mut command = std::process::Command::new("/usr/bin/open");
    #[cfg(target_os = "windows")]
    let mut command = std::process::Command::new("explorer");
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let mut command = std::process::Command::new("xdg-open");
    match command.arg(url.as_str()).spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || child.wait());
        }
        Err(err) => warn!("cannot open {url} in the browser: {err}"),
    }
}

/// Native folder picker, called by the web UI as `invoke('pick_repo_folder')`.
#[tauri::command]
async fn pick_repo_folder(app: AppHandle) -> Result<Option<String>, String> {
    let picked = tokio::task::spawn_blocking(move || {
        app.dialog()
            .file()
            .set_title("Select Git Repository")
            .blocking_pick_folder()
    })
    .await
    .map_err(|err| format!("folder picker failed: {err}"))?;
    Ok(picked
        .and_then(|path| path.into_path().ok())
        .map(|path| path.to_string_lossy().into_owned()))
}

/// Attaches to a healthy Hub of the owner's home on 7742, or serves one.
async fn connect_hub(app: &AppHandle) -> Result<(DaemonMode, String), String> {
    let opts = engine_options()?;
    if hub_answers(DEFAULT_HUB_PORT, &opts.hub_home).await {
        return Ok((DaemonMode::Attached, loopback_base_url(DEFAULT_HUB_PORT)));
    }
    let hub = EmbeddedHub::start(opts, DEFAULT_HUB_PORT).await?;
    let url = hub.base_url.clone();
    *app.state::<SharedDesktopState>().embedded.lock().await = Some(hub);
    Ok((DaemonMode::Embedded, url))
}

/// Puts `message` on the splash page (the window is still on `dist/index.html`).
fn show_startup_error(app: &AppHandle, message: &str) {
    let Ok(window) = show_and_focus_main_window(app) else {
        return;
    };
    let Ok(text) = serde_json::to_string(message) else {
        return;
    };
    let script = format!(
        "(function(m){{var e=document.getElementById('swarm-startup-error');\
         if(!e){{e=document.createElement('p');e.id='swarm-startup-error';\
         e.style.color='#f87171';document.body.appendChild(e);}}e.textContent=m;}})({text});"
    );
    if let Err(err) = window.eval(&script) {
        warn!("cannot show the startup error: {err}");
    }
}

/// Connects to a Hub (retrying every 3s with the reason on the splash), then starts the tray
/// monitor.
async fn initialize_session(app: AppHandle, handles: TrayHandles) {
    sync_start_at_login(&handles).await;
    let shared = app.state::<SharedDesktopState>();
    loop {
        let attempt = {
            let _lifecycle = shared.lifecycle.lock().await;
            connect_hub(&app).await
        };
        match attempt {
            Ok((mode, base_url)) => {
                switch_endpoint(&app, &handles, mode, &base_url);
                break;
            }
            Err(err) => {
                error!("cannot start or attach to a Hub: {err}");
                show_startup_error(
                    &app,
                    &format!("Cannot start the Hub: {err}. Retrying every 3 seconds…"),
                );
                tokio::time::sleep(STARTUP_RETRY).await;
            }
        }
    }
    tauri::async_runtime::spawn(monitor::run_monitor(app.clone(), handles));
}

#[cfg(target_os = "macos")]
fn handle_reopen(app: &AppHandle) {
    let shown = match with_runtime(app, DesktopRuntimeState::take_pending_alert_target) {
        Some(target) => focus_and_navigate(app, &target),
        None => show_and_focus_main_window(app).map(drop),
    };
    if let Err(err) = shown {
        warn!("reopen could not show the window: {err}");
    }
}

/// Runs the desktop app until Tray → Quit.
pub fn run() -> Result<(), String> {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();

    let initial =
        DesktopRuntimeState::new(DaemonMode::Embedded, loopback_base_url(DEFAULT_HUB_PORT));
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .manage(SharedDesktopState {
            runtime: Mutex::new(initial),
            lifecycle: tokio::sync::Mutex::new(()),
            embedded: tokio::sync::Mutex::new(None),
        })
        .invoke_handler(tauri::generate_handler![pick_repo_folder])
        .on_window_event(|window, event| {
            if window.label() == MAIN_WINDOW_LABEL
                && let WindowEvent::CloseRequested { api, .. } = event
            {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .setup(|app| {
            // Built here, not from the config alone, to send new-window links to the browser.
            // It opens on the `dist/` splash; `switch_endpoint` loads the Hub URL.
            let config = app
                .config()
                .app
                .windows
                .iter()
                .find(|window| window.label == MAIN_WINDOW_LABEL)
                .cloned()
                .ok_or("tauri.conf.json has no main window")?;
            tauri::WebviewWindowBuilder::from_config(app.handle(), &config)?
                .on_new_window(|url, _features| {
                    open_in_browser(&url);
                    tauri::webview::NewWindowResponse::Deny
                })
                .build()?;
            let handle = app.handle().clone();
            let summary = with_runtime(&handle, |rt| rt.latest_summary().clone());
            let handles = build_tray(&handle, &summary)?;
            app.manage(handles.clone());
            tauri::async_runtime::spawn(initialize_session(handle, handles));
            Ok(())
        })
        .build(tauri::generate_context!())
        .map_err(|err| format!("cannot build the desktop app: {err}"))?;

    app.run(|app, event| match event {
        #[cfg(target_os = "macos")]
        tauri::RunEvent::Reopen { .. } => handle_reopen(app),
        // Cmd+Q, logout and Tray → Quit: release `hub.lock`, stop workers, drop `hub.token`.
        tauri::RunEvent::Exit => tauri::async_runtime::block_on(shutdown_embedded(app)),
        _ => {}
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_web_links_go_to_the_browser() {
        let web = |s: &str| s.parse::<tauri::Url>().map(|url| super::is_web_link(&url));
        assert_eq!(
            web("https://github.com/bristowbuilt/swarm-runner"),
            Ok(true)
        );
        assert_eq!(web("http://127.0.0.1:7742/"), Ok(true));
        assert_eq!(web("file:///etc/passwd"), Ok(false));
        assert_eq!(web("javascript:alert(1)"), Ok(false));
        assert_eq!(web("smb://host/share"), Ok(false));
    }
}
