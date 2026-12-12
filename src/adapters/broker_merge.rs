//! The merge queue: merges each approved builder's exact commit into the branch the repository
//! root had checked out when the run started, one merge at a time.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Mutex, PoisonError};

use serde::Serialize;

use crate::adapters::broker::{BrokerError, SwarmBroker};
use crate::adapters::git;
use crate::core::board::MemberRecord;
use crate::core::checks::verify_owned_paths;
use crate::core::completion::{BuilderTip, VerificationLedger, latest_word};
use crate::core::pdd::PddSpec;
use crate::core::ticket::{Ticket, ticket_of};
use crate::core::types::{MemberName, RoleId};

pub(super) const BASE_BRANCH_META_KEY: &str = "base_branch";
const MERGE_QUEUE_SENDER: &str = "merge-queue";

// ponytail: one lock for the whole process, so merges of different runs in one Hub wait on each
// other too. They take seconds; use a lock per repository root if that ever matters.
static MERGE_LOCK: Mutex<()> = Mutex::new(());

/// What the merge queue did, or why it did not, for one live builder with its own worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MergeStatus {
    pub builder: MemberName,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ticket: Option<String>,
    /// `merged`, `waiting`, `failed`, `not_approved` or `ready` (approved, next to merge).
    pub status: &'static str,
    pub detail: String,
}

/// Why the merge queue stopped, apart from the sentence it gives the agents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    /// The root is on no branch; `base` is the run's branch when one is recorded.
    Detached { base: Option<String> },
    /// The root is on `current`, not on `base` where the run started.
    OtherBranch { current: String, base: String },
    /// The root is on the right branch, but its history no longer holds the run's start.
    HistoryChanged,
    /// The run recorded no branch, and `current`, where the root is, does not hold its start.
    StartNotHere { current: String },
}

/// The result of one run of the merge queue.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct MergeReport {
    /// Why nothing was merged at all, such as the root being on another branch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stopped: Option<String>,
    /// The same reason, for code to tell apart.
    #[serde(skip)]
    pub stop_reason: Option<StopReason>,
    pub builders: Vec<MergeStatus>,
}

/// A live builder working in its own worktree, at its current tip.
#[derive(Debug)]
struct Queued {
    name: MemberName,
    channel: Option<String>,
    ticket: Option<String>,
    /// Empty when the builder has no file fence.
    owned_paths: Vec<String>,
    tip: String,
    merged: bool,
    approved: bool,
    /// Tickets its ticket depends on that are not merged yet.
    waiting_on: Vec<String>,
}

impl SwarmBroker {
    /// Merges every builder that is ready, one at a time, until a pass merges nothing more. A
    /// builder is ready when it is live in its own worktree, the latest independent word on its
    /// current tip is an approval, that tip is not in the root's HEAD yet, and every ticket its
    /// ticket depends on is merged. Outside a git repository it does nothing.
    /// ponytail: no check runs on the merge result; the gate still needs a full check on the
    /// final HEAD. Run one here if merges that pass alone start failing together.
    pub fn merge_ready(&self) -> Result<MergeReport, BrokerError> {
        let root = self.repo_root();
        if !git::is_git_repo(root) {
            return Ok(MergeReport::default());
        }
        let _one_at_a_time = MERGE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let mut failed: Vec<(MemberName, String)> = Vec::new();
        // Each builder is tried once per call, so the loop ends whatever git does.
        let mut tried: Vec<MemberName> = Vec::new();
        let mut cached_queued: Option<Vec<Queued>> = None;
        let stopped = loop {
            // Before every merge: the owner may switch branches between two of them.
            if let Some(stop) = self.off_base_branch(root, true)? {
                cached_queued = None;
                break Some(stop);
            }
            let queued = match cached_queued.take() {
                Some(q) => q,
                None => self.queued(root)?,
            };
            let next_idx = queued.iter().position(|q| {
                q.approved && !q.merged && q.waiting_on.is_empty() && !tried.contains(&q.name)
            });
            let Some(idx) = next_idx else {
                cached_queued = Some(queued);
                break None;
            };
            let next = &queued[idx];
            tried.push(next.name.clone());
            match self.merge_one(root, next) {
                Ok(updated) => cached_queued = updated,
                Err(reason) => {
                    failed.push((next.name.clone(), reason));
                    // Failed merge left the root unchanged; reuse the snapshot on the next pass.
                    cached_queued = Some(queued);
                }
            }
        };
        let builders = match cached_queued {
            Some(q) => q,
            None => self.queued(root)?,
        }
        .into_iter()
        .map(|q| status_of(q, stopped.as_ref().map(|s| s.1.as_str()), &failed))
        .collect();
        Ok(report(stopped, builders))
    }

