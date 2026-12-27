//! Rejected council repairs: what failed, how it is classified, where its commit is kept, and
//! what the round repairs next.

use core::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::council::{CouncilFinding, CouncilRound, CouncilStatus};
use crate::error::CoreError;
use crate::ids::{CommitSha, RunId};
use crate::ports::tail;
use crate::scheduler_types::RunSnapshot;

/// Characters of a rejection reason kept on an attempt: more than a check's quoted output.
const MAX_REASON_CHARS: usize = 12_000;
/// Bytes of a normalized reason, counted from its end, compared between attempts. A long
/// output's quoted start shifts with the length of its durations.
const SIGNATURE_BYTES: usize = 4 * 1024;
/// Characters of a rejection reason an owner card quotes per attempt.
const CARD_REASON_CHARS: usize = 400;

/// Why a council repair did not land.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepairFailure {
    /// The machine, provider or git failed; the repair itself was never judged. Never spends
    /// a fix round.
    Infrastructure,
    /// The repair broke a rule before any check ran: path fence, locked tests, no change, or
    /// a merge conflict.
    Validation,
    /// The same findings failed for the same reason earlier in this round.
    RepeatedDeterministic,
    /// The checks ran on the repair and failed.
    Defect,
}

/// One rejected repair, saved before its worktree is removed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepairAttempt {
    /// Historical evidence from this predecessor is never executable in a new
    /// run, even if both have a generation called council-1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predecessor: Option<RunId>,
    pub round_id: String,
    /// 1-based in the original run.
    pub attempt: u32,
    /// Fix rounds already used when it was rejected.
    pub fix_round: u32,
    /// What the repair addressed (empty: it stopped before finishing any).
    pub finding_ids: Vec<u64>,
    pub file_paths: Vec<String>,
    pub failure: RepairFailure,
    pub reason: String,
    /// The rejected commit (`None` when the repair made none).
    pub head: Option<CommitSha>,
    /// Local git ref that keeps `head` reachable after its worktree is gone.
    pub recovery_ref: Option<String>,
}

/// A rejection as the engine reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectedRepair {
    pub finding_ids: Vec<u64>,
    pub failure: RepairFailure,
    pub reason: String,
    #[serde(default)]
    pub head: Option<CommitSha>,
    #[serde(default)]
    pub recovery_ref: Option<String>,
}

/// Splits `findings` into the sets one repair must address together: findings in the same
/// file, or where one names the other's file. Each group is repaired and fenced on its own, so
/// a repair that hits a protected path never discards the others.
pub fn group_findings(findings: &[&CouncilFinding]) -> Vec<Vec<u64>> {
    let related = |a: &CouncilFinding, b: &CouncilFinding| {
        let names = |f: &CouncilFinding, path: &str| {
            !path.is_empty()
                && (f.summary.contains(path)
                    || f.audit_note.as_deref().is_some_and(|n| n.contains(path)))
        };
        let (left, right) = (a.file_path.trim(), b.file_path.trim());
        left == right || names(a, right) || names(b, left)
    };
    let mut groups: Vec<Vec<&CouncilFinding>> = Vec::new();
    for &finding in findings {
        let (mut joined, rest): (Vec<_>, Vec<_>) = groups
            .into_iter()
            .partition(|group| group.iter().any(|other| related(finding, other)));
        groups = rest;
        let mut group: Vec<_> = joined.drain(..).flatten().collect();
        group.push(finding);
        groups.push(group);
    }
    let mut ids: Vec<Vec<u64>> = groups
        .into_iter()
        .map(|group| {
            let mut ids: Vec<u64> = group.iter().map(|f| f.id).collect();
            ids.sort_unstable();
            ids
        })
        .collect();
    ids.sort();
    ids
}

/// `reason` without what changes between identical failures (durations and commit hashes):
/// its first line and its end.
/// ponytail: a check that prints timestamps never looks repeated and simply uses up its fix
/// rounds; strip more here if that shows up.
fn failure_signature(reason: &str) -> (String, String) {
    let volatile = |token: &str| {
        let token = token.trim_matches('.');
        let number = token.trim_end_matches(|c: char| c.is_ascii_alphabetic());
        let duration = matches!(&token[number.len()..], "ms" | "s" | "m" | "h")
            && number.parse::<f64>().is_ok();
        let hash = token.len() >= 7
            && token.bytes().all(|b| b.is_ascii_hexdigit())
            && token.bytes().any(|b| b.is_ascii_digit());
        duration || hash
    };
    let mut out = String::with_capacity(reason.len());
    let mut token = String::new();
    for c in reason.chars().chain(Some('\n')) {
        if c.is_ascii_alphanumeric() || c == '.' {
            token.push(c);
            continue;
        }
        out.push_str(if volatile(&token) { "#" } else { &token });
        token.clear();
        out.push(c);
    }
    let summary = out.lines().next().unwrap_or_default().to_owned();
    (summary, tail(&out, SIGNATURE_BYTES).to_owned())
}

