//! The tray icon and its menu: status, Open Window, Jump to Latest Alert, Start at Login
//! (`launchd`, macOS), Restart Daemon / Reload Hub, and Quit, plus native notifications.

use std::time::Duration;

use swarm_app::desktop_support::{DEFAULT_HUB_PORT, DaemonMode, DesktopNotification, TraySummary};
use swarm_app::launchd::{install_service, restart_service, service_status, uninstall_service};
use tauri::image::Image;
use tauri::menu::{CheckMenuItem, IsMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{TrayIcon, TrayIconBuilder};
use tauri::{AppHandle, Manager, Wry};
use tauri_plugin_notification::NotificationExt;
use tracing::{info, warn};

use crate::hub::{EmbeddedHub, engine_options, hub_answers, wait_for_daemon_health};
use crate::platform::{
    MENU_ID_OPEN, MENU_ID_OPEN_ALERT, MENU_ID_QUIT, MENU_ID_RESTART_DAEMON, MENU_ID_START_AT_LOGIN,
    MENU_ID_STATUS, should_focus_window_on_tray_event, tray_icon_bytes_for_platform,
    tray_menu_spec,
};
#[cfg(target_os = "macos")]
use crate::state::format_macos_tray_title;
use crate::{
    EMBEDDED_SHUTDOWN_GRACE, SharedDesktopState, focus_and_navigate, navigate_main_window,
    show_and_focus_main_window, shutdown_embedded, switch_endpoint, with_runtime,
};

const TRAY_ID: &str = "swarm-hub-tray";
const LAUNCHD_HEALTH_TIMEOUT: Duration = Duration::from_secs(5);
const LAUNCHD_HEALTH_POLL: Duration = Duration::from_millis(150);

/// Live tray handles, updated whenever the Hub's state changes.
#[derive(Clone)]
pub(crate) struct TrayHandles {
    tray: TrayIcon,
    status_item: MenuItem<Wry>,
    alert_item: MenuItem<Wry>,
    start_at_login_item: Option<CheckMenuItem<Wry>>,
}

fn menu_err(what: &str) -> impl FnOnce(tauri::Error) -> String + '_ {
    move |err| format!("cannot create the tray {what}: {err}")
}

pub(crate) fn build_tray(app: &AppHandle, summary: &TraySummary) -> Result<TrayHandles, String> {
    let spec = tray_menu_spec(cfg!(target_os = "macos"));
    let status_item = MenuItem::with_id(
        app,
        MENU_ID_STATUS,
        &summary.status_header,
        false,
        None::<&str>,
    )
    .map_err(menu_err("status item"))?;
    let open_item = MenuItem::with_id(app, MENU_ID_OPEN, "Open Window", true, None::<&str>)
        .map_err(menu_err("open item"))?;
    let alert_item = MenuItem::with_id(
        app,
        MENU_ID_OPEN_ALERT,
        "No Recent Alerts",
        false,
        None::<&str>,
    )
    .map_err(menu_err("alert item"))?;
    let start_at_login_item = spec
        .start_at_login_label
        .map(|label| {
            CheckMenuItem::with_id(
                app,
                MENU_ID_START_AT_LOGIN,
                label,
                true,
                false,
                None::<&str>,
            )
            .map_err(menu_err("Start at Login item"))
        })
        .transpose()?;
    let restart_item = MenuItem::with_id(
        app,
        MENU_ID_RESTART_DAEMON,
        spec.reload_or_restart_label,
        true,
        None::<&str>,
    )
    .map_err(menu_err("restart item"))?;
    let quit_item = MenuItem::with_id(app, MENU_ID_QUIT, "Quit", true, None::<&str>)
        .map_err(menu_err("quit item"))?;
    let sep1 = PredefinedMenuItem::separator(app).map_err(menu_err("separator"))?;
    let sep2 = PredefinedMenuItem::separator(app).map_err(menu_err("separator"))?;

    let mut items: Vec<&dyn IsMenuItem<Wry>> = vec![&status_item, &open_item, &alert_item, &sep1];
    if let Some(item) = &start_at_login_item {
        items.push(item);
    }
    items.extend([&restart_item as &dyn IsMenuItem<Wry>, &sep2, &quit_item]);
    let menu = Menu::with_items(app, &items).map_err(menu_err("menu"))?;

    let icon = Image::from_bytes(tray_icon_bytes_for_platform(cfg!(target_os = "macos")))
        .map_err(menu_err("icon"))?;
    let builder = TrayIconBuilder::with_id(TRAY_ID)
        .icon(icon)
        .tooltip(&summary.status_header)
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| handle_menu_event(app, event.id().as_ref()))
        .on_tray_icon_event(|tray, event| {
            if should_focus_window_on_tray_event(&event)
                && let Err(err) = show_and_focus_main_window(tray.app_handle())
            {
                warn!("tray click could not show the window: {err}");
            }
        });
    #[cfg(target_os = "macos")]
    let builder = builder.icon_as_template(spec.use_template_icon);
    let tray = builder.build(app).map_err(menu_err("icon"))?;
    Ok(TrayHandles {
        tray,
        status_item,
        alert_item,
        start_at_login_item,
    })
}

