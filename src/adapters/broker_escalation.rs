use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::{BrokerError, BrokerEvent, SwarmBroker};
use crate::adapters::store::BoardStore;
use crate::core::board::MemberRecord;
use crate::core::error::CoreError;
use crate::core::escalation::{DesignCheck, EscalationCategory, validate_coordinator_escalation};
use crate::core::mentions::{ScreenshotFlag, parse_post_signals};
use crate::core::types::{ChannelName, MemberName, MemberState, RoleId, Seq, WorkflowMode};
use crate::core::visual_qa::format_screenshot_flag;

/// Structured coordinator escalation request broadcast to the Hub Advisor triage pipeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EscalationRequest {
    pub category: EscalationCategory,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
    pub channel: ChannelName,
    pub post_seq: Seq,
    /// Set when a worker asks the owner to look at a screen (`request_design_check`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub design_check: Option<DesignCheck>,
}

/// Every member's design checks, kept as one entry in the board's meta table: the open check (if
/// any) and how many rounds that member has asked for. The board is the single source of truth;
/// the Hub's card is a view of the open check.
type DesignChecks = BTreeMap<String, MemberDesignChecks>;

#[derive(Debug, Default, Serialize, Deserialize)]
struct MemberDesignChecks {
    open: Option<DesignCheck>,
    rounds: u32,
}

const DESIGN_CHECKS_KEY: &str = "design_checks";
const ESCALATION_CHANNEL_HOLDS_KEY: &str = "escalation_channel_holds";

/// Open escalation hold counts keyed by non-`main` ticket channel name. While a ticket channel's
/// hold count is `> 0`, non-coordinator workers subscribed to that channel stay parked in
/// `swarm_wait` (without dropping or advancing past held mentions) until the escalation is
/// resolved or dismissed.
type EscalationChannelHolds = BTreeMap<String, usize>;

fn is_holdable_escalation_channel(channel: &str) -> bool {
    let ch = channel.trim();
    !ch.is_empty() && ch != "main"
}

fn load_escalation_channel_holds(
    store: &BoardStore,
) -> Result<EscalationChannelHolds, BrokerError> {
    match store.get_meta(ESCALATION_CHANNEL_HOLDS_KEY)? {
        Some(raw) => Ok(serde_json::from_str(&raw)?),
        None => Ok(EscalationChannelHolds::new()),
    }
}

fn save_escalation_channel_holds(
    store: &BoardStore,
    holds: &EscalationChannelHolds,
) -> Result<(), BrokerError> {
    store.set_meta(ESCALATION_CHANNEL_HOLDS_KEY, &serde_json::to_string(holds)?)?;
    Ok(())
}

/// Every member's design checks. A killed member has no open check: nobody is left to answer
/// it, so every reader (and the next save) treats it as closed.
fn load_design_checks(store: &BoardStore) -> Result<DesignChecks, BrokerError> {
    let mut checks: DesignChecks = match store.get_meta(DESIGN_CHECKS_KEY)? {
        Some(raw) => serde_json::from_str(&raw)?,
        None => DesignChecks::new(),
    };
    for m in store.list_members()? {
        if m.state == MemberState::Killed {
            if let Some(mine) = checks.get_mut(m.name.as_str()) {
                mine.open = None;
            }
        }
    }
    Ok(checks)
}

fn save_design_checks(store: &BoardStore, checks: &DesignChecks) -> Result<(), BrokerError> {
    store.set_meta(DESIGN_CHECKS_KEY, &serde_json::to_string(checks)?)?;
    Ok(())
}

/// The owner's answer to a design check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesignCheckAnswer {
    /// The look is approved; counts as the run's passed visual check.
    Approve,
    /// What should change, sent to the member verbatim.
    Notes(String),
    /// Closed without an answer (the owner dismissed the card).
    Close,
}

