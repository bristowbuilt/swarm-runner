//! `CouncilRunner`: blind judges on a `.git`-free export and the Stage-2 trace audit.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use swarm_core::council::{
    AuditVerdict, CouncilFinding, CouncilPlan, CouncilRound, JudgeFindingInput, ReviewCoverage,
};
use swarm_core::ids::{CommitSha, MemberName, TreeOid};
use swarm_core::scheduler::{JudgeFollowup, SchedulerAction, SchedulerEvent};
use swarm_core::types::{ModelFamily, RoleId, VerifierLens};
use tokio::task::JoinSet;

use crate::context::RunCtx;
use crate::council_brief::compose_blind_judge_brief;
pub(crate) use crate::council_fix::fix;
use crate::error::EngineError;
use crate::prompts::{
    AuditItem, AuditReply, JudgeReply, SUBMIT_AUDIT_VERDICTS, SUBMIT_BLIND_FINDINGS, reply_contract,
};
use crate::review_input::{
    MAX_REVIEW_BATCH_BYTES, ReviewPacket, record_turn_coverage, recorded_turn_duration,
    run_parsed_with_step,
};
use crate::supervisor::TurnSpec;
use crate::time::{scoped_name, short_uuid};
use crate::turn_attempt::TurnTimeoutCap;

