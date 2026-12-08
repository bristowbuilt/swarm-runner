//! Cross-platform desktop shell configuration helpers (tray icons, tray menu specs, and
//! tray click handling).
//!
//! Kept decoupled from live OS handles so both macOS and Windows code paths are exhaustively
//! unit-tested on every CI platform without warnings or dead code.

use tauri::tray::{MouseButton, MouseButtonState, TrayIconEvent};

/// Monochrome macOS menu-bar template icon (44×44 `@2x`).
pub const TRAY_TEMPLATE_PNG: &[u8] = include_bytes!("../icons/tray-template@2x.png");

/// Full-color system-tray icon used on Windows and Linux (32×32 RGBA).
pub const TRAY_COLOR_PNG: &[u8] = include_bytes!("../icons/32x32.png");

pub(crate) const MENU_ID_STATUS: &str = "status";
pub(crate) const MENU_ID_OPEN: &str = "open_window";
pub(crate) const MENU_ID_OPEN_ALERT: &str = "open_latest_alert";
pub(crate) const MENU_ID_START_AT_LOGIN: &str = "start_at_login";
pub(crate) const MENU_ID_RESTART_DAEMON: &str = "restart_daemon";
pub(crate) const MENU_ID_QUIT: &str = "quit";

/// Platform-aware tray menu layout and icon configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrayMenuSpec {
    /// Whether to include the macOS `launchd` Start-at-Login check item in the tray menu.
    pub show_start_at_login: bool,
    /// Label for the Start-at-Login item when `show_start_at_login` is `true`.
    pub start_at_login_label: Option<&'static str>,
    /// Label for the reload/restart action (`Restart Daemon` on macOS, `Reload Hub` elsewhere).
    pub reload_or_restart_label: &'static str,
    /// Whether to mark the tray icon as a monochrome template image (macOS only).
    pub use_template_icon: bool,
}

/// Returns the tray menu and icon specification for the given OS family.
///
/// On macOS, exposes `Start at Login (launchd)` and `Restart Daemon` alongside the monochrome
/// template icon. On Windows (and Linux), omits macOS `launchd` copy in favor of clean
/// embedded-Hub controls and a full-color tray icon.
pub const fn tray_menu_spec(is_macos: bool) -> TrayMenuSpec {
    if is_macos {
        TrayMenuSpec {
            show_start_at_login: true,
            start_at_login_label: Some("Start at Login (launchd)"),
            reload_or_restart_label: "Restart Daemon",
            use_template_icon: true,
        }
    } else {
        TrayMenuSpec {
            show_start_at_login: false,
            start_at_login_label: None,
            reload_or_restart_label: "Reload Hub",
            use_template_icon: false,
        }
    }
}

/// Selects the raw PNG bytes for the system-tray icon: monochrome template on macOS,
/// full-color app icon on Windows and Linux.
pub const fn tray_icon_bytes_for_platform(is_macos: bool) -> &'static [u8] {
    if is_macos {
        TRAY_TEMPLATE_PNG
    } else {
        TRAY_COLOR_PNG
    }
}

/// Returns `true` when a [`TrayIconEvent`] should unminimize, show, and focus the main window.
///
/// Left-click release and left double-click focus the window; right-click is reserved for the
/// native tray context menu (`show_menu_on_left_click(false)`).
pub const fn should_focus_window_on_tray_event(event: &TrayIconEvent) -> bool {
    matches!(
        event,
        TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } | TrayIconEvent::DoubleClick {
            button: MouseButton::Left,
            ..
        }
    )
}

#[cfg(test)]
mod tests {
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconEvent, TrayIconId};
    use tauri::{PhysicalPosition, PhysicalSize, Rect};

    use super::{
        TRAY_COLOR_PNG, TRAY_TEMPLATE_PNG, should_focus_window_on_tray_event,
        tray_icon_bytes_for_platform, tray_menu_spec,
    };

    fn dummy_rect() -> Rect {
        Rect {
            position: PhysicalPosition::new(0, 0).into(),
            size: PhysicalSize::new(32, 32).into(),
        }
    }

    #[test]
    fn tray_icons_decode_cleanly_for_both_macos_and_windows() {
        let mac_bytes = tray_icon_bytes_for_platform(true);
        assert_eq!(mac_bytes, TRAY_TEMPLATE_PNG);
        let mac_img = tauri::image::Image::from_bytes(mac_bytes);
        assert!(mac_img.is_ok(), "macOS tray template PNG must decode");
        if let Ok(decoded) = mac_img {
            assert_eq!(decoded.width(), 44);
            assert_eq!(decoded.height(), 44);
        }

        let win_bytes = tray_icon_bytes_for_platform(false);
        assert_eq!(win_bytes, TRAY_COLOR_PNG);
        let win_img = tauri::image::Image::from_bytes(win_bytes);
        assert!(win_img.is_ok(), "Windows color tray PNG must decode");
        if let Ok(decoded) = win_img {
            assert_eq!(decoded.width(), 32);
            assert_eq!(decoded.height(), 32);
        }
    }

    #[test]
    fn tray_menu_spec_hides_launchd_on_windows_and_preserves_macos() {
        let mac = tray_menu_spec(true);
        assert!(mac.show_start_at_login);
        assert_eq!(mac.start_at_login_label, Some("Start at Login (launchd)"));
        assert_eq!(mac.reload_or_restart_label, "Restart Daemon");
        assert!(mac.use_template_icon);

        let win = tray_menu_spec(false);
        assert!(!win.show_start_at_login);
        assert_eq!(win.start_at_login_label, None);
        assert_eq!(win.reload_or_restart_label, "Reload Hub");
        assert!(!win.use_template_icon);
        assert!(
            !win.reload_or_restart_label
                .to_ascii_lowercase()
                .contains("launchd")
        );
    }

    #[test]
    fn tray_event_focuses_window_on_left_click_up_and_double_click_only() {
        let id = TrayIconId::new("swarm-hub-tray");
        let pos = PhysicalPosition::new(10.0, 10.0);
        let rect = dummy_rect();

        assert!(should_focus_window_on_tray_event(&TrayIconEvent::Click {
            id: id.clone(),
            position: pos,
            rect,
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
        }));
        assert!(should_focus_window_on_tray_event(
            &TrayIconEvent::DoubleClick {
                id: id.clone(),
                position: pos,
                rect,
                button: MouseButton::Left,
            }
        ));
        assert!(!should_focus_window_on_tray_event(&TrayIconEvent::Click {
            id: id.clone(),
            position: pos,
            rect,
            button: MouseButton::Left,
            button_state: MouseButtonState::Down,
        }));
        assert!(!should_focus_window_on_tray_event(&TrayIconEvent::Click {
            id: id.clone(),
            position: pos,
            rect,
            button: MouseButton::Right,
            button_state: MouseButtonState::Up,
        }));
        assert!(!should_focus_window_on_tray_event(
            &TrayIconEvent::DoubleClick {
                id,
                position: pos,
                rect,
                button: MouseButton::Right,
            }
        ));
    }
}