impl SwarmBroker {
    /// Coordinator-only structured escalation: validates inputs, posts a concise board note
    /// with all `@mentions` neutralized (case-insensitively, including `@all` and `@#channel`),
    /// and broadcasts `BrokerEvent::EscalationRequested`.
    pub fn request_escalation(
        &self,
        actor: &MemberName,
        category: EscalationCategory,
        summary: &str,
        details: Option<&str>,
        channel: Option<&str>,
    ) -> Result<EscalationRequest, BrokerError> {
        validate_coordinator_escalation(actor, category, summary, details)?;
        let resolved_channel = match channel {
            Some(ch) if !ch.trim().is_empty() => ChannelName::parse(ch)?,
            _ => ChannelName::main(),
        };
        let clean_summary = summary.trim().to_owned();
        let clean_details = details
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .map(ToOwned::to_owned);

        let sanitized_note_summary = sanitize_board_note_summary(&clean_summary);
        let note = format!(
            "[escalation:{}] {}",
            category.as_str(),
            sanitized_note_summary
        );
        let post = self.post_message(actor, Some(resolved_channel.as_str()), &note)?;

        let req = EscalationRequest {
            category,
            summary: clean_summary,
            details: clean_details,
            channel: resolved_channel,
            post_seq: post.seq,
            design_check: None,
        };
        let _ = self
            .events
            .send(BrokerEvent::EscalationRequested(req.clone()));
        Ok(req)
    }

    /// Refuses a design check outside a design run, from the coordinator, or while `actor`'s last
    /// one is unanswered. Cheap; the MCP tool calls it before capturing anything.
    pub fn ensure_design_check_allowed(&self, actor: &MemberName) -> Result<(), BrokerError> {
        if self.get_workflow_mode()? != WorkflowMode::DesignIteration {
            return Err(CoreError::Unauthorized(
                "request_design_check only works in a design run; here, tag @coordinator and ask for @qa to check the page".to_owned(),
            )
            .into());
        }
        if actor.is_coordinator() {
            return Err(CoreError::Unauthorized(
                "the coordinator has no screens to show; ask the worker who built the screen to call request_design_check".to_owned(),
            )
            .into());
        }
        if Self::open_check_of(&*self.lock_store()?, actor)?.is_some() {
            return Err(still_waiting());
        }
        Ok(())
    }

    fn open_check_of(
        store: &BoardStore,
        member: &MemberName,
    ) -> Result<Option<DesignCheck>, BrokerError> {
        Ok(load_design_checks(store)?
            .remove(member.as_str())
            .and_then(|m| m.open))
    }

