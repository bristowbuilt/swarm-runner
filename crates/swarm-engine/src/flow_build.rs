//! Build stage: `@builder` turn -> hub `commit_worktree` -> path fence -> fast check ->
//! commit-pinned, cross-family `@verifier(DiffReview)`.

use std::fmt::Write as _;
use std::sync::Arc;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use swarm_core::council::ReviewCoverage;
use swarm_core::ids::{CommitSha, MemberName, TicketId};
use swarm_core::paths::{verify_builder_paths, verify_protected_check_paths};
use swarm_core::ports::Fault;
use swarm_core::scheduler::{
    CoordinatorException, DiffReviewFollowup, SchedulerAction, SchedulerEvent,
};
use swarm_core::spec::{SpecRecord, SpecState};
use swarm_core::ticket::{Ticket, compose_ticket_prompt};
use swarm_core::types::{RoleId, VerifierLens};

use swarm_git::tree::{changed_files_between, compute_code_tree_oid, hash_spec_files};

use crate::context::{RunCtx, hub_actor};
use crate::error::EngineError;
use crate::prompts::{
    BuildReply, DiffReviewReply, SUBMIT_BUILD, SUBMIT_DIFF_SIGNOFF, parse_reply, reply_contract,
};
use crate::review_input::{
    MAX_REVIEW_BATCH_BYTES, ReviewPacket, record_turn_coverage, run_parsed_with_step,
};
use crate::supervisor::TurnSpec;
use crate::time::{now_utc, scoped_name};

/// Corrective builder turns after a path-fence rejection before @coordinator is woken.
const MAX_FENCE_RETRIES: usize = 2;
/// Bounded follow-up turns for a ticket diff verifier that left hand-written files unreviewed.
const MAX_DIFF_COVERAGE_FOLLOWUPS: usize = 2;

pub(crate) fn builder_name(ticket: &TicketId) -> Result<MemberName, EngineError> {
    Ok(MemberName::parse(&scoped_name("build", ticket.as_str()))?)
}

fn locked_spec(ctx: &RunCtx, ticket: &TicketId) -> Option<SpecRecord> {
    ctx.snap()
        .specs
        .into_iter()
        .rev()
        .find(|s| &s.ticket_id == ticket && s.state == SpecState::Locked)
}

