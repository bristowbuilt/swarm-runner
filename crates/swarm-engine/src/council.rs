//! `CouncilRunner`: blind judges on a `.git`-free export, the Stage-2 trace audit, and the
//! bounded council fix round.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use swarm_core::council::{AuditVerdict, CouncilFinding, CouncilRound};
use swarm_core::ids::{CommitSha, MemberName, TicketId};
use swarm_core::scheduler::{CoordinatorException, SchedulerEvent};
use swarm_core::types::{ModelFamily, RoleId, VerifierLens};
use swarm_git::tree::unified_diff;
use tokio::task::JoinSet;

use crate::context::{RunCtx, clip, lock};
use crate::error::EngineError;
use crate::flow_build::MAX_DIFF_BYTES;
use crate::merge::{Landing, land};
use crate::prompts::{
    AuditReply, BuildReply, JudgeReply, SUBMIT_AUDIT_VERDICTS, SUBMIT_BLIND_FINDINGS, SUBMIT_BUILD,
    parse_reply, reply_contract,
};
use crate::supervisor::TurnSpec;
use crate::time::{scoped_name, short_uuid};

/// `StartBlindCouncil`: every judge reviews the same export of `head` concurrently.
pub(crate) async fn start(
    ctx: &Arc<RunCtx>,
    round_id: &str,
    judges: Vec<(MemberName, ModelFamily)>,
    head: &CommitSha,
) -> Result<(), EngineError> {
    let export_id = format!("{round_id}-{}", short_uuid(8));
    let export = ctx
        .workspaces
        .export_blind_tree(head.as_str(), &export_id)
        .await?;
    let diff = unified_diff(ctx.repo_path(), ctx.base_sha.as_str(), head.as_str()).await?;
    let brief = Arc::new(format!(
        "Goal of the change:\n{}\n\nThe working directory is the finished code. Its diff against \
         the starting point:\n```diff\n{}\n```\n",
        ctx.goal.trim(),
        clip(&diff, MAX_DIFF_BYTES)
    ));
    let mut set = JoinSet::new();
    for (judge, family) in judges {
        let (ctx, brief, path) = (
            Arc::clone(ctx),
            Arc::clone(&brief),
            export.path().to_path_buf(),
        );
        let round_id = round_id.to_owned();
        set.spawn(async move { judge_turn(&ctx, &round_id, judge, family, path, &brief).await });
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
    judge: MemberName,
    family: ModelFamily,
    export: PathBuf,
    brief: &str,
) -> Result<(), EngineError> {
    let mut turn = TurnSpec::new(judge.clone(), RoleId::Verifier, export);
    turn.lens = Some(VerifierLens::BlindJudge);
    turn.blinded = true;
    turn.want_family = Some(family.clone());
    brief.clone_into(&mut turn.brief);
    turn.contract = reply_contract(
        SUBMIT_BLIND_FINDINGS,
        r#"{"findings": [{"severity": "P1", "file_path": "src/x.rs", "summary": "..."}]}"#,
    );
    let Some(reply) = ctx.run_turn(&turn).await? else {
        return Ok(());
    };
    let parsed: JudgeReply = parse_reply(reply.submission.as_ref(), &reply.text)?;
    ctx.send(SchedulerEvent::CouncilJudgeSubmitted {
        round_id: round_id.to_owned(),
        judge,
        judge_family: family,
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
    let auditor = MemberName::parse(&scoped_name("audit", round_id))?;
    let worktree = ctx.workspaces.run_root_path().to_path_buf();
    let mut turn = TurnSpec::new(auditor.clone(), RoleId::Verifier, worktree);
    turn.lens = Some(VerifierLens::TraceAudit);
    turn.brief = format!(
        "Run goal:\n{}\n\nBlind council findings to trace on the run-root head {}:\n{}",
        ctx.goal.trim(),
        round.head_sha,
        describe(&findings)
    );
    turn.contract = reply_contract(
        SUBMIT_AUDIT_VERDICTS,
        r#"{"verdicts": [{"finding_id": 1, "verdict": "confirmed", "note": "..."}]}"#,
    );
    let Some(reply) = ctx.run_turn(&turn).await? else {
        return Ok(());
    };
    let parsed: AuditReply = parse_reply(reply.submission.as_ref(), &reply.text)?;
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

/// `StartCouncilFixRound`: one builder fixes the confirmed findings off the run-root head;
/// the fix lands through the speculative merge train like any ticket.
pub(crate) async fn fix(
    ctx: &Arc<RunCtx>,
    round_id: &str,
    confirmed: &[u64],
) -> Result<(), EngineError> {
    let Some(round) = active_round(ctx, round_id) else {
        return Ok(());
    };
    let findings: Vec<&CouncilFinding> = round
        .findings
        .iter()
        .filter(|f| confirmed.contains(&f.id))
        .collect();
    let fix_id = TicketId::parse(&scoped_name("fix", round_id))?;
    let worktree = ctx.ticket_worktree(&fix_id, Some(&round.head_sha)).await?;
    let member = MemberName::parse(fix_id.as_str())?;
    let mut turn = TurnSpec::new(member.clone(), RoleId::Builder, worktree.clone());
    turn.brief = format!(
        "Fix these confirmed defects with the smallest correct change (do not edit locked spec \
         test files):\n{}",
        describe(&findings)
    );
    turn.contract = reply_contract(SUBMIT_BUILD, r#"{"summary": "what was fixed"}"#);
    let Some(reply) = ctx.run_turn(&turn).await? else {
        return Ok(());
    };
    let summary = parse_reply::<BuildReply>(reply.submission.as_ref(), &reply.text)
        .map(|r| r.summary)
        .unwrap_or_default();
    let message = format!(
        "council fix({round_id}): {}",
        summary.lines().next().unwrap_or("")
    );
    let head = ctx.commit_or_head(&worktree, &member, &message).await?;
    // The fix is reviewed by the next blind council round, which must pass before the run
    // completes; it counts as reviewed from the moment it lands.
    let landing = if head == round.head_sha {
        Landing::Bounced("the fix changed nothing".to_owned())
    } else {
        lock(&ctx.fix_heads).push(head.clone());
        land(ctx, &head).await?
    };
    match landing {
        Landing::Landed(run_root) => {
            if let Err(err) = ctx.workspaces.remove_ticket_worktree(&fix_id).await {
                tracing::debug!(%err, "fix worktree cleanup failed");
            }
            ctx.send(SchedulerEvent::CouncilFixMerged {
                round_id: round_id.to_owned(),
                run_root,
            });
        }
        Landing::Bounced(detail) => {
            lock(&ctx.fix_heads).retain(|h| h != &head);
            ctx.send(SchedulerEvent::CoordinatorExceptionRaised(
                CoordinatorException::FinalCheckFailed {
                    check_id: "council_fix".to_owned(),
                    detail,
                },
            ));
        }
    }
    Ok(())
}
