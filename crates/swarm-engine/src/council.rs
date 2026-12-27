//! `CouncilRunner`: blind judges on a `.git`-free export and the Stage-2 trace audit.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use swarm_core::council::{
    CouncilFinding, CouncilPlan, CouncilRound, CouncilScopeDisposition, JudgeFindingInput,
    ReviewCoverage,
};
use swarm_core::ids::{CommitSha, MemberName, TreeOid};
use swarm_core::scheduler::{JudgeFollowup, SchedulerAction, SchedulerEvent};
use swarm_core::types::{ModelFamily, RoleId, VerifierLens};
use tokio::task::JoinSet;

use crate::context::RunCtx;
use crate::council_brief::compose_blind_judge_brief;
pub(crate) use crate::council_fix::fix;
use crate::error::EngineError;
use crate::prompts::{JudgeReply, SUBMIT_BLIND_FINDINGS, reply_contract};
use crate::review_batches::{ReviewLoopConfig, run_review_batches};
use crate::review_input::ReviewPacket;
use crate::supervisor::TurnSpec;
use crate::time::short_uuid;
use crate::wiring_check::{format_wiring_audit, scan_unwired_public_symbols};

#[path = "council_rotation.rs"]
mod rotation;

/// Maximum bounded follow-up turns sent to a judge whose submission left hand-written files
/// unreviewed (still bounded by the judge's configured time limit).
const MAX_COVERAGE_FOLLOWUPS: usize = 2;

const DELIVERY_REVIEW: &str = r#"
This approval covers the complete base-to-result diff, including integration, leaf changes
and any repairs. The approval expires with this revision. Review this batch independently.
Assess maintainability (behavior boundaries, complexity, ownership), reuse (trace existing
stores, adapters and dependencies, block any unjustified second implementation), and
regression (tests must distinguish a plausible incorrect fix, malformed and neighboring
cases, and preserve approved behavior). Report a concrete finding for each blocker.
Every reply must include "quality" alongside findings and reviewed_files. For each key
use "approved" or "blocked". A clean example is
"quality":{"maintainability":"approved","reuse":"approved","regression":"approved"}.
Omitted answers, unreviewed paths and a blocked axis withhold approval.
"#;

/// Resolve only for a round that has no committed scope yet.
pub(crate) async fn resolve_council_diff_base(
    repo: &Path,
    base_sha: &CommitSha,
    round: Option<&CouncilRound>,
    prev_council_head: Option<&CommitSha>,
    head: &CommitSha,
) -> (CommitSha, CouncilScopeDisposition) {
    use CouncilScopeDisposition as Scope;
    if round.is_none_or(|r| r.fix_round == 0) {
        return (base_sha.clone(), Scope::InitialFull);
    }
    let disposition = match round
        .and_then(|r| r.scope_base_sha.as_ref())
        .or(prev_council_head)
    {
        None => Scope::FallbackMissingPreviousHead,
        Some(prev) if prev == head => Scope::FallbackIdenticalHead,
        Some(prev) => {
            // gitx::is_ancestor collapses Git errors and negative answers into false.
            let status = swarm_sandbox::platform::command_with_path("git")
                .args(["merge-base", "--is-ancestor", prev.as_str(), head.as_str()])
                .current_dir(repo)
                .env("GIT_TERMINAL_PROMPT", "0")
                .output()
                .await;
            match status {
                Ok(out) if out.status.success() => return (prev.clone(), Scope::Scoped),
                Ok(out) if out.status.code() == Some(1) => Scope::FallbackNonAncestor,
                _ => Scope::FallbackAncestryCheckFailed,
            }
        }
    };
    tracing::warn!(%head, ?disposition, "falling back to full council diff");
    (base_sha.clone(), disposition)
}

struct ReviewScope {
    round: CouncilRound,
    diff_from: CommitSha,
    disposition: CouncilScopeDisposition,
}

