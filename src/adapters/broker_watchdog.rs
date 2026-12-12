use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::adapters::broker::{BrokerError, SwarmBroker};
use crate::adapters::store::BoardStore;
use crate::core::board::BoardPost;
use crate::core::board::{StallDiagnosis, StallReport, StuckMention, stall_report};
use crate::core::escalation::EscalationCategory;
use crate::core::types::{MemberName, MemberState, Seq};

pub(super) const DEFAULT_ACTIVITY_HEARTBEAT_WINDOW: Duration = Duration::from_secs(180);
/// How often an in-flight MCP tool call refreshes its member's heartbeat; well under both the
/// turn idle timeout and the watchdog's activity window.
const TOOL_CALL_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
/// How far past the check time limit a tool-call heartbeat may run before it stops by itself, so
/// a handler that never returns cannot keep its member looking busy forever.
const TOOL_CALL_HEARTBEAT_GRACE: Duration = Duration::from_secs(5 * 60);

/// Keeps a member's heartbeat fresh while an MCP tool call runs; stops when dropped.
#[derive(Debug)]
#[must_use = "the heartbeat stops when the guard is dropped"]
pub struct ToolCallHeartbeat {
    _stop: std::sync::mpsc::Sender<()>,
}

/// Tracks live worker turn execution and `ActivityEvent` heartbeats so the stall watchdog
/// respects active tool calls and token streaming rather than only board-post silence.
#[derive(Debug, Default)]
pub(super) struct WatchdogActivityState {
    last_activity: BTreeMap<String, Instant>,
    active_turns: BTreeMap<String, usize>,
    /// Latest turn start or heartbeat per member; unlike `last_activity`, kept after the turn
    /// ends so the watchdog can tell whether a worker did anything between two ticks.
    latest_activity: BTreeMap<String, Instant>,
}

impl WatchdogActivityState {
    pub(super) fn record_heartbeat(&mut self, member: &MemberName) {
        let now = Instant::now();
        self.last_activity.insert(member.as_str().to_owned(), now);
        self.latest_activity.insert(member.as_str().to_owned(), now);
    }

    pub(super) fn begin_turn(&mut self, member: &MemberName) {
        let now = Instant::now();
        let entry = self
            .active_turns
            .entry(member.as_str().to_owned())
            .or_insert(0);
        *entry = entry.saturating_add(1);
        self.last_activity.insert(member.as_str().to_owned(), now);
        self.latest_activity.insert(member.as_str().to_owned(), now);
    }

    pub(super) fn end_turn(&mut self, member: &MemberName) {
        let key = member.as_str();
        let finished = match self.active_turns.get_mut(key) {
            Some(count) if *count > 1 => {
                *count -= 1;
                false
            }
            _ => {
                self.active_turns.remove(key);
                true
            }
        };
        if finished {
            self.last_activity.remove(key);
        }
    }

    pub(super) fn recently_active_members(&self, window: Duration) -> BTreeSet<MemberName> {
        let now = Instant::now();
        let mut active = BTreeSet::new();

        for (name, &count) in &self.active_turns {
            if count > 0
                && let Ok(member) = MemberName::parse_any(name)
            {
                active.insert(member);
            }
        }

        if !window.is_zero() {
            for (name, &ts) in &self.last_activity {
                if now.saturating_duration_since(ts) <= window
                    && let Ok(member) = MemberName::parse_any(name)
                {
                    active.insert(member);
                }
            }
        }

        active
    }

    pub(super) fn last_member_activity(&self, member: &MemberName) -> Option<Instant> {
        self.last_activity.get(member.as_str()).copied()
    }

    fn latest_activity(&self, member: &MemberName) -> Option<Instant> {
        self.latest_activity.get(member.as_str()).copied()
    }
}

type AwaitingUserCheckFn = Arc<dyn Fn() -> bool + Send + Sync>;

/// Optional read-only hook installed by the Hub so the stall watchdog can check whether the
/// persisted escalation store has an active `AwaitingUser` or `PendingAdvisor` item for this run.
#[derive(Default)]
pub(super) struct AwaitingUserHook {
    check: Mutex<Option<AwaitingUserCheckFn>>,
}

impl std::fmt::Debug for AwaitingUserHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let installed = self.check.lock().is_ok_and(|g| g.is_some());
        f.debug_struct("AwaitingUserHook")
            .field("installed", &installed)
            .finish()
    }
}

impl AwaitingUserHook {
    fn set<F>(&self, check: F)
    where
        F: Fn() -> bool + Send + Sync + 'static,
    {
        if let Ok(mut guard) = self.check.lock() {
            *guard = Some(Arc::new(check));
        }
    }

    fn is_awaiting_user(&self) -> bool {
        let check = self
            .check
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(Arc::clone));
        check.is_some_and(|f| f())
    }
}