    /// What the merge queue would say now, without merging or writing anything: the same
    /// `stopped` and statuses [`Self::merge_ready`] would report. A builder whose current tip the
    /// queue already failed to merge is `failed`.
    pub fn merge_status(&self) -> Result<MergeReport, BrokerError> {
        let root = self.repo_root();
        if !git::is_git_repo(root) {
            return Ok(MergeReport::default());
        }
        let tips = self.queue_tips()?;
        let ledger = self.get_verification_ledger()?;
        let tickets = self.get_tickets()?;
        let members = self.list_members()?;
        self.merge_status_from(&tips, &ledger, &tickets, members)
    }

    /// Each builder's tip, landed or not on the run's branch: the branch a merge moves, wherever
    /// the owner, or a hook of theirs, has left the root's HEAD since. In a git repository.
    fn queue_tips(&self) -> Result<Vec<BuilderTip>, BrokerError> {
        self.queue_tips_for(&self.list_members()?)
    }

    fn queue_tips_for(&self, members: &[MemberRecord]) -> Result<Vec<BuilderTip>, BrokerError> {
        let base = self.lock_store()?.get_meta(BASE_BRANCH_META_KEY)?;
        // A branch the owner has since renamed or deleted holds nothing to read: HEAD then.
        let target = base
            .map(|b| format!("refs/heads/{b}"))
            .filter(|r| git::resolve_commit_sha(self.repo_root(), r).is_ok())
            .unwrap_or_else(|| "HEAD".to_owned());
        Ok(self.builder_tips_on(members, true, &target))
    }

    /// [`Self::merge_status`] from facts already read, in a git repository.
    pub(super) fn merge_status_from(
        &self,
        tips: &[BuilderTip],
        ledger: &VerificationLedger,
        tickets: &[Ticket],
        members: Vec<MemberRecord>,
    ) -> Result<MergeReport, BrokerError> {
        let root = self.repo_root();
        let stopped = self.off_base_branch(root, false)?;
        let queued = queued_from(root, tips, ledger, tickets, members);
        let mut failed = Vec::new();
        // A stopped queue tries nothing, so `merge_ready` gives every builder the stop reason.
        if stopped.is_none() {
            let guard = self.lock_store()?;
            for q in &queued {
                let told = guard.get_meta(&format!("merge_failed:{}", q.name))?;
                if told.as_deref() == Some(q.tip.as_str()) {
                    let why = format!("commit {} did not merge into the root", short(&q.tip));
                    failed.push((q.name.clone(), why));
                }
            }
        }
        let builders = queued
            .into_iter()
            .map(|q| status_of(q, stopped.as_ref().map(|s| s.1.as_str()), &failed))
            .collect();
        Ok(report(stopped, builders))
    }

    /// Why the queue must not merge now: the root is detached, on a branch other than the one the
    /// run started on, or on history that does not hold the commit the run started from. A run
    /// with no branch recorded (it started detached, or was stored before branches were
    /// recorded) takes the first branch found checked out that holds its starting commit, and
    /// records it only when `record` is set.
    fn off_base_branch(
        &self,
        root: &Path,
        record: bool,
    ) -> Result<Option<(StopReason, String)>, BrokerError> {
        let (base_branch, base_sha) = {
            let guard = self.lock_store()?;
            (
                guard.get_meta(BASE_BRANCH_META_KEY)?,
                guard.get_meta("base_sha")?,
            )
        };
        let Some(current) = git::current_branch(root) else {
            return Ok(Some((
                StopReason::Detached { base: base_branch },
                "the repository root has a detached HEAD, so the merge queue merged nothing; check out the branch this run's work belongs on there".to_owned(),
            )));
        };
        if let Some(base) = base_branch.as_deref().filter(|b| *b != current) {
            return Ok(Some((
                StopReason::OtherBranch {
                    current: current.clone(),
                    base: base.to_owned(),
                },
                format!(
                    "the repository root is on branch '{current}', not '{base}' where this run started, so the merge queue merged nothing; check out '{base}' there"
                ),
            )));
        }
        if let Some(start) = base_sha.filter(|s| !git::is_ancestor(root, s, "HEAD")) {
            // Only on the run's own branch does a missing start mean rewritten history; with no
            // branch recorded, the root is simply on a branch the run's work does not belong on.
            let reason = if base_branch.is_some() {
                StopReason::HistoryChanged
            } else {
                StopReason::StartNotHere {
                    current: current.clone(),
                }
            };
            return Ok(Some((
                reason,
                format!(
                    "branch '{current}' in the repository root does not contain commit {} where this run started, so the merge queue merged nothing; check out the run's branch there",
                    short(&start)
                ),
            )));
        }
        if record && base_branch.is_none() {
            self.lock_store()?
                .set_meta(BASE_BRANCH_META_KEY, &current)?;
        }
        Ok(None)
    }