    /// Posts `actor`'s screenshots in one board message and opens its design check, in one
    /// guarded step, so a member never has two open. Clears any earlier visual-QA pass: an
    /// approval of an earlier round must not stand for this one. `screenshot_flags` are
    /// `Screenshot: <path> | <caption>` lines.
    pub fn request_design_check(
        &self,
        actor: &MemberName,
        title: &str,
        summary: &str,
        screenshot_flags: &[String],
    ) -> Result<EscalationRequest, BrokerError> {
        self.ensure_design_check_allowed(actor)?;
        // One line each, so neither can add a `Screenshot:` line or wake anyone.
        let one_line = |s: &str| {
            sanitize_board_note_summary(&s.split_whitespace().collect::<Vec<_>>().join(" "))
        };
        let (title, summary) = (one_line(title), one_line(summary));
        // Rebuilt from the parsed flags, with `@` taken out of captions so they wake nobody.
        let shots: Vec<ScreenshotFlag> = screenshot_flags
            .iter()
            .flat_map(|f| parse_post_signals(f).screenshots)
            .map(|f| ScreenshotFlag {
                caption: f.caption.replace('@', ""),
                path: f.path,
            })
            .collect();
        if title.is_empty() || summary.is_empty() || shots.is_empty() {
            return Err(CoreError::InvalidConfig(
                "a design check needs a title, a summary and at least one screenshot".to_owned(),
            )
            .into());
        }
        let lines: Vec<String> = shots
            .iter()
            .map(|f| format_screenshot_flag(&f.path, &f.caption))
            .collect();

        let head_sha = self.current_head_sha();
        let visual_runner =
            MemberName::parse_any("visual-critic").unwrap_or_else(|_| MemberName::coordinator());
        let (post, check) = {
            let guard = self.lock_store()?;
            guard.atomically(|store| {
                // Killed while its screenshots were being captured: nobody is left to answer.
                if (store.get_member(actor)?).is_some_and(|m| m.state == MemberState::Killed) {
                    return Err(CoreError::Unauthorized(format!("@{actor} was killed")).into());
                }
                let mut checks = load_design_checks(store)?;
                let mine = checks.entry(actor.to_string()).or_default();
                if mine.open.is_some() {
                    return Err(still_waiting());
                }
                let round = mine.rounds + 1;
                let text = format!(
                    "[design-check] Round {round}: {title} — {summary}\n{}",
                    lines.join("\n")
                );
                let post = Self::append_post_locked(store, actor, None, &text)?;
                let check = DesignCheck {
                    target_member: actor.to_string(),
                    post_seq: post.seq.as_u64(),
                    captions: post
                        .signals
                        .screenshots
                        .iter()
                        .map(|f| f.caption.clone())
                        .collect(),
                    round,
                    channel: post.channel.to_string(),
                    title: title.clone(),
                    summary: summary.clone(),
                };
                mine.rounds = round;
                mine.open = Some(check.clone());
                save_design_checks(store, &checks)?;
                Self::record_visual_qa_in(
                    store,
                    head_sha.clone(),
                    visual_runner.clone(),
                    RoleId::VisualCritic,
                    false,
                    Vec::new(),
                )?;
                Ok::<_, BrokerError>((post, check))
            })?
        };
        self.announce_post(&post);

        let req = EscalationRequest {
            category: EscalationCategory::VisualCheckpoint,
            summary: title,
            details: Some(summary),
            channel: post.channel.clone(),
            post_seq: post.seq,
            design_check: Some(check),
        };
        // Only a nudge for the Hub to sync its cards from the board; losing it loses nothing.
        let _ = self
            .events
            .send(BrokerEvent::EscalationRequested(req.clone()));
        Ok(req)
    }

    /// The owner's answer to `member`'s design check on post `post_seq`, in one guarded step:
    /// closes the check and posts the answer to `@member`, or changes nothing. Returns
    /// `Ok(false)` when that check is not open (already answered, a newer round is open, or the
    /// member was killed; a killed member's stored check is dropped and nothing is posted).
    /// Approval records the check's screenshots as a passed visual QA; notes clear any pass, in
    /// the same transaction.
    pub fn answer_design_check(
        &self,
        member: &MemberName,
        post_seq: u64,
        answer: &DesignCheckAnswer,
    ) -> Result<bool, BrokerError> {
        let owner = MemberName::parse_any("owner")?;
        let text = match answer {
            DesignCheckAnswer::Approve => {
                format!("@{member} The owner approved this look. You may continue.")
            }
            DesignCheckAnswer::Notes(notes) => format!(
                "@{member} The owner's notes on this look:\n{notes}\nApply them, then call request_design_check again."
            ),
            DesignCheckAnswer::Close => format!(
                "@{member} The owner closed this design check without an answer. Do not wait; ask again if you still need their eye."
            ),
        };
        let head_sha = self.current_head_sha();
        let visual_runner =
            MemberName::parse_any("visual-critic").unwrap_or_else(|_| MemberName::coordinator());
        let answered = {
            let guard = self.lock_store()?;
            guard.atomically(|store| {
                let mut checks = load_design_checks(store)?;
                let Some(mine) = checks
                    .get_mut(member.as_str())
                    .filter(|m| m.open.as_ref().is_some_and(|c| c.post_seq == post_seq))
                else {
                    // Persists the loaded view, which drops a killed member's check.
                    save_design_checks(store, &checks)?;
                    return Ok::<_, BrokerError>(None);
                };
                mine.open = None;
                save_design_checks(store, &checks)?;
                let shots: Vec<String> = store
                    .read_posts(Seq(post_seq.saturating_sub(1)), Some("*"), 1)?
                    .into_iter()
                    .filter(|p| p.seq == Seq(post_seq))
                    .flat_map(|p| p.signals.screenshots)
                    .map(|f| f.path)
                    .collect();
                match answer {
                    DesignCheckAnswer::Approve => {
                        Self::record_visual_qa_in(
                            store,
                            head_sha.clone(),
                            visual_runner.clone(),
                            RoleId::VisualCritic,
                            true,
                            shots,
                        )?;
                    }
                    DesignCheckAnswer::Notes(_) => {
                        Self::record_visual_qa_in(
                            store,
                            head_sha.clone(),
                            visual_runner.clone(),
                            RoleId::VisualCritic,
                            false,
                            Vec::new(),
                        )?;
                    }
                    DesignCheckAnswer::Close => {}
                }
                // `main` cannot be archived, and an `@member` post reaches them from any channel.
                Ok(Some(Self::append_post_locked(
                    store,
                    &owner,
                    Some("main"),
                    &text,
                )?))
            })?
        };
        let Some(post) = answered else {
            return Ok(false);
        };
        self.announce_post(&post);
        Ok(true)
    }

