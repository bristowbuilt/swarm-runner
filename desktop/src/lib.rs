//! Native Tauri v2 desktop application shell for `swarm-runner`.
//!
//! Features:
//! - Probes `http://127.0.0.1:7742/health` at startup: attaches to an existing healthy
//!   `swarm-runner-hub` daemon or boots an embedded in-process `SwarmHub` (with ephemeral
//!   loopback fallback when 7742 is occupied).
//! - Close-to-tray persistence (closing the window hides it; only Tray → Quit exits).
//! - Live menu-bar / system-tray status, Open Window, Jump to Latest Alert, Start at Login
//!   (`launchd`), Restart Daemon, and Quit.
//! - Native OS folder picker (`pick_repo_folder`), native OS notifications driven strictly by
//!   `NotificationTracker`, and click-to-focus deep-link navigation (`focus_and_navigate` +
//!   `swarm:navigate` event + `window.__swarmDesktopNavigate`).

pub mod platform;
pub mod state;

use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use swarm_runner::adapters::drivers::{MultiDriverExecutor, TurnExecutor};
use swarm_runner::adapters::hub::{HubEvent, SwarmHub, default_hub_home};
use swarm_runner::adapters::hub_web::build_hub_router;
use swarm_runner::adapters::remote_auth::{read_remote_config, validate_bind_addr};
use swarm_runner::adapters::service::{
    install_service, install_service_with_bind, restart_service, service_status, uninstall_service,
};
use swarm_runner::adapters::win_job::{HubPidGuard, HubProcessGroup, wait_for_shutdown_signal};
use swarm_runner::cli::stop::hub_shutdown_router;
use swarm_runner::core::desktop::{
    DEFAULT_HUB_PORT, DaemonMode, DeepLinkTarget, DesktopNotification, HealthProbeOutcome,
    StartupDecision, TraySummary, loopback_base_url, resolve_embedded_endpoint,
    select_startup_mode,
};
use swarm_runner::core::remote_auth::is_loopback_ip;
use tauri::image::Image;
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{TrayIcon, TrayIconBuilder};
use tauri::{AppHandle, Emitter, Manager, WebviewWindow, WindowEvent};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_notification::NotificationExt;
use tokio::net::TcpListener;
use tokio::sync::broadcast::error::RecvError;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::{error, info, warn};

use crate::platform::{
    MENU_ID_OPEN, MENU_ID_OPEN_ALERT, MENU_ID_QUIT, MENU_ID_RESTART_DAEMON, MENU_ID_START_AT_LOGIN,
    MENU_ID_STATUS, TrayMenuSpec, should_focus_window_on_tray_event, tray_icon_bytes_for_platform,
    tray_menu_spec,
};
#[cfg(target_os = "macos")]
use crate::state::format_macos_tray_title;
use crate::state::{
    BoardApiResponse, DesktopRuntimeState, ReposApiResponse, build_navigate_js_script,
    parse_hub_ws_event, ws_url_from_base,
};

/// Main window label matching `desktop/tauri.conf.json`.
pub const MAIN_WINDOW_LABEL: &str = "main";

/// Tray icon identifier.
pub const TRAY_ID: &str = "swarm-hub-tray";

/// Tauri event emitted when the desktop shell directs `ui/hub.html` to a specific repo/tab/run.
pub const NAVIGATE_EVENT: &str = "swarm:navigate";

const HEALTH_PROBE_TIMEOUT: Duration = Duration::from_millis(500);
const HTTP_POLL_TIMEOUT: Duration = Duration::from_secs(3);
const POLL_INTERVAL: Duration = Duration::from_secs(3);
const WS_RECONNECT_DELAY: Duration = Duration::from_secs(2);
const EMBEDDED_SHUTDOWN_GRACE: Duration = Duration::from_secs(1);
const LAUNCHD_HEALTH_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const LAUNCHD_HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(150);

/// Graceful shutdown handle for an in-process embedded HTTP server (`axum::serve`).
#[derive(Debug)]
pub struct EmbeddedServerHandle {
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    server_task: tokio::task::JoinHandle<()>,
}

impl EmbeddedServerHandle {
    /// Spawns `axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())`
    /// wired to a graceful shutdown channel so real TCP peer IPs (`ConnectInfo<SocketAddr>`) are
    /// always attached for `remote_auth_and_host_guard`.
    pub fn spawn(listener: TcpListener, router: axum::Router) -> Self {
        Self::spawn_inner(listener, router, None, None)
    }

    /// Spawns the embedded HTTP server with an additional external shutdown trigger (such as
    /// `POST /api/system/shutdown`) and callback invoked when that trigger fires.
    pub fn spawn_with_shutdown<F>(
        listener: TcpListener,
        router: axum::Router,
        shutdown_trigger: Arc<tokio::sync::Notify>,
        on_trigger: F,
    ) -> Self
    where
        F: FnOnce() + Send + 'static,
    {
        Self::spawn_inner(
            listener,
            router,
            Some(shutdown_trigger),
            Some(Box::new(on_trigger)),
        )
    }

    fn spawn_inner(
        listener: TcpListener,
        router: axum::Router,
        shutdown_trigger: Option<Arc<tokio::sync::Notify>>,
        on_trigger: Option<Box<dyn FnOnce() + Send>>,
    ) -> Self {
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
        let shutdown_tx_for_trigger = shutdown_tx.clone();
        let server_task = tokio::spawn(async move {
            let server = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                let wait_watch = async {
                    if *shutdown_rx.borrow() {
                        return;
                    }
                    while shutdown_rx.changed().await.is_ok() {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                };
                if let Some(trigger) = shutdown_trigger {
                    tokio::select! {
                        () = wait_watch => {}
                        () = trigger.notified() => {
                            if let Some(cb) = on_trigger {
                                cb();
                            }
                            let _ = shutdown_tx_for_trigger.send(true);
                        }
                    }
                } else {
                    wait_watch.await;
                }
            });
            if let Err(err) = server.await {
                error!("embedded SwarmHub server exited with error: {err}");
            }
        });
        Self {
            shutdown_tx,
            server_task,
        }
    }

    /// Subscribes to the shutdown signal so companion tasks (such as `run_embedded_monitor`)
    /// stop in lockstep with the embedded HTTP server.
    pub fn subscribe_shutdown(&self) -> tokio::sync::watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    /// Signals graceful shutdown and awaits completion of the server task (bounded by
    /// `grace_timeout`, aborting lingering keep-alive/WS tasks afterward) so the bound loopback
    /// port is guaranteed to be released before returning.
    pub async fn shutdown(self, grace_timeout: Duration) {
        let _ = self.shutdown_tx.send(true);
        let mut server_task = self.server_task;
        if tokio::time::timeout(grace_timeout, &mut server_task)
            .await
            .is_err()
        {
            warn!(
                timeout_ms = grace_timeout.as_millis(),
                "embedded SwarmHub graceful shutdown timed out; aborting active connections"
            );
            server_task.abort();
            let _ = server_task.await;
        }
    }
}

/// Active embedded Hub + HTTP server + monitor tasks that must be torn down together before
/// handing off port `7742` to `launchd` or exiting cleanly.
#[derive(Debug)]
struct EmbeddedSessionHandle<E: TurnExecutor + 'static = MultiDriverExecutor> {
    hub: Arc<SwarmHub<E>>,
    server: EmbeddedServerHandle,
    monitor_task: Option<tokio::task::JoinHandle<()>>,
    pid_guard: Option<HubPidGuard>,
    _process_group: HubProcessGroup,
}