impl SwarmBroker {
    /// Installs an optional read-only predicate consulted by the stall watchdog to check whether
    /// this run has an open owner-facing escalation (`EscalationStatus::AwaitingUser`) in the
    /// persisted Hub store, even after later board posts (such as `[fyi]`) follow the
    /// coordinator's `[escalation:...]` note.
    pub fn set_awaiting_user_check<F>(&self, check: F)
    where
        F: Fn() -> bool + Send + Sync + 'static,
    {
        self.awaiting_user_hook.set(check);
    }

    /// Records a live tool-call / token-stream heartbeat for `member`.
    pub fn record_turn_heartbeat(&self, member: &MemberName) {
        if let Ok(mut state) = self.watchdog_state.lock() {
            state.record_heartbeat(member);
        }
    }

    /// Records a heartbeat for `member` now and keeps recording one every
    /// [`TOOL_CALL_HEARTBEAT_INTERVAL`] until the returned guard is dropped, so a long MCP tool
    /// call (a `run_check` running the full test gate) is not mistaken for a hung turn by the
    /// idle timeout. Uses a plain thread because some tools block their async worker thread.
    /// Stops by itself a little after the check time limit, so a tool call that never returns
    /// cannot keep the member alive forever. With the check time limit switched off there is no
    /// such stop.
    pub fn tool_call_heartbeat(&self, member: &MemberName) -> ToolCallHeartbeat {
        let cap = crate::adapters::jigs::check_timeout().map_or(Duration::MAX, |limit| {
            limit.saturating_add(TOOL_CALL_HEARTBEAT_GRACE)
        });
        self.tool_call_heartbeat_every(member, TOOL_CALL_HEARTBEAT_INTERVAL, cap)
    }

    /// [`Self::tool_call_heartbeat`] with an explicit interval and cap.
    pub fn tool_call_heartbeat_every(
        &self,
        member: &MemberName,
        interval: Duration,
        cap: Duration,
    ) -> ToolCallHeartbeat {
        self.record_turn_heartbeat(member);
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let state = Arc::clone(&self.watchdog_state);
        let member = member.clone();
        let started = Instant::now();
        // If the thread cannot start, the call still counts from the heartbeat above.
        let _ = std::thread::Builder::new()
            .name("tool-heartbeat".to_owned())
            .spawn(move || {
                while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                    stopped.recv_timeout(interval)
                {
                    if started.elapsed() >= cap {
                        return;
                    }
                    if let Ok(mut s) = state.lock() {
                        s.record_heartbeat(&member);
                    }
                }
            });
        ToolCallHeartbeat { _stop: stop }
    }

    /// Marks `member` as actively executing an in-flight driver turn.
    pub fn begin_active_turn(&self, member: &MemberName) {
        if let Ok(mut state) = self.watchdog_state.lock() {
            state.begin_turn(member);
        }
    }

    /// Clears `member`'s in-flight driver turn marker when the turn completes or fails.
    pub fn end_active_turn(&self, member: &MemberName) {
        if let Ok(mut state) = self.watchdog_state.lock() {
            state.end_turn(member);
        }
    }

    /// When `member` last started a turn or emitted an activity heartbeat, if it is mid-turn.
    pub fn last_member_activity(&self, member: &MemberName) -> Option<Instant> {
        self.watchdog_state
            .lock()
            .ok()
            .and_then(|s| s.last_member_activity(member))
    }

    /// Zero-token stall diagnosis over current SQLite state and live activity heartbeats.
    pub fn check_stall(&self) -> Result<StallDiagnosis, BrokerError> {
        self.check_stall_with_window(DEFAULT_ACTIVITY_HEARTBEAT_WINDOW)
    }

    /// Zero-token stall diagnosis using a custom activity heartbeat grace window.
    pub fn check_stall_with_window(
        &self,
        activity_window: Duration,
    ) -> Result<StallDiagnosis, BrokerError> {
        // Same view as the watchdog, so a member waiting on the owner is not reported stuck.
        Ok(crate::core::board::diagnose_report(
            self.stall_report_with_window(activity_window)?,
        ))
    }

    /// Every parked worker with an unanswered mention plus the whole-swarm diagnosis; what the
    /// watchdog acts on.
    pub fn stall_report_with_window(
        &self,
        activity_window: Duration,
    ) -> Result<StallReport, BrokerError> {
        let recently_active = self.recently_active(activity_window);
        let guard = self.lock_store()?;
        let members = guard.list_members()?;
        let posts = Self::recent_posts(&guard)?;
        drop(guard);
        let mut report = stall_report(&members, &posts, &recently_active);
        // A member whose design check waits on the owner is waiting on a human, not stuck.
        let awaiting_owner = self.members_awaiting_owner();
        report.stuck.retain(|s| !awaiting_owner.contains(&s.target));
        Ok(report)
    }

