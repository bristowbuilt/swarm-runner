//! Keeps the tray and notifications current: polls `/api/repos`, `/api/runs` and
//! `/api/decisions`, and listens on `/ws` for events that notify at once or ask for a poll.
//! Both always use the runtime's current base URL, so they follow the embedded ⇄ `launchd`
//! handoff without restarting.

use std::time::Duration;

use futures_util::StreamExt;
use tauri::AppHandle;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tracing::debug;

use crate::hub::{current_token, hub_client};
use crate::state::{parse_ws_event, ws_url_from_base};
use crate::tray::{TrayHandles, apply_tray_and_notifications};
use crate::{runtime_base_url, with_runtime};

const POLL_INTERVAL: Duration = Duration::from_secs(3);
const POLL_TIMEOUT: Duration = Duration::from_secs(3);
const WS_RECONNECT_DELAY: Duration = Duration::from_secs(2);

/// Runs for the life of the app.
pub(crate) async fn run_monitor(app: AppHandle, handles: TrayHandles) {
    let (refresh_tx, mut refresh_rx) = mpsc::unbounded_channel();
    tauri::async_runtime::spawn(listen_events(app.clone(), handles.clone(), refresh_tx));
    let mut ticker = tokio::time::interval(POLL_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = ticker.tick() => {}
            Some(()) = refresh_rx.recv() => while refresh_rx.try_recv().is_ok() {},
        }
        poll_once(&app, &handles).await;
    }
}

async fn poll_once(app: &AppHandle, handles: &TrayHandles) {
    let base_url = runtime_base_url(app);
    let Some(client) = hub_client(&base_url) else {
        return;
    };
    let fetched = tokio::time::timeout(POLL_TIMEOUT, async {
        tokio::try_join!(
            client.list_repos(),
            client.list_runs(None),
            client.list_decisions(None)
        )
    })
    .await;
    let (repos, runs, decisions) = match fetched {
        Ok(Ok(all)) => all,
        Ok(Err(err)) => {
            debug!(%base_url, "Hub poll failed: {err}");
            return;
        }
        Err(_) => {
            debug!(%base_url, "Hub poll timed out");
            return;
        }
    };
    let update = with_runtime(app, |rt| {
        let poll = rt.apply_poll(&repos.repos, &runs.runs, &decisions.decisions);
        (poll, rt.latest_alert_label().map(ToOwned::to_owned))
    });
    let (poll, label) = update;
    if poll.tray_changed || !poll.notifications.is_empty() {
        apply_tray_and_notifications(
            app,
            handles,
            &poll.summary,
            &poll.notifications,
            label.as_deref(),
        );
    }
}

/// Streams `/ws` forever, reconnecting (to the current base URL) whenever it drops.
async fn listen_events(app: AppHandle, handles: TrayHandles, refresh: mpsc::UnboundedSender<()>) {
    loop {
        let url = ws_url_from_base(&runtime_base_url(&app));
        if let Some((url, req)) = url.and_then(|u| authorized(&u).map(|r| (u, r))) {
            match tokio_tungstenite::connect_async(req).await {
                Ok((socket, _)) => {
                    let (_, mut frames) = socket.split();
                    while let Some(Ok(frame)) = frames.next().await {
                        match frame {
                            Message::Text(text) => {
                                if handle_event(&app, &handles, text.as_str()) {
                                    let _ = refresh.send(());
                                }
                            }
                            Message::Close(_) => break,
                            _ => {}
                        }
                    }
                }
                Err(err) => debug!(%url, "Hub event socket unavailable: {err}"),
            }
        }
        tokio::time::sleep(WS_RECONNECT_DELAY).await;
    }
}

/// The socket request with the Hub token (re-read per connect) as a bearer header.
fn authorized(url: &str) -> Option<tokio_tungstenite::tungstenite::handshake::client::Request> {
    let mut req = url.into_client_request().ok()?;
    if let Some(value) = current_token().and_then(|t| format!("Bearer {t}").parse().ok()) {
        req.headers_mut().insert("authorization", value);
    }
    Some(req)
}

/// Notifies at once for a notable event; `true` when a poll should follow.
fn handle_event(app: &AppHandle, handles: &TrayHandles, raw: &str) -> bool {
    let Some(event) = parse_ws_event(raw) else {
        return false;
    };
    let (update, summary, label) = with_runtime(app, |rt| {
        let update = rt.apply_event(&event);
        let summary = rt.latest_summary().clone();
        (
            update,
            summary,
            rt.latest_alert_label().map(ToOwned::to_owned),
        )
    });
    if let Some(note) = update.notification {
        apply_tray_and_notifications(app, handles, &summary, &[note], label.as_deref());
    }
    update.needs_refresh
}