fn clip(text: &str, max: usize) -> String {
    let text = text.trim();
    match text.char_indices().nth(max) {
        Some((cut, _)) => format!("{}…", text[..cut].trim_end()),
        None => text.to_owned(),
    }
}

/// `CouncilRepairRejected`: saves the attempt while the round is still `Fixing`.
pub(crate) fn handle_repair_rejected(
    snapshot: &mut RunSnapshot,
    round_id: &str,
    rejected: RejectedRepair,
) -> Result<(), CoreError> {
    let round = snapshot
        .council
        .as_ref()
        .filter(|r| r.id == round_id && r.status == CouncilStatus::Fixing)
        .ok_or_else(|| {
            CoreError::invalid_transition(
                snapshot.stage().as_str(),
                "CouncilRepairRejected",
                format!("council round '{round_id}' is not being fixed"),
            )
        })?;
    let mut finding_ids = rejected.finding_ids;
    finding_ids.sort_unstable();
    finding_ids.dedup();
    let mut file_paths: Vec<String> = round
        .findings
        .iter()
        .filter(|f| finding_ids.contains(&f.id))
        .map(|f| f.file_path.trim().to_owned())
        .collect();
    file_paths.sort();
    file_paths.dedup();
    let reason = clip(&rejected.reason, MAX_REASON_CHARS);
    let signature = failure_signature(&reason);
    let repeats = rejected.failure != RepairFailure::Infrastructure
        && round_failures(snapshot, round_id)
            .any(|a| a.finding_ids == finding_ids && failure_signature(&a.reason) == signature);
    let attempt = RepairAttempt {
        predecessor: None,
        round_id: round_id.to_owned(),
        attempt: u32::try_from(
            snapshot
                .repair_attempts
                .iter()
                .filter(|a| a.predecessor.is_none())
                .count(),
        )
        .unwrap_or(u32::MAX)
        .saturating_add(1),
        fix_round: round.fix_round,
        finding_ids,
        file_paths,
        failure: if repeats {
            RepairFailure::RepeatedDeterministic
        } else {
            rejected.failure
        },
        reason,
        head: rejected.head,
        recovery_ref: rejected.recovery_ref,
    };
    snapshot.repair_attempts.push(attempt);
    Ok(())
}

/// Attempts of `round_id` that judged the repair itself, oldest first.
fn round_failures<'a>(
    snapshot: &'a RunSnapshot,
    round_id: &'a str,
) -> impl DoubleEndedIterator<Item = &'a RepairAttempt> {
    snapshot.repair_attempts.iter().filter(move |a| {
        a.predecessor.is_none()
            && a.round_id == round_id
            && a.failure != RepairFailure::Infrastructure
    })
}

/// Whether the current repair pass of the active round already saved why it failed.
pub(crate) fn failure_recorded(snapshot: &RunSnapshot) -> bool {
    snapshot.council.as_ref().is_some_and(|round| {
        round_failures(snapshot, &round.id).any(|a| a.fix_round == round.fix_round)
    })
}

impl RunSnapshot {
    /// The finished repair of `round_id` that infrastructure stopped from landing, unless a
    /// later repair was judged: its commit can be used as is.
    pub fn interrupted_repair(&self, round_id: &str) -> Option<&RepairAttempt> {
        let finished = |a: &&RepairAttempt| a.predecessor.is_none() && !a.finding_ids.is_empty();
        self.repair_attempts
            .iter()
            .rev()
            .find(finished)
            .filter(|a| {
                a.round_id == round_id
                    && a.failure == RepairFailure::Infrastructure
                    && a.head.is_some()
            })
    }

    /// Why the pass now running on `round` already gave up on `finding_id`, if it did.
    pub fn refused_this_pass(
        &self,
        round: &CouncilRound,
        finding_id: u64,
    ) -> Option<&RepairAttempt> {
        self.last_repair_failure(&round.id, &[finding_id])
            .filter(|a| a.fix_round == round.fix_round)
    }

    /// Whether the fix that landed for `round` repaired `finding_id`.
    pub fn was_repaired(&self, round: &CouncilRound, finding_id: u64) -> bool {
        self.last_repair_failure(&round.id, &[finding_id])
            .is_none_or(|a| {
                a.fix_round != round.fix_round && a.failure != RepairFailure::RepeatedDeterministic
            })
    }