impl<E: TurnExecutor + 'static> EmbeddedSessionHandle<E> {
    async fn shutdown(self) {
        let Self {
            hub,
            server,
            monitor_task,
            pid_guard,
            _process_group,
        } = self;
        // Stop in-process supervisors/drivers and mark active runs `interrupted` before releasing
        // the port so they never get orphaned against the new launchd daemon (same as CLI shutdown).
        info!("shutting down active embedded swarms before server teardown");
        hub.shutdown_all_swarms();
        server.shutdown(EMBEDDED_SHUTDOWN_GRACE).await;
        if let Some(mut monitor) = monitor_task
            && tokio::time::timeout(EMBEDDED_SHUTDOWN_GRACE, &mut monitor)
                .await
                .is_err()
        {
            monitor.abort();
            let _ = monitor.await;
        }
        drop(pid_guard);
    }
}

async fn shutdown_embedded_session(app: &AppHandle) {
    let shared = app.state::<SharedDesktopState>();
    let prior_embedded = {
        let mut slot = shared.embedded_session.lock().await;
        slot.take()
    };
    if let Some(embedded_handle) = prior_embedded {
        embedded_handle.shutdown().await;
    }
}

struct StartedEmbeddedHub {
    base_url: String,
    hub: Arc<SwarmHub<MultiDriverExecutor>>,
    server: EmbeddedServerHandle,
    pid_guard: Option<HubPidGuard>,
    process_group: HubProcessGroup,
    http_shutdown_rx: tokio::sync::oneshot::Receiver<()>,
}

/// Managed shared state registered on Tauri's application container.
#[derive(Debug)]
struct SharedDesktopState {
    runtime: Mutex<DesktopRuntimeState>,
    lifecycle_lock: tokio::sync::Mutex<()>,
    embedded_session: tokio::sync::Mutex<Option<EmbeddedSessionHandle>>,
}

impl SharedDesktopState {
    fn new(daemon_mode: DaemonMode, base_url: String) -> Self {
        Self {
            runtime: Mutex::new(DesktopRuntimeState::new(daemon_mode, base_url)),
            lifecycle_lock: tokio::sync::Mutex::new(()),
            embedded_session: tokio::sync::Mutex::new(None),
        }
    }
}

/// Live handles to tray icon + dynamic menu items updated whenever repo status changes.
#[derive(Clone)]
struct TrayHandles {
    tray: TrayIcon,
    status_item: MenuItem<tauri::Wry>,
    alert_item: MenuItem<tauri::Wry>,
    start_at_login_item: Option<CheckMenuItem<tauri::Wry>>,
}

/// Active Hub backing session: either attached to a running local daemon or embedded in-process.
enum HubSession {
    Attached { base_url: String },
    Embedded(StartedEmbeddedHub),
}

impl HubSession {
    const fn daemon_mode(&self) -> DaemonMode {
        match self {
            Self::Attached { .. } => DaemonMode::Attached,
            Self::Embedded(_) => DaemonMode::Embedded,
        }
    }

    fn base_url(&self) -> &str {
        match self {
            Self::Attached { base_url } => base_url,
            Self::Embedded(started) => &started.base_url,
        }
    }
}

/// Whether a link the Hub asked to open in a new window may go to the system browser: web
/// pages only, never `file:` or other schemes.
fn is_web_link(url: &tauri::Url) -> bool {
    matches!(url.scheme(), "https" | "http")
}

/// Opens a web link in the user's default browser. The app's own window does not open new
/// windows, so without this every `target="_blank"` link in the Hub (release page, sign-in
/// URL, GitHub, Linear) did nothing.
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
        Err(err) => warn!("failed to open {url} in the browser: {err}"),
    }
}

/// Native OS directory picker invoked by `ui/hub.html` via `window.__TAURI__.core.invoke('pick_repo_folder')`.
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri command handlers receive AppHandle by value from generated IPC wrapper"
)]
async fn pick_repo_folder(app: AppHandle) -> Result<Option<String>, String> {
    let picked = tokio::task::spawn_blocking(move || {
        app.dialog()
            .file()
            .set_title("Select Git Repository")
            .blocking_pick_folder()
    })
    .await
    .map_err(|err| format!("folder picker task failed: {err}"))?;

    Ok(picked.and_then(|file_path| {
        file_path
            .into_path()
            .ok()
            .map(|path| path.to_string_lossy().into_owned())
    }))
}

/// Brings the main window to the foreground and navigates `ui/hub.html` to `{ repo_id, tab, run_id }`.
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri command handlers receive AppHandle and deserialized payload by value"
)]
fn focus_and_navigate(app: AppHandle, target: DeepLinkTarget) -> Result<(), String> {
    focus_and_navigate_inner(&app, &target)
}

fn show_and_focus_main_window(app: &AppHandle) -> Result<WebviewWindow, String> {
    let window = app
        .get_webview_window(MAIN_WINDOW_LABEL)
        .ok_or_else(|| format!("main window '{MAIN_WINDOW_LABEL}' not found"))?;
    let _ = window.unminimize();
    window
        .show()
        .map_err(|err| format!("failed to show main window: {err}"))?;
    let _ = window.set_focus();
    Ok(window)
}

fn focus_and_navigate_inner(app: &AppHandle, target: &DeepLinkTarget) -> Result<(), String> {
    let window = show_and_focus_main_window(app)?;
    if let Err(err) = app.emit(NAVIGATE_EVENT, target) {
        warn!("failed to emit {NAVIGATE_EVENT}: {err}");
    }
    let script = build_navigate_js_script(target)
        .map_err(|err| format!("failed to build deep-link JS payload: {err}"))?;
    window
        .eval(&script)
        .map_err(|err| format!("failed to evaluate deep-link navigation script: {err}"))?;
    Ok(())
}

fn navigate_main_window(app: &AppHandle, base_url: &str) -> Result<(), String> {
    let window = show_and_focus_main_window(app)?;
    let url = tauri::Url::parse(base_url)
        .map_err(|err| format!("invalid Hub URL '{base_url}': {err}"))?;
    window
        .navigate(url)
        .map_err(|err| format!("failed to navigate main window to '{base_url}': {err}"))?;
    Ok(())
}

fn reload_main_window_url(app: &AppHandle, base_url: &str) -> Result<(), String> {
    let window = app
        .get_webview_window(MAIN_WINDOW_LABEL)
        .ok_or_else(|| format!("main window '{MAIN_WINDOW_LABEL}' not found"))?;
    let url = tauri::Url::parse(base_url)
        .map_err(|err| format!("invalid Hub URL '{base_url}': {err}"))?;
    window
        .navigate(url)
        .map_err(|err| format!("failed to navigate main window to '{base_url}': {err}"))?;
    Ok(())
}

/// Probes `GET http://127.0.0.1:<port>/health` with a bounded timeout and converts the result
/// into the pure core [`HealthProbeOutcome`].
pub async fn probe_local_hub_health(client: &reqwest::Client, port: u16) -> HealthProbeOutcome {
    let url = format!("{}/health", loopback_base_url(port));
    match client.get(&url).timeout(HEALTH_PROBE_TIMEOUT).send().await {
        Ok(resp) => {
            let status_code = resp.status().as_u16();
            match resp.text().await {
                Ok(body) => HealthProbeOutcome::HttpResponse { status_code, body },
                Err(err) => HealthProbeOutcome::Unreachable {
                    reason: format!("failed reading health response body: {err}"),
                },
            }
        }
        Err(err) => HealthProbeOutcome::Unreachable {
            reason: err.to_string(),
        },
    }
}

/// Polls `GET http://127.0.0.1:<port>/health` until a healthy `swarm-runner-hub` daemon responds
/// (`StartupDecision::Attach`) or `timeout` elapses.
pub async fn wait_for_daemon_health(
    client: &reqwest::Client,
    port: u16,
    timeout: Duration,
    poll_interval: Duration,
) -> Option<String> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let probe = probe_local_hub_health(client, port).await;
        if let StartupDecision::Attach { base_url } = select_startup_mode(&probe, port) {
            return Some(base_url);
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return None;
        }
        let sleep_for = poll_interval.min(deadline.saturating_duration_since(now));
        tokio::time::sleep(sleep_for).await;
    }
}

