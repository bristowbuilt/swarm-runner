use std::collections::BTreeSet;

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
    // A finished run has nobody left to nudge.
    let stuck = if swarm == StallDiagnosis::Completed {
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