    /// Every open design check on this run's board (none for a killed member).
    pub fn open_design_checks(&self) -> Result<Vec<DesignCheck>, BrokerError> {
        Ok(load_design_checks(&*self.lock_store()?)?
            .into_values()
            .filter_map(|m| m.open)
            .collect())
    }

    /// Members whose design check waits on the owner; the stall watchdog leaves them alone.
    pub(super) fn members_awaiting_owner(&self) -> BTreeSet<MemberName> {
        self.open_design_checks()
            .unwrap_or_default()
            .iter()
            .filter_map(|c| MemberName::parse_any(&c.target_member).ok())
            .collect()
    }

    /// Replaces the persisted escalation-hold map with the authoritative Hub snapshot of open
    /// non-`main` ticket channel holds. Empty names, `"main"`, and zero counts are never held.
    /// Wakes parked waiters whenever any previously held channel is released.
    pub(crate) fn replace_escalation_channel_holds(
        &self,
        holds: BTreeMap<String, usize>,
    ) -> Result<(), BrokerError> {
        let filtered: EscalationChannelHolds = holds
            .into_iter()
            .filter_map(|(ch, count)| {
                let trimmed = ch.trim();
                (count > 0 && is_holdable_escalation_channel(trimmed))
                    .then(|| (trimmed.to_owned(), count))
            })
            .collect();
        let released_any = {
            let guard = self.lock_store()?;
            guard.atomically(|store| {
                let prev = load_escalation_channel_holds(store)?;
                let released = prev
                    .iter()
                    .any(|(ch, &count)| count > 0 && filtered.get(ch).copied().unwrap_or(0) == 0);
                if prev != filtered {
                    save_escalation_channel_holds(store, &filtered)?;
                }
                Ok::<bool, BrokerError>(released)
            })?
        };
        if released_any {
            self.notify.notify_waiters();
        }
        Ok(())
    }

    /// Returns true iff `member` is a non-coordinator worker subscribed to a non-`main` ticket
    /// channel with an open escalation hold.
    pub(super) fn is_member_held_by_escalation_in(
        store: &BoardStore,
        member: &MemberRecord,
    ) -> Result<bool, BrokerError> {
        if member.name.is_coordinator() {
            return Ok(false);
        }
        let holds = load_escalation_channel_holds(store)?;
        if holds.is_empty() {
            return Ok(false);
        }
        Ok(member.channels.iter().any(|ch| {
            is_holdable_escalation_channel(ch.as_str())
                && holds.get(ch.as_str()).copied().unwrap_or(0) > 0
        }))
    }
}

fn still_waiting() -> BrokerError {
    CoreError::Unauthorized(
        "your last design check is still waiting for the owner; end your turn and wait for their answer".to_owned(),
    )
    .into()
}