    /// Every live builder with its own worktree, in the order they were added.
    fn queued(&self, root: &Path) -> Result<Vec<Queued>, BrokerError> {
        Ok(queued_from(
            root,
            &self.queue_tips()?,
            &self.get_verification_ledger()?,
            &self.get_tickets()?,
            self.list_members()?,
        ))
    }

    /// Merges `q`'s tip into the root. On failure the root is as it was and the reason is returned.
    fn merge_one(&self, root: &Path, q: &Queued) -> Result<Option<Vec<Queued>>, String> {
        let tip = short(&q.tip);
        let ticket = q.ticket.as_deref().unwrap_or("no ticket");
        let msg = format!(
            "Merge @{} ({ticket}) at {tip} via the swarm merge queue",
            q.name
        );
        let branch = git::current_branch(root).unwrap_or_else(|| "HEAD".to_owned());
        // The fence that counts is on what lands: whatever history the commit carries, merging
        // it may change only the builder's own paths. The merge runs only once that has been
        // read, so if it cannot be read (a conflict included) that error is the reason.
        let outside = if q.owned_paths.is_empty() {
            Ok(Vec::new())
        } else {
            let specs = self
                .list_pdd_specs()
                .map(|all| super::broker_checks::specs_for_member(all, &q.name, RoleId::Builder))
                .unwrap_or_default();
            let exempt = exempt_locked_spec_paths_for_merge(root, &q.tip, &specs);
            git::merge_would_change(root, &q.tip).map(|changed| {
                let effective: Vec<String> = if exempt.is_empty() {
                    changed
                } else {
                    changed
                        .into_iter()
                        .filter(|path| !exempt.contains(path))
                        .collect()
                };
                verify_owned_paths(&q.owned_paths, &effective)
                    .into_iter()
                    .map(|finding| finding.path)
                    .collect::<Vec<String>>()
            })
        };
        let merged = outside.and_then(|outside| {
            if outside.is_empty() {
                return git::merge_branch(root, &q.tip, &msg);
            }
            Err(git::GitError::CommandFailed {
                cmd: "git merge".to_owned(),
                stderr: format!(
                    "{OUTSIDE_OWNED_PATHS} @{}'s owned paths: {}",
                    q.name,
                    outside.join(", ")
                ),
            })
        });
        match merged {
            Ok(head) => {
                let updated = self.after_merge(root, q, &head).ok();
                let _ = self.post_message(
                    &queue_sender(),
                    q.channel.as_deref(),
                    &format!(
                        "@coordinator Merge queue: merged builder {}'s commit {tip} (ticket {ticket}) into {branch} at {}.",
                        q.name,
                        short(&head)
                    ),
                );
                Ok(updated)
            }
            Err(e) => {
                let full = match e {
                    git::GitError::CommandFailed { stderr, .. } => stderr,
                    other => other.to_string(),
                };
                // Git's reason, plus the file names it lists on the tab-indented lines below it.
                let lines: Vec<&str> = full.lines().collect();
                let at = lines
                    .iter()
                    .position(|l| {
                        let l = l.trim();
                        l.starts_with("CONFLICT")
                            || l.starts_with("error")
                            || l.starts_with("fatal")
                    })
                    .or_else(|| lines.iter().position(|l| !l.trim().is_empty()));
                let cause = at.map_or("git gave no reason", |i| lines[i].trim());
                let names: Vec<&str> = at.map_or_else(Vec::new, |i| {
                    lines[i + 1..]
                        .iter()
                        .take_while(|l| l.starts_with('\t'))
                        .map(|l| l.trim())
                        .collect()
                });
                let first = format!("{cause} {}", names.join(", "));
                let reason = format!("commit {tip} did not merge into {branch}: {}", first.trim());
                // The advice goes by git's own words, never by a file name that follows them.
                let _ = self.post_failure_once(q, &reason, advice(cause));
                Err(reason)
            }
        }
    }

