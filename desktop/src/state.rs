//! Pure desktop-shell state: turns Hub polls (`/api/repos`, `/api/runs`, `/api/decisions`) and
//! `/ws` domain events into the tray summary, native notifications and the latest alert, with
//! no OS handles so every path is unit-testable.

use swarm_app::desktop_support::{
    DEEP_LINK_JS_HOOK, DaemonMode, DeepLinkTarget, DesktopNotification, NotificationTracker,
    RepoRunSummary, TraySummary, format_deep_link_fragment, summarize_repos, summarize_tray,
};
use swarm_core::ports::DomainEvent;
use swarm_store::{HubDecisionEntry, HubRepoEntry, HubRunEntry};

/// Outcome of applying one full poll.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollUpdate {
    pub summary: TraySummary,
    pub notifications: Vec<DesktopNotification>,
    pub tray_changed: bool,
}

/// Outcome of applying one live domain event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventUpdate {
    pub notification: Option<DesktopNotification>,
    /// The event changes what a poll would see (run state or decisions), so poll now.
    pub needs_refresh: bool,
}

/// State shared by the tray menu, the event listener and the poll loop.
#[derive(Debug, Clone)]
pub struct DesktopRuntimeState {
    daemon_mode: DaemonMode,
    base_url: String,
    tracker: NotificationTracker,
    latest_rows: Vec<RepoRunSummary>,
    latest_summary: TraySummary,
    latest_alert_target: Option<DeepLinkTarget>,
    pending_alert_target: Option<DeepLinkTarget>,
    latest_alert_label: Option<String>,
}

impl DesktopRuntimeState {
    pub fn new(daemon_mode: DaemonMode, base_url: String) -> Self {
        Self {
            daemon_mode,
            base_url,
            tracker: NotificationTracker::new(),
            latest_rows: Vec::new(),
            latest_summary: summarize_tray(&[], daemon_mode),
            latest_alert_target: None,
            pending_alert_target: None,
            latest_alert_label: None,
        }
    }

    pub const fn daemon_mode(&self) -> DaemonMode {
        self.daemon_mode
    }

    /// The Hub base URL (`http://127.0.0.1:<port>`).
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Switches to another Hub (startup, or the embedded ⇄ `launchd` handoff), keeping the
    /// notification history so the same states are not announced again.
    pub fn set_endpoint(&mut self, daemon_mode: DaemonMode, base_url: String) -> TraySummary {
        self.daemon_mode = daemon_mode;
        self.base_url = base_url;
        self.latest_summary = summarize_tray(&self.latest_rows, daemon_mode);
        self.latest_summary.clone()
    }

    pub const fn latest_summary(&self) -> &TraySummary {
        &self.latest_summary
    }

    pub const fn latest_alert_target(&self) -> Option<&DeepLinkTarget> {
        self.latest_alert_target.as_ref()
    }

    /// The unread alert, once (macOS Dock / notification reopen); the tray keeps the latest.
    pub const fn take_pending_alert_target(&mut self) -> Option<DeepLinkTarget> {
        self.pending_alert_target.take()
    }

    pub fn clear_pending_alert_target(&mut self) {
        self.pending_alert_target = None;
    }

    pub fn latest_alert_label(&self) -> Option<&str> {
        self.latest_alert_label.as_deref()
    }

    fn record_alert(&mut self, notification: &DesktopNotification) {
        self.latest_alert_target = Some(notification.target.clone());
        self.pending_alert_target = Some(notification.target.clone());
        self.latest_alert_label = Some(format!("Open Alert: {}", notification.title));
    }

    /// Applies a full poll (runs oldest first, as `/api/runs` returns them).
    pub fn apply_poll(
        &mut self,
        repos: &[HubRepoEntry],
        runs: &[HubRunEntry],
        decisions: &[HubDecisionEntry],
    ) -> PollUpdate {
        let rows = summarize_repos(repos, runs, decisions);
        let summary = summarize_tray(&rows, self.daemon_mode);
        let tray_changed = summary != self.latest_summary;
        let notifications = self.tracker.ingest_snapshot(&rows);
        if let Some(last) = notifications.last() {
            self.record_alert(last);
        }
        self.latest_rows = rows;
        self.latest_summary = summary.clone();
        PollUpdate {
            summary,
            notifications,
            tray_changed,
        }
    }

