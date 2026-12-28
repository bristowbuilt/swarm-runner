//! Pure desktop-shell logic (no I/O beyond canonicalizing Hub homes): attach to a running Hub or embed one, tell GUI launches
//! from CLI launches, summarize repos for the tray, and turn Hub state changes into native
//! notifications without repeats or cold-start spam.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use swarm_core::gates::DecisionStatus;
use swarm_core::ports::DomainEvent;
use swarm_core::scheduler::RunState;
use swarm_store::{HubDecisionEntry, HubRepoEntry, HubRunEntry};

use crate::client::same_hub_home;
use crate::dto::{HUB_SERVICE, HealthResponse};

pub const DEFAULT_HUB_PORT: u16 = 7742;
pub const EXPECTED_HUB_SERVICE: &str = HUB_SERVICE;
pub const LOOPBACK_HOST: &str = "127.0.0.1";
/// Global JS function the web UI exposes for click-to-focus navigation.
pub const DEEP_LINK_JS_HOOK: &str = "__swarmDesktopNavigate";

/// `swarm-runner` subcommands (and flags) the desktop binary runs headless.
const HEADLESS_COMMANDS: &[&str] = &[
    "run",
    "status",
    "pause",
    "resume",
    "cancel",
    "apply",
    "steer",
    "ticket",
    "decisions",
    "gc",
    "doctor",
    "hub",
    "hub-mcp",
    "mcp-bridge",
    "pr-land",
    "pr-babysit",
    "service",
    "check",
    "eval",
    "help",
    "--help",
    "-h",
    "--version",
    "-V",
];

/// Result of `GET http://127.0.0.1:<port>/health` at startup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HealthProbeOutcome {
    HttpResponse { status_code: u16, body: String },
    Unreachable { reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopLaunchMode {
    Gui,
    HeadlessCli,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonMode {
    Attached,
    Embedded,
}

impl DaemonMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Attached => "attached",
            Self::Embedded => "embedded",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum StartupDecision {
    /// A healthy Hub already answers at `base_url`.
    Attach { base_url: String },
    /// Start an in-process Hub, preferring `preferred_port`.
    Embed { preferred_port: u16 },
}

impl StartupDecision {
    pub const fn daemon_mode(&self) -> DaemonMode {
        match self {
            Self::Attach { .. } => DaemonMode::Attached,
            Self::Embed { .. } => DaemonMode::Embedded,
        }
    }
}

/// Where an embedded Hub ended up listening.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbeddedBindOutcome {
    pub preferred_port: u16,
    pub actual_port: u16,
    pub used_fallback_port: bool,
    pub base_url: String,
}

/// What a repo needs, most urgent first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttentionState {
    NeedsDecision,
    Running,
    Paused,
    Completed,
    Idle,
}

/// One repo as the tray sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoRunSummary {
    pub repo_id: String,
    pub repo_name: String,
    /// Latest run that is working (neither paused nor finished).
    pub active_run_id: Option<String>,
    pub paused_run_id: Option<String>,
    /// Latest completed run not applied yet.
    pub completed_run_id: Option<String>,
    pub pending_decisions: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraySummary {
    pub total_repos: usize,
    pub running: usize,
    pub needs_decision: usize,
    pub paused: usize,
    /// `needs_decision + paused`: repos waiting on the owner.
    pub needs_you: usize,
    pub daemon_mode: DaemonMode,
    pub tray_title: String,
    pub status_header: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationKind {
    NeedsDecision,
    Paused,
    Completed,
}

impl NotificationKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NeedsDecision => "needs_decision",
            Self::Paused => "paused",
            Self::Completed => "completed",
        }
    }
}

/// Where a click on a notification takes the UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeepLinkTarget {
    pub repo_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
}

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

/// `http://127.0.0.1:<port>`.
pub fn loopback_base_url(port: u16) -> String {
    format!("http://{LOOPBACK_HOST}:{port}")
}

/// Attach when a healthy swarm-runner Hub of `expected_hub_home` answered on
/// `preferred_port`, else embed one (another `--hub-home` owning the port means embed).
pub fn select_startup_mode(
    probe: &HealthProbeOutcome,
    preferred_port: u16,
    expected_hub_home: &Path,
) -> StartupDecision {
    let healthy = match probe {
        HealthProbeOutcome::HttpResponse {
            status_code: 200,
            body,
        } => serde_json::from_str::<HealthResponse>(body).is_ok_and(|h| {
            h.ok && h.service == EXPECTED_HUB_SERVICE
                && same_hub_home(&h.hub_home, expected_hub_home)
        }),
        _ => false,
    };
    if healthy && preferred_port != 0 {
        StartupDecision::Attach {
            base_url: loopback_base_url(preferred_port),
        }
    } else {
        StartupDecision::Embed { preferred_port }
    }
}

