//! `CouncilRunner`: blind judges on a `.git`-free export and the Stage-2 trace audit.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use swarm_core::council::{
    AuditVerdict, CouncilFinding, CouncilPlan, CouncilRound, JudgeFindingInput, ReviewCoverage,
};
use swarm_core::ids::{CommitSha, MemberName, TreeOid};
use swarm_core::scheduler::{JudgeFollowup, SchedulerAction, SchedulerEvent};
use swarm_core::types::{ModelFamily, RoleId, VerifierLens};
use tokio::task::JoinSet;

use crate::context::RunCtx;
use crate::council_audit_brief::{
    blocking_confirmed_ids, format_trace_audit_brief, p0_finding_ids, pending_audit_findings,
    trace_audit_avoid_families, trace_audit_batch_note,
};
use crate::council_brief::compose_blind_judge_brief;
pub(crate) use crate::council_fix::fix;
use crate::error::EngineError;
use crate::prompts::{
    AuditItem, AuditReply, JudgeReply, SUBMIT_AUDIT_VERDICTS, SUBMIT_BLIND_FINDINGS, reply_contract,
};
use crate::review_batches::{ReviewLoopConfig, run_review_batches};
use crate::review_input::{MAX_REVIEW_BATCH_BYTES, ReviewPacket};
use crate::supervisor::TurnSpec;
use crate::time::{scoped_name, short_uuid};
use crate::wiring_check::{format_wiring_audit, scan_unwired_public_symbols};

/// Maximum bounded follow-up turns sent to a judge whose submission left hand-written files
/// unreviewed (still bounded by the judge's configured time limit).
const MAX_COVERAGE_FOLLOWUPS: usize = 2;

/// Resolves `(diff_from, scoped_reverification)` for `round` at `head`:
/// - `fix_round == 0` -> `(base_sha, false)` (full PR diff).
/// - `fix_round >= 1` -> uses `round.scope_base_sha` (or `prev_council_head`) when
///   it differs from `head` and is a valid git ancestor of `head`, returning `(prev, true)`;
///   otherwise logs a warning and falls back cleanly to `(base_sha, false)`.
pub(crate) async fn resolve_council_diff_base(
    repo: &Path,
    base_sha: &CommitSha,
    round: Option<&CouncilRound>,
    prev_council_head: Option<&CommitSha>,
    head: &CommitSha,
) -> (CommitSha, bool) {
    if round.is_none_or(|r| r.fix_round == 0) {
        return (base_sha.clone(), false);
    }
    let round_id = round.map(|r| r.id.as_str());
    let Some(prev) = round
        .and_then(|r| r.scope_base_sha.as_ref())
        .or(prev_council_head)
    else {
        tracing::warn!(
            round = round_id,
            %head,
            "missing prior council head; falling back to full base_sha..head diff"
        );
        return (base_sha.clone(), false);
    };
    let valid = prev != head
        && match crate::gitx::is_ancestor(repo, prev, head).await {
            Ok(ok) => ok,
            Err(err) => {
                tracing::warn!(round = round_id, %prev, %head, %err, "ancestry check failed");
                false
            }
        };
    if valid {
        (prev.clone(), true)
    } else {
        tracing::warn!(
            round = round_id,
            %prev,
            %head,
            "prior council head unusable for scoped diff; falling back to full base_sha..head diff"
        );
        (base_sha.clone(), false)
    }
}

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
    let snap = ctx.snap();
    let round = active_round(ctx, round_id);
    let (diff_from, scoped) = resolve_council_diff_base(
        ctx.repo_path(),
        &ctx.base_sha,
        round.as_ref(),
        snap.prev_council_head.as_ref(),
        head,
    )
    .await;
    let export_id = format!("{round_id}-{}", short_uuid(8));
    let export = ctx
        .workspaces
        .export_blind_tree(head.as_str(), &export_id)
        .await?;
    let packet = Arc::new(
        ReviewPacket::build(
            ctx.repo_path(),
            ctx.base_sha.as_str(),
            diff_from.as_str(),
            head.as_str(),
            &ctx.config.review.generated_patterns,
        )
        .await?,
    );
    let wiring_findings = scan_unwired_public_symbols(
        ctx.repo_path(),
        diff_from.as_str(),
        head.as_str(),
        &ctx.config.review.generated_patterns,
    )
    .await;
    let wiring_audit = Arc::new(format_wiring_audit(&wiring_findings, 30));
    let mut set = JoinSet::new();
    for (judge, family) in judges {
        let (ctx, packet, wiring_audit, path) = (
            Arc::clone(ctx),
            Arc::clone(&packet),
            Arc::clone(&wiring_audit),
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
                wiring_audit.as_deref(),
                scoped,
                step,
                followup,
            )
            .await
        });
    }
    let mut first_error = None;
    let mut submissions = Vec::new();
    while let Some(joined) = set.join_next().await {
        let result = joined.map_err(|e| EngineError::InvalidInput(format!("judge task: {e}")));
        match result.and_then(|r| r) {
            Ok(Some(event)) => submissions.push(event),
            Ok(None) => {}
            Err(err) => {
                first_error.get_or_insert(err);
            }
        }
    }
    if let Err(err) = export.cleanup().await {
        tracing::warn!(
            run = %ctx.run_id,
            round = %round_id,
            %err,
            "cannot clean up blind export directory"
        );
    }
    // Deliver submissions right before returning so `CouncilJudgeSubmitted` and `Msg::Done`
    // enqueue back-to-back with no async cleanup gap holding the judge in `inflight`.
    for event in submissions {
        ctx.send(event);
    }
    first_error.map_or(Ok(()), Err)
}

