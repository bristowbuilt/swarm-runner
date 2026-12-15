//! Pure, zero-I/O state-machine and formatting logic for the Native Desktop App (Tauri v2).
//!
//! Strictly pure core module: zero `std::fs`, `std::process`, `std::net`, `tokio`, `axum`,
//! `rusqlite`, `reqwest`, or GUI imports.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::core::service::xml_escape;

/// Default loopback port for the local `swarm-runner-hub` daemon.
pub const DEFAULT_HUB_PORT: u16 = 7742;

/// Expected `service` identifier returned by `GET /health` on `swarm-runner-hub`.
pub const EXPECTED_HUB_SERVICE: &str = "swarm-runner-hub";

/// Strict loopback host used for all desktop-to-hub connections.
pub const LOOPBACK_HOST: &str = "127.0.0.1";

/// Global JS hook exposed by `ui/hub.html` for click-to-focus deep-link navigation.
pub const DEEP_LINK_JS_HOOK: &str = "__swarmDesktopNavigate";

/// Result of probing `GET http://127.0.0.1:<port>/health` at desktop startup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HealthProbeOutcome {
    /// Received an HTTP response from the local health probe.
    HttpResponse { status_code: u16, body: String },
    /// Transport or connection failure (refused, timeout, reset, etc.).
    Unreachable { reason: String },
}

/// Launch mode selected by [`classify_desktop_launch`] for the unified `swarm-runner-desktop` binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopLaunchMode {
    /// Start the native GUI desktop window and system tray.
    Gui,
    /// Dispatch directly to the embedded headless CLI (`swarm-runner` subcommands/flags).
    HeadlessCli,
}

/// Metadata used to render a standalone macOS `.app` bundle `Info.plist`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MacOsBundleConfig {
    pub bundle_name: String,
    pub display_name: String,
    pub identifier: String,
    pub executable: String,
    pub icon_file: String,
    pub short_version: String,
    pub min_system_version: String,
}

impl MacOsBundleConfig {
    /// Returns the default macOS `.app` bundle metadata for `Swarm Runner.app`.
    pub fn swarm_runner_default(version: &str) -> Self {
        Self {
            bundle_name: "Swarm Runner".to_owned(),
            display_name: "Swarm Runner".to_owned(),
            identifier: "com.swarmrunner.desktop".to_owned(),
            executable: "swarm-runner-desktop".to_owned(),
            icon_file: "icon.icns".to_owned(),
            short_version: version.to_owned(),
            min_system_version: "11.0".to_owned(),
        }
    }
}

/// Classifies CLI arguments after `argv[0]` into GUI shell launch vs. headless CLI dispatch.
pub fn classify_desktop_launch(args: &[String]) -> DesktopLaunchMode {
    match args.first().map(String::as_str) {
        Some(
            "mcp-stdio" | "hub-mcp" | "ui" | "service" | "check" | "doctor" | "status" | "auth"
            | "run" | "resume" | "board" | "mcp-serve" | "render-prompt" | "visual-qa" | "impact"
            | "pair" | "init" | "gc" | "stop" | "pr-babysit" | "help" | "--help" | "-h"
            | "--version" | "-V",
        ) => DesktopLaunchMode::HeadlessCli,
        _ => DesktopLaunchMode::Gui,
    }
}

/// Renders a valid XML 1.0 macOS `Info.plist` for a `.app` bundle with XML-escaped string values.
pub fn render_macos_info_plist(cfg: &MacOsBundleConfig) -> String {
    let bundle_name = xml_escape(&cfg.bundle_name);
    let display_name = xml_escape(&cfg.display_name);
    let identifier = xml_escape(&cfg.identifier);
    let executable = xml_escape(&cfg.executable);
    let icon_file = xml_escape(&cfg.icon_file);
    let short_version = xml_escape(&cfg.short_version);
    let min_system_version = xml_escape(&cfg.min_system_version);

    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key>
  <string>{bundle_name}</string>
  <key>CFBundleDisplayName</key>
  <string>{display_name}</string>
  <key>CFBundleIdentifier</key>
  <string>{identifier}</string>
  <key>CFBundleExecutable</key>
  <string>{executable}</string>
  <key>CFBundleIconFile</key>
  <string>{icon_file}</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>{short_version}</string>
  <key>CFBundleVersion</key>
  <string>{short_version}</string>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>LSMinimumSystemVersion</key>
  <string>{min_system_version}</string>
</dict>
</plist>
"#
    )
}

