//! `CouncilRunner`: blind judges on a `.git`-free export, the Stage-2 trace audit, and the
//! bounded council fix round.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use swarm_core::council::{AuditVerdict, CouncilFinding, CouncilPlan, CouncilRound};
use swarm_core::ids::{CommitSha, MemberName, TicketId, TreeOid};
use swarm_core::paths::{verify_builder_paths, verify_protected_check_paths};
use swarm_core::scheduler::{SchedulerAction, SchedulerEvent};
use swarm_core::spec::SpecState;
use swarm_core::types::{ModelFamily, RoleId, VerifierLens};
use swarm_git::tree::{changed_files_between, hash_spec_files, unified_diff};
use tokio::task::JoinSet;

use crate::context::{RunCtx, clip, lock};
use crate::council_brief::compose_blind_judge_brief;
use crate::error::EngineError;
use crate::flow_build::MAX_DIFF_BYTES;
use crate::merge::{Landing, land, locked_spec_paths};
use crate::prompts::{
    AuditReply, BuildReply, JudgeReply, SUBMIT_AUDIT_VERDICTS, SUBMIT_BLIND_FINDINGS, SUBMIT_BUILD,
    parse_reply, reply_contract,
};
use crate::supervisor::TurnSpec;
use crate::time::{scoped_name, short_uuid};

/// `StartBlindCouncil`: every judge reviews the same export of `head` concurrently. Each
/// judge's turn re-runs as `StartBlindCouncil` for that judge alone, so a judge that faults
/// is re-run without touching its siblings.
pub(crate) async fn start(
    ctx: &Arc<RunCtx>,
    round_id: &str,
    plan: &CouncilPlan,
    judges: Vec<(MemberName, ModelFamily)>,
    head: &CommitSha,
    tree: &TreeOid,
) -> Result<(), EngineError> {
    let export_id = format!("{round_id}-{}", short_uuid(8));
    let export = ctx
        .workspaces
        .export_blind_tree(head.as_str(), &export_id)
        .await?;
    let diff = unified_diff(ctx.repo_path(), ctx.base_sha.as_str(), head.as_str()).await?;
    let brief = Arc::new(compose_blind_judge_brief(ctx, &diff));
    let mut set = JoinSet::new();
    for (judge, family) in judges {
        let (ctx, brief, path) = (
            Arc::clone(ctx),
            Arc::clone(&brief),
            export.path().to_path_buf(),
        );
        let step = SchedulerAction::StartBlindCouncil {
            round_id: round_id.to_owned(),
            plan: plan.clone(),
            judges: vec![(judge.clone(), family.clone())],
            head_sha: head.clone(),
            code_tree_oid: tree.clone(),
        };
        let round_id = round_id.to_owned();
        set.spawn(
            async move { judge_turn(&ctx, &round_id, (judge, family), path, &brief, step).await },
        );
    }
    let mut first_error = None;
    while let Some(joined) = set.join_next().await {
        let result = joined.map_err(|e| EngineError::InvalidInput(format!("judge task: {e}")));
        if let Err(err) = result.and_then(|r| r) {
            first_error.get_or_insert(err);
        }
    }
    export.cleanup().await?;
    first_error.map_or(Ok(()), Err)
}

async fn judge_turn(
    ctx: &RunCtx,
    round_id: &str,
    (judge, family): (MemberName, ModelFamily),
    export: PathBuf,
    brief: &str,
    step: SchedulerAction,
) -> Result<(), EngineError> {
    let active_family = match active_round(ctx, round_id) {
        Some(round) => match round.expected_judges.iter().find(|(m, _)| m == &judge) {
            Some((_, fam)) => fam.clone(),
            // Dropped by the owner ("proceed without this judge") before running.
            None => return Ok(()),
        },
        None => family,
    };
    let mut turn = TurnSpec::new(judge.clone(), RoleId::Verifier, export, step);
    turn.lens = Some(VerifierLens::BlindJudge);
    turn.blinded = true;
    turn.want_family = Some(active_family.clone());
    brief.clone_into(&mut turn.brief);
    turn.contract = reply_contract(
        SUBMIT_BLIND_FINDINGS,
        r#"{"findings": [{"severity": "P1", "file_path": "src/x.rs", "summary": "..."}]}"#,
    );
    let Some(parsed) = ctx.run_turn_parsed::<JudgeReply>(&turn).await? else {
        return Ok(());
    };
    let judge_family = ctx.member_family(&judge).await?.unwrap_or(active_family);
    ctx.send(SchedulerEvent::CouncilJudgeSubmitted {
        round_id: round_id.to_owned(),
        judge,
        judge_family,
        findings: parsed.findings,
    });
    Ok(())
}