    /// Applies one event from `/ws`.
    pub fn apply_event(&mut self, event: &DomainEvent) -> EventUpdate {
        let notification = self.tracker.ingest_event(event);
        if let Some(notification) = &notification {
            self.record_alert(notification);
        }
        let needs_refresh = matches!(
            event,
            DomainEvent::RunStateChanged { .. }
                | DomainEvent::RunCompleted { .. }
                | DomainEvent::DecisionOpened { .. }
                | DomainEvent::DecisionResolved { .. }
        );
        EventUpdate {
            notification,
            needs_refresh,
        }
    }
}

/// One `/ws` text frame as a domain event.
pub fn parse_ws_event(raw: &str) -> Option<DomainEvent> {
    serde_json::from_str(raw).ok()
}

/// `http://127.0.0.1:7742` → `ws://127.0.0.1:7742/ws` (the Hub is loopback `http` only).
pub fn ws_url_from_base(base_url: &str) -> Option<String> {
    let rest = base_url
        .trim()
        .trim_end_matches('/')
        .strip_prefix("http://")?;
    (!rest.is_empty()).then(|| format!("ws://{rest}/ws"))
}

/// The macOS menu-bar title beside the icon: `● 2 running · 1 needs you`, empty when idle.
pub fn format_macos_tray_title(summary: &TraySummary) -> String {
    if summary.running > 0 || summary.needs_you > 0 {
        format!("● {}", summary.tray_title)
    } else {
        String::new()
    }
}

/// JS that calls `window.__swarmDesktopNavigate(target)`, or sets the `#desktop?...` hash when
/// the UI has not registered the hook. Both values are JSON-encoded, so ids cannot inject code.
pub fn build_navigate_js_script(target: &DeepLinkTarget) -> Result<String, serde_json::Error> {
    let payload = serde_json::to_string(target)?;
    let fragment = serde_json::to_string(&format_deep_link_fragment(target))?;
    Ok(format!(
        "(function(payload, fallbackHash) {{ \
            if (typeof window.{DEEP_LINK_JS_HOOK} === 'function') {{ \
                window.{DEEP_LINK_JS_HOOK}(payload); \
            }} else {{ \
                window.location.hash = fallbackHash; \
            }} \
        }})({payload}, {fragment});"
    ))
}

#[cfg(test)]
mod tests {
    use swarm_app::desktop_support::{DaemonMode, DeepLinkTarget, NotificationKind};
    use swarm_core::gates::{DecisionCard, DecisionKind, DecisionStatus};
    use swarm_core::ids::{CommitSha, DecisionCardId, RepoId, RunId};
    use swarm_core::ports::DomainEvent;
    use swarm_core::scheduler::RunState;
    use swarm_core::types::Rigour;
    use swarm_store::{HubDecisionEntry, HubRepoEntry, HubRunEntry};

    use super::{
        DesktopRuntimeState, build_navigate_js_script, format_macos_tray_title, parse_ws_event,
        ws_url_from_base,
    };

    type Res<T> = Result<T, Box<dyn std::error::Error>>;

    fn repo(id: &str) -> Res<HubRepoEntry> {
        Ok(HubRepoEntry {
            id: RepoId::parse(id)?,
            name: id.to_uppercase(),
            path: format!("/tmp/{id}"),
            default_base_branch: "main".to_owned(),
            github_enabled: false,
            auto_land_pr: false,
            auto_babysit_pr: false,
            created_at_utc: "2026-12-01T00:00:00Z".to_owned(),
        })
    }