async fn review_scope(ctx: &RunCtx, round_id: &str) -> Result<Option<ReviewScope>, EngineError> {
    // expand_action dispatches judges separately. Use one run-local lock key
    // for the read/resolve/submit sequence, releasing it before any turns.
    let scope_lock = ctx.member_lock(&MemberName::parse("council-scope")?);
    let _guard = scope_lock.lock().await;
    let snap = ctx.snap();
    let require_full = snap.delivery_scope.is_some()
        || snap
            .unresolved_defects
            .iter()
            .any(|d| d.origin_run_id != snap.run_id);
    let Some(mut round) = snap.council.filter(|r| r.id == round_id) else {
        return Ok(None);
    };
    if round.scope_disposition.is_none() {
        let (base, disposition) = if require_full {
            (ctx.base_sha.clone(), CouncilScopeDisposition::InitialFull)
        } else {
            resolve_council_diff_base(
                ctx.repo_path(),
                &ctx.base_sha,
                Some(&round),
                snap.prev_council_head.as_ref(),
                &round.head_sha,
            )
            .await
        };
        ctx.submit(SchedulerEvent::CouncilScopeRecorded {
            round_id: round.id,
            disposition,
            scope_base_sha: (disposition == CouncilScopeDisposition::Scoped).then_some(base),
        })
        .await?;
        let Some(saved) = active_round(ctx, round_id) else {
            return Ok(None);
        };
        round = saved;
    }
    let disposition = round
        .scope_disposition
        .ok_or_else(|| EngineError::Conflict(format!("missing scope for {round_id}")))?;
    let diff_from = if disposition == CouncilScopeDisposition::Scoped {
        round
            .scope_base_sha
            .clone()
            .ok_or_else(|| EngineError::Conflict(format!("missing scoped base for {round_id}")))?
    } else {
        ctx.base_sha.clone()
    };
    Ok(Some(ReviewScope {
        round,
        diff_from,
        disposition,
    }))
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
    let Some(ReviewScope {
        diff_from,
        disposition,
        ..
    }) = review_scope(ctx, round_id).await?
    else {
        return Ok(());
    };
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
                disposition,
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
    disposition: CouncilScopeDisposition,
    step: SchedulerAction,
    followup: Option<JudgeFollowup>,
) -> Result<Option<SchedulerEvent>, EngineError> {
    let mut active_family = family;
    let mut followup = followup;
    let mut step = step;
    loop {
        let Some(round) = active_round(ctx, round_id) else {
            return Ok(None);
        };
        let Some((_, bound)) = round.expected_judges.iter().find(|(m, _)| m == &judge) else {
            return Ok(None);
        };
        if bound != &active_family {
            active_family.clone_from(bound);
            followup = None;
            if let SchedulerAction::StartBlindCouncil {
                judges, followup, ..
            } = &mut step
            {
                *judges = vec![(judge.clone(), bound.clone())];
                *followup = None;
            }
            ctx.shared.driver.release_member(&ctx.run_id, &judge).await;
        }
        let mut turn = TurnSpec::new(
            judge.clone(),
            RoleId::Verifier,
            export.clone(),
            step.clone(),
        );
        turn.lens = Some(VerifierLens::BlindJudge);
        turn.blinded = true;
        turn.want_family = Some(active_family.clone());
        turn.contract = reply_contract(
            SUBMIT_BLIND_FINDINGS,
            r#"{"findings": [{"severity": "P1", "file_path": "src/x.rs", "summary": "..."}], "reviewed_files": ["src/x.rs"]}"#,
        );
        let cfg = judge_config(followup.as_ref());
        let quality = ctx.snap().delivery_scope.is_some();
        let mut answers = followup
            .take()
            .map(|f| (f.findings, f.assessments))
            .unwrap_or_default();
        let Some(state) = run_review_batches(
            ctx,
            &mut turn,
            packet,
            cfg,
            &mut answers,
            |batch, idx, total, missing| {
                let mut brief = compose_blind_judge_brief(
                    ctx,
                    packet,
                    batch,
                    idx,
                    total,
                    missing,
                    wiring_audit,
                    disposition,
                );
                brief.push_str("\nUse a single exact repository-relative file_path per finding. Copy bracketed file names exactly from the manifest. Put line numbers in summary. No globs, anchors or line suffixes.\n");
                if quality {
                    brief.push_str(DELIVERY_REVIEW);
                }
                brief
            },
            save_followup,
            |current, reply: JudgeReply| {
                push_unique_findings(&mut current.0, reply.findings);
                if quality {
                    current.1.record(reply.quality);
                }
                (reply.reviewed_files, true)
            },
        )
        .await?
        else {
            // A committed swap invalidates every batch, including coverage follow-ups.
            if active_round(ctx, round_id).is_some_and(|round| {
                round
                    .expected_judges
                    .iter()
                    .any(|(m, f)| m == &judge && f != &active_family)
            }) {
                continue;
            }
            return Ok(None);
        };

        let mut coverage = coverage_record(state);
        let (findings, assessments) = answers;
        coverage.assessments = assessments;
        let judge_family = ctx.member_family(&judge).await?.unwrap_or(active_family);
        return Ok(Some(SchedulerEvent::CouncilJudgeSubmitted {
            round_id: round_id.to_owned(),
            judge,
            judge_family,
            findings,
            coverage: Some(coverage),
        }));
    }
}

fn coverage_record(state: crate::review_batches::ReviewLoopState) -> ReviewCoverage {
    let delivered: Vec<String> = state.delivered.into_iter().collect();
    let claimed: Vec<String> = state.covered.into_iter().collect();
    let mut coverage = ReviewCoverage::from_delivered_submission(
        state.files,
        &delivered,
        state.generated,
        &claimed,
    );
    coverage.ignored_unshown_claims = state.ignored_unshown.into_iter().collect();
    coverage
}

fn judge_config(followup: Option<&JudgeFollowup>) -> ReviewLoopConfig {
    ReviewLoopConfig {
        covered: followup
            .map(|f| f.covered_files.iter().cloned().collect())
            .unwrap_or_default(),
        ignored_unshown: followup
            .map(|f| f.ignored_unshown_claims.iter().cloned().collect())
            .unwrap_or_default(),
        followup_round: followup.map_or(0, |f| f.followup_round),
        has_prior_followup: followup.is_some(),
        max_followups: MAX_COVERAGE_FOLLOWUPS,
        always_persist: true,
    }
}

fn save_followup(
    step: &mut SchedulerAction,
    st: &crate::review_batches::ReviewLoopState,
    answers: &(Vec<JudgeFindingInput>, swarm_core::delivery::Assessments),
    round: usize,
) {
    if let SchedulerAction::StartBlindCouncil { followup: slot, .. } = step {
        *slot = Some(JudgeFollowup {
            covered_files: st.covered.iter().cloned().collect(),
            findings: answers.0.clone(),
            assessments: answers.1.clone(),
            followup_round: u32::try_from(round).unwrap_or(u32::MAX),
            ignored_unshown_claims: st.ignored_unshown.iter().cloned().collect(),
        });
    }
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

#[path = "council_audit.rs"]
mod council_audit;
pub(crate) use council_audit::{audit, validate_audit_item};

#[cfg(test)]
#[path = "council_tests.rs"]
mod tests;
