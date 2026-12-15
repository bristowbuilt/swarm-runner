//! Pure-Rust adapter state and mapping helpers for the Tauri v2 desktop shell.
//!
//! Keeps HTTP/WebSocket payload adaptation, `completed_run_id` extraction, tray formatting,
//! notification transition tracking, and safe JS deep-link serialization decoupled from the
//! native OS window/tray handles so every code path is directly unit-testable.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use swarm_runner::adapters::hub::{HubBoardCard, HubEvent, RepoListEntry};
use swarm_runner::core::desktop::{
    DEEP_LINK_JS_HOOK, DaemonMode, DeepLinkTarget, DesktopNotification, NotificationTracker,
    RepoStatusSnapshot, TraySummary, format_deep_link_fragment, summarize_tray,
};

/// Response shape returned by `GET /api/repos`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReposApiResponse {
    #[serde(default)]
    pub repos: Vec<RepoListEntry>,
}

/// Response shape returned by `GET /api/board`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardApiResponse {
    #[serde(default)]
    pub cards: Vec<HubBoardCard>,
}

/// Outcome of applying a multi-repo + board poll to [`DesktopRuntimeState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollUpdate {
    pub summary: TraySummary,
    pub notifications: Vec<DesktopNotification>,
    pub tray_changed: bool,
}

/// Outcome of applying a single WebSocket [`HubEvent`] to [`DesktopRuntimeState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsUpdate {
    pub notification: Option<DesktopNotification>,
    pub needs_refresh: bool,
}

/// Runtime state shared between the Tauri tray menu, WebSocket listener, and poll loop.
#[derive(Debug, Clone)]
pub struct DesktopRuntimeState {
    daemon_mode: DaemonMode,
    base_url: String,
    tracker: NotificationTracker,
    latest_repos: Vec<RepoStatusSnapshot>,
    repo_names: BTreeMap<String, String>,
    latest_summary: TraySummary,
    latest_alert_target: Option<DeepLinkTarget>,
    pending_alert_target: Option<DeepLinkTarget>,
    latest_alert_label: Option<String>,
}

impl DesktopRuntimeState {
    /// Creates a new desktop runtime state initialized for the chosen daemon mode and base URL.
    pub fn new(daemon_mode: DaemonMode, base_url: String) -> Self {
        let latest_summary = summarize_tray(&[], daemon_mode);
        Self {
            daemon_mode,
            base_url,
            tracker: NotificationTracker::new(),
            latest_repos: Vec::new(),
            repo_names: BTreeMap::new(),
            latest_summary,
            latest_alert_target: None,
            pending_alert_target: None,
            latest_alert_label: None,
        }
    }

    /// Returns whether the desktop shell is attached to an external daemon or running embedded.
    pub const fn daemon_mode(&self) -> DaemonMode {
        self.daemon_mode
    }

    /// Returns the active local Hub base URL (`http://127.0.0.1:<port>`).
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Updates the resolved daemon mode and base URL once startup probing finishes.
    pub fn set_endpoint(&mut self, daemon_mode: DaemonMode, base_url: String) {
        self.daemon_mode = daemon_mode;
        self.base_url = base_url;
        self.latest_summary = summarize_tray(&self.latest_repos, daemon_mode);
    }

    /// Transitions from an in-process embedded Hub to an attached persistent daemon endpoint
    /// (e.g., after installing and health-checking the macOS `launchd` service), returning the
    /// refreshed [`TraySummary`] while preserving tracked repo/notification state.
    pub fn transition_to_attached(&mut self, base_url: String) -> TraySummary {
        self.set_endpoint(DaemonMode::Attached, base_url);
        self.latest_summary.clone()
    }

    /// Transitions (or rolls back) to an in-process embedded Hub endpoint, returning the
    /// refreshed [`TraySummary`] while preserving tracked repo/notification state.
    pub fn transition_to_embedded(&mut self, base_url: String) -> TraySummary {
        self.set_endpoint(DaemonMode::Embedded, base_url);
        self.latest_summary.clone()
    }