/// Whether the desktop shell attached to an existing daemon or started an embedded Hub.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonMode {
    Attached,
    Embedded,
}

impl DaemonMode {
    /// Canonical lowercase label (`"attached"` or `"embedded"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Attached => "attached",
            Self::Embedded => "embedded",
        }
    }
}

/// Startup decision returned by [`select_startup_mode`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum StartupDecision {
    /// Attach to an existing healthy `swarm-runner-hub` daemon at `base_url`.
    Attach { base_url: String },
    /// Spawn an in-process embedded Hub server preferring `preferred_port`.
    Embed { preferred_port: u16 },
}

impl StartupDecision {
    /// Returns the corresponding [`DaemonMode`] for this startup decision.
    pub const fn daemon_mode(&self) -> DaemonMode {
        match self {
            Self::Attach { .. } => DaemonMode::Attached,
            Self::Embed { .. } => DaemonMode::Embedded,
        }
    }
}

/// Resolved bind outcome for an embedded Hub server (preferred port vs ephemeral fallback).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbeddedBindOutcome {
    pub preferred_port: u16,
    pub actual_port: u16,
    pub used_fallback_port: bool,
    pub base_url: String,
}

/// Canonical attention state derived from a repository snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoAttentionState {
    Idle,
    Running,
    NeedsSignoff,
    NeedsHuman,
    Interrupted,
    Completed,
}

/// Pure snapshot of a single repository's status as observed by the desktop tray and notifier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoStatusSnapshot {
    pub repo_id: String,
    pub repo_name: String,
    pub stage: String,
    pub active_run_id: Option<String>,
    pub interrupted_run_id: Option<String>,
    pub completed_run_id: Option<String>,
    pub pending_pdd_approvals: usize,
    pub pending_human_mentions: usize,
}

/// Aggregated multi-repo counts and formatted menu-bar / system-tray strings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraySummary {
    pub total_repos: usize,
    pub running: usize,
    pub needs_signoff: usize,
    pub needs_human: usize,
    pub needs_you: usize,
    pub interrupted: usize,
    pub daemon_mode: DaemonMode,
    pub tray_title: String,
    pub status_header: String,
}

/// Event kinds that trigger native OS desktop notifications on genuine transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationKind {
    NeedsSignoff,
    NeedsHuman,
    Interrupted,
    Paused,
    Completed,
}

impl NotificationKind {
    /// Canonical lowercase `snake_case` identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NeedsSignoff => "needs_signoff",
            Self::NeedsHuman => "needs_human",
            Self::Interrupted => "interrupted",
            Self::Paused => "paused",
            Self::Completed => "completed",
        }
    }
}

/// Valid navigation destinations matching `ui/hub.html` view modes and `data-tab` tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NavigationTab {
    Board,
    Advisor,
    Overview,
    Diff,
    Activity,
}

impl NavigationTab {
    /// Exact lowercase tab/view name used by `ui/hub.html`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Board => "board",
            Self::Advisor => "advisor",
            Self::Overview => "overview",
            Self::Diff => "diff",
            Self::Activity => "activity",
        }
    }

    /// Parses a tab name strictly (`"board" | "advisor" | "overview" | "diff" | "activity"`).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "board" => Some(Self::Board),
            "advisor" => Some(Self::Advisor),
            "overview" => Some(Self::Overview),
            "diff" => Some(Self::Diff),
            "activity" => Some(Self::Activity),
            _ => None,
        }
    }
}

/// Deterministic click-to-focus destination inside `ui/hub.html`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeepLinkTarget {
    pub repo_id: String,
    pub tab: NavigationTab,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
}

/// Native desktop notification emitted on a genuine state transition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopNotification {
    pub kind: NotificationKind,
    pub repo_id: String,
    pub repo_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub title: String,
    pub body: String,
    pub target: DeepLinkTarget,
}