async fn start_embedded_hub(preferred_port: u16) -> Result<StartedEmbeddedHub, String> {
    let process_group = HubProcessGroup::install_kill_on_close();
    let (listener, endpoint) = bind_embedded_listener(preferred_port).await?;
    let hub_home = default_hub_home();
    let hub = Arc::new(
        SwarmHub::open(hub_home.clone(), Arc::new(MultiDriverExecutor::new()))
            .map_err(|err| format!("failed to open embedded SwarmHub: {err}"))?,
    );
    let pid_guard = match HubPidGuard::create(&hub_home, std::process::id()) {
        Ok(guard) => Some(guard),
        Err(err) => {
            warn!("failed to write embedded hub.pid: {err}");
            None
        }
    };
    let base_url = endpoint.base_url.clone();
    hub.set_base_url(base_url.clone());
    let shutdown_trigger = Arc::new(tokio::sync::Notify::new());
    let router = build_hub_router(Arc::clone(&hub))
        .merge(hub_shutdown_router(Arc::clone(&shutdown_trigger)));
    if endpoint.used_fallback_port {
        warn!(
            preferred_port = endpoint.preferred_port,
            actual_port = endpoint.actual_port,
            "preferred Hub port occupied; started embedded SwarmHub on fallback port"
        );
    } else {
        info!(%base_url, "started embedded SwarmHub server");
    }
    let (http_shutdown_tx, http_shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let hub_for_trigger = Arc::clone(&hub);
    let server =
        EmbeddedServerHandle::spawn_with_shutdown(listener, router, shutdown_trigger, move || {
            info!("embedded SwarmHub HTTP shutdown requested; shutting down active swarms");
            hub_for_trigger.shutdown_all_swarms();
            let _ = http_shutdown_tx.send(());
        });
    Ok(StartedEmbeddedHub {
        base_url,
        hub,
        server,
        pid_guard,
        process_group,
        http_shutdown_rx,
    })
}

async fn boot_or_attach_hub(
    client: &reqwest::Client,
    preferred_port: u16,
) -> Result<HubSession, String> {
    let probe = probe_local_hub_health(client, preferred_port).await;
    match select_startup_mode(&probe, preferred_port) {
        StartupDecision::Attach { base_url } => {
            info!(%base_url, "attaching desktop app to existing swarm-runner-hub daemon");
            Ok(HubSession::Attached { base_url })
        }
        StartupDecision::Embed { preferred_port } => {
            let started = start_embedded_hub(preferred_port).await?;
            Ok(HubSession::Embedded(started))
        }
    }
}

fn spawn_http_shutdown_watcher(
    app: AppHandle,
    http_shutdown_rx: tokio::sync::oneshot::Receiver<()>,
) {
    tokio::spawn(async move {
        if http_shutdown_rx.await.is_ok() {
            shutdown_embedded_session(&app).await;
            app.exit(0);
        }
    });
}

async fn bind_embedded_listener(
    preferred_port: u16,
) -> Result<
    (
        TcpListener,
        swarm_runner::core::desktop::EmbeddedBindOutcome,
    ),
    String,
> {
    if preferred_port != 0
        && let Ok(listener) = TcpListener::bind(("127.0.0.1", preferred_port)).await
        && let Some(outcome) = resolve_embedded_endpoint(preferred_port, true, 0)
    {
        return Ok((listener, outcome));
    }

    let fallback = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|err| format!("failed to bind ephemeral loopback port: {err}"))?;
    let ephemeral_port = fallback
        .local_addr()
        .map_err(|err| format!("failed to inspect ephemeral listener address: {err}"))?
        .port();
    let outcome = resolve_embedded_endpoint(preferred_port, false, ephemeral_port)
        .ok_or_else(|| "ephemeral loopback bind returned port 0".to_owned())?;
    Ok((fallback, outcome))
}

type TrayMenuBundle = (
    Menu<tauri::Wry>,
    MenuItem<tauri::Wry>,
    MenuItem<tauri::Wry>,
    Option<CheckMenuItem<tauri::Wry>>,
);

fn build_tray_menu(
    app: &AppHandle,
    initial_summary: &TraySummary,
    spec: TrayMenuSpec,
) -> Result<TrayMenuBundle, String> {
    let status_item = MenuItem::with_id(
        app,
        MENU_ID_STATUS,
        &initial_summary.status_header,
        false,
        None::<&str>,
    )
    .map_err(|err| format!("failed to create status menu item: {err}"))?;
    let open_item = MenuItem::with_id(app, MENU_ID_OPEN, "Open Window", true, None::<&str>)
        .map_err(|err| format!("failed to create open menu item: {err}"))?;
    let alert_item = MenuItem::with_id(
        app,
        MENU_ID_OPEN_ALERT,
        "No Recent Alerts",
        false,
        None::<&str>,
    )
    .map_err(|err| format!("failed to create alert menu item: {err}"))?;
    let sep1 = PredefinedMenuItem::separator(app)
        .map_err(|err| format!("failed to create tray separator: {err}"))?;

    let start_at_login_item = spec
        .start_at_login_label
        .map(|label| {
            CheckMenuItem::with_id(
                app,
                MENU_ID_START_AT_LOGIN,
                label,
                spec.show_start_at_login,
                false,
                None::<&str>,
            )
            .map_err(|err| format!("failed to create login check item: {err}"))
        })
        .transpose()?;

    let restart_item = MenuItem::with_id(
        app,
        MENU_ID_RESTART_DAEMON,
        spec.reload_or_restart_label,
        true,
        None::<&str>,
    )
    .map_err(|err| format!("failed to create restart menu item: {err}"))?;
    let sep2 = PredefinedMenuItem::separator(app)
        .map_err(|err| format!("failed to create tray separator: {err}"))?;
    let quit_item = MenuItem::with_id(app, MENU_ID_QUIT, "Quit", true, None::<&str>)
        .map_err(|err| format!("failed to create quit menu item: {err}"))?;

    let mut items: Vec<&dyn tauri::menu::IsMenuItem<tauri::Wry>> =
        vec![&status_item, &open_item, &alert_item, &sep1];
    if let Some(ref login_item) = start_at_login_item {
        items.push(login_item);
    }
    items.extend([
        &restart_item as &dyn tauri::menu::IsMenuItem<tauri::Wry>,
        &sep2,
        &quit_item,
    ]);

    let menu = Menu::with_items(app, &items)
        .map_err(|err| format!("failed to construct tray menu: {err}"))?;
    Ok((menu, status_item, alert_item, start_at_login_item))
}

fn build_tray(app: &AppHandle, initial_summary: &TraySummary) -> Result<TrayHandles, String> {
    let spec = tray_menu_spec(cfg!(target_os = "macos"));
    let (menu, status_item, alert_item, start_at_login_item) =
        build_tray_menu(app, initial_summary, spec)?;

    let tray_icon = Image::from_bytes(tray_icon_bytes_for_platform(cfg!(target_os = "macos")))
        .map_err(|err| format!("failed to decode tray icon PNG: {err}"))?;

    let login_item_for_menu = start_at_login_item.clone();
    let builder = TrayIconBuilder::with_id(TRAY_ID)
        .icon(tray_icon)
        .tooltip(&initial_summary.status_header)
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(move |app_handle, event| {
            handle_tray_menu_event(
                app_handle,
                event.id().as_ref(),
                login_item_for_menu.as_ref(),
            );
        })
        .on_tray_icon_event(|tray, event| {
            if should_focus_window_on_tray_event(&event)
                && let Err(err) = show_and_focus_main_window(tray.app_handle())
            {
                warn!("tray click failed to show window: {err}");
            }
        });

    #[cfg(target_os = "macos")]
    let builder = builder.icon_as_template(spec.use_template_icon);

    let tray = builder
        .build(app)
        .map_err(|err| format!("failed to build system tray icon: {err}"))?;

    Ok(TrayHandles {
        tray,
        status_item,
        alert_item,
        start_at_login_item,
    })
}