    fn recently_active(&self, window: Duration) -> BTreeSet<MemberName> {
        self.watchdog_state
            .lock()
            .map(|s| s.recently_active_members(window))
            .unwrap_or_default()
    }

    /// The last 500 posts, the window every stall diagnosis looks at.
    fn recent_posts(store: &BoardStore) -> Result<Vec<BoardPost>, BrokerError> {
        let head = store.head_seq()?;
        let since = Seq(head.as_u64().saturating_sub(500));
        Ok(store.read_posts(since, Some("*"), 500)?)
    }

    /// What restores the whole-swarm nudge budget: the latest turn or heartbeat of any live
    /// worker, the latest post by a worker or a human, and how many live workers there are. The
    /// coordinator and the watchdog are left out, so a nudge and the coordinator turn it wakes do
    /// not count as progress, and neither does a killed member's leftover heartbeat. Also says
    /// whether the run waits on the human: the board ends on a coordinator escalation, a design
    /// check is open, or the installed Hub escalation-store hook reports an active `AwaitingUser`
    /// escalation for this run.
    fn swarm_progress(&self) -> Result<(SwarmProgress, bool), BrokerError> {
        let (members, posts) = {
            let guard = self.lock_store()?;
            (guard.list_members()?, Self::recent_posts(&guard)?)
        };
        let workers: Vec<&MemberName> = members
            .iter()
            .filter(|m| !m.name.is_coordinator() && m.state != MemberState::Killed)
            .map(|m| &m.name)
            .collect();
        let activity = self
            .watchdog_state
            .lock()
            .ok()
            .and_then(|s| workers.iter().filter_map(|w| s.latest_activity(w)).max());
        let last_post = posts.iter().rev().find(|p| !p.signals.is_stall());
        let awaiting_human = last_post.is_some_and(|p| {
            p.sender.is_coordinator() && p.text.trim_start().starts_with("[escalation:")
        }) || !self.members_awaiting_owner().is_empty()
            || self.awaiting_user_hook.is_awaiting_user();
        let progress_seq = posts
            .iter()
            .rev()
            .find(|p| {
                !p.signals.is_stall()
                    && !p.sender.is_coordinator()
                    && p.sender.as_str() != WATCHDOG_SENDER
            })
            .map_or(Seq::ZERO, |p| p.seq);
        Ok(((activity, progress_seq, workers.len()), awaiting_human))
    }