    /// Records the queue's merge commit, sets `merged_sha` on a ticket this merge completed,
    /// and returns the refreshed queue snapshot so `merge_ready` avoids redundant git tip scans.
    fn after_merge(&self, root: &Path, q: &Queued, head: &str) -> Result<Vec<Queued>, BrokerError> {
        if head != q.tip {
            self.update_verification_ledger(|l| l.queue_merges.push(head.to_owned()))?;
        }
        let members = self.list_members()?;
        let tips = self.queue_tips_for(&members)?;
        let ledger = self.get_verification_ledger()?;
        let mode = self.get_workflow_mode()?;
        let tickets = {
            let guard = self.lock_store()?;
            let mut tickets = Self::tickets_in(&guard, mode)?;
            let mut changed = false;
            for t in &mut tickets {
                if Some(&t.id) == q.ticket.as_ref()
                    && t.merged_sha.is_none()
                    && ticket_merged(t, &tips, &ledger)
                {
                    t.merged_sha = Some(head.to_owned());
                    changed = true;
                }
            }
            if changed {
                Self::save_tickets_in(&guard, &tickets)?;
            }
            tickets
        };
        Ok(queued_from(root, &tips, &ledger, &tickets, members))
    }

    /// Tells the builder once per tip that it did not merge and what to do.
    fn post_failure_once(&self, q: &Queued, reason: &str, advice: &str) -> Result<(), BrokerError> {
        let key = format!("merge_failed:{}", q.name);
        let told = self.lock_store()?.get_meta(&key)?;
        if told.as_deref() == Some(q.tip.as_str()) {
            return Ok(());
        }
        self.post_message(
            &queue_sender(),
            q.channel.as_deref(),
            &format!(
                "@{} Merge queue: {reason}. The repository root is unchanged. {advice}",
                q.name
            ),
        )?;
        // Recorded only once the builder has been told, so a post that failed is tried again.
        self.lock_store()?.set_meta(&key, &q.tip)?;
        Ok(())
    }
}

/// Every live builder in `members` with its own worktree, in the order they were added.
fn queued_from(
    root: &Path,
    tips: &[BuilderTip],
    ledger: &VerificationLedger,
    tickets: &[Ticket],
    members: Vec<MemberRecord>,
) -> Vec<Queued> {
    let mut out = Vec::new();
    for m in members {
        let own_worktree = Path::new(&m.workspace_path) != root;
        let Some(tip) = tips.iter().find(|t| t.name == m.name) else {
            continue;
        };
        let (true, true, Some(sha)) = (own_worktree, tip.live, tip.tip.clone()) else {
            continue;
        };
        let ticket = ticket_of(tickets, &m.name);
        let waiting_on = ticket.map_or_else(Vec::new, |t| {
            t.depends_on
                .iter()
                .filter(|d| {
                    // Once a ticket's work has landed, later commits on it hold nobody up.
                    !tickets.iter().any(|x| {
                        x.id == **d && (x.merged_sha.is_some() || ticket_merged(x, tips, ledger))
                    })
                })
                .cloned()
                .collect()
        });
        out.push(Queued {
            approved: latest_word(ledger, tips, Some(&m.name), Some(&sha))
                .is_some_and(|w| w.passed),
            name: m.name,
            channel: m.channels.first().map(|c| c.as_str().to_owned()),
            ticket: ticket.map(|t| t.id.clone()),
            owned_paths: m.owned_paths,
            tip: sha,
            merged: tip.merged,
            waiting_on,
        });
    }
    out
}

/// How the refusal of a commit that would change files outside its builder's paths begins.
pub(super) const OUTSIDE_OWNED_PATHS: &str = "error: merging it would change files outside";

/// The advice for a clash with newer work, the one cause a rebase fixes.
pub(super) const REBASE_ADVICE: &str = "Rebase your branch onto the root's HEAD, run the full check, commit, and ask your reviewer to sign off again.";

/// What to do about a commit that did not merge, from the first line of the cause. Only a clash
/// with newer work is fixed by rebasing; the other causes are not in the builder's branch, and
/// rebasing for them would send the builder round the same refusal again. A line that begins
/// `@coordinator` is what wakes the coordinator.
fn advice(cause: &str) -> &'static str {
    if cause.starts_with(OUTSIDE_OWNED_PATHS) {
        "Take those changes out, commit, and ask your reviewer to sign off again; or, if they belong to your task:\n@coordinator add those paths to this builder with `swarm` action `own`, then call `swarm` with action `merge`, which tries the same commit again."
    } else if cause.starts_with("CONFLICT")
        || cause.starts_with("fatal: Not possible to fast-forward")
    {
        REBASE_ADVICE
    } else {
        "Rebasing will not fix this: something in the repository root that is not part of this run is in the way.\n@coordinator do not delete or overwrite it. Have the builder use another path, or ask the owner to move it and then call `swarm` with action `merge`, which tries the same commit again."
    }
}