fn handle_tray_menu_event(
    app: &AppHandle,
    menu_id: &str,
    start_at_login_item: Option<&CheckMenuItem<tauri::Wry>>,
) {
    match menu_id {
        MENU_ID_OPEN => {
            if let Err(err) = show_and_focus_main_window(app) {
                warn!("Open Window failed: {err}");
            }
        }
        MENU_ID_OPEN_ALERT => {
            let shared = app.state::<SharedDesktopState>();
            let target = shared.runtime.lock().ok().and_then(|mut rt| {
                rt.clear_pending_alert_target();
                rt.latest_alert_target().cloned()
            });
            if let Some(target) = target {
                if let Err(err) = focus_and_navigate_inner(app, &target) {
                    warn!("Jump to Latest Alert failed: {err}");
                }
            } else if let Err(err) = show_and_focus_main_window(app) {
                warn!("Open Window fallback failed: {err}");
            }
        }
        MENU_ID_START_AT_LOGIN => {
            if !cfg!(target_os = "macos") {
                return;
            }
            let Some(start_at_login_item) = start_at_login_item else {
                return;
            };
            let desired_checked = start_at_login_item.is_checked().unwrap_or(false);
            let item = start_at_login_item.clone();
            let app_clone = app.clone();
            tauri::async_runtime::spawn(async move {
                handle_start_at_login_toggle(app_clone, item, desired_checked).await;
            });
        }
        MENU_ID_RESTART_DAEMON => {
            let shared = app.state::<SharedDesktopState>();
            let (mode, base_url) = shared.runtime.lock().map_or_else(
                |_| (DaemonMode::Embedded, loopback_base_url(DEFAULT_HUB_PORT)),
                |rt| (rt.daemon_mode(), rt.base_url().to_owned()),
            );
            let app_clone = app.clone();
            tauri::async_runtime::spawn(async move {
                if cfg!(target_os = "macos") && mode == DaemonMode::Attached {
                    let restart_res = tokio::task::spawn_blocking(restart_service).await;
                    match restart_res {
                        Ok(Ok(pid)) => {
                            info!(?pid, "restarted launchd swarm-runner-hub daemon");
                            tokio::time::sleep(Duration::from_millis(600)).await;
                            if let Err(err) = navigate_main_window(&app_clone, &base_url) {
                                warn!("failed reloading WebView after daemon restart: {err}");
                            }
                        }
                        Ok(Err(err)) => {
                            warn!("launchd daemon restart failed: {err}");
                        }
                        Err(err) => {
                            warn!("launchd restart task failed: {err}");
                        }
                    }
                } else if let Err(err) = navigate_main_window(&app_clone, &base_url) {
                    warn!("failed reloading Hub view: {err}");
                }
            });
        }
        MENU_ID_QUIT => {
            info!("explicit Quit selected from tray menu");
            let app_clone = app.clone();
            tauri::async_runtime::spawn(async move {
                shutdown_embedded_session(&app_clone).await;
                app_clone.exit(0);
            });
        }
        _ => {}
    }
}

async fn disable_start_at_login(item: &CheckMenuItem<tauri::Wry>) {
    match tokio::task::spawn_blocking(uninstall_service).await {
        Ok(Ok(_)) => {
            let _ = item.set_checked(false);
            info!(enabled = false, "updated launchd Start at Login");
        }
        Ok(Err(err)) => {
            warn!("failed to toggle launchd Start at Login: {err}");
            let _ = item.set_checked(true);
        }
        Err(err) => {
            warn!("launchd toggle task panicked/cancelled: {err}");
            let _ = item.set_checked(true);
        }
    }
}

fn resolve_launchd_bind_override(hub_home: &Path) -> Option<String> {
    match read_remote_config(hub_home) {
        Ok(remote) if remote.enabled => match validate_bind_addr(&remote.bind_addr) {
            Ok(bind_addr) if !is_loopback_ip(&bind_addr) => Some(bind_addr),
            Ok(_) => None,
            Err(err) => {
                warn!(
                    path = %hub_home.display(),
                    "ignoring invalid bind_addr in remote.json before launchd install: {err}"
                );
                None
            }
        },
        Ok(_) => None,
        Err(err) => {
            warn!(
                path = %hub_home.display(),
                "failed to read remote.json before launchd install; falling back to loopback: {err}"
            );
            None
        }
    }
}

async fn install_launchd_service_blocking() -> bool {
    match tokio::task::spawn_blocking(|| {
        let hub_home = default_hub_home();
        if let Some(bind_addr) = resolve_launchd_bind_override(&hub_home) {
            install_service_with_bind(DEFAULT_HUB_PORT, None, Some(bind_addr))
        } else {
            install_service(DEFAULT_HUB_PORT, None)
        }
    })
    .await
    {
        Ok(Ok(report)) => {
            info!(
                port = report.port,
                pid = ?report.pid,
                "installed launchd swarm-runner-hub service"
            );
            true
        }
        Ok(Err(err)) => {
            warn!("failed to install launchd Start at Login service: {err}");
            false
        }
        Err(err) => {
            warn!("launchd install task panicked/cancelled: {err}");
            false
        }
    }
}

async fn handle_start_at_login_toggle(
    app: AppHandle,
    item: CheckMenuItem<tauri::Wry>,
    desired_checked: bool,
) {
    let shared = app.state::<SharedDesktopState>();
    let _lifecycle_guard = shared.lifecycle_lock.lock().await;

    if !desired_checked {
        disable_start_at_login(&item).await;
        return;
    }

    // Enabling Start at Login (launchd): if currently serving an embedded Hub, gracefully shut
    // down the embedded HTTP server and monitor first so port 7742 is released before launchd
    // starts the persistent daemon (avoiding EADDRINUSE crash loops).
    let prior_embedded = {
        let mut slot = shared.embedded_session.lock().await;
        slot.take()
    };
    let was_embedded = prior_embedded.is_some()
        || shared
            .runtime
            .lock()
            .is_ok_and(|rt| rt.daemon_mode() == DaemonMode::Embedded);

    if let Some(embedded_handle) = prior_embedded {
        info!("shutting down embedded SwarmHub before installing launchd service");
        embedded_handle.shutdown().await;
    }

    let installed = install_launchd_service_blocking().await;

    if !was_embedded {
        let _ = item.set_checked(installed);
        if installed {
            info!(enabled = true, "updated launchd Start at Login");
        }
        return;
    }

    complete_embedded_to_launchd_handoff(&app, &item, installed).await;
}