/// `DispatchBuilder`: build until the change passes the path fence, then `BuilderCommitted`.
pub(crate) async fn build(ctx: &Arc<RunCtx>, ticket_id: &TicketId) -> Result<(), EngineError> {
    let snap = ctx.snap();
    let ticket = ctx.ticket(ticket_id)?;
    let locked = locked_spec(ctx, ticket_id);
    // A fresh worktree (first build, or after a retry) starts on the locked spec commit.
    let start = locked
        .as_ref()
        .map(|s| s.commit_sha.clone())
        .or_else(|| ticket.base_sha.clone());
    let worktree = ctx.ticket_worktree(ticket_id, start.as_ref()).await?;
    let member = builder_name(ticket_id)?;
    let mut brief = compose_ticket_prompt(&ticket, &snap.tickets);
    if let Some(spec) = &locked {
        let _ = write!(
            brief,
            "\n## Locked spec tests (make them pass; never edit them)\n- {}\n",
            spec.test_paths.join("\n- ")
        );
    }
    let step = SchedulerAction::DispatchBuilder {
        ticket_id: ticket_id.clone(),
    };
    let mut turn = TurnSpec::new(member.clone(), RoleId::Builder, worktree.clone(), step);
    turn.ticket_id = Some(ticket_id.clone());
    turn.contract = reply_contract(SUBMIT_BUILD, r#"{"summary": "what changed and why"}"#);
    let mut violations = Vec::new();
    for round in 0..=MAX_FENCE_RETRIES {
        turn.brief.clone_from(&brief);
        if round > 0 {
            let _ = write!(
                turn.brief,
                "\n## Path fence rejected your last commit\nRevert these changes:\n- {}\n",
                violations.join("\n- ")
            );
        }
        let Some(reply) = ctx.run_turn(&turn).await? else {
            return Ok(());
        };
        let summary = parse_reply::<BuildReply>(reply.submission.as_ref(), &reply.text)
            .map(|r| r.summary)
            .unwrap_or_default();
        let message = format!(
            "build({ticket_id}): {}",
            summary.lines().next().unwrap_or("")
        );
        let head = ctx.commit_or_head(&worktree, &member, &message).await?;
        violations = fence(ctx, &ticket, locked.as_ref(), &head).await?;
        if violations.is_empty() {
            ctx.send(SchedulerEvent::BuilderCommitted {
                ticket_id: ticket_id.clone(),
                builder: member,
                commit_sha: head,
            });
            return Ok(());
        }
        let body = format!("path fence: {}", violations.join("; "));
        ctx.feedback(member.as_str(), &body).await;
    }
    ctx.send(SchedulerEvent::CoordinatorExceptionRaised(
        CoordinatorException::FenceExpansionRequested {
            ticket_id: ticket_id.clone(),
            requested_paths: violations,
        },
    ));
    Ok(())
}

/// Where the ticket's own changes start: its merge base with the run-root head (so siblings
/// merged into a retargeted ticket are not counted as its changes), else the ticket base.
async fn ticket_diff_base(
    ctx: &RunCtx,
    ticket: &Ticket,
    head: &CommitSha,
) -> Result<CommitSha, EngineError> {
    let fallback = ticket
        .base_sha
        .clone()
        .unwrap_or_else(|| ctx.base_sha.clone());
    diff_base(
        ctx.repo_path(),
        head,
        ctx.snap().run_root_head.as_ref(),
        fallback,
    )
    .await
}

async fn diff_base(
    repo: &Path,
    head: &CommitSha,
    run_root_head: Option<&CommitSha>,
    fallback: CommitSha,
) -> Result<CommitSha, EngineError> {
    Ok(match run_root_head {
        Some(run_head) => crate::gitx::merge_base(repo, head, run_head)
            .await?
            .unwrap_or(fallback),
        None => fallback,
    })
}

/// Path-fence violations of `head` (empty = clean): files outside `owned_paths`, any locked
/// spec file changed or deleted, or no change at all.
async fn fence(
    ctx: &RunCtx,
    ticket: &Ticket,
    locked: Option<&SpecRecord>,
    head: &CommitSha,
) -> Result<Vec<String>, EngineError> {
    let repo = ctx.repo_path();
    let from = ticket_diff_base(ctx, ticket, head).await?;
    let changed = changed_files_between(repo, from.as_str(), head.as_str()).await?;
    let locked_paths = locked.map(|s| s.test_paths.clone()).unwrap_or_default();
    let current = hash_spec_files(repo, head.as_str(), &locked_paths).await?;
    // Only a locked spec file whose blob is unchanged is the author's, not the builder's.
    let intact = |path: &String| {
        locked.is_some_and(|s| {
            s.locked_hashes
                .get(path)
                .is_some_and(|h| current.get(path).map(CommitSha::as_str) == Some(h.as_str()))
        })
    };
    let candidate: Vec<String> = changed.into_iter().filter(|p| !intact(p)).collect();
    if candidate.is_empty() {
        return Ok(vec![
            "no code changes: the ticket head changes nothing".to_owned(),
        ]);
    }
    let mut violations: Vec<String> =
        verify_builder_paths(&candidate, &ticket.owned_paths, &locked_paths)
            .err()
            .unwrap_or_default()
            .iter()
            .map(ToString::to_string)
            .collect();
    if let Err(errs) = verify_protected_check_paths(&candidate, &ctx.protected_check_paths) {
        violations.extend(errs.iter().map(ToString::to_string));
    }
    // A deleted spec file may not show in the diff (the spec commit came after the base).
    if let Some(spec) = locked {
        let hashes: BTreeMap<String, String> = current
            .into_iter()
            .map(|(path, oid)| (path, String::from(oid)))
            .collect();
        if let Err(broken) = spec.verify_locked_hashes(&hashes) {
            violations.extend(broken.into_iter().map(|p| format!("locked spec file {p}")));
        }
    }
    Ok(violations)
}

/// `RunFastCheck`: the jigs' fast mode on the ticket head (invalidating the cache first when
/// `uncached` is requested by an explicit `RerunStep`).
pub(crate) async fn fast_check(
    ctx: &Arc<RunCtx>,
    ticket_id: &TicketId,
    commit: &CommitSha,
    uncached: bool,
) -> Result<(), EngineError> {
    let worktree = ctx.ticket_worktree(ticket_id, Some(commit)).await?;
    let check = ctx.check_ctx(&worktree, commit).await?;
    if uncached {
        ctx.checks.cache().invalidate(
            &check.code_tree_oid,
            &swarm_core::gates::ProofKind::FastCheck,
        );
    }
    let outcome = ctx.checks.run_fast_check(&check).await?;
    // Only a check the code failed is the builder's to fix; one that could not run is the
    // owner's (an environment card).
    if outcome.status.fault() == Some(Fault::Work) {
        let detail = outcome.output_excerpt.as_deref().unwrap_or("");
        let body = format!("fast check failed: {}\n{detail}", outcome.summary);
        ctx.feedback(builder_name(ticket_id)?.as_str(), &body).await;
    }
    ctx.send(SchedulerEvent::FastCheckCompleted {
        ticket_id: ticket_id.clone(),
        commit_sha: commit.clone(),
        code_tree_oid: outcome.code_tree_oid,
        actor: hub_actor()?,
        status: outcome.status,
        summary: outcome.summary,
        output: outcome.output_excerpt,
        duration_ms: outcome.duration_ms,
        env_keys: outcome.env_keys,
        timestamp_utc: now_utc(),
    });
    Ok(())
}

/// `DispatchVerifier(DiffReview)`: a sign-off pinned to `commit`, from another family.
pub(crate) async fn diff_review(
    ctx: &Arc<RunCtx>,
    ticket_id: &TicketId,
    commit: &CommitSha,
    followup: Option<DiffReviewFollowup>,
) -> Result<(), EngineError> {
    let snap = ctx.snap();
    let ticket = ctx.ticket(ticket_id)?;
    let builder = snap
        .ticket_builders
        .get(ticket_id)
        .cloned()
        .ok_or_else(|| EngineError::NotFound(format!("builder of '{ticket_id}'")))?;
    let worktree = ctx.ticket_worktree(ticket_id, Some(commit)).await?;
    let repo = ctx.repo_path();
    let from = ticket_diff_base(ctx, &ticket, commit).await?;
    let packet = ReviewPacket::build(
        repo,
        from.as_str(),
        commit.as_str(),
        &ctx.config.review.generated_patterns,
    )
    .await?;
    let member = MemberName::parse(&scoped_name("review", ticket_id.as_str()))?;
    let step = SchedulerAction::DispatchVerifier {
        ticket_id: ticket_id.clone(),
        lens: VerifierLens::DiffReview,
        commit_sha: commit.clone(),
        followup: followup.clone(),
    };
    let mut turn = TurnSpec::new(member.clone(), RoleId::Verifier, worktree, step);
    turn.lens = Some(VerifierLens::DiffReview);
    turn.ticket_id = Some(ticket_id.clone());
    turn.avoid_family = ctx.member_family(&builder).await?;
    turn.contract = reply_contract(
        SUBMIT_DIFF_SIGNOFF,
        r#"{"approved": true, "summary": "why", "reviewed_files": ["src/x.rs"]}"#,
    );
    let ticket_prompt = compose_ticket_prompt(&ticket, &snap.tickets);
    let Some((approved, summary)) = run_diff_review_batches(
        ctx,
        &mut turn,
        ticket_id,
        &ticket_prompt,
        commit,
        &packet,
        followup,
    )
    .await?
    else {
        return Ok(());
    };

    if !approved {
        let body = format!("diff review rejected {commit}: {summary}");
        ctx.feedback(builder.as_str(), &body).await;
    }
    ctx.send(SchedulerEvent::DiffSignoffSubmitted {
        ticket_id: ticket_id.clone(),
        reviewer: member,
        builder,
        commit_sha: commit.clone(),
        code_tree_oid: compute_code_tree_oid(repo, commit.as_str()).await?,
        approved,
        summary,
        timestamp_utc: now_utc(),
    });
    Ok(())
}

/// Runs batched diff-review turns plus bounded follow-ups for any unreviewed hand-written files.
async fn run_diff_review_batches(
    ctx: &Arc<RunCtx>,
    turn: &mut TurnSpec,
    ticket_id: &TicketId,
    ticket_prompt: &str,
    commit: &CommitSha,
    packet: &ReviewPacket,
    followup: Option<DiffReviewFollowup>,
) -> Result<Option<(bool, String)>, EngineError> {
    let manifest = packet.format_manifest();
    let files_to_review = packet.review_paths();
    let generated_files = packet.generated_paths();
    let mut covered: BTreeSet<String> = followup
        .as_ref()
        .map(|f| f.covered_files.iter().cloned().collect())
        .unwrap_or_default();
    let mut summary = String::new();
    let mut followups = followup.as_ref().map_or(0usize, |f| {
        usize::try_from(f.followup_round)
            .unwrap_or(0)
            .saturating_sub(1)
    });

    if followup.is_none() {
        let batches = packet.batches(MAX_REVIEW_BATCH_BYTES);
        for (idx, batch) in batches.iter().enumerate() {
            let batch_note = if batches.len() > 1 {
                format!(" (batch {} of {})", idx + 1, batches.len())
            } else {
                String::new()
            };
            turn.brief = format!(
                "{ticket_prompt}\n## Commit under review: {commit}{batch_note}\n{manifest}\n\
                 ```diff\n{}```\n\nInclude `reviewed_files` with the exact repo-relative paths of \
                 every hand-written file you reviewed.\n",
                batch.render_diff()
            );
            let Some((ok, next)) =
                run_diff_batch(ctx, turn, &files_to_review, &generated_files, &mut covered).await?
            else {
                return Ok(None);
            };
            summary = next;
            if !ok {
                return Ok(Some((false, summary)));
            }
        }
    }

    loop {
        let missing: Vec<String> = files_to_review
            .iter()
            .filter(|p| !covered.contains(*p))
            .cloned()
            .collect();
        if missing.is_empty() || followups >= MAX_DIFF_COVERAGE_FOLLOWUPS {
            let approved = missing.is_empty();
            if !approved {
                summary = format!(
                    "incomplete diff review: unreviewed hand-written file(s): {}",
                    missing.join(", ")
                );
            }
            return Ok(Some((approved, summary)));
        }
        followups += 1;
        let follow_batches = packet.batches_for_paths(&missing, MAX_REVIEW_BATCH_BYTES);
        for (idx, batch) in follow_batches.iter().enumerate() {
            turn.step = SchedulerAction::DispatchVerifier {
                ticket_id: ticket_id.clone(),
                lens: VerifierLens::DiffReview,
                commit_sha: commit.clone(),
                followup: Some(DiffReviewFollowup {
                    covered_files: covered.iter().cloned().collect(),
                    followup_round: u32::try_from(followups).unwrap_or(u32::MAX),
                }),
            };
            let batch_note = if follow_batches.len() > 1 {
                format!(" (follow-up batch {} of {})", idx + 1, follow_batches.len())
            } else {
                " (follow-up for unreviewed files)".to_owned()
            };
            turn.brief = format!(
                "{ticket_prompt}\n## Commit under review: {commit}{batch_note}\n{manifest}\n\
                 Your previous sign-off missed these hand-written files: {}.\n\
                 Review them below and list them in `reviewed_files`:\n\
                 ```diff\n{}```\n",
                missing.join(", "),
                batch.render_diff()
            );
            let Some((ok, next)) =
                run_diff_batch(ctx, turn, &files_to_review, &generated_files, &mut covered).await?
            else {
                return Ok(None);
            };
            summary = next;
            if !ok {
                return Ok(Some((false, summary)));
            }
        }
    }
}

async fn run_diff_batch(
    ctx: &Arc<RunCtx>,
    turn: &TurnSpec,
    files_to_review: &[String],
    generated_files: &[String],
    covered: &mut BTreeSet<String>,
) -> Result<Option<(bool, String)>, EngineError> {
    let Some((parsed, step_id)) = run_parsed_with_step::<DiffReviewReply>(ctx, turn).await? else {
        return Ok(None);
    };
    let cov = ReviewCoverage::from_submission(
        files_to_review.to_vec(),
        generated_files.to_vec(),
        &parsed.reviewed_files,
    );
    record_turn_coverage(ctx, &step_id, &cov).await?;
    covered.extend(cov.reviewed_files);
    Ok(Some((parsed.approved, parsed.summary)))
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::{Command, Stdio};

    use swarm_core::ids::CommitSha;

    use super::diff_base;

    type R<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn git(dir: &Path, args: &[&str]) -> R<String> {
        let out = Command::new("git")
            .current_dir(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .stdin(Stdio::null())
            .output()?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).into_owned().into());
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    fn commit(dir: &Path, file: &str, msg: &str) -> R<CommitSha> {
        std::fs::write(dir.join(file), msg)?;
        git(dir, &["add", "-A"])?;
        git(dir, &["commit", "-q", "-m", msg])?;
        Ok(CommitSha::parse(&git(dir, &["rev-parse", "HEAD"])?)?)
    }

    /// The ticket merged run-root once (conflict retarget), then a sibling landed: the
    /// ticket's own changes start at the run-root it merged, not at its original base.
    #[tokio::test]
    async fn diff_base_after_a_sibling_merge_is_the_merge_base() -> R {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path();
        git(repo, &["init", "-q", "-b", "run"])?;
        let base = commit(repo, "base.txt", "base")?;
        let first_sibling = commit(repo, "a.txt", "sibling a")?;
        git(repo, &["checkout", "-q", "-b", "ticket", base.as_str()])?;
        commit(repo, "t.txt", "ticket work")?;
        git(repo, &["merge", "-q", "--no-edit", "run"])?;
        let head = commit(repo, "t.txt", "ticket fix")?;
        git(repo, &["checkout", "-q", "run"])?;
        let run_head = commit(repo, "b.txt", "sibling b")?;
        let from = diff_base(repo, &head, Some(&run_head), base.clone()).await?;
        assert_eq!(from, first_sibling);
        let changed = git(repo, &["diff", "--name-only", from.as_str(), head.as_str()])?;
        assert_eq!(changed, "t.txt", "sibling files are not the ticket's");
        assert_eq!(diff_base(repo, &head, None, base.clone()).await?, base);
        Ok(())
    }
}