/// Maximum bounded follow-up turns sent to a judge whose submission left hand-written files
/// unreviewed (still bounded by the judge's configured time limit).
const MAX_COVERAGE_FOLLOWUPS: usize = 2;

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
    followup: Option<JudgeFollowup>,
) -> Result<(), EngineError> {
    let export_id = format!("{round_id}-{}", short_uuid(8));
    let export = ctx
        .workspaces
        .export_blind_tree(head.as_str(), &export_id)
        .await?;
    let packet = Arc::new(
        ReviewPacket::build(
            ctx.repo_path(),
            ctx.base_sha.as_str(),
            head.as_str(),
            &ctx.config.review.generated_patterns,
        )
        .await?,
    );
    let mut set = JoinSet::new();
    for (judge, family) in judges {
        let (ctx, packet, path) = (
            Arc::clone(ctx),
            Arc::clone(&packet),
            export.path().to_path_buf(),
        );
        let step = SchedulerAction::StartBlindCouncil {
            round_id: round_id.to_owned(),
            plan: plan.clone(),
            judges: vec![(judge.clone(), family.clone())],
            head_sha: head.clone(),
            code_tree_oid: tree.clone(),
            followup: followup.clone(),
        };
        let round_id = round_id.to_owned();
        let followup = followup.clone();
        set.spawn(async move {
            judge_turn(
                &ctx,
                &round_id,
                (judge, family),
                path,
                &packet,
                step,
                followup,
            )
            .await
        });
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
    packet: &ReviewPacket,
    step: SchedulerAction,
    followup: Option<JudgeFollowup>,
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
    turn.contract = reply_contract(
        SUBMIT_BLIND_FINDINGS,
        r#"{"findings": [{"severity": "P1", "file_path": "src/x.rs", "summary": "..."}], "reviewed_files": ["src/x.rs"]}"#,
    );
    let budget = ctx.turn_timeout_for(Some(VerifierLens::BlindJudge));
    let mut state = JudgeState {
        spent: Duration::ZERO,
        covered: followup
            .as_ref()
            .map(|f| f.covered_files.iter().cloned().collect())
            .unwrap_or_default(),
        findings: followup
            .as_ref()
            .map(|f| f.findings.clone())
            .unwrap_or_default(),
        files: packet.review_paths(),
        generated: packet.generated_paths(),
    };
    let mut followups = followup.as_ref().map_or(0usize, |f| {
        usize::try_from(f.followup_round)
            .unwrap_or(0)
            .saturating_sub(1)
    });

    if followup.is_none() {
        let batches = packet.batches(MAX_REVIEW_BATCH_BYTES);
        for (idx, batch) in batches.iter().enumerate() {
            let remaining = budget.saturating_sub(state.spent);
            if idx > 0 && remaining.is_zero() {
                break;
            }
            turn.brief =
                compose_blind_judge_brief(ctx, packet, batch, idx + 1, batches.len(), None);
            if !run_judge_batch(ctx, &turn, remaining, &mut state).await? {
                return Ok(());
            }
        }
    }

    loop {
        let missing = unreviewed_from(&state.files, &state.covered);
        if missing.is_empty() || followups >= MAX_COVERAGE_FOLLOWUPS {
            break;
        }
        if budget.saturating_sub(state.spent).is_zero() {
            break;
        }
        followups += 1;
        let follow_batches = packet.batches_for_paths(&missing, MAX_REVIEW_BATCH_BYTES);
        for (idx, batch) in follow_batches.iter().enumerate() {
            let remaining = budget.saturating_sub(state.spent);
            if remaining.is_zero() {
                break;
            }
            if let SchedulerAction::StartBlindCouncil { followup: slot, .. } = &mut turn.step {
                *slot = Some(JudgeFollowup {
                    covered_files: state.covered.iter().cloned().collect(),
                    findings: state.findings.clone(),
                    followup_round: u32::try_from(followups).unwrap_or(u32::MAX),
                });
            }
            turn.brief = compose_blind_judge_brief(
                ctx,
                packet,
                batch,
                idx + 1,
                follow_batches.len(),
                Some(&missing),
            );
            if !run_judge_batch(ctx, &turn, remaining, &mut state).await? {
                return Ok(());
            }
        }
    }

    let claimed: Vec<String> = state.covered.into_iter().collect();
    let coverage = ReviewCoverage::from_submission(state.files, state.generated, &claimed);
    let judge_family = ctx.member_family(&judge).await?.unwrap_or(active_family);
    ctx.send(SchedulerEvent::CouncilJudgeSubmitted {
        round_id: round_id.to_owned(),
        judge,
        judge_family,
        findings: state.findings,
        coverage: Some(coverage),
    });
    Ok(())
}

struct JudgeState {
    spent: Duration,
    covered: BTreeSet<String>,
    findings: Vec<JudgeFindingInput>,
    files: Vec<String>,
    generated: Vec<String>,
}

async fn run_judge_batch(
    ctx: &RunCtx,
    turn: &TurnSpec,
    remaining: Duration,
    state: &mut JudgeState,
) -> Result<bool, EngineError> {
    let _cap = TurnTimeoutCap::new(ctx.run_id.clone(), turn.member.clone(), remaining);
    let Some((parsed, step_id)) = run_parsed_with_step::<JudgeReply>(ctx, turn).await? else {
        return Ok(false);
    };
    let cov = ReviewCoverage::from_submission(
        state.files.clone(),
        state.generated.clone(),
        &parsed.reviewed_files,
    );
    record_turn_coverage(ctx, &step_id, &cov).await?;
    state.spent = state
        .spent
        .saturating_add(recorded_turn_duration(ctx, &step_id).await);
    state.covered.extend(cov.reviewed_files);
    push_unique_findings(&mut state.findings, parsed.findings);
    Ok(true)
}

fn unreviewed_from(files_to_review: &[String], covered: &BTreeSet<String>) -> Vec<String> {
    files_to_review
        .iter()
        .filter(|p| !covered.contains(*p))
        .cloned()
        .collect()
}

fn push_unique_findings(out: &mut Vec<JudgeFindingInput>, incoming: Vec<JudgeFindingInput>) {
    for f in incoming {
        if !out.contains(&f) {
            out.push(f);
        }
    }
}

pub(crate) fn active_round(ctx: &RunCtx, round_id: &str) -> Option<CouncilRound> {
    ctx.snap().council.filter(|r| r.id == round_id)
}

pub(crate) fn describe(findings: &[&CouncilFinding]) -> String {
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
    let mut packet = ReviewPacket::build(
        ctx.repo_path(),
        ctx.base_sha.as_str(),
        round.head_sha.as_str(),
        &ctx.config.review.generated_patterns,
    )
    .await?;
    let finding_paths: Vec<String> = findings.iter().map(|f| f.file_path.clone()).collect();
    packet.prioritize_paths(&finding_paths);
    let manifest = packet.format_manifest();
    let batches = packet.batches(MAX_REVIEW_BATCH_BYTES);
    let auditor = MemberName::parse(&scoped_name("audit", round_id))?;
    let worktree = ctx.workspaces.run_root_path().to_path_buf();
    let step = SchedulerAction::StartTraceAudit {
        round_id: round_id.to_owned(),
        finding_ids: finding_ids.to_vec(),
    };
    let mut turn = TurnSpec::new(auditor.clone(), RoleId::Verifier, worktree, step);
    turn.lens = Some(VerifierLens::TraceAudit);
    turn.contract = reply_contract(
        SUBMIT_AUDIT_VERDICTS,
        r#"{"verdicts": [{"finding_id": 1, "verdict": "confirmed", "note": "..."}]}"#,
    );
    let mut verdicts: BTreeMap<u64, AuditItem> = BTreeMap::new();
    for (idx, batch) in batches.iter().enumerate() {
        let batch_note = if batches.len() > 1 {
            format!(" (batch {} of {})", idx + 1, batches.len())
        } else {
            String::new()
        };
        turn.brief = format!(
            "Run goal:\n{}\n\nBase..HEAD range: {}..{}\n\n{}\nUnified diff ({}..{}){}:\n\
             ```diff\n{}```\n\nBlind council findings to trace on the run-root head {}:\n{}",
            ctx.goal.trim(),
            ctx.base_sha,
            round.head_sha,
            manifest,
            ctx.base_sha,
            round.head_sha,
            batch_note,
            batch.render_diff(),
            round.head_sha,
            describe(&findings)
        );
        let Some(parsed) = ctx.run_turn_parsed::<AuditReply>(&turn).await? else {
            return Ok(());
        };
        for item in parsed.verdicts {
            verdicts.insert(item.finding_id, item);
        }
        if finding_ids.iter().all(|id| verdicts.contains_key(id)) {
            break;
        }
    }
    for id in finding_ids {
        let item = verdicts.get(id);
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
