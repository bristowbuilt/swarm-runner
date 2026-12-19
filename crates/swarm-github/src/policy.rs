//! The pure, deterministic PR babysitting decision table. No I/O, no clock, no model calls.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::client::{CiCheckSummary, MergeableState, PrDetails, PrState, ReviewThreadSummary};

/// What the babysitter can see of a PR at one poll.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrWatchSnapshot {
    pub pr_number: u64,
    pub head_sha: String,
    /// Open, closed or merged (one field: `clippy::struct_excessive_bools`).
    pub state: PrState,
    pub merge_conflict: bool,
    pub failing_checks: Vec<String>,
    pub pending_checks: Vec<String>,
    pub unresolved_threads: Vec<ReviewThreadSummary>,
    pub changes_requested: bool,
    pub fix_rounds_used: u32,
    pub max_fix_rounds: u32,
}

/// The babysitter's next move. There is no merge action: [`PrAction::ReadyToMerge`] only
/// reports that a human can merge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum PrAction {
    /// Nothing to fix yet: checks are running or a reviewer has to act.
    Wait,
    FixCi {
        checks: Vec<String>,
    },
    AddressReview {
        threads: Vec<ReviewThreadSummary>,
    },
    /// Merge the base branch into the PR branch and resolve conflicts.
    RebaseConflict,
    ReadyToMerge,
    StopMerged,
    StopClosed,
    /// A human must take over; the watcher stops as failed.
    Escalate(String),
}

impl PrAction {
    /// `true` when the watch ends (no further polling is useful).
    pub const fn is_settled(&self) -> bool {
        matches!(
            self,
            Self::ReadyToMerge | Self::StopMerged | Self::StopClosed | Self::Escalate(_)
        )
    }

    /// `true` for the actions that spend a fix round.
    pub const fn is_fix(&self) -> bool {
        matches!(
            self,
            Self::FixCi { .. } | Self::AddressReview { .. } | Self::RebaseConflict
        )
    }
}

/// A thread the babysitter should act on: open, still pointing at current code, and written
/// only by trusted accounts (a stranger's comment on a public PR is never an instruction).
pub fn is_actionable(thread: &ReviewThreadSummary) -> bool {
    thread.trusted && !thread.is_resolved && !thread.is_outdated
}

/// Priority rules, first match wins:
/// 1. merged -> `StopMerged`; closed -> `StopClosed`.
/// 2. Work needed (merge conflict, then failing checks, then actionable review threads):
///    with the fix budget spent -> `Escalate`, else that fix. Failing checks are fixed even
///    while other checks are still pending.
/// 3. Pending checks or a changes-requested review with nothing actionable -> `Wait`.
/// 4. Otherwise -> `ReadyToMerge`.
pub fn evaluate_pr_state(snap: &PrWatchSnapshot) -> PrAction {
    match snap.state {
        PrState::Merged => return PrAction::StopMerged,
        PrState::Closed => return PrAction::StopClosed,
        PrState::Open => {}
    }
    let threads: Vec<ReviewThreadSummary> = snap
        .unresolved_threads
        .iter()
        .filter(|t| is_actionable(t))
        .cloned()
        .collect();
    let (fix, why) = if snap.merge_conflict {
        (
            Some(PrAction::RebaseConflict),
            "a merge conflict".to_owned(),
        )
    } else if !snap.failing_checks.is_empty() {
        let why = format!("failing checks: {}", snap.failing_checks.join(", "));
        let checks = snap.failing_checks.clone();
        (Some(PrAction::FixCi { checks }), why)
    } else if !threads.is_empty() {
        let why = format!("{} unresolved review thread(s)", threads.len());
        (Some(PrAction::AddressReview { threads }), why)
    } else {
        (None, String::new())
    };
    if let Some(fix) = fix {
        if snap.fix_rounds_used >= snap.max_fix_rounds {
            return PrAction::Escalate(format!(
                "PR #{} still has {why} after {}/{} fix rounds",
                snap.pr_number, snap.fix_rounds_used, snap.max_fix_rounds
            ));
        }
        return fix;
    }
    if !snap.pending_checks.is_empty() || snap.changes_requested {
        return PrAction::Wait;
    }
    PrAction::ReadyToMerge
}

/// Severity of one check, worst last: duplicate names keep the worst.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Bucket {
    Pass,
    Pending,
    Fail,
}

fn bucket(check: &CiCheckSummary) -> Bucket {
    if check.status != "completed" {
        return Bucket::Pending;
    }
    match check.conclusion.as_deref() {
        Some("success" | "neutral" | "skipped") => Bucket::Pass,
        Some(
            "failure" | "timed_out" | "action_required" | "startup_failure" | "stale" | "cancelled",
        ) => Bucket::Fail,
        _ => Bucket::Pending,
    }
}

impl PrWatchSnapshot {
    /// Reduces live PR details to a snapshot. Unknown check states count as pending.
    pub fn from_details(details: &PrDetails, fix_rounds_used: u32, max_fix_rounds: u32) -> Self {
        let mut worst: BTreeMap<&str, Bucket> = BTreeMap::new();
        for check in &details.checks {
            let b = bucket(check);
            let slot = worst.entry(check.name.as_str()).or_insert(b);
            *slot = (*slot).max(b);
        }
        let named = |want: Bucket| {
            worst
                .iter()
                .filter(|(_, b)| **b == want)
                .map(|(n, _)| (*n).to_owned())
                .collect()
        };
        let info = &details.info;
        Self {
            pr_number: info.number,
            head_sha: info.head_sha.clone(),
            state: info.state,
            merge_conflict: info.mergeable == MergeableState::Conflicting,
            failing_checks: named(Bucket::Fail),
            pending_checks: named(Bucket::Pending),
            unresolved_threads: details
                .review_threads
                .iter()
                .filter(|t| !t.is_resolved)
                .cloned()
                .collect(),
            changes_requested: details.reviews_changes_requested_count > 0,
            fix_rounds_used,
            max_fix_rounds,
        }
    }
}
