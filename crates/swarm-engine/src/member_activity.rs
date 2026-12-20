//! In-memory live activity timestamps for active and recently active members of a run.
//!
//! Kept in memory on [`crate::context::RunCtx`] so live status views expose when a working
//! member's turn started and when it was last active without requiring a SQLite migration.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use swarm_core::ids::MemberName;
use swarm_core::types::{MemberRecord, MemberState};
use swarm_store::TurnUsageRow;

use crate::time::now_utc;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct MemberActivity {
    current_turn_started_at: Option<String>,
    last_activity_at: Option<String>,
}

/// RAII guard that marks a member's active turn finished when dropped.
pub(crate) struct TurnActivityGuard<'a> {
    tracker: &'a MemberActivityTracker,
    member: MemberName,
}

impl Drop for TurnActivityGuard<'_> {
    fn drop(&mut self) {
        self.tracker.end_turn(&self.member);
    }
}

/// Thread-safe per-run tracker of live member turn start and last activity timestamps.
#[derive(Debug, Default)]
pub(crate) struct MemberActivityTracker {
    entries: Mutex<HashMap<MemberName, MemberActivity>>,
}

impl MemberActivityTracker {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Marks `member` as starting a turn now and returns a guard that clears
    /// `current_turn_started_at` and updates `last_activity_at` on drop.
    pub(crate) fn start_turn(&self, member: &MemberName) -> TurnActivityGuard<'_> {
        self.begin_turn_at(member, now_utc());
        TurnActivityGuard {
            tracker: self,
            member: member.clone(),
        }
    }

    fn begin_turn_at(&self, member: &MemberName, timestamp: String) {
        let mut map = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        map.insert(
            member.clone(),
            MemberActivity {
                current_turn_started_at: Some(timestamp.clone()),
                last_activity_at: Some(timestamp),
            },
        );
    }

    /// Marks `member`'s active turn as finished (clears `current_turn_started_at` and updates
    /// `last_activity_at`).
    pub(crate) fn end_turn(&self, member: &MemberName) {
        self.end_turn_at(member, now_utc());
    }

    fn end_turn_at(&self, member: &MemberName, timestamp: String) {
        let mut map = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = map.entry(member.clone()).or_default();
        entry.current_turn_started_at = None;
        entry.last_activity_at = Some(timestamp);
    }

    /// Overlays live timestamps onto a single [`MemberRecord`].
    pub(crate) fn apply_to_record(&self, record: &mut MemberRecord) {
        let map = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        apply_entry(record, map.get(&record.name));
    }

    /// Overlays live timestamps onto every [`MemberRecord`] in `records`.
    pub(crate) fn overlay(&self, records: &mut [MemberRecord]) {
        let map = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        for record in records {
            apply_entry(record, map.get(&record.name));
        }
    }
}

fn apply_entry(record: &mut MemberRecord, entry: Option<&MemberActivity>) {
    if let Some(activity) = entry {
        record.current_turn_started_at = if record.state == MemberState::Working {
            activity.current_turn_started_at.clone()
        } else {
            None
        };
        record
            .last_activity_at
            .clone_from(&activity.last_activity_at);
    }
}

/// Backfills `last_activity_at` from recorded `turn_usage` rows when live in-memory activity is
/// absent (for example after a run finishes and is reaped, or after a Hub restart).
pub(crate) fn overlay_turn_usage(records: &mut [MemberRecord], turns: &[TurnUsageRow]) {
    let mut latest: HashMap<&MemberName, &str> = HashMap::new();
    for turn in turns {
        latest
            .entry(&turn.member)
            .and_modify(|ts| {
                if turn.created_at_utc.as_str() > *ts {
                    *ts = turn.created_at_utc.as_str();
                }
            })
            .or_insert(turn.created_at_utc.as_str());
    }
    for record in records {
        if record.last_activity_at.is_none()
            && let Some(ts) = latest.get(&record.name)
        {
            record.last_activity_at = Some((*ts).to_owned());
        }
    }
}

#[cfg(test)]
mod tests {
    use swarm_core::ids::MemberName;
    use swarm_core::types::{MemberRecord, MemberState, RoleId};

    use super::MemberActivityTracker;

    type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    fn sample_member(name: &str, state: MemberState) -> Res<MemberRecord> {
        Ok(MemberRecord {
            name: MemberName::parse(name)?,
            role: RoleId::Builder,
            lens: None,
            blinded: false,
            ticket_id: None,
            provider: "openai".to_owned(),
            model: "gpt-5.4".to_owned(),
            worktree_path: None,
            state,
            session_id: None,
            turns_used: 0,
            current_turn_started_at: None,
            last_activity_at: None,
        })
    }

    #[test]
    fn start_and_drop_guard_overlays_and_clears_turn_started_at() -> Res<()> {
        let tracker = MemberActivityTracker::new();
        let name = MemberName::parse("builder-1")?;
        let guard = tracker.start_turn(&name);

        let mut working = vec![sample_member("builder-1", MemberState::Working)?];
        tracker.overlay(&mut working);
        let started = working[0]
            .current_turn_started_at
            .clone()
            .ok_or("missing current_turn_started_at")?;
        let active = working[0]
            .last_activity_at
            .clone()
            .ok_or("missing last_activity_at")?;
        assert_ne!(started, "");
        assert_eq!(started, active);

        drop(guard);

        let mut finished = vec![sample_member("builder-1", MemberState::Waiting)?];
        tracker.overlay(&mut finished);
        assert_eq!(finished[0].current_turn_started_at, None);
        assert!(finished[0].last_activity_at.is_some());
        Ok(())
    }

    #[test]
    fn non_working_member_never_exposes_current_turn_started_at() -> Res<()> {
        let tracker = MemberActivityTracker::new();
        let name = MemberName::parse("builder-2")?;
        tracker.begin_turn_at(&name, "2026-12-20T00:00:00Z".to_owned());

        let mut waiting = sample_member("builder-2", MemberState::Waiting)?;
        tracker.apply_to_record(&mut waiting);
        assert_eq!(waiting.current_turn_started_at, None);
        assert_eq!(
            waiting.last_activity_at.as_deref(),
            Some("2026-12-20T00:00:00Z")
        );

        tracker.end_turn_at(&name, "2026-12-20T00:01:00Z".to_owned());
        let mut working = sample_member("builder-2", MemberState::Working)?;
        tracker.apply_to_record(&mut working);
        assert_eq!(working.current_turn_started_at, None);
        assert_eq!(
            working.last_activity_at.as_deref(),
            Some("2026-12-20T00:01:00Z")
        );
        Ok(())
    }
}