    /// Returns the most recent computed tray summary.
    pub fn latest_summary(&self) -> &TraySummary {
        &self.latest_summary
    }

    /// Returns the latest notification's deep-link destination, if any alert has fired.
    pub fn latest_alert_target(&self) -> Option<&DeepLinkTarget> {
        self.latest_alert_target.as_ref()
    }

    /// Consumes and returns the latest unread alert target (used on macOS `RunEvent::Reopen`
    /// when activating the app from a notification or the Dock), leaving `latest_alert_target`
    /// intact for the tray menu's "Open Alert" action.
    pub fn take_pending_alert_target(&mut self) -> Option<DeepLinkTarget> {
        self.pending_alert_target.take()
    }

    /// Marks the pending alert as handled (e.g. after explicitly clicking the tray alert item).
    pub fn clear_pending_alert_target(&mut self) {
        self.pending_alert_target = None;
    }

    /// Returns a human-readable menu label for the latest alert, if any.
    pub fn latest_alert_label(&self) -> Option<&str> {
        self.latest_alert_label.as_deref()
    }

    /// Applies a full snapshot from `/api/repos` + `/api/board` (or in-process `SwarmHub`).
    pub fn apply_poll(&mut self, repos: &[RepoListEntry], cards: &[HubBoardCard]) -> PollUpdate {
        let snapshots = build_repo_snapshots(repos, cards);
        self.repo_names.clear();
        for snap in &snapshots {
            self.repo_names
                .insert(snap.repo_id.clone(), snap.repo_name.clone());
        }

        let summary = summarize_tray(&snapshots, self.daemon_mode);
        let tray_changed = summary != self.latest_summary;
        let notifications = self.tracker.ingest_snapshot(&snapshots);

        if let Some(last) = notifications.last() {
            self.latest_alert_target = Some(last.target.clone());
            self.pending_alert_target = Some(last.target.clone());
            self.latest_alert_label = Some(format!("Open Alert: {}", last.title));
        }

        self.latest_repos = snapshots;
        self.latest_summary = summary.clone();

        PollUpdate {
            summary,
            notifications,
            tray_changed,
        }
    }

    /// Applies a live [`HubEvent`] received from `/ws` or `SwarmHub::subscribe_events`.
    pub fn apply_ws_event(&mut self, event: &HubEvent) -> WsUpdate {
        match event {
            HubEvent::SwarmStatusChanged {
                repo_id,
                run_id,
                status,
            } => {
                let repo_name = self
                    .repo_names
                    .get(repo_id)
                    .map_or(repo_id.as_str(), String::as_str)
                    .to_owned();
                let notification = self
                    .tracker
                    .ingest_swarm_status_event(repo_id, &repo_name, run_id, status);
                if let Some(ref notif) = notification {
                    self.latest_alert_target = Some(notif.target.clone());
                    self.pending_alert_target = Some(notif.target.clone());
                    self.latest_alert_label = Some(format!("Open Alert: {}", notif.title));
                }
                WsUpdate {
                    notification,
                    needs_refresh: true,
                }
            }
            HubEvent::ReposUpdated
            | HubEvent::InterviewCardCreated { .. }
            | HubEvent::InterviewCardUpdated { .. }
            | HubEvent::BriefCreated { .. }
            | HubEvent::BriefUpdated { .. }
            | HubEvent::BlueprintCreated { .. }
            | HubEvent::BlueprintUpdated { .. }
            | HubEvent::EscalationCreated { .. }
            | HubEvent::EscalationUpdated { .. } => WsUpdate {
                notification: None,
                needs_refresh: true,
            },
            HubEvent::AdvisorMessage { .. }
            | HubEvent::AdvisorActivity { .. }
            | HubEvent::AdvisorTextDelta { .. }
            | HubEvent::AdvisorTurnState { .. }
            | HubEvent::BlueprintChallengeState { .. }
            | HubEvent::MemoryUpdated { .. }
            | HubEvent::SettingsUpdated
            | HubEvent::SystemUpdateProgress { .. } => WsUpdate {
                notification: None,
                needs_refresh: false,
            },
        }
    }
}