#[expect(
    clippy::too_many_arguments,
    reason = "single-judge blind council turn driver"
)]
async fn judge_turn(
    ctx: &RunCtx,
    round_id: &str,
    (judge, family): (MemberName, ModelFamily),
    export: PathBuf,
    packet: &ReviewPacket,
    wiring_audit: Option<&str>,
    scoped: bool,
    step: SchedulerAction,
    followup: Option<JudgeFollowup>,
) -> Result<Option<SchedulerEvent>, EngineError> {
    let active_family = match active_round(ctx, round_id) {
        Some(round) => match round.expected_judges.iter().find(|(m, _)| m == &judge) {
            Some((_, fam)) => fam.clone(),
            // Dropped by the owner ("proceed without this judge") before running.
            None => return Ok(None),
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
    let cfg = ReviewLoopConfig {
        covered: followup
            .as_ref()
            .map(|f| f.covered_files.iter().cloned().collect())
            .unwrap_or_default(),
        ignored_unshown: followup
            .as_ref()
            .map(|f| f.ignored_unshown_claims.iter().cloned().collect())
            .unwrap_or_default(),
        followup_round: followup.as_ref().map_or(0, |f| f.followup_round),
        has_prior_followup: followup.is_some(),
        max_followups: MAX_COVERAGE_FOLLOWUPS,
        always_persist: true,
    };
    let mut findings = followup.map(|f| f.findings).unwrap_or_default();
    let Some(state) = run_review_batches(
        ctx,
        &mut turn,
        packet,
        cfg,
        &mut findings,
        |batch, idx, total, missing| {
            compose_blind_judge_brief(
                ctx,
                packet,
                batch,
                idx,
                total,
                missing,
                wiring_audit,
                scoped,
            )
        },
        |step, st, cur_findings, round| {
            if let SchedulerAction::StartBlindCouncil { followup: slot, .. } = step {
                *slot = Some(JudgeFollowup {
                    covered_files: st.covered.iter().cloned().collect(),
                    findings: cur_findings.clone(),
                    followup_round: u32::try_from(round).unwrap_or(u32::MAX),
                    ignored_unshown_claims: st.ignored_unshown.iter().cloned().collect(),
                });
            }
        },
        |cur_findings, reply: JudgeReply| {
            push_unique_findings(cur_findings, reply.findings);
            (reply.reviewed_files, true)
        },
    )
    .await?
    else {
        return Ok(None);
    };

    let delivered: Vec<String> = state.delivered.into_iter().collect();
    let claimed: Vec<String> = state.covered.into_iter().collect();
    let mut coverage = ReviewCoverage::from_delivered_submission(
        state.files,
        &delivered,
        state.generated,
        &claimed,
    );
    coverage.ignored_unshown_claims = state.ignored_unshown.into_iter().collect();
    let judge_family = ctx.member_family(&judge).await?.unwrap_or(active_family);
    Ok(Some(SchedulerEvent::CouncilJudgeSubmitted {
        round_id: round_id.to_owned(),
        judge,
        judge_family,
        findings,
        coverage: Some(coverage),
    }))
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
        let _ = write!(
            out,
            "- finding {} [{:?}] `{}`: {}",
            f.id, f.severity, f.file_path, f.summary
        );
        if let Some(note) = f
            .audit_note
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let _ = write!(out, " (audit note: {note})");
        }
        out.push('\n');
    }
    out
}