/// Neutralize all `@<token>` and `@#<channel>` mention tokens (case-insensitively, including
/// `@all`, `@human`, `@owner`, and worker handles) so concise escalation board notes never
/// accidentally wake members or trigger broadcasts, while preserving normal text and emails.
fn sanitize_board_note_summary(summary: &str) -> String {
    let bytes = summary.as_bytes();
    let mut out = String::with_capacity(summary.len());
    let mut copy_start = 0usize;
    let mut idx = 0usize;

    while idx < bytes.len() {
        if bytes[idx] == b'@' {
            let prev_is_boundary = idx == 0
                || !(bytes[idx - 1].is_ascii_alphanumeric()
                    || bytes[idx - 1] == b'_'
                    || bytes[idx - 1] == b'-'
                    || bytes[idx - 1] == b'#');

            let mut at_end = idx;
            while at_end < bytes.len() && bytes[at_end] == b'@' {
                at_end += 1;
            }

            let triggers_mention = prev_is_boundary
                && at_end < bytes.len()
                && (bytes[at_end].is_ascii_alphanumeric()
                    || (bytes[at_end] == b'#'
                        && at_end + 1 < bytes.len()
                        && (bytes[at_end + 1].is_ascii_alphanumeric()
                            || bytes[at_end + 1] == b'-'
                            || bytes[at_end + 1] == b'_')));

            if triggers_mention {
                out.push_str(&summary[copy_start..idx]);
                copy_start = at_end;
            }
            idx = at_end;
        } else {
            idx += 1;
        }
    }

    out.push_str(&summary[copy_start..]);
    out
}

#[cfg(test)]
mod tests {
    use super::sanitize_board_note_summary;
    use crate::core::mentions::parse_post_signals;

    #[test]
    fn sanitize_neutralizes_all_mentions_case_insensitively() {
        let raw = "Ask @human, @Human, @OWNER, @all, @ALL, @@all, (@builder-1), and @#backend (cc dev@example.com)";
        let sanitized = sanitize_board_note_summary(raw);
        assert_eq!(
            sanitized,
            "Ask human, Human, OWNER, all, ALL, all, (builder-1), and #backend (cc dev@example.com)"
        );

        let note = format!("[escalation:product_ambiguity] {sanitized}");
        let signals = parse_post_signals(&note);
        assert_eq!(signals.member_mentions, Vec::<String>::new());
        assert_eq!(signals.channel_mentions, Vec::new());
        assert!(!signals.mentions_all);
        let lower = note.to_ascii_lowercase();
        assert!(!lower.contains("@human"));
        assert!(!lower.contains("@owner"));
        assert!(!lower.contains("@all"));
        assert!(!lower.contains("@builder-1"));
        assert!(!lower.contains("@#backend"));
    }

    #[test]
    fn sanitize_preserves_plain_summary_and_unicode() {
        let raw = "Should OAuth refresh tokens rotate on every use — e.g. dev@example.com?";
        assert_eq!(sanitize_board_note_summary(raw), raw);
    }

    #[tokio::test]
    async fn main_and_none_escalations_never_freeze_main_workers()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::collections::BTreeMap;
        use std::time::Duration;

        use tempfile::TempDir;

        use crate::adapters::broker::{AddWorkerParams, SwarmBroker};
        use crate::core::escalation::EscalationCategory;
        use crate::core::providers::ModelsConfig;
        use crate::core::types::{MemberName, RoleId, WorkspaceMode};

        let tmp = TempDir::new()?;
        let (broker, _tok) = SwarmBroker::open_in_memory_with_models_config(
            tmp.path().to_path_buf(),
            tmp.path().join("run"),
            ModelsConfig::default(),
        )?;
        let coord = MemberName::coordinator();
        broker.add_worker(
            &coord,
            AddWorkerParams {
                name: "rev-main".to_owned(),
                role: RoleId::Reviewer,
                brief: "Review on main".to_owned(),
                model: None,
                workspace: WorkspaceMode::Inherit,
                channels: vec!["main".to_owned()],
                fork: None,
                owned_paths: Vec::new(),
            },
        )?;
        let rev = MemberName::parse_any("rev-main")?;