async fn complete_embedded_to_launchd_handoff(
    app: &AppHandle,
    item: &CheckMenuItem<tauri::Wry>,
    installed: bool,
) {
    let client = match reqwest::Client::builder().build() {
        Ok(c) => c,
        Err(err) => {
            warn!("failed to construct HTTP client for launchd health poll: {err}");
            if installed {
                let _ = tokio::task::spawn_blocking(uninstall_service).await;
            }
            restore_embedded_after_handoff_failure(app, item).await;
            return;
        }
    };

    if installed
        && let Some(attached_url) = wait_for_daemon_health(
            &client,
            DEFAULT_HUB_PORT,
            LAUNCHD_HEALTH_WAIT_TIMEOUT,
            LAUNCHD_HEALTH_POLL_INTERVAL,
        )
        .await
    {
        let shared = app.state::<SharedDesktopState>();
        let updated_summary = shared.runtime.lock().map_or_else(
            |_| swarm_runner::core::desktop::summarize_tray(&[], DaemonMode::Attached),
            |mut rt| rt.transition_to_attached(attached_url.clone()),
        );
        let _ = item.set_checked(true);
        if let Some(handles) = app.try_state::<TrayHandles>() {
            let handles_owned = (*handles).clone();
            apply_tray_and_notifications(app, &handles_owned, &updated_summary, &[], None);
            let monitor_app = app.clone();
            let monitor_url = attached_url.clone();
            tokio::spawn(async move {
                run_attached_monitor(client, monitor_url, monitor_app, handles_owned).await;
            });
        }
        if let Err(err) = reload_main_window_url(app, &attached_url) {
            warn!("failed reloading main window onto attached launchd daemon: {err}");
        }
        info!(%attached_url, "completed clean embedded-to-launchd handoff");
        return;
    }

    if installed {
        warn!(
            port = DEFAULT_HUB_PORT,
            "newly installed launchd daemon did not report healthy within timeout; rolling back to embedded mode"
        );
        let _ = tokio::task::spawn_blocking(uninstall_service).await;
    }
    restore_embedded_after_handoff_failure(app, item).await;
}

async fn restore_embedded_after_handoff_failure(app: &AppHandle, item: &CheckMenuItem<tauri::Wry>) {
    let _ = item.set_checked(false);
    match start_embedded_hub(DEFAULT_HUB_PORT).await {
        Ok(StartedEmbeddedHub {
            base_url,
            hub,
            server,
            pid_guard,
            process_group,
            http_shutdown_rx,
        }) => {
            let shared = app.state::<SharedDesktopState>();
            let updated_summary = shared.runtime.lock().map_or_else(
                |_| swarm_runner::core::desktop::summarize_tray(&[], DaemonMode::Embedded),
                |mut rt| rt.transition_to_embedded(base_url.clone()),
            );
            let monitor_task = if let Some(handles) = app.try_state::<TrayHandles>() {
                let handles_owned = (*handles).clone();
                apply_tray_and_notifications(app, &handles_owned, &updated_summary, &[], None);
                let shutdown_rx = server.subscribe_shutdown();
                let monitor_app = app.clone();
                let monitor_hub = Arc::clone(&hub);
                Some(tokio::spawn(async move {
                    run_embedded_monitor(monitor_hub, monitor_app, handles_owned, shutdown_rx)
                        .await;
                }))
            } else {
                None
            };
            let mut slot = shared.embedded_session.lock().await;
            *slot = Some(EmbeddedSessionHandle {
                hub,
                server,
                monitor_task,
                pid_guard,
                _process_group: process_group,
            });
            drop(slot);
            spawn_http_shutdown_watcher(app.clone(), http_shutdown_rx);
            if let Err(err) = reload_main_window_url(app, &base_url) {
                warn!("failed reloading main window onto restored embedded Hub: {err}");
            }
            info!(%base_url, "restored embedded SwarmHub after launchd handoff failure");
        }
        Err(err) => {
            error!("failed to restore embedded SwarmHub after launchd handoff failure: {err}");
        }
    }
}

fn apply_tray_and_notifications(
    app: &AppHandle,
    handles: &TrayHandles,
    summary: &TraySummary,
    notifications: &[DesktopNotification],
    latest_alert_label: Option<&str>,
) {
    let _ = handles.status_item.set_text(&summary.status_header);
    let _ = handles.tray.set_tooltip(Some(&summary.status_header));

    #[cfg(target_os = "macos")]
    {
        let title = format_macos_tray_title(summary);
        let _ = handles.tray.set_title(Some(&title));
    }

    if let Some(label) = latest_alert_label {
        let _ = handles.alert_item.set_text(label);
        let _ = handles.alert_item.set_enabled(true);
    }

    for notif in notifications {
        if let Err(err) = app
            .notification()
            .builder()
            .title(&notif.title)
            .body(&notif.body)
            .show()
        {
            warn!(
                repo_id = %notif.repo_id,
                kind = notif.kind.as_str(),
                "failed to show OS notification: {err}"
            );
        }
    }
}

async fn sync_start_at_login_checkbox(handles: &TrayHandles) {
    if !cfg!(target_os = "macos") {
        return;
    }
    let Some(ref start_at_login_item) = handles.start_at_login_item else {
        return;
    };
    if let Ok(status) = service_status(DEFAULT_HUB_PORT, None).await {
        let _ = start_at_login_item.set_checked(status.plist_installed);
    }
}

async fn poll_http_once(
    client: &reqwest::Client,
    base_url: &str,
    app: &AppHandle,
    handles: &TrayHandles,
) {
    let repos_url = format!("{base_url}/api/repos");
    let board_url = format!("{base_url}/api/board");

    let repos_fut = client.get(&repos_url).timeout(HTTP_POLL_TIMEOUT).send();
    let board_fut = client.get(&board_url).timeout(HTTP_POLL_TIMEOUT).send();
    let (repos_res, board_res) = tokio::join!(repos_fut, board_fut);

    let Ok(repos_resp) = repos_res else {
        return;
    };
    if !repos_resp.status().is_success() {
        return;
    }
    let Ok(repos_body) = repos_resp.json::<ReposApiResponse>().await else {
        return;
    };

    let cards = match board_res {
        Ok(resp) if resp.status().is_success() => resp
            .json::<BoardApiResponse>()
            .await
            .map_or_else(|_| Vec::new(), |b| b.cards),
        _ => Vec::new(),
    };

    apply_poll_result(app, handles, &repos_body.repos, &cards);
}

fn poll_embedded_once(
    hub: &Arc<SwarmHub<MultiDriverExecutor>>,
    app: &AppHandle,
    handles: &TrayHandles,
) {
    let Ok(repos) = hub.list_repos() else {
        return;
    };
    let cards = hub.list_board_cards().unwrap_or_default();
    apply_poll_result(app, handles, &repos, &cards);
}

fn apply_poll_result(
    app: &AppHandle,
    handles: &TrayHandles,
    repos: &[swarm_runner::adapters::hub::RepoListEntry],
    cards: &[swarm_runner::adapters::hub::HubBoardCard],
) {
    let shared = app.state::<SharedDesktopState>();
    let update = {
        let Ok(mut rt) = shared.runtime.lock() else {
            return;
        };
        let poll = rt.apply_poll(repos, cards);
        let alert_label = rt.latest_alert_label().map(ToOwned::to_owned);
        (poll, alert_label)
    };

    let (poll, alert_label) = update;
    if poll.tray_changed || !poll.notifications.is_empty() {
        apply_tray_and_notifications(
            app,
            handles,
            &poll.summary,
            &poll.notifications,
            alert_label.as_deref(),
        );
    }
}

fn handle_live_hub_event(app: &AppHandle, handles: &TrayHandles, event: &HubEvent) -> bool {
    let shared = app.state::<SharedDesktopState>();
    let (ws_update, summary, alert_label) = {
        let Ok(mut rt) = shared.runtime.lock() else {
            return false;
        };
        let upd = rt.apply_ws_event(event);
        let summary = rt.latest_summary().clone();
        let alert_label = rt.latest_alert_label().map(ToOwned::to_owned);
        (upd, summary, alert_label)
    };

    if let Some(notif) = ws_update.notification {
        apply_tray_and_notifications(app, handles, &summary, &[notif], alert_label.as_deref());
    }
    ws_update.needs_refresh
}