/// Extracts the latest completed (`badge == "Landed"` / `"completed"`) `run_id` per repository
/// from `/api/board` `column == "done"` cards.
///
/// `RepoAttention` in `hub.rs` sets `stage == "ready"` without carrying `completed_run_id`
/// directly; extracting it from `done` board cards lets polling-only completions classify
/// accurately as `RepoAttentionState::Completed` instead of `Idle`.
pub fn extract_completed_run_ids(cards: &[HubBoardCard]) -> BTreeMap<String, String> {
    let mut best: BTreeMap<String, (String, String)> = BTreeMap::new();
    for card in cards {
        if card.column != "done" {
            continue;
        }
        let is_completed_badge = card.badge.eq_ignore_ascii_case("landed")
            || card.badge.eq_ignore_ascii_case("completed");
        if !is_completed_badge {
            continue;
        }
        let Some(run_id) = card
            .run_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };

        let should_replace = match best.get(&card.repo_id) {
            None => true,
            Some((best_ts, _)) => card.timestamp_utc > *best_ts,
        };
        if should_replace {
            best.insert(
                card.repo_id.clone(),
                (card.timestamp_utc.clone(), run_id.to_owned()),
            );
        }
    }

    best.into_iter()
        .map(|(repo_id, (_, run_id))| (repo_id, run_id))
        .collect()
}

/// Maps Hub `/api/repos` entries enriched with `/api/board` done cards into pure core snapshots.
pub fn build_repo_snapshots(
    repos: &[RepoListEntry],
    cards: &[HubBoardCard],
) -> Vec<RepoStatusSnapshot> {
    let completed_by_repo = extract_completed_run_ids(cards);
    repos
        .iter()
        .map(|entry| RepoStatusSnapshot {
            repo_id: entry.repo.id.clone(),
            repo_name: entry.repo.name.clone(),
            stage: entry.attention.stage.clone(),
            active_run_id: entry.attention.active_run_id.clone(),
            interrupted_run_id: entry.attention.interrupted_run_id.clone(),
            completed_run_id: completed_by_repo.get(&entry.repo.id).cloned(),
            pending_pdd_approvals: entry.attention.pending_pdd_approvals,
            pending_human_mentions: entry.attention.pending_human_mentions,
        })
        .collect()
}

/// Parses a JSON WebSocket text frame from `/ws` into a typed [`HubEvent`].
pub fn parse_hub_ws_event(raw: &str) -> Option<HubEvent> {
    serde_json::from_str::<HubEvent>(raw).ok()
}

/// Converts a local Hub HTTP base URL (`http://127.0.0.1:7742`) into its `/ws` endpoint URL.
pub fn ws_url_from_base(base_url: &str) -> Option<String> {
    let trimmed = base_url.trim().trim_end_matches('/');
    if let Some(rest) = trimmed.strip_prefix("http://") {
        (!rest.is_empty()).then(|| format!("ws://{rest}/ws"))
    } else if let Some(rest) = trimmed.strip_prefix("https://") {
        (!rest.is_empty()).then(|| format!("wss://{rest}/ws"))
    } else {
        None
    }
}

/// Formats the macOS menu-bar live title next to the monochrome template icon.
///
/// Shows `● <tray_title>` (e.g. `● 2 running · 1 needs you`) when any repo is active or needs
/// attention, and an empty string when completely idle (keeping the menu bar uncluttered while
/// tooltip and status header display `Swarm Hub (<mode>) · Idle`).
pub fn format_macos_tray_title(summary: &TraySummary) -> String {
    if summary.running > 0 || summary.needs_you > 0 {
        format!("● {}", summary.tray_title)
    } else {
        String::new()
    }
}