    /// Spawns a background Tokio watchdog that costs 0 LLM tokens while healthy and posts
    /// targeted `[stall]` nudges.
    ///
    /// Every parked worker with an unanswered mention is handled on its own, even while others
    /// work: a first nudge to the worker, then escalation to the coordinator, capped at
    /// [`MAX_ALERTS_PER_STALL`] per mention. Escalations for several workers in one tick go out
    /// as one coordinator post. When every member is parked without `[done]`, the coordinator
    /// gets a whole-swarm nudge on ticks where no worker alert was sent, at most
    /// [`MAX_ALERTS_PER_STALL`] until a worker or a human makes progress. Nothing is nudged once
    /// the run is complete, or while it waits on the human after an escalation.
    pub fn spawn_stall_watchdog(
        self: &Arc<Self>,
        interval: Duration,
    ) -> tokio::task::JoinHandle<()> {
        let broker = Arc::clone(self);
        tokio::spawn(async move {
            let start = tokio::time::Instant::now() + interval;
            let mut ticker = tokio::time::interval_at(start, interval);
            let mut last_progress = broker.swarm_progress().ok().map(|(p, _)| p);
            // Alerts already sent per unanswered mention. Never pruned: a nudged worker that runs
            // a turn without answering reappears with the same key and must not get a new budget.
            let mut mention_alerts: BTreeMap<(MemberName, Seq), u8> = BTreeMap::new();
            let mut swarm_alerts: u8 = 0;
            // Worker activity and worker count the last whole-swarm escalation was raised at.
            let mut escalated_at: Option<(Option<Instant>, usize)> = None;

            let Ok(watchdog_sender) = MemberName::parse_any(WATCHDOG_SENDER) else {
                return;
            };

            loop {
                ticker.tick().await;
                let Ok(report) = broker.stall_report_with_window(interval) else {
                    continue;
                };

                // Only real progress restores the whole-swarm budget; see `swarm_progress`.
                let progress = broker.swarm_progress().ok();
                if let Some((current, _)) = &progress
                    && last_progress.as_ref() != Some(current)
                {
                    last_progress = Some(*current);
                    swarm_alerts = 0;
                }
                let awaiting_human = progress.is_some_and(|(_, waiting)| waiting);
                // A run waiting on the human or Advisor triage is left alone — check BEFORE firing
                // `report.stuck` alerts so an unanswered mention does not trigger false worker or
                // coordinator `[stall]` nudges while paused on human/advisor guidance.
                if awaiting_human {
                    continue;
                }

                let mut escalate: Vec<StuckMention> = Vec::new();
                let mut worker_alerted = false;
                for stuck in report.stuck {
                    let sent = mention_alerts
                        .entry((stuck.target.clone(), stuck.mention_seq))
                        .or_insert(0);
                    if *sent >= MAX_ALERTS_PER_STALL {
                        continue;
                    }
                    *sent += 1;
                    worker_alerted = true;
                    if stuck.had_error || *sent > 1 {
                        escalate.push(stuck);
                    } else {
                        let text = format!(
                            "@{} [stall] {} in {} is still unanswered.",
                            stuck.target, stuck.mention_seq, stuck.channel
                        );
                        let _ = broker.post_message(
                            &watchdog_sender,
                            Some(stuck.channel.as_str()),
                            &text,
                        );
                    }
                }
                if !escalate.is_empty() {
                    let _ = broker.post_message(
                        &watchdog_sender,
                        Some("main"),
                        &escalation_text(&escalate),
                    );
                }

                // A worker alert this tick already woke someone; give it a tick before also
                // nudging the coordinator about the whole swarm.
                if worker_alerted || swarm_alerts > MAX_ALERTS_PER_STALL {
                    continue;
                }
                let text = match report.swarm {
                    StallDiagnosis::CoordinatorUnread { unread_seqs } => {
                        let refs: Vec<String> =
                            unread_seqs.iter().map(ToString::to_string).collect();
                        format!(
                            "@coordinator [stall] all workers parked with unread posts: {}. Hand out next step or post unaddressed `[done] <summary>` to finish.",
                            refs.join(", ")
                        )
                    }
                    StallDiagnosis::GlobalIdle { head_seq } => format!(
                        "@coordinator [stall] all workers are parked at {head_seq} with no unaddressed `[done]`; hand out next step or post `[done] <summary>` with no `@mentions` to close the swarm."
                    ),
                    // Every coordinator attempt failed before it added anyone (a short outage
                    // at kickoff); without this the run would hang silently.
                    StallDiagnosis::NoWorkers => "@coordinator [stall] nothing is running and no workers have been added; add workers for the goal or post `[done] <summary>` with no `@mentions` to close the swarm.".to_owned(),
                    _ => continue,
                };
                swarm_alerts = swarm_alerts.saturating_add(1);
                if swarm_alerts > MAX_ALERTS_PER_STALL {
                    // The nudges changed nothing. Hand the run to the owner, on the coordinator's
                    // behalf, so it shows as waiting on a person instead of sitting silent while
                    // it still reads as in progress. Once per stretch without worker activity:
                    // an answer that changes nothing restores the nudges but must not start a
                    // nudge, escalate, answer loop.
                    let stretch = last_progress.map(|(activity, _, workers)| (activity, workers));
                    if stretch.is_some() && escalated_at != stretch {
                        let raised = broker.request_escalation(
                            &MemberName::coordinator(),
                            EscalationCategory::UnrecoverableFailure,
                            STALLED_RUN_ESCALATION,
                            None,
                            None,
                        );
                        if raised.is_ok() {
                            escalated_at = stretch;
                        } else {
                            // A busy store dropped it; try again next tick.
                            swarm_alerts = MAX_ALERTS_PER_STALL;
                        }
                    }
                    continue;
                }
                let _ = broker.post_message(&watchdog_sender, Some("main"), &text);
            }
        })
    }
}

/// Alerts per unanswered mention, and per whole-swarm stall between progress.
const MAX_ALERTS_PER_STALL: u8 = 3;
/// What the owner is told when the whole-swarm nudges are used up.
const STALLED_RUN_ESCALATION: &str = "Watchdog: this run stopped making progress. Every member is parked, and three nudges to the coordinator changed nothing. Tell the coordinator what to do next, or stop the run.";
/// Sender name of the watchdog's own posts.
const WATCHDOG_SENDER: &str = "watchdog";
/// Latest live-worker activity, latest worker or human post, live worker count.
type SwarmProgress = (Option<Instant>, Seq, usize);

/// One coordinator post naming every worker that ignored its nudge (or whose turn errored).
/// Targets are backticked so the post does not wake them.
fn escalation_text(stuck: &[StuckMention]) -> String {
    let who: Vec<String> = stuck
        .iter()
        .map(|m| format!("`@{}` did not respond to {}", m.target, m.mention_seq))
        .collect();
    format!(
        "@coordinator [stall] {}; step in, switch model, or post unaddressed `[done]` if work is finished.",
        who.join("; ")
    )
}
