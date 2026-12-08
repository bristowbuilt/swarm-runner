use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::core::mentions::{ParsedPostSignals, parse_post_signals};
use crate::core::types::{
    ChannelName, MemberName, MemberState, RoleId, Seq, WakeMode, WorkspaceMode,
};

/// Immutable sequenced message on the shared board.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardPost {
    pub seq: Seq,
    pub timestamp_utc: String,
    pub channel: ChannelName,
    pub sender: MemberName,
    pub text: String,
    pub signals: ParsedPostSignals,
}

impl BoardPost {
    pub fn new(
        seq: Seq,
        timestamp_utc: String,
        channel: ChannelName,
        sender: MemberName,
        text: String,
    ) -> Self {
        let signals = parse_post_signals(&text);
        Self {
            seq,
            timestamp_utc,
            channel,
            sender,
            text,
            signals,
        }
    }
}

/// Snapshot of a swarm member's roster & cursor telemetry (`members.json` equivalent).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberRecord {
    pub name: MemberName,
    pub role: RoleId,
    pub parent: Option<MemberName>,
    pub model: String,
    pub workspace_mode: WorkspaceMode,
    pub workspace_path: String,
    pub channels: Vec<ChannelName>,
    pub state: MemberState,
    pub wake_mode: WakeMode,
    pub wait_since: Seq,
    pub last_read_seq: Seq,
    pub last_post_seq: Seq,
    pub last_error: Option<String>,
    #[serde(default)]
    pub owned_paths: Vec<String>,
}

impl MemberRecord {
    /// Whether this member sees traffic from `channel` (`main` is visible to everyone;
    /// coordinator sees every channel).
    pub fn sees_channel(&self, channel: &ChannelName) -> bool {
        self.name.is_coordinator()
            || channel.is_main()
            || self.channels.iter().any(|c| c == channel)
    }

    /// Whether a board post explicitly addresses this member (crosses channels).
    ///
    /// Purely informational posts (`Ack`, `FYI`, `[fyi]`, `[no-wake]`, `Status:`, `Heads-up:`)
    /// never wake members. When a post starts with explicit line-leading `@mentions` / `@#channels`,
    /// only those explicitly addressed recipients match so mid-sentence references do not cause
    /// stray wakeups.
    pub fn is_addressed_by(&self, post: &BoardPost) -> bool {
        if post.sender == self.name || post.signals.informational {
            return false;
        }
        if post.signals.has_explicit_addressing() {
            if post.signals.addressed_all {
                return true;
            }
            if post
                .signals
                .addressed_members
                .iter()
                .any(|m| self.name.matches_mention(m))
            {
                return true;
            }
            if post
                .signals
                .addressed_channels
                .iter()
                .any(|ch| self.name.is_coordinator() || self.channels.contains(ch))
            {
                return true;
            }
            return false;
        }
        if post.signals.mentions_all {
            return true;
        }
        if post
            .signals
            .member_mentions
            .iter()
            .any(|m| self.name.matches_mention(m))
        {
            return true;
        }
        if post
            .signals
            .channel_mentions
            .iter()
            .any(|ch| self.name.is_coordinator() || self.channels.contains(ch))
        {
            return true;
        }
        false
    }
}

/// Core Antigravity wakeup physics: decides whether `post` should wake `member` given `since`
/// and `mentions_only`.
pub fn should_wake_member(
    member: &MemberRecord,
    post: &BoardPost,
    since: Seq,
    mentions_only: bool,
) -> bool {
    if member.state == MemberState::Killed {
        return false;
    }
    if post.seq <= since {
        return false;
    }
    if post.sender == member.name {
        return false;
    }
    if member.is_addressed_by(post) {
        return true;
    }
    if !mentions_only && member.sees_channel(&post.channel) {
        return true;
    }
    false
}

/// Stall diagnosis produced by the zero-token deterministic watchdog (faithful to `swarm_monitor`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StallDiagnosis {
    /// At least one member is actively working and no parked worker has an unanswered mention.
    HealthyActive,
    /// Coordinator already posted an unaddressed `[done]` summary — swarm finished.
    Completed,
    /// No non-coordinator workers exist yet.
    NoWorkers,
    /// A worker was `@mentioned` at `mention_seq` after its `last_post_seq` and is now parked/stopped.
    UnansweredMention {
        target: MemberName,
        mention_seq: Seq,
        channel: ChannelName,
        had_error: bool,
    },
    /// Coordinator has unread posts past its `last_read_seq` while everyone is idle.
    CoordinatorUnread { unread_seqs: Vec<Seq> },
    /// Run paused after consecutive process spawn failures; never misreported as `GlobalIdle`.
    SpawnBlocked {
        member: MemberName,
        program_path: String,
        error: String,
        failures: u32,
    },
    /// Everyone is waiting/stopped with no `[done]` and no obvious single unanswered mention.
    GlobalIdle { head_seq: Seq },
}