    fn run(id: &str, repo: &str, state: RunState) -> Res<HubRunEntry> {
        Ok(HubRunEntry {
            id: RunId::parse(id)?,
            repo_id: RepoId::parse(repo)?,
            title: id.to_owned(),
            goal: id.to_owned(),
            rigour: Rigour::Fast,
            state,
            base_branch: "main".to_owned(),
            base_sha: CommitSha::parse(&"a".repeat(40))?,
            run_branch: format!("swarm/{id}"),
            run_root_path: format!("/tmp/runs/{id}"),
            max_cost_usd: None,
            max_turns_per_worker: 8,
            total_input_tokens: 0,
            total_output_tokens: 0,
            total_cost_usd: None,
            unreported_cost_turns: 0,
            created_at_utc: "2026-12-01T00:00:00Z".to_owned(),
            updated_at_utc: "2026-12-01T00:00:00Z".to_owned(),
            finished_at_utc: None,
            applied_at_utc: None,
        })
    }

    fn pending_card(run: &str) -> Res<HubDecisionEntry> {
        Ok(HubDecisionEntry {
            card: DecisionCard {
                id: DecisionCardId::parse("c1")?,
                run_id: RunId::parse(run)?,
                kind: DecisionKind::BudgetPause,
                gate_id: None,
                code_tree_oid: None,
                title: "Budget".to_owned(),
                body: "Over budget".to_owned(),
                options: Vec::new(),
                status: DecisionStatus::Pending,
                resolution_choice: None,
                resolution_note: None,
                reruns: Vec::new(),
            },
            created_at_utc: "2026-12-01T00:00:00Z".to_owned(),
            resolved_at_utc: None,
        })
    }

    #[test]
    fn polls_hydrate_silently_then_announce_transitions_once() -> Res<()> {
        let mut state =
            DesktopRuntimeState::new(DaemonMode::Embedded, "http://127.0.0.1:7742".to_owned());
        let repos = [repo("alpha")?, repo("beta")?];
        let runs = [
            run("r1", "alpha", RunState::Running)?,
            run("r2", "beta", RunState::Completed)?,
        ];
        let first = state.apply_poll(&repos, &runs, &[]);
        assert!(first.notifications.is_empty(), "cold start is a baseline");
        assert!(first.tray_changed);
        assert_eq!(format_macos_tray_title(&first.summary), "● 1 running");

        let paused = [run("r1", "alpha", RunState::Paused)?, runs[1].clone()];
        let next = state.apply_poll(&repos, &paused, &[pending_card("r1")?]);
        assert_eq!(next.notifications.len(), 1);
        assert_eq!(next.notifications[0].kind, NotificationKind::NeedsDecision);
        assert_eq!(format_macos_tray_title(&next.summary), "● 1 needs you");
        assert_eq!(
            state.latest_alert_label(),
            Some("Open Alert: ALPHA needs a decision")
        );

        let again = state.apply_poll(&repos, &paused, &[pending_card("r1")?]);
        assert!(again.notifications.is_empty() && !again.tray_changed);

        let target = DeepLinkTarget {
            repo_id: "alpha".to_owned(),
            run_id: Some("r1".to_owned()),
        };
        assert_eq!(state.take_pending_alert_target(), Some(target));
        assert_eq!(state.take_pending_alert_target(), None);
        assert!(
            state.latest_alert_target().is_some(),
            "tray keeps the latest"
        );
        Ok(())
    }

    #[test]
    fn live_events_notify_known_runs_and_ask_for_a_refresh() -> Res<()> {
        let mut state =
            DesktopRuntimeState::new(DaemonMode::Attached, "http://127.0.0.1:7742".to_owned());
        state.apply_poll(
            &[repo("alpha")?],
            &[run("r1", "alpha", RunState::Running)?],
            &[],
        );
        let raw = format!(
            r#"{{"event":"run_completed","run_id":"r1","repo_id":"alpha","head_sha":"{}","waived_gates":[]}}"#,
            "b".repeat(40)
        );
        let done = parse_ws_event(&raw).ok_or("frame did not parse")?;
        let update = state.apply_event(&done);
        assert!(update.needs_refresh);
        let note = update.notification.ok_or("no completion notice")?;
        assert_eq!(note.kind, NotificationKind::Completed);
        assert!(state.apply_event(&done).notification.is_none(), "no repeat");

        let usage = DomainEvent::RunError {
            run_id: RunId::parse("r1")?,
            error: "x".to_owned(),
        };
        assert!(!state.apply_event(&usage).needs_refresh);
        assert!(parse_ws_event("{broken").is_none());
        Ok(())
    }