/// Stateful per-repo / per-run transition detector that suppresses duplicates, re-arms cleanly
/// on state exit or `run_id` change, and avoids historical spam on cold-start baseline hydration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NotificationTracker {
    hydrated: bool,
    repo_states: BTreeMap<String, (RepoAttentionState, Option<String>)>,
}

impl NotificationTracker {
    /// Creates an unhydrated tracker awaiting its initial cold-start baseline snapshot.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the initial cold-start baseline snapshot has been ingested.
    pub fn is_hydrated(&self) -> bool {
        self.hydrated
    }

    /// Number of repositories currently tracked in memory.
    pub fn tracked_repo_count(&self) -> usize {
        self.repo_states.len()
    }

    /// Ingests a full multi-repo snapshot (e.g., from `GET /api/repos`) and returns any
    /// notifications triggered by genuine transitions.
    pub fn ingest_snapshot(&mut self, repos: &[RepoStatusSnapshot]) -> Vec<DesktopNotification> {
        if !self.hydrated {
            self.hydrated = true;
            self.repo_states.clear();
            for repo in repos {
                let state = classify_repo_state(repo);
                let run_id = relevant_run_id(repo, state);
                self.repo_states
                    .insert(repo.repo_id.clone(), (state, run_id));
            }
            return Vec::new();
        }

        let present: BTreeSet<&str> = repos.iter().map(|r| r.repo_id.as_str()).collect();
        self.repo_states
            .retain(|repo_id, _| present.contains(repo_id.as_str()));

        let mut emitted = Vec::new();
        for repo in repos {
            let new_state = classify_repo_state(repo);
            let new_run = relevant_run_id(repo, new_state);
            let prev = self.repo_states.get(&repo.repo_id).cloned();
            let should_emit = match (notification_kind_for_state(new_state), prev) {
                (Some(kind), Some((prev_state, prev_run))) => {
                    let transitioned =
                        prev_state != new_state || (new_run.is_some() && prev_run != new_run);
                    transitioned.then_some(kind)
                }
                (Some(kind), None) => match kind {
                    NotificationKind::NeedsSignoff | NotificationKind::NeedsHuman => Some(kind),
                    NotificationKind::Interrupted
                    | NotificationKind::Paused
                    | NotificationKind::Completed => None,
                },
                (None, _) => None,
            };

            self.repo_states
                .insert(repo.repo_id.clone(), (new_state, new_run.clone()));

            if let Some(kind) = should_emit {
                emitted.push(build_notification(
                    paused_if(kind, repo.stage == "paused"),
                    &repo.repo_id,
                    &repo.repo_name,
                    new_run,
                ));
            }
        }

        emitted
    }

    /// Ingests a live WebSocket `HubEvent::SwarmStatusChanged` update and returns a notification
    /// if it represents a genuine, non-duplicate transition into a notifiable terminal state.
    pub fn ingest_swarm_status_event(
        &mut self,
        repo_id: &str,
        repo_name: &str,
        run_id: &str,
        status: &str,
    ) -> Option<DesktopNotification> {
        let norm_run = normalize_run_id(Some(run_id));
        let new_state = match status {
            "running" => RepoAttentionState::Running,
            "completed" => RepoAttentionState::Completed,
            "interrupted" | "paused" => RepoAttentionState::Interrupted,
            "stopped" => RepoAttentionState::Idle,
            _ => return None,
        };

        let prev = self.repo_states.get(repo_id).cloned();
        self.repo_states
            .insert(repo_id.to_owned(), (new_state, norm_run.clone()));

        let kind = notification_kind_for_state(new_state)?;
        let is_duplicate = prev.as_ref().is_some_and(|(prev_state, prev_run)| {
            *prev_state == new_state && *prev_run == norm_run
        });
        if is_duplicate {
            None
        } else {
            Some(build_notification(
                paused_if(kind, status == "paused"),
                repo_id,
                repo_name,
                norm_run,
            ))
        }
    }
}

/// Formats the canonical loopback base URL (`http://127.0.0.1:<port>`).
pub fn loopback_base_url(port: u16) -> String {
    format!("http://{LOOPBACK_HOST}:{port}")
}