    /// The last rejection of any of `finding_ids` in `round_id` that judged the repair.
    pub fn last_repair_failure(
        &self,
        round_id: &str,
        finding_ids: &[u64],
    ) -> Option<&RepairAttempt> {
        self.repair_attempts.iter().rev().find(|a| {
            a.predecessor.is_none()
                && a.round_id == round_id
                && a.failure != RepairFailure::Infrastructure
                && a.finding_ids.iter().any(|id| finding_ids.contains(id))
        })
    }

    /// `confirmed` without the findings whose last repair only repeated an earlier failure.
    /// Empty means another automatic attempt would fail the same way.
    pub fn repairable_findings(&self, round_id: &str, confirmed: &[u64]) -> Vec<u64> {
        confirmed
            .iter()
            .copied()
            .filter(|id| {
                self.last_repair_failure(round_id, &[*id])
                    .is_none_or(|a| a.failure != RepairFailure::RepeatedDeterministic)
            })
            .collect()
    }
}

/// The rejected repairs of `round_id` with how to get each commit back (empty when none).
pub(crate) fn repair_attempts_note(snapshot: &RunSnapshot, round_id: &str) -> String {
    let mut note = String::new();
    for a in snapshot
        .repair_attempts
        .iter()
        .filter(|a| a.predecessor.is_none() && a.round_id == round_id)
    {
        let kind = match a.failure {
            RepairFailure::Infrastructure => "infrastructure",
            RepairFailure::Validation => "validation",
            RepairFailure::RepeatedDeterministic => "repeated, deterministic",
            RepairFailure::Defect => "failed checks",
        };
        let what = if a.finding_ids.is_empty() {
            "unfinished".to_owned()
        } else {
            format!("for findings {:?}", a.finding_ids)
        };
        let _ = write!(
            note,
            "\n- Attempt {} {what} ({kind}): {}",
            a.attempt,
            clip(&a.reason, CARD_REASON_CHARS)
        );
        if let Some(git_ref) = &a.recovery_ref {
            let _ = write!(note, "\n  Commit kept at `{git_ref}`");
        }
    }
    if note.is_empty() {
        return note;
    }
    format!(
        "Rejected repairs (inspect one with `git show <ref>`, or continue from it with \
         `git switch -c <branch> <ref>`):{note}\n\n"
    )
}

#[cfg(test)]
mod tests {
    use super::{failure_signature, group_findings};
    use crate::council::{CouncilFinding, FindingSeverity};
    use crate::error::CoreError;
    use crate::ids::MemberName;
    use crate::types::ModelFamily;

    fn finding(id: u64, path: &str, summary: &str) -> Result<CouncilFinding, CoreError> {
        Ok(CouncilFinding {
            id,
            judge_member: MemberName::parse("judge-1-1")?,
            judge_family: ModelFamily::Claude,
            severity: FindingSeverity::P1,
            file_path: path.to_owned(),
            summary: summary.to_owned(),
            auditor: None,
            audit_verdict: None,
            audit_note: None,
        })
    }

    #[test]
    fn findings_group_by_file_and_by_the_files_they_name() -> Result<(), CoreError> {
        let findings = [
            finding(1, "src/a.rs", "overflow")?,
            finding(2, "tests/locked.rs", "weak assertion")?,
            finding(3, "src/a.rs", "off by one")?,
            finding(4, "src/c.rs", "ignores the error from src/b.rs")?,
            finding(5, "src/b.rs", "wrong error")?,
        ];
        let refs: Vec<_> = findings.iter().collect();
        assert_eq!(group_findings(&refs), [vec![1, 3], vec![2], vec![4, 5]]);
        assert_eq!(group_findings(&[]), Vec::<Vec<u64>>::new());
        Ok(())
    }

    #[test]
    fn signatures_ignore_durations_and_hashes_but_not_what_failed() {
        let sig = failure_signature;
        assert_eq!(
            sig("2 failed in 0.31s at 1a2b3c4d5e"),
            sig("2 failed in 12.9s at 99ffee00aa")
        );
        assert_ne!(sig("2 failed in 0.31s"), sig("1 failed in 0.31s"));
        assert_ne!(sig("src/a.rs:12:5 bad"), sig("src/a.rs:40:5 bad"));
        assert_ne!(sig("defaced"), sig("feedbac"));
        // The quoted output is cut by length, so its start differs with a longer duration.
        let long = |took: &str| {
            let output = format!("{}took {took}\n1 failed", "noise line\n".repeat(900));
            format!("fast check failed\n{}", &output[took.len()..])
        };
        assert_eq!(sig(&long("0.31s")), sig(&long("12.31s")));
    }
}