    #[test]
    fn handoff_keeps_counts_and_history() -> Res<()> {
        let mut state =
            DesktopRuntimeState::new(DaemonMode::Embedded, "http://127.0.0.1:51234".to_owned());
        let repos = [repo("alpha")?];
        let runs = [run("r1", "alpha", RunState::Running)?];
        state.apply_poll(&repos, &runs, &[]);
        let attached = state.set_endpoint(DaemonMode::Attached, "http://127.0.0.1:7742".into());
        assert_eq!(state.base_url(), "http://127.0.0.1:7742");
        assert_eq!(attached.status_header, "Swarm Hub (attached) · 1 running");
        let after = state.apply_poll(&repos, &runs, &[]);
        assert!(after.notifications.is_empty() && !after.tray_changed);
        Ok(())
    }

    #[test]
    fn urls_and_navigation_script() -> Res<()> {
        assert_eq!(
            ws_url_from_base("http://127.0.0.1:7742/").as_deref(),
            Some("ws://127.0.0.1:7742/ws")
        );
        assert_eq!(ws_url_from_base("https://127.0.0.1:7742"), None);
        assert_eq!(ws_url_from_base("http://"), None);

        let script = build_navigate_js_script(&DeepLinkTarget {
            repo_id: "a'b".to_owned(),
            run_id: Some("r1".to_owned()),
        })?;
        assert!(script.contains("window.__swarmDesktopNavigate(payload)"));
        assert!(script.contains(r#"{"repo_id":"a'b","run_id":"r1"}"#));
        assert!(script.contains("#desktop?repo=a%27b&run=r1"));
        Ok(())
    }

    #[test]
    fn plan_review_pending_card_notifies_and_targets_the_run() -> Res<()> {
        let mut state =
            DesktopRuntimeState::new(DaemonMode::Attached, "http://127.0.0.1:7742".to_owned());
        let repos = [repo("alpha")?];
        let planning = [run("r-plan", "alpha", RunState::Planning)?];
        assert_eq!(state.apply_poll(&repos, &planning, &[]).notifications, []);

        let paused = [run("r-plan", "alpha", RunState::Paused)?];
        let card = HubDecisionEntry {
            card: DecisionCard {
                id: DecisionCardId::parse("dc-plan")?,
                run_id: RunId::parse("r-plan")?,
                kind: DecisionKind::PlanReview,
                gate_id: Some("plan_review".to_owned()),
                code_tree_oid: None,
                title: "Plan review requires owner decision".to_owned(),
                body: "Review escalated".to_owned(),
                options: vec![
                    "Approve & Proceed".to_owned(),
                    "Revise Plan".to_owned(),
                    "Cancel Run".to_owned(),
                ],
                status: DecisionStatus::Pending,
                resolution_choice: None,
                resolution_note: None,
                reruns: Vec::new(),
            },
            created_at_utc: "2026-12-19T00:00:00Z".to_owned(),
            resolved_at_utc: None,
        };
        let update = state.apply_poll(&repos, &paused, &[card]);
        assert_eq!(update.notifications.len(), 1);
        assert_eq!(
            update.notifications[0].kind,
            NotificationKind::NeedsDecision
        );
        assert_eq!(update.notifications[0].run_id.as_deref(), Some("r-plan"));
        assert_eq!(format_macos_tray_title(&update.summary), "● 1 needs you");
        assert_eq!(
            state.take_pending_alert_target(),
            Some(DeepLinkTarget {
                repo_id: "alpha".to_owned(),
                run_id: Some("r-plan".to_owned()),
            })
        );
        Ok(())
    }
}
