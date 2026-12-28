//! Build stage: `@builder` turn -> hub `commit_worktree` -> path fence -> fast check ->
//! commit-pinned, cross-family `@verifier(DiffReview)`.

use std::fmt::Write as _;
use std::sync::Arc;

use std::collections::BTreeMap;
use std::path::Path;
use swarm_core::ids::{CommitSha, MemberName, TicketId};
use swarm_core::paths::{verify_builder_paths, verify_protected_check_paths};
use swarm_core::ports::Fault;
use swarm_core::scheduler::{
    CoordinatorException, DiffReviewFollowup, SchedulerAction, SchedulerEvent,
};
use swarm_core::spec::{SpecRecord, SpecState};
use swarm_core::ticket::{Ticket, TicketState};
use swarm_core::types::{Rigour, RoleId, VerifierLens};

use swarm_git::tree::{changed_files_between, compute_code_tree_oid, hash_spec_files};

use crate::context::{RunCtx, hub_actor};
use crate::error::EngineError;
use crate::prompts::{
    BuildReply, DiffReviewReply, SUBMIT_BUILD, SUBMIT_DIFF_SIGNOFF, parse_reply, reply_contract,
};
use crate::review_batches::{format_diff_review_batch_prompt, run_verifier_batches};
use crate::review_contract;
use crate::review_input::ReviewPacket;
use crate::scenario_check::verify_ticket_scenario_tests;
use crate::supervisor::TurnSpec;
use crate::time::{now_utc, scoped_name};
use crate::wiring_check::{format_wiring_audit, scan_unwired_public_symbols};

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
    let mut brief = review_contract::compose_ticket_contract_prompt(&snap, &ticket);
    let enforce_scenarios = matches!(snap.rigour, Rigour::Standard | Rigour::Formal)
        && !ticket.acceptance_scenarios.is_empty();
    let step = SchedulerAction::DispatchBuilder {
        ticket_id: ticket_id.clone(),
    };
    let mut turn = TurnSpec::new(member.clone(), RoleId::Builder, worktree.clone(), step);
    let existing = snap
        .characterization()
        .map(|tests| tests.keys().cloned().collect::<Vec<_>>());
    let paths = locked
        .as_ref()
        .map(|s| s.test_paths.as_slice())
        .or(existing.as_deref());
    apply_locked_tests(&mut turn, &mut brief, paths);
    if let Some(spec) = &locked {
        turn.avoid_family = ctx.member_family(&spec.author).await?;
    }
    turn.ticket_id = Some(ticket_id.clone());
    let contract_example = if enforce_scenarios {
        r#"{"summary": "what changed and why", "scenario_tests": [{"scenario": "<exact scenario>", "test": "<test symbol>"}]}"#
    } else {
        r#"{"summary": "what changed and why"}"#
    };
    turn.contract = reply_contract(SUBMIT_BUILD, contract_example);
    let mut violations = Vec::new();
    let mut scenario_errors = Vec::new();
    for round in 0..=MAX_FENCE_RETRIES {
        turn.brief.clone_from(&brief);
        if round > 0 {
            append_build_feedback(&mut turn.brief, &violations, &scenario_errors);
        }
        let Some(reply) = ctx.run_turn(&turn).await? else {
            return Ok(());
        };
        let parsed =
            parse_reply::<BuildReply>(reply.submission.as_ref(), &reply.text).unwrap_or_default();
        let summary = parsed.summary;
        let message = format!(
            "build({ticket_id}): {}",
            summary.lines().next().unwrap_or("")
        );
        let head = ctx.commit_or_head(&worktree, &member, &message).await?;
        violations = fence(ctx, &ticket, locked.as_ref(), &head).await?;
        if !violations.is_empty() {
            scenario_errors.clear();
            let body = format!("path fence: {}", violations.join("; "));
            ctx.feedback(member.as_str(), &body).await;
            continue;
        }
        if enforce_scenarios
            && let Err(errs) = check_build_scenarios(
                ctx,
                &ticket,
                locked.as_ref(),
                &worktree,
                &head,
                &parsed.scenario_tests,
            )
            .await?
        {
            scenario_errors = errs;
            let body = format!("scenario traceability: {}", scenario_errors.join("; "));
            ctx.feedback(member.as_str(), &body).await;
            continue;
        }
        ctx.send(SchedulerEvent::BuilderCommitted {
            ticket_id: ticket_id.clone(),
            builder: member,
            commit_sha: head,
            handoff_summary: non_empty_summary(&summary),
        });
        return Ok(());
    }
    let exception = if violations.is_empty() {
        CoordinatorException::SpecDispute {
            ticket_id: ticket_id.clone(),
            evidence: format!("scenario traceability: {}", scenario_errors.join("; ")),
        }
    } else {
        CoordinatorException::FenceExpansionRequested {
            ticket_id: ticket_id.clone(),
            requested_paths: violations,
        }
    };
    ctx.send(SchedulerEvent::CoordinatorExceptionRaised(exception));
    Ok(())
}