/// Decides whether to attach to an existing local Hub daemon or spawn an embedded Hub server.
pub fn select_startup_mode(probe: &HealthProbeOutcome, preferred_port: u16) -> StartupDecision {
    if preferred_port == 0 {
        return StartupDecision::Embed { preferred_port };
    }
    let HealthProbeOutcome::HttpResponse {
        status_code: 200,
        body,
    } = probe
    else {
        return StartupDecision::Embed { preferred_port };
    };

    let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(body) else {
        return StartupDecision::Embed { preferred_port };
    };

    let status_ok = map.get("status").and_then(serde_json::Value::as_str) == Some("ok");
    let service_ok =
        map.get("service").and_then(serde_json::Value::as_str) == Some(EXPECTED_HUB_SERVICE);

    if status_ok && service_ok {
        StartupDecision::Attach {
            base_url: loopback_base_url(preferred_port),
        }
    } else {
        StartupDecision::Embed { preferred_port }
    }
}

/// Resolves the final embedded loopback endpoint when `preferred_port` may be occupied.
pub fn resolve_embedded_endpoint(
    preferred_port: u16,
    preferred_port_available: bool,
    ephemeral_port: u16,
) -> Option<EmbeddedBindOutcome> {
    if preferred_port_available && preferred_port != 0 {
        Some(EmbeddedBindOutcome {
            preferred_port,
            actual_port: preferred_port,
            used_fallback_port: false,
            base_url: loopback_base_url(preferred_port),
        })
    } else if ephemeral_port != 0 {
        Some(EmbeddedBindOutcome {
            preferred_port,
            actual_port: ephemeral_port,
            used_fallback_port: true,
            base_url: loopback_base_url(ephemeral_port),
        })
    } else {
        None
    }
}

/// Classifies a single repository snapshot into its canonical [`RepoAttentionState`].
pub fn classify_repo_state(snap: &RepoStatusSnapshot) -> RepoAttentionState {
    if snap.pending_pdd_approvals > 0 || snap.stage == "needs_signoff" {
        RepoAttentionState::NeedsSignoff
    } else if snap.pending_human_mentions > 0 || snap.stage == "needs_human" {
        RepoAttentionState::NeedsHuman
    } else if snap.active_run_id.is_some()
        || matches!(
            snap.stage.as_str(),
            "planning" | "spec" | "building" | "reviewing" | "running"
        )
    {
        RepoAttentionState::Running
    } else if matches!(snap.stage.as_str(), "interrupted" | "paused")
        || snap.interrupted_run_id.is_some()
    {
        RepoAttentionState::Interrupted
    } else if snap.stage == "completed"
        || (snap.stage == "ready" && snap.completed_run_id.is_some())
    {
        RepoAttentionState::Completed
    } else {
        RepoAttentionState::Idle
    }
}

/// Computes exact multi-repo counts and formats the tray title and status header line.
pub fn summarize_tray(repos: &[RepoStatusSnapshot], daemon_mode: DaemonMode) -> TraySummary {
    let mut running = 0usize;
    let mut needs_signoff = 0usize;
    let mut needs_human = 0usize;
    let mut interrupted = 0usize;

    for repo in repos {
        match classify_repo_state(repo) {
            RepoAttentionState::Running => running += 1,
            RepoAttentionState::NeedsSignoff => needs_signoff += 1,
            RepoAttentionState::NeedsHuman => needs_human += 1,
            RepoAttentionState::Interrupted => interrupted += 1,
            RepoAttentionState::Completed | RepoAttentionState::Idle => {}
        }
    }

    let needs_you = needs_signoff + needs_human;
    let tray_title = match (running, needs_you) {
        (0, 0) => "Idle".to_owned(),
        (r, 0) => format!("{r} running"),
        (0, n) => format!("{n} needs you"),
        (r, n) => format!("{r} running · {n} needs you"),
    };
    let status_header = format!("Swarm Hub ({}) · {tray_title}", daemon_mode.as_str());

    TraySummary {
        total_repos: repos.len(),
        running,
        needs_signoff,
        needs_human,
        needs_you,
        interrupted,
        daemon_mode,
        tray_title,
        status_header,
    }
}