async fn run_attached_monitor(
    client: reqwest::Client,
    base_url: String,
    app: AppHandle,
    handles: TrayHandles,
) {
    // Immediate baseline hydration poll before streaming live WS events.
    poll_http_once(&client, &base_url, &app, &handles).await;

    let (refresh_tx, mut refresh_rx) = tokio::sync::mpsc::unbounded_channel::<()>();

    // Spawn reconnecting WebSocket listener on `/ws`.
    if let Some(ws_url) = ws_url_from_base(&base_url) {
        let app_ws = app.clone();
        let handles_ws = handles.clone();
        let tx = refresh_tx.clone();
        tauri::async_runtime::spawn(async move {
            loop {
                match tokio_tungstenite::connect_async(&ws_url).await {
                    Ok((ws_stream, _)) => {
                        let (_, mut read) = ws_stream.split();
                        while let Some(frame) = read.next().await {
                            match frame {
                                Ok(WsMessage::Text(text)) => {
                                    if let Some(event) = parse_hub_ws_event(text.as_str())
                                        && handle_live_hub_event(&app_ws, &handles_ws, &event)
                                    {
                                        let _ = tx.send(());
                                    }
                                }
                                Ok(WsMessage::Close(_)) | Err(_) => break,
                                _ => {}
                            }
                        }
                    }
                    Err(err) => {
                        warn!(%ws_url, "desktop WS connect failed, retrying: {err}");
                    }
                }
                tokio::time::sleep(WS_RECONNECT_DELAY).await;
            }
        });
    }

    // Periodic poll + WS-triggered immediate refresh loop.
    let mut ticker = tokio::time::interval(POLL_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ticker.tick().await;
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                poll_http_once(&client, &base_url, &app, &handles).await;
            }
            maybe_signal = refresh_rx.recv() => {
                if maybe_signal.is_none() {
                    break;
                }
                // Drain coalesced refresh hints.
                while refresh_rx.try_recv().is_ok() {}
                poll_http_once(&client, &base_url, &app, &handles).await;
            }
        }
    }
}

async fn run_embedded_monitor(
    hub: Arc<SwarmHub<MultiDriverExecutor>>,
    app: AppHandle,
    handles: TrayHandles,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) {
    if *shutdown_rx.borrow() {
        return;
    }

    // Immediate baseline hydration poll before streaming in-process Hub events.
    poll_embedded_once(&hub, &app, &handles);

    let mut rx = hub.subscribe_events();
    let mut ticker = tokio::time::interval(POLL_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ticker.tick().await;

    loop {
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    info!("stopping embedded SwarmHub monitor");
                    break;
                }
            }
            _ = ticker.tick() => {
                poll_embedded_once(&hub, &app, &handles);
            }
            ev = rx.recv() => match ev {
                Ok(event) => {
                    if handle_live_hub_event(&app, &handles, &event) {
                        poll_embedded_once(&hub, &app, &handles);
                    }
                }
                Err(RecvError::Lagged(_)) => {
                    poll_embedded_once(&hub, &app, &handles);
                }
                Err(RecvError::Closed) => break,
            }
        }
    }
}

async fn initialize_desktop_session(startup_app: AppHandle, startup_handles: TrayHandles) {
    sync_start_at_login_checkbox(&startup_handles).await;

    let client = match reqwest::Client::builder().build() {
        Ok(c) => c,
        Err(err) => {
            error!("failed to build HTTP client: {err}");
            return;
        }
    };

    let shared = startup_app.state::<SharedDesktopState>();
    let _lifecycle_guard = shared.lifecycle_lock.lock().await;

    let session = match boot_or_attach_hub(&client, DEFAULT_HUB_PORT).await {
        Ok(s) => s,
        Err(err) => {
            error!("failed to boot or attach SwarmHub: {err}");
            let _ = show_and_focus_main_window(&startup_app);
            return;
        }
    };

    let mode = session.daemon_mode();
    let base_url = session.base_url().to_owned();
    let updated_summary = shared.runtime.lock().map_or_else(
        |_| swarm_runner::core::desktop::summarize_tray(&[], mode),
        |mut rt| {
            rt.set_endpoint(mode, base_url.clone());
            rt.latest_summary().clone()
        },
    );
    apply_tray_and_notifications(&startup_app, &startup_handles, &updated_summary, &[], None);

    if let Err(err) = navigate_main_window(&startup_app, &base_url) {
        error!("failed to load Hub UI in main window: {err}");
    }

    match session {
        HubSession::Attached { base_url } => {
            let monitor_app = startup_app.clone();
            let monitor_handles = startup_handles.clone();
            tokio::spawn(async move {
                run_attached_monitor(client, base_url, monitor_app, monitor_handles).await;
            });
        }
        HubSession::Embedded(StartedEmbeddedHub {
            hub,
            server,
            pid_guard,
            process_group,
            http_shutdown_rx,
            ..
        }) => {
            let shutdown_rx = server.subscribe_shutdown();
            let monitor_app = startup_app.clone();
            let monitor_handles = startup_handles.clone();
            let monitor_hub = Arc::clone(&hub);
            let monitor_task = tokio::spawn(async move {
                run_embedded_monitor(monitor_hub, monitor_app, monitor_handles, shutdown_rx).await;
            });
            let mut slot = shared.embedded_session.lock().await;
            *slot = Some(EmbeddedSessionHandle {
                hub,
                server,
                monitor_task: Some(monitor_task),
                pid_guard,
                _process_group: process_group,
            });
            drop(slot);
            spawn_http_shutdown_watcher(startup_app.clone(), http_shutdown_rx);
        }
    }
}