fn apply_locked_tests(turn: &mut TurnSpec, brief: &mut String, locked: Option<&[String]>) {
    turn.has_locked_spec = locked.is_some();
    if let Some(paths) = locked {
        let _ = write!(
            brief,
            "\n## Locked spec tests (make them pass; never edit them)\n- {}\n",
            paths.join("\n- ")
        );
    }
}

fn append_build_feedback(brief: &mut String, violations: &[String], scenario_errors: &[String]) {
    if !violations.is_empty() {
        let _ = write!(
            brief,
            "\n## Path fence rejected your last commit\nRevert these changes:\n- {}\n",
            violations.join("\n- ")
        );
    }
    if !scenario_errors.is_empty() {
        let _ = write!(
            brief,
            "\n## Scenario test traceability rejected your last submission\n\
             Map every acceptance scenario to a real, non-hollow test on disk:\n- {}\n",
            scenario_errors.join("\n- ")
        );
    }
}

async fn check_build_scenarios(
    ctx: &RunCtx,
    ticket: &Ticket,
    locked: Option<&SpecRecord>,
    worktree: &Path,
    head: &CommitSha,
    refs: &[swarm_core::scenario_trace::ScenarioTestRef],
) -> Result<Result<(), Vec<String>>, EngineError> {
    // Extraction is verified against the same pinned, pre-existing suite
    // before and after. Its test symbols must come from that suite alone.
    if let Some(tests) = ctx.snap().characterization() {
        return Ok(verify_ticket_scenario_tests(
            worktree,
            &tests.keys().cloned().collect::<Vec<_>>(),
            &ticket.acceptance_scenarios,
            refs,
        ));
    }
    let from = ticket_diff_base(ctx, ticket, head).await?;
    let mut candidates =
        changed_files_between(ctx.repo_path(), from.as_str(), head.as_str()).await?;
    if let Some(spec) = locked {
        candidates.extend(spec.test_paths.iter().cloned());
    }
    Ok(verify_ticket_scenario_tests(
        worktree,
        &candidates,
        &ticket.acceptance_scenarios,
        refs,
    ))
}

fn non_empty_summary(summary: &str) -> Option<String> {
    let trimmed = summary.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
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
    let label = format!("fast-{ticket_id}");
    let outcome =
        crate::final_checks::in_check_worktree(ctx, &label, commit, |worktree| async move {
            let check = ctx.check_ctx(&worktree, commit).await?;
            if uncached {
                ctx.checks.cache().invalidate(
                    &check.code_tree_oid,
                    &swarm_core::gates::ProofKind::FastCheck,
                );
            }
            Ok(ctx.checks.run_fast_check(&check).await?)
        })
        .await?;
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
        ctx.base_sha.as_str(),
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
    let mut ticket_prompt = review_contract::compose_diff_review_context(&ctx.goal, &snap, &ticket);
    let is_leaf = !snap
        .tickets
        .iter()
        .any(|t| t.state != TicketState::Cancelled && t.depends_on.contains(&ticket.id));
    let has_wiring = ticket.wiring.iter().any(|w| !w.trim().is_empty());
    if is_leaf || has_wiring {
        let findings = scan_unwired_public_symbols(
            repo,
            from.as_str(),
            commit.as_str(),
            &ctx.config.review.generated_patterns,
        )
        .await;
        if let Some(audit) = format_wiring_audit(&findings, 30) {
            let _ = write!(ticket_prompt, "\n{audit}");
        }
    }
    let Some((approved, summary)) =
        run_diff_review_batches(ctx, &mut turn, &ticket_prompt, commit, &packet, followup).await?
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
    ticket_prompt: &str,
    commit: &CommitSha,
    packet: &ReviewPacket,
    followup: Option<DiffReviewFollowup>,
) -> Result<Option<(bool, String)>, EngineError> {
    let manifest = packet.format_manifest();
    let c = commit.as_str();
    let Some(outcome) = run_verifier_batches::<DiffReviewReply, _, _, _>(
        ctx,
        turn,
        packet,
        followup,
        MAX_DIFF_COVERAGE_FOLLOWUPS,
        |b, i, n| format_diff_review_batch_prompt(ticket_prompt, c, &manifest, b, i, n, None),
        |b, i, n, m| format_diff_review_batch_prompt(ticket_prompt, c, &manifest, b, i, n, Some(m)),
        |reply| (reply.reviewed_files.as_slice(), reply.approved),
    )
    .await?
    else {
        return Ok(None);
    };
    if let Some(reply) = outcome.last_reply {
        if !reply.approved {
            return Ok(Some((false, reply.summary)));
        }
        if !outcome.unreviewed.is_empty() {
            return Ok(Some((
                false,
                format!(
                    "incomplete diff review: unreviewed hand-written file(s): {}",
                    outcome.unreviewed.join(", ")
                ),
            )));
        }
        return Ok(Some((true, reply.summary)));
    }
    if packet.hand_written.is_empty() {
        return Ok(Some((true, String::new())));
    }
    Ok(Some((
        false,
        "incomplete diff review: no verifier reply recorded".to_owned(),
    )))
}

#[cfg(test)]
#[path = "flow_build_tests.rs"]
mod tests;
