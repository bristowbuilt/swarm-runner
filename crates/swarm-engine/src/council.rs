//! `CouncilRunner`: blind judges on a `.git`-free export and the Stage-2 trace audit.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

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
use crate::review_batches::{ReviewLoopConfig, run_review_batches};
use crate::review_input::{MAX_REVIEW_BATCH_BYTES, ReviewPacket};
use crate::supervisor::TurnSpec;
use crate::time::{scoped_name, short_uuid};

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

async fn judge_turn(
    ctx: &RunCtx,
    round_id: &str,
    (judge, family): (MemberName, ModelFamily),
    export: PathBuf,
    packet: &ReviewPacket,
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
            compose_blind_judge_brief(ctx, packet, batch, idx, total, missing)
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
/// ignored safely so findings are never silently dropped.
fn resolve_audit_verdicts(
    finding_ids: &[u64],
    already_confirmed: &BTreeSet<u64>,
    verdicts: &BTreeMap<u64, AuditItem>,
) -> Vec<(u64, AuditVerdict, Option<String>)> {
    finding_ids
        .iter()
        .map(|&id| {
            let item = verdicts.get(&id);
            let verdict = item.map_or(AuditVerdict::Confirmed, |v| v.verdict);
            let note = item.and_then(|v| v.note.as_deref());
            match canonical_duplicate_target(id, finding_ids, already_confirmed, verdicts) {
                Some(orig_id) => (
                    id,
                    AuditVerdict::FalsePositive,
                    Some(duplicate_note(orig_id, note)),
                ),
                None => (id, verdict, note.map(ToOwned::to_owned)),
            }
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
    match original.map(str::trim).filter(|s| !s.is_empty()) {
        Some(existing) => format!("duplicate of finding #{orig_id}; {existing}"),
        None => format!("duplicate of finding #{orig_id}"),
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
    let findings: Vec<&CouncilFinding> = round
        .findings
        .iter()
        .filter(|f| finding_ids.contains(&f.id))
        .collect();
    let mut packet = ReviewPacket::build(
        ctx.repo_path(),
        ctx.base_sha.as_str(),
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
        r#"{"verdicts": [{"finding_id": 1, "verdict": "confirmed", "note": "...", "duplicate_of": null}]}"#,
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
             ```diff\n{}```\n\nBlind council findings to trace on the run-root head {}:\n{}\n\
             If multiple findings describe the same root defect, confirm the canonical finding \
             and set `duplicate_of` to its `finding_id` on the duplicates.",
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
    let already_confirmed: BTreeSet<u64> = round
        .findings
        .iter()
        .filter(|f| f.audit_verdict == Some(AuditVerdict::Confirmed))
        .map(|f| f.id)
        .collect();
    for (finding_id, verdict, note) in
        resolve_audit_verdicts(finding_ids, &already_confirmed, &verdicts)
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
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use swarm_core::council::{AuditVerdict, CouncilFinding, FindingSeverity};
    use swarm_core::ids::MemberName;
    use swarm_core::types::ModelFamily;

    use super::{AuditItem, describe, resolve_audit_verdicts};

    fn item(id: u64, verdict: AuditVerdict, dup: Option<u64>, note: Option<&str>) -> AuditItem {
        AuditItem {
            finding_id: id,
            verdict,
            note: note.map(ToOwned::to_owned),
            duplicate_of: dup,
        }
    }

    fn map(items: impl IntoIterator<Item = AuditItem>) -> BTreeMap<u64, AuditItem> {
        items.into_iter().map(|i| (i.finding_id, i)).collect()
    }

    #[test]
    fn deduplicates_valid_and_chained_duplicates_preserving_notes() {
        let (c, fp) = (AuditVerdict::Confirmed, AuditVerdict::FalsePositive);
        let verdicts = map([
            item(1, c, None, Some("root cause")),
            item(2, c, Some(1), Some("same branch")),
            item(3, fp, Some(2), None),
            item(4, c, Some(1), Some("   ")),
            item(6, c, Some(5), None),
            item(7, c, Some(10), Some("prior round")),
        ]);
        let prior = BTreeSet::from([10]);
        let res = resolve_audit_verdicts(&[1, 2, 3, 4, 5, 6, 7], &prior, &verdicts);
        let got: Vec<_> = res
            .iter()
            .map(|(id, v, n)| (*id, *v, n.as_deref()))
            .collect();
        assert_eq!(
            got,
            vec![
                (1, c, Some("root cause")),
                (2, fp, Some("duplicate of finding #1; same branch")),
                (3, fp, Some("duplicate of finding #1")),
                (4, fp, Some("duplicate of finding #1")),
                (5, c, None),
                (6, fp, Some("duplicate of finding #5")),
                (7, fp, Some("duplicate of finding #10; prior round")),
            ]
        );
    }

    #[test]
    fn cycles_missing_and_non_confirmed_targets_never_drop_findings() {
        let (c, fp, oos) = (
            AuditVerdict::Confirmed,
            AuditVerdict::FalsePositive,
            AuditVerdict::OutOfScope,
        );
        let verdicts = map([
            item(1, c, Some(1), Some("self")),
            item(2, c, Some(3), Some("a")),
            item(3, c, Some(2), Some("b")),
            item(4, c, Some(2), None),
            item(5, c, Some(99), Some("missing")),
            item(6, fp, None, Some("fp")),
            item(7, c, Some(6), Some("targets fp")),
            item(8, oos, None, Some("oos")),
            item(9, c, Some(8), Some("targets oos")),
        ]);
        let ids = [1, 2, 3, 4, 5, 6, 7, 8, 9];
        for (id, verdict, note) in resolve_audit_verdicts(&ids, &BTreeSet::new(), &verdicts) {
            assert!(
                note.as_deref().is_none_or(|n| !n.starts_with("duplicate")),
                "finding {id} rewritten as duplicate: {note:?}"
            );
            if matches!(id, 1..=5 | 7 | 9) {
                assert_eq!(verdict, c, "finding {id} dropped");
            }
        }
    }

    #[test]
    fn describe_includes_only_non_empty_audit_notes() -> Result<(), Box<dyn std::error::Error>> {
        let mk = |id, note: Option<&str>| -> Result<CouncilFinding, Box<dyn std::error::Error>> {
            Ok(CouncilFinding {
                id,
                judge_member: MemberName::parse("judge-1-1")?,
                judge_family: ModelFamily::Claude,
                severity: FindingSeverity::P1,
                file_path: "src/a.rs".to_owned(),
                summary: "bad state".to_owned(),
                auditor: None,
                audit_verdict: Some(AuditVerdict::Confirmed),
                audit_note: note.map(ToOwned::to_owned),
            })
        };
        let f1 = mk(1, Some("  line 42  "))?;
        let f2 = mk(2, Some("   "))?;
        let f3 = mk(3, None)?;
        let text = describe(&[&f1, &f2, &f3]);
        assert!(text.contains("- finding 1 [P1] `src/a.rs`: bad state (audit note: line 42)\n"));
        assert!(text.contains("- finding 2 [P1] `src/a.rs`: bad state\n"));
        assert!(text.contains("- finding 3 [P1] `src/a.rs`: bad state\n"));
        assert_eq!(text.matches("audit note:").count(), 1);
        Ok(())
    }
}