/// Shows `summary` in the tray and posts `notifications` as native notifications.
pub(crate) fn apply_tray_and_notifications(
    app: &AppHandle,
    handles: &TrayHandles,
    summary: &TraySummary,
    notifications: &[DesktopNotification],
    latest_alert_label: Option<&str>,
) {
    let _ = handles.status_item.set_text(&summary.status_header);
    let _ = handles.tray.set_tooltip(Some(&summary.status_header));
    #[cfg(target_os = "macos")]
    let _ = handles
        .tray
        .set_title(Some(format_macos_tray_title(summary).as_str()));
    if let Some(label) = latest_alert_label {
        let _ = handles.alert_item.set_text(label);
        let _ = handles.alert_item.set_enabled(true);
    }
    for note in notifications {
        let shown = app
            .notification()
            .builder()
            .title(&note.title)
            .body(&note.body)
            .show();
        if let Err(err) = shown {
            warn!(repo_id = %note.repo_id, kind = note.kind.as_str(), "notification failed: {err}");
        }
    }
}

/// Ticks Start at Login when the `launchd` plist is installed.
pub(crate) async fn sync_start_at_login(handles: &TrayHandles) {
    let Some(item) = &handles.start_at_login_item else {
        return;
    };
    let Ok(opts) = engine_options() else {
        return;
    };
    if let Ok(status) = service_status(DEFAULT_HUB_PORT, &opts.hub_home).await {
        let _ = item.set_checked(status.plist_installed);
    }
}

fn handle_menu_event(app: &AppHandle, id: &str) {
    let app = app.clone();
    match id {
        MENU_ID_OPEN => {
            if let Err(err) = show_and_focus_main_window(&app) {
                warn!("Open Window failed: {err}");
            }
        }
        MENU_ID_OPEN_ALERT => {
            let target = with_runtime(&app, |rt| {
                rt.clear_pending_alert_target();
                rt.latest_alert_target().cloned()
            });
            let shown = match target {
                Some(target) => focus_and_navigate(&app, &target),
                None => show_and_focus_main_window(&app).map(drop),
            };
            if let Err(err) = shown {
                warn!("Jump to Latest Alert failed: {err}");
            }
        }
        MENU_ID_START_AT_LOGIN => {
            tauri::async_runtime::spawn(async move { toggle_start_at_login(&app).await });
        }
        MENU_ID_RESTART_DAEMON => {
            tauri::async_runtime::spawn(async move { restart_hub(&app).await });
        }
        MENU_ID_QUIT => {
            info!("Quit chosen from the tray");
            tauri::async_runtime::spawn(async move {
                shutdown_embedded(&app).await;
                app.exit(0);
            });
        }
        _ => {}
    }
}

/// `launchd` restart when attached on macOS; otherwise reloads the window.
async fn restart_hub(app: &AppHandle) {
    let (mode, base_url) = with_runtime(app, |rt| (rt.daemon_mode(), rt.base_url().to_owned()));
    if cfg!(target_os = "macos") && mode == DaemonMode::Attached {
        let hub_home = match engine_options() {
            Ok(opts) => opts.hub_home,
            Err(err) => {
                warn!("{err}");
                return;
            }
        };
        let home = hub_home.clone();
        let restarted = tokio::task::spawn_blocking(move || restart_service(None, &home)).await;
        let failure = match restarted {
            Ok(Ok(pid)) => {
                info!(?pid, "restarted the launchd Hub");
                None
            }
            Ok(Err(err)) => Some(err.to_string()),
            Err(err) => Some(err.to_string()),
        };
        if let Some(err) = failure {
            warn!("launchd restart failed: {err}");
            return;
        }
        wait_for_daemon_health(
            DEFAULT_HUB_PORT,
            &hub_home,
            LAUNCHD_HEALTH_TIMEOUT,
            LAUNCHD_HEALTH_POLL,
        )
        .await;
    }
    if let Err(err) = navigate_main_window(app, &base_url) {
        warn!("could not reload the Hub window: {err}");
    }
}