/// The preferred port when free, else the ephemeral one; `None` when neither is usable.
pub fn resolve_embedded_endpoint(
    preferred_port: u16,
    preferred_port_available: bool,
    ephemeral_port: u16,
) -> Option<EmbeddedBindOutcome> {
    let (actual_port, used_fallback_port) = if preferred_port_available && preferred_port != 0 {
        (preferred_port, false)
    } else if ephemeral_port != 0 {
        (ephemeral_port, true)
    } else {
        return None;
    };
    Some(EmbeddedBindOutcome {
        preferred_port,
        actual_port,
        used_fallback_port,
        base_url: loopback_base_url(actual_port),
    })
}

/// GUI unless the first argument after the global flags is a `swarm-runner` subcommand.
pub fn classify_desktop_launch(args: &[String]) -> DesktopLaunchMode {
    let mut rest = args.iter().map(String::as_str);
    while let Some(arg) = rest.next() {
        match arg {
            "--json" => {}
            "--hub-home" | "--hub-url" => {
                rest.next();
            }
            flag if flag.starts_with("--hub-home=") || flag.starts_with("--hub-url=") => {}
            command if HEADLESS_COMMANDS.contains(&command) => {
                return DesktopLaunchMode::HeadlessCli;
            }
            _ => return DesktopLaunchMode::Gui,
        }
    }
    DesktopLaunchMode::Gui
}

/// Per-repo tray rows from the Hub's repos, runs (oldest first) and decision cards.
pub fn summarize_repos(
    repos: &[HubRepoEntry],
    runs: &[HubRunEntry],
    decisions: &[HubDecisionEntry],
) -> Vec<RepoRunSummary> {
    repos
        .iter()
        .map(|repo| {
            let own: Vec<&HubRunEntry> = runs.iter().filter(|r| r.repo_id == repo.id).collect();
            let latest = |pred: &dyn Fn(&HubRunEntry) -> bool| {
                own.iter().rev().find(|r| pred(r)).map(|r| r.id.to_string())
            };
            RepoRunSummary {
                repo_id: repo.id.to_string(),
                repo_name: repo.name.clone(),
                active_run_id: latest(&|r| !r.state.is_terminal() && r.state != RunState::Paused),
                paused_run_id: latest(&|r| r.state == RunState::Paused),
                completed_run_id: latest(&|r| {
                    r.state == RunState::Completed && r.applied_at_utc.is_none()
                }),
                pending_decisions: decisions
                    .iter()
                    .filter(|d| d.card.status == DecisionStatus::Pending)
                    .filter(|d| own.iter().any(|r| r.id == d.card.run_id))
                    .count(),
            }
        })
        .collect()
}

pub fn classify_repo(repo: &RepoRunSummary) -> AttentionState {
    if repo.pending_decisions > 0 {
        AttentionState::NeedsDecision
    } else if repo.active_run_id.is_some() {
        AttentionState::Running
    } else if repo.paused_run_id.is_some() {
        AttentionState::Paused
    } else if repo.completed_run_id.is_some() {
        AttentionState::Completed
    } else {
        AttentionState::Idle
    }
}

/// Counts and the menu-bar title (`2 running · 1 needs you`).
pub fn summarize_tray(repos: &[RepoRunSummary], daemon_mode: DaemonMode) -> TraySummary {
    let count = |state| repos.iter().filter(|r| classify_repo(r) == state).count();
    let running = count(AttentionState::Running);
    let needs_decision = count(AttentionState::NeedsDecision);
    let paused = count(AttentionState::Paused);
    let needs_you = needs_decision + paused;
    let tray_title = match (running, needs_you) {
        (0, 0) => "Idle".to_owned(),
        (r, 0) => format!("{r} running"),
        (0, n) => format!("{n} needs you"),
        (r, n) => format!("{r} running · {n} needs you"),
    };
    TraySummary {
        total_repos: repos.len(),
        running,
        needs_decision,
        paused,
        needs_you,
        daemon_mode,
        status_header: format!("Swarm Hub ({}) · {tray_title}", daemon_mode.as_str()),
        tray_title,
    }
}

/// `#desktop?repo=<id>[&run=<id>]`, percent-encoded.
pub fn format_deep_link_fragment(target: &DeepLinkTarget) -> String {
    let mut out = format!("#desktop?repo={}", percent_encode(&target.repo_id));
    if let Some(run) = target.run_id.as_deref().filter(|r| !r.trim().is_empty()) {
        out.push_str("&run=");
        out.push_str(&percent_encode(run));
    }
    out
}