/// Resolves `(finding_id, verdict, note)` for every finding in `finding_ids`, collapsing valid
/// `duplicate_of` links to a `Confirmed` canonical finding in the same round as
/// `AuditVerdict::FalsePositive` with note `"duplicate of finding #<orig_id>"` (appending any
/// original note). Self-cycles, mutual cycles, missing targets, and non-`Confirmed` targets are
/// ignored safely so findings are never silently dropped. A P0 never collapses into a lesser
/// finding: it stays `Confirmed`, since only a P0 stops a run that is out of fix rounds.
fn resolve_audit_verdicts(
    finding_ids: &[u64],
    p0_ids: &BTreeSet<u64>,
    already_confirmed: &BTreeSet<u64>,
    verdicts: &BTreeMap<u64, AuditItem>,
) -> Vec<(u64, AuditVerdict, Option<String>)> {
    finding_ids
        .iter()
        .map(|&id| {
            let item = verdicts.get(&id);
            let verdict = item.map_or(AuditVerdict::Confirmed, |v| v.verdict);
            let note = item.and_then(|v| v.note.as_deref());
            if matches!(
                verdict,
                AuditVerdict::Confirmed | AuditVerdict::FalsePositive
            ) && let Some(orig_id) =
                canonical_duplicate_target(id, finding_ids, already_confirmed, verdicts)
            {
                if p0_ids.contains(&id) && !p0_ids.contains(&orig_id) {
                    return (id, AuditVerdict::Confirmed, note.map(ToOwned::to_owned));
                }
                return (
                    id,
                    AuditVerdict::FalsePositive,
                    Some(duplicate_note(orig_id, note)),
                );
            }
            (id, verdict, note.map(ToOwned::to_owned))
        })
        .collect()
}

fn canonical_duplicate_target(
    id: u64,
    finding_ids: &[u64],
    already_confirmed: &BTreeSet<u64>,
    verdicts: &BTreeMap<u64, AuditItem>,
) -> Option<u64> {
    let mut next = verdicts.get(&id).and_then(|v| v.duplicate_of)?;
    let mut visited = BTreeSet::from([id]);
    loop {
        if !visited.insert(next) {
            return None;
        }
        if !finding_ids.contains(&next) {
            return already_confirmed.contains(&next).then_some(next);
        }
        let item = verdicts.get(&next);
        let verdict = item.map_or(AuditVerdict::Confirmed, |v| v.verdict);
        match item.and_then(|v| v.duplicate_of) {
            Some(further) => next = further,
            None => return (verdict == AuditVerdict::Confirmed).then_some(next),
        }
    }
}

fn duplicate_note(orig_id: u64, original: Option<&str>) -> String {
    let prefix = format!("duplicate of finding #{orig_id}");
    match original.map(str::trim).filter(|s| !s.is_empty()) {
        Some(existing) if existing.to_ascii_lowercase().starts_with(&prefix) => existing.to_owned(),
        Some(existing) => format!("{prefix}; {existing}"),
        None => prefix,
    }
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
    let snap = ctx.snap();
    let findings: Vec<&CouncilFinding> = round
        .findings
        .iter()
        .filter(|f| finding_ids.contains(&f.id))
        .collect();
    let (diff_from, _scoped) = resolve_council_diff_base(
        ctx.repo_path(),
        &ctx.base_sha,
        Some(&round),
        snap.prev_council_head.as_ref(),
        &round.head_sha,
    )
    .await;
    let mut packet = ReviewPacket::build(
        ctx.repo_path(),
        ctx.base_sha.as_str(),
        diff_from.as_str(),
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
    turn.extra_avoid_families = trace_audit_avoid_families(&snap, &round, finding_ids);
    turn.contract = reply_contract(
        SUBMIT_AUDIT_VERDICTS,
        r#"{"verdicts": [{"finding_id": 1, "verdict": "confirmed", "note": "...", "duplicate_of": null}]}"#,
    );
    let mut verdicts: BTreeMap<u64, AuditItem> = BTreeMap::new();
    for (idx, batch) in batches.iter().enumerate() {
        let seen: BTreeSet<u64> = verdicts.keys().copied().collect();
        let pending = pending_audit_findings(&findings, &seen);
        if pending.is_empty() {
            break;
        }
        let batch_note = trace_audit_batch_note(idx + 1, batches.len());
        turn.brief = format_trace_audit_brief(
            &ctx.goal,
            &snap,
            diff_from.as_str(),
            round.head_sha.as_str(),
            &manifest,
            &batch_note,
            &batch.render_diff(),
            &describe(&pending),
        );
        let Some(parsed) = ctx.run_turn_parsed::<AuditReply>(&turn).await? else {
            return Ok(());
        };
        for item in parsed.verdicts {
            if finding_ids.contains(&item.finding_id) {
                verdicts.entry(item.finding_id).or_insert(item);
            }
        }
        if finding_ids.iter().all(|id| verdicts.contains_key(id)) {
            break;
        }
    }
    let already_confirmed = blocking_confirmed_ids(&round);
    let p0_ids = p0_finding_ids(&round);
    for (finding_id, verdict, note) in
        resolve_audit_verdicts(finding_ids, &p0_ids, &already_confirmed, &verdicts)
    {
        ctx.send(SchedulerEvent::CouncilAuditSubmitted {
            round_id: round_id.to_owned(),
            finding_id,
            auditor: auditor.clone(),
            verdict,
            note,
        });
    }
    Ok(())
}

#[cfg(test)]
#[path = "council_tests.rs"]
mod tests;
