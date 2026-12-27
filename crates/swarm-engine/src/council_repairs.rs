//! One pass of a council fix round: each group of related findings gets its own turn and fence
//! check on top of the repairs accepted so far, and no commit is dropped with its worktree.

use swarm_core::council::{
    CouncilFinding, CouncilRound, CouncilStatus, RejectedRepair, RepairFailure, group_findings,
};
use swarm_core::ids::{CommitSha, MemberName, TicketId};
use swarm_core::scheduler::{SchedulerAction, SchedulerEvent};
use swarm_core::types::RoleId;
use swarm_git::keep_rejected;

use crate::actions::evict_member_session;
use crate::context::RunCtx;
use crate::council_fix::{fix_violations, format_fix_brief, format_fix_history};
use crate::error::EngineError;
use crate::merge::locked_spec_paths;
use crate::prompts::{BuildReply, SUBMIT_BUILD, parse_reply, reply_contract};
use crate::supervisor::TurnSpec;
use crate::time::{scoped_name, short_uuid};

/// The repairs a pass has accepted so far: one commit on top of the round's head.
pub(crate) struct Repair {
    pub head: CommitSha,
    pub finding_ids: Vec<u64>,
}

/// The builder, worktree and round of one fix pass.
pub(crate) struct Fixer<'a> {
    ctx: &'a RunCtx,
    round: &'a CouncilRound,
    id: TicketId,
    member: MemberName,
}

impl<'a> Fixer<'a> {
    pub(crate) fn new(ctx: &'a RunCtx, round: &'a CouncilRound) -> Result<Self, EngineError> {
        let id = TicketId::parse(&scoped_name("fix", &round.id))?;
        let member = MemberName::parse(id.as_str())?;
        Ok(Self {
            ctx,
            round,
            id,
            member,
        })
    }

    /// Repairs `confirmed` group by group, adding every accepted repair to `done`. A refused
    /// group is saved, listed in `refused`, and leaves the others alone. `false` when a turn
    /// did not finish (paused, cancelled or failed; already reported).
    pub(crate) async fn repair_groups(
        &self,
        confirmed: &[u64],
        bounce_feedback: Option<&str>,
        done: &mut Repair,
        refused: &mut Vec<String>,
    ) -> Result<bool, EngineError> {
        let snap = self.ctx.snap();
        if let Some((head, finding_ids)) = snap
            .interrupted_repair(&self.round.id)
            .and_then(|a| Some((a.head.clone()?, a.finding_ids.clone())))
        {
            match fix_violations(self.ctx, &self.round.head_sha, &head).await {
                Ok(broken) if broken.is_empty() => *done = Repair { head, finding_ids },
                Ok(broken) => tracing::warn!(%head, ?broken, "interrupted repair not reused"),
                Err(err) => tracing::warn!(%head, %err, "interrupted repair not reused"),
            }
        }
        self.clear_worktree(
            &done.head,
            "the Hub stopped before this repair was finished",
        )
        .await?;
        let mut findings: Vec<&CouncilFinding> = Vec::new();
        for finding in &self.round.findings {
            if !confirmed.contains(&finding.id) || done.finding_ids.contains(&finding.id) {
                continue;
            }
            // A pass that starts over does not repeat what it already gave up on.
            match snap.refused_this_pass(self.round, finding.id) {
                Some(attempt) => {
                    let reason = format!("findings {:?}: {}", attempt.finding_ids, attempt.reason);
                    if !refused.contains(&reason) {
                        refused.push(reason);
                    }
                }
                None => findings.push(finding),
            }
        }
        for group in group_findings(&findings) {
            let Some(head) = self
                .turn(confirmed, &group, bounce_feedback, &done.head)
                .await?
            else {
                return Ok(false);
            };
            let reason = if head == done.head {
                "the fix changed nothing".to_owned()
            } else {
                let broken = fix_violations(self.ctx, &done.head, &head).await?;
                if broken.is_empty() {
                    done.head = head;
                    done.finding_ids.extend(group);
                    continue;
                }
                format!("the fix broke the path fence: {}", broken.join("; "))
            };
            let kept = (head != done.head).then_some(&head);
            self.reject(&group, RepairFailure::Validation, &reason, kept)
                .await?;
            refused.push(format!("findings {group:?}: {reason}"));
            // The next group starts again from the accepted repairs.
            self.remove_worktree().await?;
        }
        Ok(true)
    }