/// Entrypoint for the native Tauri v2 desktop application.
pub fn run() -> Result<(), String> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .try_init();

    let _process_group = HubProcessGroup::install_kill_on_close();

    let initial_url = loopback_base_url(DEFAULT_HUB_PORT);
    let shared_state = SharedDesktopState::new(DaemonMode::Embedded, initial_url);

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .manage(shared_state)
        .invoke_handler(tauri::generate_handler![
            pick_repo_folder,
            focus_and_navigate
        ])
        .on_window_event(|window, event| {
            if window.label() == MAIN_WINDOW_LABEL
                && let WindowEvent::CloseRequested { api, .. } = event
            {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .setup(|app| {
            // Built here rather than from tauri.conf.json alone, to send new-window links to
            // the browser.
            let main_window = app
                .config()
                .app
                .windows
                .iter()
                .find(|window| window.label == MAIN_WINDOW_LABEL)
                .cloned()
                .ok_or("tauri.conf.json has no main window")?;
            tauri::WebviewWindowBuilder::from_config(app.handle(), &main_window)?
                .on_new_window(|url, _features| {
                    open_in_browser(&url);
                    tauri::webview::NewWindowResponse::Deny
                })
                .build()?;

            let app_handle = app.handle().clone();
            let initial_summary = {
                let shared = app.state::<SharedDesktopState>();
                shared.runtime.lock().map_or_else(
                    |_| swarm_runner::core::desktop::summarize_tray(&[], DaemonMode::Embedded),
                    |rt| rt.latest_summary().clone(),
                )
            };

            let tray_handles = build_tray(&app_handle, &initial_summary)
                .map_err(|err| -> Box<dyn std::error::Error> { err.into() })?;
            app.manage(tray_handles.clone());

            let signal_app = app_handle.clone();
            tauri::async_runtime::spawn(async move {
                wait_for_shutdown_signal().await;
                info!("desktop shutdown signal received; shutting down embedded Hub");
                shutdown_embedded_session(&signal_app).await;
                signal_app.exit(0);
            });

            tauri::async_runtime::spawn(initialize_desktop_session(app_handle, tray_handles));
            Ok(())
        })
        .build(tauri::generate_context!())
        .map_err(|err| format!("failed to build Tauri desktop app: {err}"))?;

    app.run(|app_handle, event| {
        #[cfg(target_os = "macos")]
        if let tauri::RunEvent::Reopen { .. } = event {
            handle_macos_reopen(app_handle);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = (app_handle, event);
    });
    Ok(())
}

#[cfg(target_os = "macos")]
fn handle_macos_reopen(app: &AppHandle) {
    let shared = app.state::<SharedDesktopState>();
    let pending_target = shared
        .runtime
        .lock()
        .ok()
        .and_then(|mut rt| rt.take_pending_alert_target());
    if let Some(target) = pending_target {
        if let Err(err) = focus_and_navigate_inner(app, &target) {
            warn!("macOS reopen navigation failed: {err}");
        }
    } else if let Err(err) = show_and_focus_main_window(app) {
        warn!("macOS reopen failed to show main window: {err}");
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_web_links_go_to_the_browser() {
        let web = |s: &str| s.parse::<tauri::Url>().map(|url| super::is_web_link(&url));
        assert_eq!(
            web("https://github.com/bristowbuilt/swarm-runner/releases/tag/v0.1.1"),
            Ok(true)
        );
        assert_eq!(web("http://127.0.0.1:7742/"), Ok(true));
        assert_eq!(web("file:///etc/passwd"), Ok(false));
        assert_eq!(web("javascript:alert(1)"), Ok(false));
        assert_eq!(web("smb://host/share"), Ok(false));
    }

    use std::net::SocketAddr;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::{Arc, OnceLock};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use axum::routing::get;
    use axum::{Json, Router};
    use serde_json::json;
    use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
    use swarm_runner::adapters::hub::SwarmHub;
    use swarm_runner::adapters::hub_web::build_hub_router;
    use swarm_runner::adapters::remote_auth::{remote_config_path, update_remote_settings};
    use swarm_runner::core::desktop::{
        DaemonMode, HealthProbeOutcome, StartupDecision, select_startup_mode,
    };
    use swarm_runner::core::types::ProofTier;
    use tokio::net::{TcpListener, TcpStream};

    use super::{
        EmbeddedServerHandle, EmbeddedSessionHandle, bind_embedded_listener,
        probe_local_hub_health, resolve_launchd_bind_override, wait_for_daemon_health,
    };

    struct HoldingExecutor;

    impl TurnExecutor for HoldingExecutor {
        fn execute_turn(&self, _req: TurnRequest) -> BoxTurnFuture<'_> {
            Box::pin(async move {
                tokio::time::sleep(Duration::from_secs(60)).await;
                Ok(TurnOutcome {
                    session_id: Some("sess-hold".to_owned()),
                    final_text: "done".to_owned(),
                    quota_exhausted: false,
                })
            })
        }
    }

    struct TempDirGuard(PathBuf);

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn health_probe_distinguishes_swarm_hub_from_foreign_service()
    -> Result<(), Box<dyn std::error::Error>> {
        let hub_listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let hub_port = hub_listener.local_addr()?.port();
        let hub_app = Router::new().route(
            "/health",
            get(|| async { Json(json!({ "status": "ok", "service": "swarm-runner-hub" })) }),
        );
        let hub_task = tokio::spawn(async move {
            let _ = axum::serve(
                hub_listener,
                hub_app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let foreign_listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let foreign_port = foreign_listener.local_addr()?.port();
        let foreign_app = Router::new().route(
            "/health",
            get(|| async { Json(json!({ "status": "ok", "service": "other-service" })) }),
        );
        let foreign_task = tokio::spawn(async move {
            let _ = axum::serve(
                foreign_listener,
                foreign_app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let client = reqwest::Client::builder().build()?;

        let hub_probe = probe_local_hub_health(&client, hub_port).await;
        assert!(matches!(
            hub_probe,
            HealthProbeOutcome::HttpResponse {
                status_code: 200,
                ..
            }
        ));
        let hub_decision = select_startup_mode(&hub_probe, hub_port);
        assert_eq!(
            hub_decision,
            StartupDecision::Attach {
                base_url: format!("http://127.0.0.1:{hub_port}")
            }
        );
        assert_eq!(hub_decision.daemon_mode(), DaemonMode::Attached);

        let foreign_probe = probe_local_hub_health(&client, foreign_port).await;
        let foreign_decision = select_startup_mode(&foreign_probe, foreign_port);
        assert_eq!(
            foreign_decision,
            StartupDecision::Embed {
                preferred_port: foreign_port
            }
        );
        assert_eq!(foreign_decision.daemon_mode(), DaemonMode::Embedded);

        // When preferred port is occupied, embedded listener falls back to an ephemeral port.
        let (_fallback_listener, endpoint) = bind_embedded_listener(foreign_port)
            .await
            .map_err(std::io::Error::other)?;
        assert!(endpoint.used_fallback_port);
        assert_ne!(endpoint.actual_port, foreign_port);
        assert_ne!(endpoint.actual_port, 0);

        hub_task.abort();
        foreign_task.abort();
        Ok(())
    }

    /// Serializes port-rebind tests against tests that fork `git` subprocesses so a concurrent
    /// `fork()`/`exec()` window on macOS cannot transiently inherit a closing `TcpListener` fd.
    fn port_rebind_test_lock() -> &'static tokio::sync::Mutex<()> {
        static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
    }

    #[tokio::test]
    async fn embedded_server_graceful_shutdown_releases_loopback_port_for_rebind()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = port_rebind_test_lock().lock().await;
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = listener.local_addr()?.port();
        let router = Router::new().route(
            "/health",
            get(|| async { Json(json!({ "status": "ok", "service": "swarm-runner-hub" })) }),
        );
        let server = EmbeddedServerHandle::spawn(listener, router);
        let mut shutdown_rx = server.subscribe_shutdown();
        assert!(!*shutdown_rx.borrow());

        // Verify the embedded server is actively serving on `port` and port is occupied.
        let client = reqwest::Client::builder().build()?;
        let probe = probe_local_hub_health(&client, port).await;
        assert_eq!(
            select_startup_mode(&probe, port),
            StartupDecision::Attach {
                base_url: format!("http://127.0.0.1:{port}")
            }
        );
        assert!(
            TcpListener::bind(("127.0.0.1", port)).await.is_err(),
            "port {port} must be occupied while embedded server is running"
        );

        // Shut down embedded server cleanly -> monitor watch fires and port is immediately free.
        server.shutdown(Duration::from_secs(1)).await;
        assert!(*shutdown_rx.borrow_and_update());

        // Simulates launchd daemon immediately binding the exact same port without EADDRINUSE.
        let rebound_listener = TcpListener::bind(("127.0.0.1", port)).await?;
        let rebound_router = Router::new().route(
            "/health",
            get(|| async { Json(json!({ "status": "ok", "service": "swarm-runner-hub" })) }),
        );
        let daemon_handle = EmbeddedServerHandle::spawn(rebound_listener, rebound_router);

        let attached_url = wait_for_daemon_health(
            &client,
            port,
            Duration::from_secs(2),
            Duration::from_millis(50),
        )
        .await;
        assert_eq!(attached_url, Some(format!("http://127.0.0.1:{port}")));

        daemon_handle.shutdown(Duration::from_secs(1)).await;
        Ok(())
    }

    #[tokio::test]
    async fn embedded_server_shutdown_bounds_lingering_connection_and_wait_for_health_times_out()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = port_rebind_test_lock().lock().await;
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = listener.local_addr()?.port();
        let router = Router::new().route(
            "/health",
            get(|| async { Json(json!({ "status": "ok", "service": "swarm-runner-hub" })) }),
        );
        let server = EmbeddedServerHandle::spawn(listener, router);

        // Hold an idle open TCP connection (simulating a WebView keep-alive or WS socket).
        let _open_conn = TcpStream::connect(("127.0.0.1", port)).await?;

        // Shutdown must complete promptly within the bounded grace period and release the port.
        server.shutdown(Duration::from_millis(120)).await;
        let rebound = TcpListener::bind(("127.0.0.1", port)).await?;
        drop(rebound);

        // With nothing listening on `port`, wait_for_daemon_health returns None cleanly on timeout.
        let client = reqwest::Client::builder().build()?;
        let timed_out = wait_for_daemon_health(
            &client,
            port,
            Duration::from_millis(150),
            Duration::from_millis(40),
        )
        .await;
        assert_eq!(timed_out, None);
        Ok(())
    }

    #[tokio::test]
    async fn embedded_session_shutdown_marks_active_swarms_interrupted_and_releases_port()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = port_rebind_test_lock().lock().await;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "swarm-desktop-handoff-test-{}-{nanos}",
            std::process::id()
        ));
        let _cleanup = TempDirGuard(root.clone());
        let hub_home = root.join("hub");
        let repo_dir = root.join("repo");
        std::fs::create_dir_all(&repo_dir)?;

        // Initialize a minimal git repo so `SwarmHub::register_repo` + `launch_brief` succeed.
        for args in [
            vec!["init"],
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "user.name", "Test User"],
        ] {
            let status = Command::new("git")
                .args(args)
                .current_dir(&repo_dir)
                .status()?;
            assert!(status.success(), "git setup command failed");
        }
        std::fs::write(repo_dir.join("README.md"), "# test\n")?;
        let add_ok = Command::new("git")
            .args(["add", "README.md"])
            .current_dir(&repo_dir)
            .status()?
            .success();
        assert!(add_ok);
        let commit_ok = Command::new("git")
            .args(["commit", "-m", "init"])
            .current_dir(&repo_dir)
            .status()?
            .success();
        assert!(commit_ok);

        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = listener.local_addr()?.port();
        let hub = Arc::new(
            SwarmHub::open(hub_home, Arc::new(HoldingExecutor)).map_err(std::io::Error::other)?,
        );
        hub.set_base_url(format!("http://127.0.0.1:{port}"));
        let reg = hub
            .register_repo(&repo_dir)
            .map_err(std::io::Error::other)?;
        let brief = hub
            .create_brief_proposal(
                &reg.id,
                "Handoff Safety",
                "Verify active embedded swarm is marked interrupted before launchd handoff.",
                &[],
                ProofTier::Contract,
            )
            .map_err(std::io::Error::other)?;
        let rec = hub
            .launch_brief(&reg.id, &brief.id, None, None, None)
            .map_err(std::io::Error::other)?;

        let server = EmbeddedServerHandle::spawn(listener, build_hub_router(Arc::clone(&hub)));
        let mut monitor_shutdown = server.subscribe_shutdown();
        let monitor_task = tokio::spawn(async move {
            let _ = monitor_shutdown.wait_for(|v| *v).await;
        });

        let session = EmbeddedSessionHandle {
            hub: Arc::clone(&hub),
            server,
            monitor_task: Some(monitor_task),
            pid_guard: None,
            _process_group: super::HubProcessGroup::install_kill_on_close(),
        };
        session.shutdown().await;

        // 1. Active swarm was gracefully shut down and persisted as `interrupted` for 1-click resume.
        let (_, store) = hub.open_store(&reg.id).map_err(std::io::Error::other)?;
        let persisted = store
            .list_run_records()
            .map_err(std::io::Error::other)?
            .into_iter()
            .find(|r| r.run_id == rec.run_id);
        assert_eq!(
            persisted.as_ref().map(|r| r.status.as_str()),
            Some("interrupted"),
            "EmbeddedSessionHandle::shutdown must mark active runs interrupted before handoff"
        );

        // 2. Port is genuinely released and immediately rebindable by launchd.
        let rebound = TcpListener::bind(("127.0.0.1", port)).await?;
        drop(rebound);
        Ok(())
    }

    #[tokio::test]
    async fn embedded_server_allows_loopback_api_requests_when_remote_auth_is_enabled()
    -> Result<(), Box<dyn std::error::Error>> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "swarm-desktop-remote-loopback-test-{}-{nanos}",
            std::process::id()
        ));
        let _cleanup = TempDirGuard(root.clone());
        let hub_home = root.join("hub");

        let hub = Arc::new(
            SwarmHub::open(hub_home.clone(), Arc::new(HoldingExecutor))
                .map_err(std::io::Error::other)?,
        );
        update_remote_settings(&hub_home, Some(true), Some("0.0.0.0"))
            .map_err(std::io::Error::other)?;

        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = listener.local_addr()?.port();
        let base_url = format!("http://127.0.0.1:{port}");
        hub.set_base_url(base_url.clone());

        let server = EmbeddedServerHandle::spawn(listener, build_hub_router(Arc::clone(&hub)));

        let client = reqwest::Client::builder().build()?;
        let resp = client.get(format!("{base_url}/api/repos")).send().await?;
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::OK,
            "loopback GET /api/repos on embedded desktop Hub must return 200 OK even when remote.json has enabled=true"
        );

        server.shutdown(Duration::from_secs(1)).await;
        Ok(())
    }

    #[test]
    fn resolve_launchd_bind_override_preserves_remote_bind_addr_when_enabled()
    -> Result<(), Box<dyn std::error::Error>> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "swarm-desktop-launchd-bind-test-{}-{nanos}",
            std::process::id()
        ));
        let _cleanup = TempDirGuard(root.clone());
        let hub_home = root.join("hub");

        assert_eq!(resolve_launchd_bind_override(&hub_home), None);

        update_remote_settings(&hub_home, Some(false), Some("0.0.0.0"))
            .map_err(std::io::Error::other)?;
        assert_eq!(resolve_launchd_bind_override(&hub_home), None);

        update_remote_settings(&hub_home, Some(true), Some("127.0.0.1"))
            .map_err(std::io::Error::other)?;
        assert_eq!(resolve_launchd_bind_override(&hub_home), None);

        update_remote_settings(&hub_home, Some(true), Some("0.0.0.0"))
            .map_err(std::io::Error::other)?;
        assert_eq!(
            resolve_launchd_bind_override(&hub_home),
            Some("0.0.0.0".to_owned())
        );

        std::fs::write(remote_config_path(&hub_home), "{not-valid-json")?;
        assert_eq!(resolve_launchd_bind_override(&hub_home), None);
        Ok(())
    }

    #[tokio::test]
    async fn embedded_server_stops_cleanly_via_loopback_hub_shutdown_router()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = port_rebind_test_lock().lock().await;
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = listener.local_addr()?.port();
        let trigger = Arc::new(tokio::sync::Notify::new());
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let router = Router::new()
            .route(
                "/health",
                get(|| async { Json(json!({ "status": "ok", "service": "swarm-runner-hub" })) }),
            )
            .merge(swarm_runner::cli::stop::hub_shutdown_router(Arc::clone(
                &trigger,
            )));
        let server =
            EmbeddedServerHandle::spawn_with_shutdown(listener, router, trigger, move || {
                let _ = tx.send(());
            });
        let mut shutdown_rx = server.subscribe_shutdown();

        let client = reqwest::Client::builder().no_proxy().build()?;
        let resp = client
            .post(format!("http://127.0.0.1:{port}/api/system/shutdown"))
            .send()
            .await?;
        assert!(resp.status().is_success());
        tokio::time::timeout(Duration::from_secs(2), rx).await??;
        let _ = tokio::time::timeout(Duration::from_secs(2), shutdown_rx.wait_for(|v| *v)).await?;

        server.shutdown(Duration::from_secs(1)).await;
        let rebound = TcpListener::bind(("127.0.0.1", port)).await?;
        drop(rebound);
        Ok(())
    }
}