/// Builds a safely serialized JS evaluation snippet that invokes `window.__swarmDesktopNavigate`
/// (or falls back to setting `window.location.hash` to the canonical `#desktop?...` fragment).
pub fn build_navigate_js_script(target: &DeepLinkTarget) -> Result<String, serde_json::Error> {
    let payload_json = serde_json::to_string(target)?;
    let fragment_json = serde_json::to_string(&format_deep_link_fragment(target))?;
    Ok(format!(
        "(function(payload, fallbackHash) {{ \
            if (typeof window.{DEEP_LINK_JS_HOOK} === 'function') {{ \
                window.{DEEP_LINK_JS_HOOK}(payload); \
            }} else {{ \
                window.location.hash = fallbackHash; \
            }} \
        }})({payload_json}, {fragment_json});"
    ))
}

#[cfg(test)]
mod tests {
    use swarm_runner::adapters::hub::{
        HubBoardCard, HubEvent, RegisteredRepo, RepoAttention, RepoListEntry,
    };
    use swarm_runner::core::desktop::{
        DaemonMode, DeepLinkTarget, NavigationTab, NotificationKind, RepoAttentionState,
        classify_repo_state, summarize_tray,
    };

    use super::{
        DesktopRuntimeState, build_navigate_js_script, build_repo_snapshots,
        extract_completed_run_ids, format_macos_tray_title, parse_hub_ws_event, ws_url_from_base,
    };

    fn sample_repo_entry(
        id: &str,
        name: &str,
        stage: &str,
        active_run_id: Option<&str>,
        interrupted_run_id: Option<&str>,
        pdd: usize,
        human: usize,
    ) -> RepoListEntry {
        RepoListEntry {
            repo: RegisteredRepo {
                id: id.to_owned(),
                name: name.to_owned(),
                path: format!("/tmp/{id}"),
                added_at_utc: "2026-12-01T00:00:00Z".to_owned(),
            },
            attention: RepoAttention {
                active_run_id: active_run_id.map(ToOwned::to_owned),
                interrupted_run_id: interrupted_run_id.map(ToOwned::to_owned),
                pending_pdd_approvals: pdd,
                pending_human_mentions: human,
                latest_human_mention: None,
                pending_escalations: 0,
                triaging_escalations: 0,
                active_escalations: Vec::new(),
                pending_interviews: 0,
                pending_briefs: 0,
                pending_blueprints: 0,
                stage: stage.to_owned(),
                advisor_busy: false,
            },
        }
    }

    fn sample_done_card(repo: &str, run: Option<&str>, badge: &str, ts: &str) -> HubBoardCard {
        HubBoardCard {
            id: run.unwrap_or("card").to_owned(),
            column: "done".to_owned(),
            kind: "run".to_owned(),
            repo_id: repo.to_owned(),
            repo_name: "Repo".to_owned(),
            title: "Run".to_owned(),
            subtitle: "Summary".to_owned(),
            badge: badge.to_owned(),
            target_tab: "overview".to_owned(),
            run_id: run.map(ToOwned::to_owned),
            brief: None,
            blueprint: None,
            blueprint_link: None,
            interview: None,
            escalation: None,
            timestamp_utc: ts.to_owned(),
        }
    }

    #[test]
    fn extract_completed_run_ids_picks_latest_landed_and_ignores_stopped() {
        let t = "2026-12-01T02:00:00Z";
        let cards = vec![
            sample_done_card("r1", Some("run-old"), "Landed", "2026-12-01T01:00:00Z"),
            sample_done_card("r1", Some("run-new"), "Landed", "2026-12-01T03:00:00Z"),
            sample_done_card("r1", Some("run-stopped"), "stopped", "2026-12-01T04:00:00Z"),
            sample_done_card("r2", Some("run-only-stopped"), "stopped", t),
            sample_done_card("r3", Some("   "), "Landed", t),
        ];

        let map = extract_completed_run_ids(&cards);
        assert_eq!(map.get("r1").map(String::as_str), Some("run-new"));
        assert!(!map.contains_key("r2"));
        assert!(!map.contains_key("r3"));
    }