/// Deterministically maps a notification event to its exact `ui/hub.html` navigation target.
pub fn deep_link_for_notification(
    kind: NotificationKind,
    repo_id: &str,
    run_id: Option<&str>,
) -> DeepLinkTarget {
    let tab = match kind {
        NotificationKind::NeedsSignoff
        | NotificationKind::Interrupted
        | NotificationKind::Paused
        | NotificationKind::Completed => NavigationTab::Overview,
        NotificationKind::NeedsHuman => NavigationTab::Activity,
    };
    DeepLinkTarget {
        repo_id: repo_id.to_owned(),
        tab,
        run_id: normalize_run_id(run_id),
    }
}

/// Encodes a [`DeepLinkTarget`] into a deterministic hash fragment (`#desktop?repo=...&tab=...`).
pub fn format_deep_link_fragment(target: &DeepLinkTarget) -> String {
    let encoded_repo = percent_encode(&target.repo_id);
    let mut out = format!("#desktop?repo={encoded_repo}&tab={}", target.tab.as_str());
    if let Some(run_id) = normalize_run_id(target.run_id.as_deref()) {
        out.push_str("&run=");
        out.push_str(&percent_encode(&run_id));
    }
    out
}

/// Parses and validates a `#desktop?...` deep-link hash fragment (fail-closed on invalid input).
pub fn parse_deep_link_fragment(fragment: &str) -> Option<DeepLinkTarget> {
    let query = fragment.strip_prefix("#desktop?")?;
    if query.is_empty() {
        return None;
    }

    let mut repo_id: Option<String> = None;
    let mut tab: Option<NavigationTab> = None;
    let mut run_id: Option<String> = None;
    let mut seen_run = false;

    for pair in query.split('&') {
        let (key, raw_val) = pair.split_once('=')?;
        let val = percent_decode(raw_val)?;
        match key {
            "repo" => {
                if repo_id.is_some() || val.trim().is_empty() {
                    return None;
                }
                repo_id = Some(val);
            }
            "tab" => {
                if tab.is_some() {
                    return None;
                }
                tab = Some(NavigationTab::parse(&val)?);
            }
            "run" => {
                if seen_run {
                    return None;
                }
                seen_run = true;
                run_id = normalize_run_id(Some(&val));
            }
            _ => return None,
        }
    }

    Some(DeepLinkTarget {
        repo_id: repo_id?,
        tab: tab?,
        run_id,
    })
}

fn normalize_run_id(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn relevant_run_id(snap: &RepoStatusSnapshot, state: RepoAttentionState) -> Option<String> {
    let raw = match state {
        RepoAttentionState::NeedsSignoff
        | RepoAttentionState::NeedsHuman
        | RepoAttentionState::Running => snap.active_run_id.as_deref(),
        RepoAttentionState::Interrupted => snap
            .interrupted_run_id
            .as_deref()
            .or(snap.active_run_id.as_deref()),
        RepoAttentionState::Completed => snap.completed_run_id.as_deref(),
        RepoAttentionState::Idle => None,
    };
    normalize_run_id(raw)
}

const fn notification_kind_for_state(state: RepoAttentionState) -> Option<NotificationKind> {
    match state {
        RepoAttentionState::NeedsSignoff => Some(NotificationKind::NeedsSignoff),
        RepoAttentionState::NeedsHuman => Some(NotificationKind::NeedsHuman),
        RepoAttentionState::Interrupted => Some(NotificationKind::Interrupted),
        RepoAttentionState::Completed => Some(NotificationKind::Completed),
        RepoAttentionState::Idle | RepoAttentionState::Running => None,
    }
}

/// A paused run shares the interrupted attention state but gets its own wording.
const fn paused_if(kind: NotificationKind, paused: bool) -> NotificationKind {
    if paused && matches!(kind, NotificationKind::Interrupted) {
        NotificationKind::Paused
    } else {
        kind
    }
}

fn build_notification(
    kind: NotificationKind,
    repo_id: &str,
    repo_name: &str,
    run_id: Option<String>,
) -> DesktopNotification {
    let (title, body) = match kind {
        NotificationKind::NeedsSignoff => (
            format!("{repo_name} — PDD sign-off required"),
            run_id.as_deref().map_or_else(
                || "Review and approve PDD invariants to unlock the build.".to_owned(),
                |run| format!("Run {run} is waiting for your PDD invariant sign-off."),
            ),
        ),
        NotificationKind::NeedsHuman => (
            format!("{repo_name} — Decision needed"),
            run_id.as_deref().map_or_else(
                || "A curated swarm escalation is awaiting your decision.".to_owned(),
                |run| format!("Run {run} has a curated escalation awaiting your decision."),
            ),
        ),
        NotificationKind::Interrupted => (
            format!("{repo_name} — Swarm interrupted"),
            run_id.as_deref().map_or_else(
                || "Swarm run was interrupted. Click to inspect or resume.".to_owned(),
                |run| format!("Run {run} was interrupted; board and worktrees are preserved."),
            ),
        ),
        NotificationKind::Paused => (
            format!("{repo_name} — Paused"),
            run_id.as_deref().map_or_else(
                || "A tool couldn't start. Fix it in Settings → Tools, then resume.".to_owned(),
                |run| {
                    format!(
                        "Run {run} is paused because a tool couldn't start. Fix it in Settings → Tools, then resume."
                    )
                },
            ),
        ),
        NotificationKind::Completed => (
            format!("{repo_name} — Swarm completed"),
            run_id.as_deref().map_or_else(
                || "Swarm run completed cleanly. Click to inspect results.".to_owned(),
                |run| format!("Run {run} completed cleanly. Click to review overview and diff."),
            ),
        ),
    };

    let target = deep_link_for_notification(kind, repo_id, run_id.as_deref());
    DesktopNotification {
        kind,
        repo_id: repo_id.to_owned(),
        repo_name: repo_name.to_owned(),
        run_id,
        title,
        body,
        target,
    }
}

fn percent_encode(raw: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0F)]));
        }
    }
    out
}