fn percent_encode(raw: &str) -> String {
    raw.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

const fn kind_for(state: AttentionState) -> Option<NotificationKind> {
    match state {
        AttentionState::NeedsDecision => Some(NotificationKind::NeedsDecision),
        AttentionState::Paused => Some(NotificationKind::Paused),
        AttentionState::Completed => Some(NotificationKind::Completed),
        AttentionState::Running | AttentionState::Idle => None,
    }
}

fn relevant_run(repo: &RepoRunSummary, state: AttentionState) -> Option<String> {
    match state {
        AttentionState::NeedsDecision => repo.active_run_id.clone().or(repo.paused_run_id.clone()),
        AttentionState::Running => repo.active_run_id.clone(),
        AttentionState::Paused => repo.paused_run_id.clone(),
        AttentionState::Completed => repo.completed_run_id.clone(),
        AttentionState::Idle => None,
    }
}

/// `question`: what a decision card asks (its title), when known.
fn notification(
    kind: NotificationKind,
    repo_id: &str,
    repo_name: &str,
    run_id: Option<String>,
    question: Option<&str>,
) -> DesktopNotification {
    let (title, body) = match kind {
        NotificationKind::NeedsDecision => (
            format!("{repo_name} needs a decision"),
            question.unwrap_or("A run is waiting for your decision."),
        ),
        NotificationKind::Paused => (format!("{repo_name} is paused"), "Resume it when ready."),
        NotificationKind::Completed => (
            format!("{repo_name}: run completed"),
            "Open it to see the result and whether it can be applied.",
        ),
    };
    DesktopNotification {
        kind,
        repo_id: repo_id.to_owned(),
        repo_name: repo_name.to_owned(),
        target: DeepLinkTarget {
            repo_id: repo_id.to_owned(),
            run_id: run_id.clone(),
        },
        run_id,
        title,
        body: body.to_owned(),
    }
}

/// Emits a notification only on a real transition: the first snapshot is a silent baseline,
/// and a state is announced once per run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NotificationTracker {
    hydrated: bool,
    repos: BTreeMap<String, (AttentionState, Option<String>)>,
    /// `run_id -> (repo_id, repo_name)`, learned from snapshots.
    runs: BTreeMap<String, (String, String)>,
}

impl NotificationTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub const fn is_hydrated(&self) -> bool {
        self.hydrated
    }

    /// Ingests a full poll of every repo.
    pub fn ingest_snapshot(&mut self, repos: &[RepoRunSummary]) -> Vec<DesktopNotification> {
        let first = !self.hydrated;
        self.hydrated = true;
        self.repos
            .retain(|id, _| repos.iter().any(|r| &r.repo_id == id));
        let mut out = Vec::new();
        for repo in repos {
            for run in [
                &repo.active_run_id,
                &repo.paused_run_id,
                &repo.completed_run_id,
            ]
            .into_iter()
            .flatten()
            {
                let owner = (repo.repo_id.clone(), repo.repo_name.clone());
                self.runs.insert(run.clone(), owner);
            }
            let state = classify_repo(repo);
            let now = (state, relevant_run(repo, state));
            let prev = self.repos.insert(repo.repo_id.clone(), now.clone());
            let Some(kind) = kind_for(state).filter(|_| !first) else {
                continue;
            };
            let changed = match prev {
                Some(prev) => prev != now,
                None => kind == NotificationKind::NeedsDecision,
            };
            if changed {
                out.push(notification(
                    kind,
                    &repo.repo_id,
                    &repo.repo_name,
                    now.1,
                    None,
                ));
            }
        }
        out
    }

    /// Ingests one live domain event (runs not yet seen in a snapshot are ignored).
    pub fn ingest_event(&mut self, event: &DomainEvent) -> Option<DesktopNotification> {
        let mut question = None;
        let (run_id, state) = match event {
            DomainEvent::DecisionOpened { run_id, title, .. } => {
                question = Some(title.trim()).filter(|t| !t.is_empty());
                (run_id, AttentionState::NeedsDecision)
            }
            DomainEvent::RunStateChanged {
                run_id,
                state: RunState::Paused,
            } => (run_id, AttentionState::Paused),
            DomainEvent::RunCompleted { run_id, .. } => (run_id, AttentionState::Completed),
            _ => return None,
        };
        let run = run_id.to_string();
        let (repo_id, repo_name) = self.runs.get(&run)?.clone();
        let now = (state, Some(run.clone()));
        if self.repos.insert(repo_id.clone(), now.clone()) == Some(now) {
            return None;
        }
        Some(notification(
            kind_for(state)?,
            &repo_id,
            &repo_name,
            Some(run),
            question,
        ))
    }
}