    #[test]
    fn ready_stage_with_done_card_classifies_as_completed_not_idle() {
        let repos = vec![sample_repo_entry("r1", "Alpha", "ready", None, None, 0, 0)];
        let cards = vec![sample_done_card(
            "r1",
            Some("run-42"),
            "Landed",
            "2026-12-01T05:00:00Z",
        )];

        let snapshots = build_repo_snapshots(&repos, &cards);
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].completed_run_id.as_deref(), Some("run-42"));
        assert_eq!(
            classify_repo_state(&snapshots[0]),
            RepoAttentionState::Completed
        );
    }

    #[test]
    fn runtime_state_hydrates_silently_then_emits_transitions_and_converges_ws() {
        let mut state =
            DesktopRuntimeState::new(DaemonMode::Attached, "http://127.0.0.1:7742".to_owned());

        let initial_repos = vec![
            sample_repo_entry("r1", "Alpha", "building", Some("run-1"), None, 0, 0),
            sample_repo_entry("r2", "Beta", "ready", None, None, 0, 0),
        ];
        let initial_cards = vec![sample_done_card(
            "r2",
            Some("run-old"),
            "Landed",
            "2026-12-01T01:00:00Z",
        )];

        // Cold-start baseline emits 0 notifications.
        let p1 = state.apply_poll(&initial_repos, &initial_cards);
        assert_eq!(p1.notifications, Vec::new());
        assert_eq!(p1.summary.running, 1);
        assert_eq!(p1.summary.needs_you, 0);
        assert_eq!(format_macos_tray_title(&p1.summary), "● 1 running");

        // WS reports r1 completed -> emits Completed notification and records latest alert target.
        let ws = state.apply_ws_event(&HubEvent::SwarmStatusChanged {
            repo_id: "r1".to_owned(),
            run_id: "run-1".to_owned(),
            status: "completed".to_owned(),
        });
        assert!(ws.needs_refresh);
        let notif = ws.notification;
        assert!(notif.is_some());
        if let Some(n) = notif {
            assert_eq!(n.kind, NotificationKind::Completed);
            assert_eq!(n.repo_name, "Alpha");
            assert_eq!(n.target.tab, NavigationTab::Overview);
            assert_eq!(n.target.run_id.as_deref(), Some("run-1"));
        }
        assert!(state.latest_alert_target().is_some());

        // Follow-up poll showing r1 as ready + done card run-1 suppresses duplicate.
        let next_repos = vec![
            sample_repo_entry("r1", "Alpha", "ready", None, None, 0, 0),
            sample_repo_entry("r2", "Beta", "needs_human", Some("run-2"), None, 0, 1),
        ];
        let next_cards = vec![
            sample_done_card("r1", Some("run-1"), "Landed", "2026-12-01T06:00:00Z"),
            sample_done_card("r2", Some("run-old"), "Landed", "2026-12-01T01:00:00Z"),
        ];
        let p2 = state.apply_poll(&next_repos, &next_cards);
        assert_eq!(p2.notifications.len(), 1);
        assert_eq!(p2.notifications[0].kind, NotificationKind::NeedsHuman);
        assert_eq!(p2.notifications[0].repo_id, "r2");
        assert_eq!(p2.notifications[0].target.tab, NavigationTab::Activity);
        assert_eq!(format_macos_tray_title(&p2.summary), "● 1 needs you");

        // Reopen consumes the unread pending alert once while preserving latest_alert_target for the tray menu.
        let taken = state.take_pending_alert_target();
        assert_eq!(
            taken,
            Some(DeepLinkTarget {
                repo_id: "r2".to_owned(),
                tab: NavigationTab::Activity,
                run_id: Some("run-2".to_owned()),
            })
        );
        assert_eq!(state.take_pending_alert_target(), None);
        assert!(state.latest_alert_target().is_some());
    }

    #[test]
    fn ws_event_parsing_and_url_helpers() {
        let raw = r#"{"type":"swarm_status_changed","repo_id":"r1","run_id":"run-9","status":"interrupted"}"#;
        let parsed = parse_hub_ws_event(raw);
        assert!(matches!(
            parsed,
            Some(HubEvent::SwarmStatusChanged {
                ref repo_id,
                ref run_id,
                ref status
            }) if repo_id == "r1" && run_id == "run-9" && status == "interrupted"
        ));
        assert!(parse_hub_ws_event("{broken").is_none());

        assert_eq!(
            ws_url_from_base("http://127.0.0.1:7742/"),
            Some("ws://127.0.0.1:7742/ws".to_owned())
        );
        assert_eq!(
            ws_url_from_base("https://127.0.0.1:8443"),
            Some("wss://127.0.0.1:8443/ws".to_owned())
        );
        assert_eq!(ws_url_from_base("ftp://invalid"), None);
    }

    #[test]
    fn macos_tray_title_idle_is_empty_and_navigate_script_is_valid_json() {
        let idle = summarize_tray(&[], DaemonMode::Embedded);
        assert_eq!(format_macos_tray_title(&idle), "");

        let target = DeepLinkTarget {
            repo_id: "repo-alpha".to_owned(),
            tab: NavigationTab::Activity,
            run_id: Some("run-123".to_owned()),
        };
        let js = build_navigate_js_script(&target);
        assert!(js.is_ok());
        if let Ok(script) = js {
            assert!(script.contains("__swarmDesktopNavigate"));
            assert!(script.contains("\"repo_id\":\"repo-alpha\""));
            assert!(script.contains("\"tab\":\"activity\""));
            assert!(script.contains("\"run_id\":\"run-123\""));
            assert!(script.contains("#desktop?repo=repo-alpha&tab=activity&run=run-123"));
        }
    }

    #[test]
    fn embedded_to_attached_handoff_updates_mode_endpoint_and_summary_without_notification_spam() {
        let mut state =
            DesktopRuntimeState::new(DaemonMode::Embedded, "http://127.0.0.1:51234".to_owned());

        let repos = vec![
            sample_repo_entry("r1", "Alpha", "building", Some("run-7"), None, 0, 0),
            sample_repo_entry("r2", "Beta", "needs_human", Some("run-8"), None, 0, 1),
        ];
        let initial = state.apply_poll(&repos, &[]);
        assert_eq!(initial.notifications, Vec::new());
        assert_eq!(state.daemon_mode(), DaemonMode::Embedded);
        assert_eq!(
            state.latest_summary().status_header,
            "Swarm Hub (embedded) · 1 running · 1 needs you"
        );

        // Handoff to newly installed launchd daemon on port 7742.
        let attached_summary = state.transition_to_attached("http://127.0.0.1:7742".to_owned());
        assert_eq!(state.daemon_mode(), DaemonMode::Attached);
        assert_eq!(state.base_url(), "http://127.0.0.1:7742");
        assert_eq!(attached_summary.daemon_mode, DaemonMode::Attached);
        assert_eq!(attached_summary.running, 1);
        assert_eq!(attached_summary.needs_you, 1);
        assert_eq!(
            attached_summary.status_header,
            "Swarm Hub (attached) · 1 running · 1 needs you"
        );

        // First poll against the attached daemon with identical state emits 0 duplicate alerts.
        let post_handoff_poll = state.apply_poll(&repos, &[]);
        assert_eq!(post_handoff_poll.notifications, Vec::new());
        assert!(!post_handoff_poll.tray_changed);

        // Rollback helper restores Embedded mode cleanly if handoff fails.
        let rolled_back = state.transition_to_embedded("http://127.0.0.1:7742".to_owned());
        assert_eq!(state.daemon_mode(), DaemonMode::Embedded);
        assert_eq!(rolled_back.daemon_mode, DaemonMode::Embedded);
        assert_eq!(
            rolled_back.status_header,
            "Swarm Hub (embedded) · 1 running · 1 needs you"
        );
    }
}