fn percent_decode(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] == b'%' {
            let hi = decode_hex_nibble(*bytes.get(idx + 1)?)?;
            let lo = decode_hex_nibble(*bytes.get(idx + 2)?)?;
            out.push(hi * 16 + lo);
            idx += 3;
        } else {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8(out).ok()
}

const fn decode_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DeepLinkTarget, DesktopLaunchMode, MacOsBundleConfig, NavigationTab,
        classify_desktop_launch, decode_hex_nibble, format_deep_link_fragment,
        parse_deep_link_fragment, percent_decode, percent_encode, render_macos_info_plist,
    };

    #[test]
    fn macos_info_plist_includes_bundle_version_matching_escaped_short_version() {
        let cfg = MacOsBundleConfig::swarm_runner_default("1.2.3-rc&1");
        let plist = render_macos_info_plist(&cfg);
        assert!(
            plist.contains(
                "<key>CFBundleShortVersionString</key>\n  <string>1.2.3-rc&amp;1</string>"
            )
        );
        assert!(plist.contains("<key>CFBundleVersion</key>\n  <string>1.2.3-rc&amp;1</string>"));
        assert!(plist.contains("<key>CFBundlePackageType</key>\n  <string>APPL</string>"));
        assert!(plist.contains("<key>NSHighResolutionCapable</key>\n  <true/>"));
    }

    #[test]
    fn classify_desktop_launch_separates_cli_from_gui() {
        assert_eq!(classify_desktop_launch(&[]), DesktopLaunchMode::Gui);
        assert_eq!(
            classify_desktop_launch(&["-psn_0_42".to_owned()]),
            DesktopLaunchMode::Gui
        );
        assert_eq!(
            classify_desktop_launch(&["ui".to_owned(), "--port".to_owned(), "7742".to_owned()]),
            DesktopLaunchMode::HeadlessCli
        );
        assert_eq!(
            classify_desktop_launch(&["hub-mcp".to_owned()]),
            DesktopLaunchMode::HeadlessCli
        );
        assert_eq!(
            classify_desktop_launch(&["--version".to_owned()]),
            DesktopLaunchMode::HeadlessCli
        );
    }

    #[test]
    fn percent_encode_preserves_unreserved_and_escapes_special_and_utf8() {
        assert_eq!(percent_encode("azAZ09-_.~"), "azAZ09-_.~");
        assert_eq!(percent_encode(" /%&=#"), "%20%2F%25%26%3D%23");
        assert_eq!(percent_encode("café"), "caf%C3%A9");
        assert_eq!(percent_encode("my repo/x"), "my%20repo%2Fx");
    }

    #[test]
    fn percent_decode_handles_upper_lower_hex_mixed_literals_and_fails_closed() {
        assert_eq!(
            percent_decode("plain-text_1.0~"),
            Some("plain-text_1.0~".to_owned())
        );
        assert_eq!(percent_decode("a%20b%2fc%2Fd"), Some("a b/c/d".to_owned()));
        assert_eq!(
            percent_decode("%30%39%61%66%41%46%c3%a9%C3%A9"),
            Some("09afAFéé".to_owned())
        );
        assert_eq!(percent_decode("%25%26%3d%23"), Some("%&=#".to_owned()));

        for invalid in [
            "%", "%A", "%a", "abc%2", "%G1", "%1G", "%g0", "%0g", "%ZZ", "%FF",
        ] {
            assert_eq!(
                percent_decode(invalid),
                None,
                "malformed escape '{invalid}' must fail closed"
            );
        }
    }

    #[test]
    fn decode_hex_nibble_covers_all_ranges_and_rejects_non_hex() {
        for d in 0u8..=9 {
            assert_eq!(decode_hex_nibble(b'0' + d), Some(d));
        }
        for offset in 0u8..6 {
            assert_eq!(decode_hex_nibble(b'a' + offset), Some(10 + offset));
            assert_eq!(decode_hex_nibble(b'A' + offset), Some(10 + offset));
        }
        for bad in [b'/', b':', b'@', b'G', b'`', b'g', b' ', 0x00, 0xFF] {
            assert_eq!(decode_hex_nibble(bad), None);
        }
    }

    #[test]
    fn deep_link_fragment_roundtrips_escaped_and_non_ascii_identifiers() {
        let target = DeepLinkTarget {
            repo_id: "my repo/x%&=#é".to_owned(),
            tab: NavigationTab::Overview,
            run_id: Some("run/1 & 2=é#%".to_owned()),
        };
        let frag = format_deep_link_fragment(&target);
        assert_eq!(
            frag,
            "#desktop?repo=my%20repo%2Fx%25%26%3D%23%C3%A9&tab=overview&run=run%2F1%20%26%202%3D%C3%A9%23%25"
        );
        assert_eq!(parse_deep_link_fragment(&frag), Some(target));

        // Lowercase and uppercase hex both decode cleanly in fragment query parameters.
        let mixed = parse_deep_link_fragment("#desktop?repo=my%20repo%2fx&tab=diff&run=r%2F9%2fa");
        assert_eq!(
            mixed,
            Some(DeepLinkTarget {
                repo_id: "my repo/x".to_owned(),
                tab: NavigationTab::Diff,
                run_id: Some("r/9/a".to_owned()),
            })
        );

        // Malformed percent-escapes fail closed.
        assert_eq!(
            parse_deep_link_fragment("#desktop?repo=bad%G1&tab=overview"),
            None
        );
        assert_eq!(
            parse_deep_link_fragment("#desktop?repo=bad%A&tab=overview"),
            None
        );
        assert_eq!(
            parse_deep_link_fragment("#desktop?repo=alpha&tab=overview&run=bad%2"),
            None
        );
    }

    #[test]
    fn paused_stage_and_status_map_to_interrupted_attention_state() {
        use super::{
            DesktopNotification, NotificationKind, NotificationTracker, RepoAttentionState,
            RepoStatusSnapshot, classify_repo_state,
        };

        let snap = RepoStatusSnapshot {
            repo_id: "repo-1".to_owned(),
            repo_name: "Repo One".to_owned(),
            stage: "paused".to_owned(),
            active_run_id: None,
            interrupted_run_id: Some("run-paused-1".to_owned()),
            completed_run_id: None,
            pending_pdd_approvals: 0,
            pending_human_mentions: 0,
        };
        assert_eq!(classify_repo_state(&snap), RepoAttentionState::Interrupted);

        let mut tracker = NotificationTracker::new();
        let notif =
            tracker.ingest_swarm_status_event("repo-1", "Repo One", "run-paused-1", "paused");
        assert!(matches!(
            notif,
            Some(DesktopNotification {
                kind: NotificationKind::Paused,
                ref title,
                ..
            }) if title == "Repo One — Paused"
        ));
    }
}