/// Pure deterministic stall detector: inspects live roster + board history with 0 LLM tokens.
pub fn diagnose_stall(members: &[MemberRecord], posts: &[BoardPost]) -> StallDiagnosis {
    diagnose_stall_with_active(members, posts, &BTreeSet::new())
}

/// One parked worker whose latest addressing post is still unanswered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StuckMention {
    pub target: MemberName,
    pub mention_seq: Seq,
    pub channel: ChannelName,
    pub had_error: bool,
}

impl From<StuckMention> for StallDiagnosis {
    fn from(m: StuckMention) -> Self {
        Self::UnansweredMention {
            target: m.target,
            mention_seq: m.mention_seq,
            channel: m.channel,
            had_error: m.had_error,
        }
    }
}

/// Full watchdog view of the swarm: every parked worker with an unanswered mention, judged
/// independently, plus the whole-swarm diagnosis, which those mentions never shadow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StallReport {
    /// One entry per parked (not working, no recent heartbeat) worker, in roster order.
    pub stuck: Vec<StuckMention>,
    /// `HealthyActive`, `Completed`, `NoWorkers`, `CoordinatorUnread` or `GlobalIdle`; never
    /// `UnansweredMention`.
    pub swarm: StallDiagnosis,
}

/// Pure deterministic stall detector aware of members currently executing turns or emitting
/// live activity heartbeats (`ActivityEvent` / active turn progress).
///
/// Returns a single diagnosis: the most recent unanswered mention wins over whole-swarm idle
/// states. The watchdog uses [`stall_report`] instead so every stuck worker is handled.
pub fn diagnose_stall_with_active(
    members: &[MemberRecord],
    posts: &[BoardPost],
    recently_active: &BTreeSet<MemberName>,
) -> StallDiagnosis {
    diagnose_report(stall_report(members, posts, recently_active))
}

/// The single diagnosis for a [`StallReport`]: its most recent stuck mention, else the swarm state.
pub fn diagnose_report(report: StallReport) -> StallDiagnosis {
    match report.swarm {
        StallDiagnosis::HealthyActive
        | StallDiagnosis::CoordinatorUnread { .. }
        | StallDiagnosis::GlobalIdle { .. } => report
            .stuck
            .into_iter()
            .reduce(|best, m| {
                if m.mention_seq > best.mention_seq {
                    m
                } else {
                    best
                }
            })
            .map_or(report.swarm, StallDiagnosis::from),
        other => other,
    }
}

/// See [`StallReport`]. A member that is `Working` or in `recently_active` is never reported stuck.
pub fn stall_report(
    members: &[MemberRecord],
    posts: &[BoardPost],
    recently_active: &BTreeSet<MemberName>,
) -> StallReport {
    let live: Vec<&MemberRecord> = members
        .iter()
        .filter(|m| m.state != MemberState::Killed)
        .collect();
    let is_active =
        |m: &MemberRecord| m.state == MemberState::Working || recently_active.contains(&m.name);
    let swarm = if live.iter().any(|m| is_active(m)) {
        StallDiagnosis::HealthyActive
    } else {
        diagnose_all_parked(members, &live, posts)
    };
    // A finished or spawn-blocked run has nobody left to nudge.
    let stuck = if matches!(
        swarm,
        StallDiagnosis::Completed | StallDiagnosis::SpawnBlocked { .. }
    ) {
        Vec::new()
    } else {
        live.iter()
            .filter(|m| !m.name.is_coordinator() && !is_active(m))
            .filter_map(|w| unanswered_mention(w, posts))
            .collect()
    };
    StallReport { stuck, swarm }
}