        // Watchdog / channel-less (`None`), explicit `"main"`, and direct `"main"` hold attempts
        // must never freeze non-coordinator workers on `main`.
        broker.request_escalation(
            &coord,
            EscalationCategory::UnrecoverableFailure,
            "Run stalled",
            None,
            None,
        )?;
        broker.request_escalation(
            &coord,
            EscalationCategory::ProductAmbiguity,
            "Main question",
            None,
            Some("main"),
        )?;
        broker.replace_escalation_channel_holds(BTreeMap::from([("main".to_owned(), 2)]))?;

        let cursor = broker.latest_seq()?;
        let ping = broker.post_message(&coord, Some("main"), "@rev-main [done] build ready")?;
        let woke = broker
            .swarm_wait(&rev, cursor, true, Some(Duration::from_millis(300)))
            .await?;
        assert!(
            woke.iter().any(|p| p.seq == ping.seq),
            "main/None escalation must never block main worker wake, got {woke:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn cli_escalation_never_strands_and_clearing_hold_delivers_mentions()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::collections::BTreeMap;
        use std::time::Duration;

        use tempfile::TempDir;

        use crate::adapters::broker::{AddWorkerParams, SwarmBroker};
        use crate::core::escalation::EscalationCategory;
        use crate::core::providers::ModelsConfig;
        use crate::core::types::{MemberName, RoleId, WorkspaceMode};

        let tmp = TempDir::new()?;
        let (broker, _tok) = SwarmBroker::open_in_memory_with_models_config(
            tmp.path().to_path_buf(),
            tmp.path().join("run"),
            ModelsConfig::default(),
        )?;
        let coord = MemberName::coordinator();
        broker.add_worker(
            &coord,
            AddWorkerParams {
                name: "worker-t1".to_owned(),
                role: RoleId::Builder,
                brief: "Work on t1".to_owned(),
                model: None,
                workspace: WorkspaceMode::Inherit,
                channels: vec!["t1".to_owned()],
                fork: None,
                owned_paths: Vec::new(),
            },
        )?;
        let w1 = MemberName::parse_any("worker-t1")?;

        // Standalone CLI `request_escalation` (no Hub) must not strand a hold on `t1`.
        broker.request_escalation(
            &coord,
            EscalationCategory::ProductAmbiguity,
            "CLI-only escalation on t1",
            None,
            Some("t1"),
        )?;
        let t1_cursor = broker.latest_seq()?;
        let t1_ping = broker.post_message(&coord, Some("t1"), "@worker-t1 continue")?;
        let woke_t1 = broker
            .swarm_wait(&w1, t1_cursor, true, Some(Duration::from_millis(300)))
            .await?;
        assert!(
            woke_t1.iter().any(|p| p.seq == t1_ping.seq),
            "standalone CLI request_escalation must not strand a hold on t1, got {woke_t1:?}"
        );

        // Hub hold on non-`main` ticket channel parks `worker-t1`; clearing on resume delivers
        // the held mention without loss.
        broker.replace_escalation_channel_holds(BTreeMap::from([("t1".to_owned(), 1)]))?;
        let held_cursor = broker.latest_seq()?;
        let held_ping =
            broker.post_message(&coord, Some("t1"), "@worker-t1 held during escalation")?;
        let still_held = broker
            .swarm_wait(&w1, held_cursor, true, Some(Duration::from_millis(80)))
            .await?;
        assert!(
            still_held.is_empty(),
            "worker-t1 must stay parked while t1 is held, got {still_held:?}"
        );

        broker.replace_escalation_channel_holds(BTreeMap::new())?;
        let resumed = broker
            .swarm_wait(&w1, held_cursor, true, Some(Duration::from_millis(300)))
            .await?;
        assert!(
            resumed.iter().any(|p| p.seq == held_ping.seq),
            "clearing stale hold must deliver held mention without loss, got {resumed:?}"
        );
        Ok(())
    }
}