    /// One builder turn on `group` in the fix worktree (created at `start` when missing), and
    /// the commit it leaves.
    async fn turn(
        &self,
        confirmed: &[u64],
        group: &[u64],
        bounce_feedback: Option<&str>,
        start: &CommitSha,
    ) -> Result<Option<CommitSha>, EngineError> {
        let ctx = self.ctx;
        let findings: Vec<&CouncilFinding> = self
            .round
            .findings
            .iter()
            .filter(|f| group.contains(&f.id))
            .collect();
        let worktree = ctx.ticket_worktree(&self.id, Some(start)).await?;
        let step = SchedulerAction::StartCouncilFixRound {
            round_id: self.round.id.clone(),
            confirmed_finding_ids: confirmed.to_vec(),
            head: None,
            bounce_feedback: bounce_feedback.map(ToOwned::to_owned),
        };
        let snap = ctx.snap();
        let non_goals = snap
            .spec_brief
            .as_ref()
            .map(|b| b.non_goals.clone())
            .unwrap_or_default();
        let feedback = snap
            .last_repair_failure(&self.round.id, group)
            .map(|a| a.reason.as_str())
            .or(bounce_feedback);
        let mut turn = TurnSpec::new(self.member.clone(), RoleId::Builder, worktree.clone(), step);
        turn.builder_preamble_only = true;
        turn.has_locked_spec = !locked_spec_paths(&snap).is_empty();
        turn.brief = format_fix_brief(&ctx.goal, &non_goals, &findings, feedback);
        let mut history = ctx.store.list_council_rounds().await?;
        for past in &mut history {
            let landed = past.clone();
            past.findings.retain(|f| snap.was_repaired(&landed, f.id));
        }
        turn.brief
            .push_str(&format_fix_history(&history, &self.round.id, &findings));
        turn.contract = reply_contract(SUBMIT_BUILD, r#"{"summary": "what was fixed"}"#);
        let Some(reply) = ctx.run_turn(&turn).await? else {
            return Ok(None);
        };
        let summary = parse_reply::<BuildReply>(reply.submission.as_ref(), &reply.text)
            .map(|r| r.summary)
            .unwrap_or_default();
        let message = format!(
            "council fix({}): {}",
            self.round.id,
            summary.lines().next().unwrap_or("")
        );
        let head = ctx
            .commit_or_head(&worktree, &self.member, &message)
            .await?;
        Ok(Some(head))
    }

    /// Saves a repair that will not land: its commit under a ref first, then the attempt.
    pub(crate) async fn reject(
        &self,
        finding_ids: &[u64],
        failure: RepairFailure,
        reason: &str,
        head: Option<&CommitSha>,
    ) -> Result<(), EngineError> {
        let rejected = self.keep(finding_ids, failure, reason, head).await?;
        let kept = rejected.recovery_ref.clone();
        let event = SchedulerEvent::CouncilRepairRejected {
            round_id: self.round.id.clone(),
            rejected,
        };
        match self.ctx.submit(event).await {
            // The round was replaced meanwhile. The ref holds the commit; say where.
            Err(EngineError::Core(err)) => {
                tracing::warn!(%err, "rejected repair not recorded on the round");
                if let Some(kept) = kept {
                    let note = format!("A rejected council repair is kept at `{kept}`: {reason}");
                    self.ctx.feedback("owner", &note).await;
                }
                Ok(())
            }
            other => other,
        }
    }

    async fn keep(
        &self,
        finding_ids: &[u64],
        failure: RepairFailure,
        reason: &str,
        head: Option<&CommitSha>,
    ) -> Result<RejectedRepair, EngineError> {
        let recovery_ref = match head {
            Some(head) => {
                let repo = self.ctx.repo_path();
                Some(keep_rejected(repo, &self.ctx.run_id, &self.round.id, head).await?)
            }
            None => None,
        };
        Ok(RejectedRepair {
            finding_ids: finding_ids.to_vec(),
            failure,
            reason: reason.to_owned(),
            head: head.cloned(),
            recovery_ref,
        })
    }

    /// Saves a pass that could not finish: the turn's leftovers, then the accepted repairs the
    /// next pass starts from.
    pub(crate) async fn keep_unfinished(
        &self,
        done: &Repair,
        reason: &str,
    ) -> Result<(), EngineError> {
        self.clear_worktree(&done.head, reason).await?;
        if done.head == self.round.head_sha {
            return Ok(());
        }
        let failure = RepairFailure::Infrastructure;
        self.reject(&done.finding_ids, failure, reason, Some(&done.head))
            .await
    }

    /// Commits and keeps what a stopped turn left in the fix worktree (`None` when that is
    /// only `known` or something already saved).
    async fn leftover(
        &self,
        known: &CommitSha,
        reason: &str,
    ) -> Result<Option<RejectedRepair>, EngineError> {
        let ctx = self.ctx;
        let worktree = ctx.workspaces.builders_dir().join(self.id.as_str());
        if !worktree.exists() {
            return Ok(None);
        }
        let message = format!("council fix({}): unfinished", self.round.id);
        let head = ctx
            .commit_or_head(&worktree, &self.member, &message)
            .await?;
        let saved = |sha: &CommitSha| {
            sha == known
                || *sha == self.round.head_sha
                || ctx.snap().repair_attempts.iter().any(|a| {
                    a.predecessor.is_none()
                        && a.head.as_ref() == Some(sha)
                        && a.recovery_ref.is_some()
                })
        };
        if saved(&head) {
            return Ok(None);
        }
        let failure = RepairFailure::Infrastructure;
        self.keep(&[], failure, reason, Some(&head)).await.map(Some)
    }

    /// Removes the fix worktree after saving any unfinished work in it.
    async fn clear_worktree(&self, known: &CommitSha, reason: &str) -> Result<(), EngineError> {
        match self.leftover(known, reason).await {
            Ok(Some(left)) => {
                self.reject(&[], left.failure, &left.reason, left.head.as_ref())
                    .await?;
            }
            Ok(None) => {}
            Err(err) => self.set_aside(&err).await?,
        }
        self.remove_worktree().await
    }

    /// Git cannot commit the fix worktree (say, a lock left by a killed Hub): moves its files
    /// out of the way, so they are kept and the fix is not stuck on them.
    async fn set_aside(&self, err: &EngineError) -> Result<(), EngineError> {
        let ctx = self.ctx;
        let name = format!("unsaved-{}-{}", self.id, short_uuid(8));
        let aside = ctx.workspaces.run_dir().join(name);
        let worktree = ctx.workspaces.builders_dir().join(self.id.as_str());
        tokio::fs::rename(&worktree, &aside).await?;
        let note = format!(
            "An unfinished council repair could not be committed ({err}). Its files are kept in \
             `{}` until this run is cleaned up.",
            aside.display()
        );
        ctx.feedback("owner", &note).await;
        Ok(())
    }

    pub(crate) async fn remove_worktree(&self) -> Result<(), EngineError> {
        if self.worktree_exists() {
            evict_member_session(self.ctx, &self.member).await;
            self.ctx.workspaces.remove_ticket_worktree(&self.id).await?;
        }
        Ok(())
    }

    fn worktree_exists(&self) -> bool {
        let dir = self.ctx.workspaces.builders_dir();
        dir.join(self.id.as_str()).exists()
    }
}

/// What an aborted fix of a finished run left behind, saved under a ref and ready to record.
/// Call once no task is running, before the builder worktrees are swept.
pub(crate) async fn abandoned_repair(ctx: &RunCtx) -> Option<SchedulerEvent> {
    let round = ctx
        .snap()
        .council
        .filter(|r| r.status == CouncilStatus::Fixing)?;
    let fixer = Fixer::new(ctx, &round).ok()?;
    let reason = "the run ended before this repair was finished";
    match fixer.leftover(&round.head_sha, reason).await {
        Ok(rejected) => Some(SchedulerEvent::CouncilRepairRejected {
            round_id: round.id.clone(),
            rejected: rejected?,
        }),
        Err(err) => {
            tracing::warn!(run = %ctx.run_id, %err, "cannot save the abandoned repair");
            if let Err(err) = fixer.set_aside(&err).await {
                tracing::warn!(run = %ctx.run_id, %err, "cannot set the abandoned repair aside");
            }
            None
        }
    }
}