/// Whole-swarm diagnosis once nobody is working; ignores per-worker unanswered mentions.
fn diagnose_all_parked(
    members: &[MemberRecord],
    live: &[&MemberRecord],
    posts: &[BoardPost],
) -> StallDiagnosis {
    let head_seq = posts.last().map_or(Seq::ZERO, |p| p.seq);
    // Check if coordinator already posted unaddressed `[done]` as the terminal signal.
    if let Some(last_coord_done) = posts.iter().rev().find(|p| {
        p.sender.is_coordinator()
            && p.signals.is_done()
            && p.signals.member_mentions.is_empty()
            && !p.signals.mentions_all
    }) && last_coord_done.seq == head_seq
    {
        return StallDiagnosis::Completed;
    }

    // A run paused on repeated spawn failures must never downgrade to `NoWorkers` or `GlobalIdle`.
    if let Some(last_non_stall) = posts.iter().rev().find(|p| !p.signals.is_stall())
        && let Some(snap) = parse_spawn_blocked_post(&last_non_stall.text)
    {
        return StallDiagnosis::SpawnBlocked {
            member: snap.member,
            program_path: snap.program_path,
            error: snap.error,
            failures: snap.failures,
        };
    }

    if !live.iter().any(|m| !m.name.is_coordinator()) {
        if members.iter().any(|m| !m.name.is_coordinator()) {
            return StallDiagnosis::GlobalIdle { head_seq };
        }
        return StallDiagnosis::NoWorkers;
    }

    // Coordinator has unread posts past `last_read_seq`.
    if let Some(coord) = live.iter().find(|m| m.name.is_coordinator()) {
        let unread: Vec<Seq> = posts
            .iter()
            .filter(|p| {
                p.seq > coord.last_read_seq && !p.sender.is_coordinator() && !p.signals.is_stall()
            })
            .map(|p| p.seq)
            .collect();
        if !unread.is_empty() {
            return StallDiagnosis::CoordinatorUnread {
                unread_seqs: unread,
            };
        }
    }

    StallDiagnosis::GlobalIdle { head_seq }
}

/// Latest post addressing `worker` after its `last_post_seq` (catches silent parks and crashed
/// turns). Skips `[stall]`, `[done]`, and pure acknowledgement/FYI posts so parked workers are
/// not harassed after completion or approval messages.
fn unanswered_mention(worker: &MemberRecord, posts: &[BoardPost]) -> Option<StuckMention> {
    posts
        .iter()
        .rev()
        .take_while(|post| post.seq > worker.last_post_seq)
        .find(|post| {
            !(post.signals.is_stall()
                || post.signals.is_done()
                || post.signals.informational
                || is_informational_ack(&post.text))
                && worker.is_addressed_by(post)
        })
        .map(|post| StuckMention {
            target: worker.name.clone(),
            mention_seq: post.seq,
            channel: post.channel.clone(),
            had_error: worker.last_error.is_some(),
        })
}

fn is_informational_ack(text: &str) -> bool {
    let stripped = text
        .split_whitespace()
        .skip_while(|tok| tok.starts_with('@'))
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    stripped.starts_with("ack ")
        || stripped == "ack"
        || stripped.starts_with("ack.")
        || stripped.starts_with("fyi ")
        || stripped.starts_with("fyi:")
}

/// Default consecutive process spawn failures before pausing the run and raising one `Needs You`.
pub const DEFAULT_SPAWN_FAILURE_PAUSE_THRESHOLD: u32 = 3;

/// Decision produced after observing consecutive process spawn failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SpawnFailureAction {
    /// Below the threshold; another launch attempt is permitted.
    Retryable,
    /// Reached or exceeded the threshold; pause the run and escalate once.
    PauseAndEscalate,
}

/// Pure threshold classifier for consecutive spawn failures (`threshold` clamps to `>= 1`).
pub fn classify_spawn_failure_threshold(consecutive: u32, threshold: u32) -> SpawnFailureAction {
    if consecutive < threshold.max(1) {
        SpawnFailureAction::Retryable
    } else {
        SpawnFailureAction::PauseAndEscalate
    }
}

/// Snapshot of the fatal process spawn failure that paused a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnFailureSnapshot {
    pub member: MemberName,
    pub program_path: String,
    pub error: String,
    pub failures: u32,
}

/// Pure run-level tracker for consecutive process spawn failures (both run-wide and per-member).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnFailureTracker {
    pub threshold: u32,
    pub consecutive_spawn_failures: u32,
    #[serde(default)]
    pub per_member_failures: BTreeMap<MemberName, u32>,
    pub last_failure: Option<SpawnFailureSnapshot>,
    pub escalation_raised: bool,
}