fn active_round(ctx: &RunCtx, round_id: &str) -> Option<CouncilRound> {
    ctx.snap().council.filter(|r| r.id == round_id)
}

fn describe(findings: &[&CouncilFinding]) -> String {
    let mut out = String::new();
    for f in findings {
        let _ = writeln!(
            out,
            "- finding {} [{:?}] `{}`: {}",
            f.id, f.severity, f.file_path, f.summary
        );
    }
    out
}

/// `StartTraceAudit`: an auditor who neither built nor judged traces each blocking finding.
/// A finding the auditor skips counts as `Confirmed` (fail safe).
pub(crate) async fn audit(
    ctx: &Arc<RunCtx>,
    round_id: &str,
    finding_ids: &[u64],
) -> Result<(), EngineError> {
    let Some(round) = active_round(ctx, round_id) else {
        return Ok(());
    };
    let findings: Vec<&CouncilFinding> = round
        .findings
        .iter()
        .filter(|f| finding_ids.contains(&f.id))
        .collect();
    let changed = changed_files_between(
        ctx.repo_path(),
        ctx.base_sha.as_str(),
        round.head_sha.as_str(),
    )
    .await?;
    let diff = unified_diff(
        ctx.repo_path(),
        ctx.base_sha.as_str(),
        round.head_sha.as_str(),
    )
    .await?;
    let changed_list = if changed.is_empty() {
        "- (none)".to_owned()
    } else {
        changed
            .iter()
            .map(|p| format!("- `{p}`"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let auditor = MemberName::parse(&scoped_name("audit", round_id))?;
    let worktree = ctx.workspaces.run_root_path().to_path_buf();
    let step = SchedulerAction::StartTraceAudit {
        round_id: round_id.to_owned(),
        finding_ids: finding_ids.to_vec(),
    };
    let mut turn = TurnSpec::new(auditor.clone(), RoleId::Verifier, worktree, step);
    turn.lens = Some(VerifierLens::TraceAudit);
    turn.brief = format!(
        "Run goal:\n{}\n\nBase..HEAD range: {}..{}\n\nChanged files ({}..{}):\n{}\n\nUnified diff ({}..{}):\n```diff\n{}\n```\n\nBlind council findings to trace on the run-root head {}:\n{}",
        ctx.goal.trim(),
        ctx.base_sha,
        round.head_sha,
        ctx.base_sha,
        round.head_sha,
        changed_list,
        ctx.base_sha,
        round.head_sha,
        clip(&diff, MAX_DIFF_BYTES),
        round.head_sha,
        describe(&findings)
    );
    turn.contract = reply_contract(
        SUBMIT_AUDIT_VERDICTS,
        r#"{"verdicts": [{"finding_id": 1, "verdict": "confirmed", "note": "..."}]}"#,
    );
    let Some(parsed) = ctx.run_turn_parsed::<AuditReply>(&turn).await? else {
        return Ok(());
    };
    for id in finding_ids {
        let item = parsed.verdicts.iter().find(|v| v.finding_id == *id);
        ctx.send(SchedulerEvent::CouncilAuditSubmitted {
            round_id: round_id.to_owned(),
            finding_id: *id,
            auditor: auditor.clone(),
            verdict: item.map_or(AuditVerdict::Confirmed, |v| v.verdict),
            note: item.and_then(|v| v.note.clone()),
        });
    }
    Ok(())
}

/// `StartCouncilFixRound`: one builder fixes the confirmed findings in a fresh worktree off
/// the round's head; the fix must pass the path fence (no locked spec file touched, no swarm
/// config) and lands through the speculative merge train like any ticket. With `head` (a fix
/// already made, whose landing check could not run) only the landing runs again. A bounce
/// or error leaves no fix head or worktree behind.
pub(crate) async fn fix(
    ctx: &Arc<RunCtx>,
    round_id: &str,
    confirmed: &[u64],
    head: Option<&CommitSha>,
) -> Result<(), EngineError> {
    let Some(round) = active_round(ctx, round_id) else {
        return Ok(());
    };
    let fix_id = TicketId::parse(&scoped_name("fix", round_id))?;
    let mut fix_head = head.cloned();
    let landed = if let Some(head) = head {
        land_fix(ctx, head).await.map(Some)
    } else {
        if ctx.workspaces.builders_dir().join(fix_id.as_str()).exists() {
            ctx.workspaces.remove_ticket_worktree(&fix_id).await?;
        }
        fix_round(ctx, &round, confirmed, &fix_id, &mut fix_head).await
    };
    let landed = match landed {
        Ok(Some(Landing::Landed(run_root, check))) => {
            ctx.send(SchedulerEvent::CouncilFixMerged {
                round_id: round_id.to_owned(),
                run_root,
                check,
            });
            Ok(true)
        }
        Ok(Some(Landing::Bounced(detail, check))) => {
            ctx.send(SchedulerEvent::CouncilFixBounced {
                round_id: round_id.to_owned(),
                detail,
                head: fix_head.clone(),
                check,
            });
            Ok(false)
        }
        Ok(None) => Ok(false),
        Err(err) => Err(err),
    };
    if !matches!(landed, Ok(true))
        && let Some(head) = &fix_head
    {
        lock(&ctx.fix_heads).retain(|h| h != head);
    }
    if head.is_none()
        && let Err(err) = ctx.workspaces.remove_ticket_worktree(&fix_id).await
    {
        tracing::debug!(%err, "fix worktree cleanup failed");
    }
    landed.map(drop)
}

/// Lands a fix head through the merge train. It counts as reviewed from the moment it lands:
/// the next blind council round reviews it, and must pass before the run completes.
async fn land_fix(ctx: &RunCtx, head: &CommitSha) -> Result<Landing, EngineError> {
    lock(&ctx.fix_heads).push(head.clone());
    land(ctx, head, None).await
}

/// The fix turn, fence and landing; `None` when the turn produced nothing to land.
async fn fix_round(
    ctx: &RunCtx,
    round: &CouncilRound,
    confirmed: &[u64],
    fix_id: &TicketId,
    fix_head: &mut Option<CommitSha>,
) -> Result<Option<Landing>, EngineError> {
    let findings: Vec<&CouncilFinding> = round
        .findings
        .iter()
        .filter(|f| confirmed.contains(&f.id))
        .collect();
    let worktree = ctx.ticket_worktree(fix_id, Some(&round.head_sha)).await?;
    let member = MemberName::parse(fix_id.as_str())?;
    let step = SchedulerAction::StartCouncilFixRound {
        round_id: round.id.clone(),
        confirmed_finding_ids: confirmed.to_vec(),
        head: None,
    };
    let mut turn = TurnSpec::new(member.clone(), RoleId::Builder, worktree.clone(), step);
    turn.brief = format!(
        "Fix these confirmed defects with the smallest correct change (do not edit locked spec \
         test files):\n{}",
        describe(&findings)
    );
    turn.contract = reply_contract(SUBMIT_BUILD, r#"{"summary": "what was fixed"}"#);
    let Some(reply) = ctx.run_turn(&turn).await? else {
        return Ok(None);
    };
    let summary = parse_reply::<BuildReply>(reply.submission.as_ref(), &reply.text)
        .map(|r| r.summary)
        .unwrap_or_default();
    let message = format!(
        "council fix({}): {}",
        round.id,
        summary.lines().next().unwrap_or("")
    );
    let head = ctx.commit_or_head(&worktree, &member, &message).await?;
    if head == round.head_sha {
        let detail = "the fix changed nothing".to_owned();
        return Ok(Some(Landing::Bounced(detail, None)));
    }
    let violations = fix_violations(ctx, &round.head_sha, &head).await?;
    if !violations.is_empty() {
        let detail = format!("the fix broke the path fence: {}", violations.join("; "));
        return Ok(Some(Landing::Bounced(detail, None)));
    }
    *fix_head = Some(head.clone());
    land_fix(ctx, &head).await.map(Some)
}

/// Locked spec files changed or deleted, or swarm config touched, by `from..head`.
async fn fix_violations(
    ctx: &RunCtx,
    from: &CommitSha,
    head: &CommitSha,
) -> Result<Vec<String>, EngineError> {
    let repo = ctx.repo_path();
    let changed = changed_files_between(repo, from.as_str(), head.as_str()).await?;
    let snap = ctx.snap();
    let locked = locked_spec_paths(&snap);
    let mut violations: Vec<String> = verify_builder_paths(&changed, &["**".to_owned()], &locked)
        .err()
        .unwrap_or_default()
        .iter()
        .map(ToString::to_string)
        .collect();
    if let Err(errs) = verify_protected_check_paths(&changed, &ctx.protected_check_paths) {
        violations.extend(errs.iter().map(ToString::to_string));
    }
    let hashes: BTreeMap<String, String> = hash_spec_files(repo, head.as_str(), &locked)
        .await?
        .into_iter()
        .map(|(path, oid)| (path, String::from(oid)))
        .collect();
    for spec in snap.specs.iter().filter(|s| s.state == SpecState::Locked) {
        if let Err(broken) = spec.verify_locked_hashes(&hashes) {
            violations.extend(broken.into_iter().map(|p| format!("locked spec file {p}")));
        }
    }
    Ok(violations)
}