async fn toggle_start_at_login(app: &AppHandle) {
    let Some(handles) = app.try_state::<TrayHandles>().map(|h| (*h).clone()) else {
        return;
    };
    let Some(item) = handles.start_at_login_item.clone() else {
        return;
    };
    let shared = app.state::<SharedDesktopState>();
    let _lifecycle = shared.lifecycle.lock().await;
    let Ok(opts) = engine_options() else {
        let _ = item.set_checked(!item.is_checked().unwrap_or(false));
        return;
    };
    if item.is_checked().unwrap_or(false) {
        enable_start_at_login(app, &handles, &item, opts).await;
    } else {
        disable_start_at_login(app, &handles, &item, opts).await;
    }
}

/// Installs the `launchd` Hub. When this app serves the Hub itself, it stops first (freeing
/// port 7742 and `hub.lock`), then attaches to the `launchd` Hub, or comes back on failure.
async fn enable_start_at_login(
    app: &AppHandle,
    handles: &TrayHandles,
    item: &CheckMenuItem<Wry>,
    opts: swarm_engine::EngineOptions,
) {
    let embedded = app
        .state::<SharedDesktopState>()
        .embedded
        .lock()
        .await
        .take();
    let was_embedded = embedded.is_some();
    if let Some(hub) = embedded {
        info!("stopping the embedded Hub before installing the launchd Hub");
        hub.shutdown(EMBEDDED_SHUTDOWN_GRACE).await;
    }
    let hub_home = opts.hub_home.clone();
    let installed =
        match tokio::task::spawn_blocking(move || install_service(DEFAULT_HUB_PORT, &hub_home))
            .await
        {
            Ok(Ok(report)) => {
                info!(port = report.port, pid = ?report.pid, "installed the launchd Hub");
                true
            }
            Ok(Err(err)) => {
                warn!("could not install the launchd Hub: {err}");
                false
            }
            Err(err) => {
                warn!("launchd install task failed: {err}");
                false
            }
        };
    if !was_embedded {
        let _ = item.set_checked(installed);
        return;
    }
    if installed
        && let Some(url) = wait_for_daemon_health(
            DEFAULT_HUB_PORT,
            &opts.hub_home,
            LAUNCHD_HEALTH_TIMEOUT,
            LAUNCHD_HEALTH_POLL,
        )
        .await
    {
        let _ = item.set_checked(true);
        switch_endpoint(app, handles, DaemonMode::Attached, &url);
        info!("handed the Hub over to launchd");
        return;
    }
    if installed {
        warn!("the launchd Hub did not become healthy; going back to the embedded Hub");
        let _ = tokio::task::spawn_blocking(uninstall_service).await;
    }
    let _ = item.set_checked(false);
    restore_embedded(app, handles, opts).await;
}

/// Removes the `launchd` Hub; if that was the Hub this app used, serves one itself again.
async fn disable_start_at_login(
    app: &AppHandle,
    handles: &TrayHandles,
    item: &CheckMenuItem<Wry>,
    opts: swarm_engine::EngineOptions,
) {
    match tokio::task::spawn_blocking(uninstall_service).await {
        Ok(Ok(_)) => info!("removed the launchd Hub"),
        Ok(Err(err)) => {
            warn!("could not remove the launchd Hub: {err}");
            let _ = item.set_checked(true);
            return;
        }
        Err(err) => {
            warn!("launchd uninstall task failed: {err}");
            let _ = item.set_checked(true);
            return;
        }
    }
    let attached = with_runtime(app, |rt| rt.daemon_mode()) == DaemonMode::Attached;
    if attached && !hub_answers(DEFAULT_HUB_PORT, &opts.hub_home).await {
        restore_embedded(app, handles, opts).await;
    }
}

async fn restore_embedded(
    app: &AppHandle,
    handles: &TrayHandles,
    opts: swarm_engine::EngineOptions,
) {
    match EmbeddedHub::start(opts, DEFAULT_HUB_PORT).await {
        Ok(hub) => {
            let url = hub.base_url.clone();
            *app.state::<SharedDesktopState>().embedded.lock().await = Some(hub);
            switch_endpoint(app, handles, DaemonMode::Embedded, &url);
        }
        Err(err) => warn!("could not start the embedded Hub: {err}"),
    }
}