impl SpawnFailureTracker {
    pub fn new(threshold: u32) -> Self {
        Self {
            threshold: threshold.max(1),
            consecutive_spawn_failures: 0,
            per_member_failures: BTreeMap::new(),
            last_failure: None,
            escalation_raised: false,
        }
    }

    pub fn with_default_threshold() -> Self {
        Self::new(DEFAULT_SPAWN_FAILURE_PAUSE_THRESHOLD)
    }

    pub fn record_success(&mut self, member: &MemberName) {
        self.consecutive_spawn_failures = 0;
        self.per_member_failures.remove(member);
        if !self.is_blocked() {
            self.escalation_raised = false;
            self.last_failure = None;
        }
    }

    pub fn record_spawn_failure(
        &mut self,
        member: MemberName,
        program_path: impl Into<String>,
        error: impl Into<String>,
    ) -> SpawnFailureAction {
        let eff_threshold = self.threshold.max(1);
        self.consecutive_spawn_failures = self.consecutive_spawn_failures.saturating_add(1);
        let per_member = self.per_member_failures.entry(member.clone()).or_insert(0);
        *per_member = per_member.saturating_add(1);
        let failures = (*per_member).max(self.consecutive_spawn_failures);
        self.last_failure = Some(SpawnFailureSnapshot {
            member,
            program_path: program_path.into(),
            error: error.into(),
            failures,
        });
        classify_spawn_failure_threshold(failures, eff_threshold)
    }

    pub fn consecutive_failures_for(&self, member: &MemberName) -> u32 {
        self.per_member_failures.get(member).copied().unwrap_or(0)
    }

    pub fn is_blocked(&self) -> bool {
        let eff = self.threshold.max(1);
        self.consecutive_spawn_failures >= eff
            || self.per_member_failures.values().any(|&c| c >= eff)
    }

    pub fn blocked_snapshot(&self) -> Option<&SpawnFailureSnapshot> {
        self.is_blocked()
            .then_some(self.last_failure.as_ref())
            .flatten()
    }

    pub fn claim_escalation_once(&mut self) -> Option<SpawnFailureSnapshot> {
        if self.escalation_raised || !self.is_blocked() {
            return None;
        }
        let snapshot = self.last_failure.clone()?;
        self.escalation_raised = true;
        Some(snapshot)
    }
}

const SPAWN_BLOCKED_MARKER: &str = "[spawn-blocked]";

/// Formats a canonical spawn-blocked summary naming member, failure count, program path, and error.
pub fn format_spawn_blocked_summary(snapshot: &SpawnFailureSnapshot) -> String {
    format!(
        "{SPAWN_BLOCKED_MARKER} Paused after {} consecutive spawn failures for {} (program: {}) — error: {}",
        snapshot.failures, snapshot.member, snapshot.program_path, snapshot.error
    )
}

/// Parses a canonical spawn-blocked summary or escalation post back into a [`SpawnFailureSnapshot`].
pub fn parse_spawn_blocked_post(text: &str) -> Option<SpawnFailureSnapshot> {
    let idx = text.find(SPAWN_BLOCKED_MARKER)?;
    let rest = text[idx + SPAWN_BLOCKED_MARKER.len()..].trim();
    let rest = rest.strip_prefix("Paused after ")?;
    let (failures_raw, rest) = rest.split_once(" consecutive spawn failures for ")?;
    let failures = failures_raw.trim().parse::<u32>().ok()?;
    let (member_raw, rest) = rest.split_once(" (program: ")?;
    let member = MemberName::parse_any(member_raw.trim()).ok()?;
    let (program_path, error) = rest.split_once(") — error: ")?;
    Some(SpawnFailureSnapshot {
        member,
        program_path: program_path.to_owned(),
        error: error.to_owned(),
        failures,
    })
}

/// Pure deterministic stall detector aware of an in-memory [`SpawnFailureTracker`].
pub fn diagnose_stall_with_spawn_state(
    members: &[MemberRecord],
    posts: &[BoardPost],
    recently_active: &BTreeSet<MemberName>,
    spawn_tracker: Option<&SpawnFailureTracker>,
) -> StallDiagnosis {
    if let Some(snap) = spawn_tracker.and_then(SpawnFailureTracker::blocked_snapshot) {
        return StallDiagnosis::SpawnBlocked {
            member: snap.member.clone(),
            program_path: snap.program_path.clone(),
            error: snap.error.clone(),
            failures: snap.failures,
        };
    }
    diagnose_stall_with_active(members, posts, recently_active)
}