/// A ticket's work has landed once at least one of its builders has an approved current commit in
/// the root's HEAD and every live builder on it does (the finish gate's rule for a builder). A
/// builder with no commits yet, or killed with nothing merged, lands nothing.
pub(super) fn ticket_merged(
    ticket: &Ticket,
    tips: &[BuilderTip],
    ledger: &VerificationLedger,
) -> bool {
    let landed = |t: &BuilderTip| {
        t.merged
            && latest_word(ledger, tips, Some(&t.name), t.tip.as_deref()).is_some_and(|w| w.passed)
    };
    let mine = || tips.iter().filter(|t| ticket.builders.contains(&t.name));
    mine().any(landed) && mine().all(|t| !t.live || landed(t))
}

fn status_of(q: Queued, stopped: Option<&str>, failed: &[(MemberName, String)]) -> MergeStatus {
    let tip = short(&q.tip);
    let (status, detail) = if q.merged {
        // A stopped queue's root may be off the run's branch, where the commit is.
        let detail = if stopped.is_some() {
            format!("its commit {tip} is already merged")
        } else {
            format!("its commit {tip} is in the root's HEAD")
        };
        ("merged", detail)
    } else if !q.approved {
        (
            "not_approved",
            format!("no standing approval at its current commit {tip}"),
        )
    } else if let Some((_, reason)) = failed.iter().find(|(n, _)| *n == q.name) {
        ("failed", reason.clone())
    } else if !q.waiting_on.is_empty() {
        (
            "waiting",
            format!(
                "approved at {tip}, waiting on ticket(s) {} to merge first",
                q.waiting_on.join(", ")
            ),
        )
    } else if let Some(why) = stopped {
        ("failed", why.to_owned())
    } else {
        (
            "ready",
            format!("approved at {tip}, next for the merge queue"),
        )
    };
    MergeStatus {
        builder: q.name,
        ticket: q.ticket,
        status,
        detail,
    }
}

fn report(stopped: Option<(StopReason, String)>, builders: Vec<MergeStatus>) -> MergeReport {
    let (stop_reason, stopped) = stopped.map_or((None, None), |(r, s)| (Some(r), Some(s)));
    MergeReport {
        stopped,
        stop_reason,
        builders,
    }
}

/// Paths introduced by a locked PDD spec (either ancestor or cherry-picked onto `tip`) whose blob
/// at `tip` is byte-identical to its blob at `lock_commit`, so `merge_one` exempts untouched
/// locked-spec files from the builder's `owned_paths` fence while still refusing any tampered file.
fn exempt_locked_spec_paths_for_merge(
    root: &Path,
    tip: &str,
    locked_specs: &[PddSpec],
) -> BTreeSet<String> {
    let mut exempt = BTreeSet::new();
    for spec in locked_specs {
        let Some(lock_commit) = spec
            .locked_commit
            .as_deref()
            .filter(|sha| !sha.trim().is_empty())
        else {
            continue;
        };
        let spec_on_branch = git::is_ancestor(root, lock_commit, tip)
            || git::is_cherry_picked(root, lock_commit, tip);
        if !spec_on_branch {
            continue;
        }
        let Some(mb) = git::merge_base(root, "HEAD", lock_commit) else {
            continue;
        };
        let Ok(spec_introduced) = git::committed_diff_files(root, &mb, lock_commit) else {
            continue;
        };
        for path in spec_introduced {
            if git::blob_oid_at(root, tip, &path) == git::blob_oid_at(root, lock_commit, &path) {
                exempt.insert(path);
            }
        }
    }
    exempt
}

fn short(sha: &str) -> &str {
    sha.get(..8).unwrap_or(sha)
}

fn queue_sender() -> MemberName {
    MemberName::parse_any(MERGE_QUEUE_SENDER).unwrap_or_else(|_| MemberName::coordinator())
}

#[cfg(test)]
mod tests {
    use super::advice;

    #[test]
    fn only_gits_own_refusal_to_fast_forward_gets_the_rebase_advice() {
        let rebase = "Rebase your branch";
        assert!(advice("fatal: Not possible to fast-forward, aborting.").starts_with(rebase));
        let names_a_file = "error: unable to unlink old 'fast-forward.txt': Permission denied";
        assert!(advice(names_a_file).starts_with("Rebasing will not fix this"));
    }
}
