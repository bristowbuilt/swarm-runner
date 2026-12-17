//! `CouncilRunner`: blind judges on a `.git`-free export, the Stage-2 trace audit, and the
//! bounded council fix round.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use swarm_core::council::{AuditVerdict, CouncilFinding, CouncilRound};
use swarm_core::gates::{DecisionKind, ProofKind, gate_for, has_approved_gate_override};
use swarm_core::ids::{CommitSha, MemberName, TicketId};
use swarm_core::paths::{verify_builder_paths, verify_protected_check_paths};
use swarm_core::scheduler::{CoordinatorException, RunSnapshot, SchedulerEvent};
use swarm_core::spec::SpecState;
use swarm_core::ticket::TicketState;
use swarm_core::types::{ModelFamily, RoleId, VerifierLens};
use swarm_git::tree::{changed_files_between, hash_spec_files, unified_diff};
use tokio::task::JoinSet;

use crate::context::{RunCtx, clip, lock};
use crate::error::EngineError;
use crate::flow_build::MAX_DIFF_BYTES;
use crate::merge::{Landing, land, locked_spec_paths};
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
    let brief = Arc::new(compose_blind_judge_brief(ctx, &diff));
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
    let Some(parsed) = ctx.run_turn_parsed::<JudgeReply>(&turn).await? else {
        return Ok(());
    };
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

/// Builds the blind judge brief with the run goal, every non-cancelled ticket's acceptance
/// scenarios, every final check result and owner-waived gate on the current tree, and
/// the unified diff (never exposing member names or peer review comments).
fn compose_blind_judge_brief(ctx: &RunCtx, diff: &str) -> String {
    let snap = ctx.snap();
    let mut out = format!("Goal of the change:\n{}\n", ctx.goal.trim());

    let tickets_with_scenarios: Vec<_> = snap
        .tickets
        .iter()
        .filter(|t| t.state != TicketState::Cancelled && !t.acceptance_scenarios.is_empty())
        .collect();
    if !tickets_with_scenarios.is_empty() {
        out.push_str("\n## Acceptance scenarios to audit\n");
        for ticket in tickets_with_scenarios {
            let _ = writeln!(out, "### `{}` — {}", ticket.id, ticket.title.trim());
            for scenario in &ticket.acceptance_scenarios {
                let _ = writeln!(out, "- {}", scenario.trim());
            }
        }
    }

    let checks = final_check_lines(&snap);
    if !checks.is_empty() {
        out.push_str("\n## Mechanical final checks on this tree\n");
        for line in checks {
            let _ = writeln!(out, "- {line}");
        }
    }

    let _ = write!(
        out,
        "\nThe working directory is the finished code. Its diff against the starting point:\n```diff\n{}\n```\n",
        clip(diff, MAX_DIFF_BYTES)
    );
    out
}

/// Bytes of the owner's CLI override reason quoted in a judge brief.
const OVERRIDE_REASON_BYTES: usize = 500;

/// The latest result of every final check on the current tree, plus every gate the owner
/// waived there: a judge must be told a failed gate was waived, not only what passed.
fn final_check_lines(snap: &RunSnapshot) -> Vec<String> {
    let Some(tree) = snap.code_tree_oid.as_ref() else {
        return Vec::new();
    };
    let waived = |gate: &str| has_approved_gate_override(&snap.decisions, &snap.run_id, tree, gate);
    let on_tree = || snap.proofs.iter().filter(|p| p.code_tree_oid == *tree);
    let (mut kinds, mut covered, mut lines) = (Vec::new(), Vec::new(), Vec::new());
    for kind in on_tree().map(|p| &p.kind) {
        if gate_for(kind).is_some() && !kinds.contains(&kind) {
            kinds.push(kind);
        }
    }
    for kind in kinds {
        let (Some(gate), Some(latest)) = (gate_for(kind), on_tree().rfind(|p| p.kind == *kind))
        else {
            continue;
        };
        let verdict = match (latest.passed, waived(gate)) {
            (true, _) => "passed",
            (false, true) => "FAILED, waived by owner decision",
            (false, false) => "FAILED",
        };
        if !latest.passed {
            covered.push(gate);
        }
        let label = match kind {
            ProofKind::ProjectCheck(id) => format!("project_check:{id}"),
            ProofKind::SpecTests => "spec_tests".to_owned(),
            _ => "full_check".to_owned(),
        };
        lines.push(format!("`{label}` {verdict}: {}", latest.summary.trim()));
    }
    for card in &snap.decisions {
        if let Some(gate) = card.gate_id.as_deref()
            && !covered.contains(&gate)
            && card.kind == DecisionKind::GateOverride
            && waived(gate)
        {
            covered.push(gate);
            lines.push(format!("gate `{gate}` waived by owner decision"));
        }
    }
    if let Some(reason) = snap
        .cli_override_reason
        .as_deref()
        .filter(|r| !r.trim().is_empty())
    {
        // The reason is the owner's free text: bound what reaches the blind judge's brief.
        let reason = clip(reason.trim(), OVERRIDE_REASON_BYTES);
        lines.push(format!(
            "owner CLI override in effect (waivable failed gates are waived): {reason}"
        ));
    }
    lines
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
    let mut turn = TurnSpec::new(auditor.clone(), RoleId::Verifier, worktree);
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
/// config) and lands through the speculative merge train like any ticket. A bounce or error
/// leaves no fix head or worktree behind.
pub(crate) async fn fix(
    ctx: &Arc<RunCtx>,
    round_id: &str,
    confirmed: &[u64],
) -> Result<(), EngineError> {
    let Some(round) = active_round(ctx, round_id) else {
        return Ok(());
    };
    let fix_id = TicketId::parse(&scoped_name("fix", round_id))?;
    if ctx.workspaces.builders_dir().join(fix_id.as_str()).exists() {
        ctx.workspaces.remove_ticket_worktree(&fix_id).await?;
    }
    let mut head = None;
    let landed = fix_round(ctx, &round, confirmed, &fix_id, &mut head).await;
    let landed = match landed {
        Ok(Some(Landing::Landed(run_root))) => {
            ctx.send(SchedulerEvent::CouncilFixMerged {
                round_id: round_id.to_owned(),
                run_root,
            });
            Ok(true)
        }
        Ok(Some(Landing::Bounced(detail))) => {
            ctx.send(SchedulerEvent::CoordinatorExceptionRaised(
                CoordinatorException::FinalCheckFailed {
                    check_id: "council_fix".to_owned(),
                    detail,
                },
            ));
            Ok(false)
        }
        Ok(None) => Ok(false),
        Err(err) => Err(err),
    };
    if !matches!(landed, Ok(true))
        && let Some(head) = &head
    {
        lock(&ctx.fix_heads).retain(|h| h != head);
    }
    if let Err(err) = ctx.workspaces.remove_ticket_worktree(&fix_id).await {
        tracing::debug!(%err, "fix worktree cleanup failed");
    }
    landed.map(drop)
}

/// The fix turn, fence and landing; `None` when the turn was parked.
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
    let mut turn = TurnSpec::new(member.clone(), RoleId::Builder, worktree.clone());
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
        return Ok(Some(Landing::Bounced("the fix changed nothing".to_owned())));
    }
    let violations = fix_violations(ctx, &round.head_sha, &head).await?;
    if !violations.is_empty() {
        let detail = format!("the fix broke the path fence: {}", violations.join("; "));
        return Ok(Some(Landing::Bounced(detail)));
    }
    // The fix is reviewed by the next blind council round, which must pass before the run
    // completes; it counts as reviewed from the moment it lands.
    lock(&ctx.fix_heads).push(head.clone());
    *fix_head = Some(head.clone());
    land(ctx, &head).await.map(Some)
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

#[cfg(test)]
mod tests {
    use swarm_core::ids::{CommitSha, RepoId, RunId, TreeOid};
    use swarm_core::scheduler::RunSnapshot;
    use swarm_core::types::{BudgetConfig, Rigour};

    use super::{OVERRIDE_REASON_BYTES, final_check_lines};

    #[test]
    fn override_reason_is_bounded_in_the_judge_brief() -> Result<(), Box<dyn std::error::Error>> {
        let mut snap = RunSnapshot::new(
            RepoId::parse("repo")?,
            RunId::parse("run-1")?,
            Rigour::Fast,
            CommitSha::parse(&"a".repeat(40))?,
            TreeOid::parse(&"b".repeat(40))?,
            Vec::new(),
            Vec::new(),
            BudgetConfig::default(),
        )?;
        snap.cli_override_reason = Some("x".repeat(10 * OVERRIDE_REASON_BYTES));
        let lines = final_check_lines(&snap);
        let line = lines.last().ok_or("no override line")?;
        assert!(
            line.len() < 2 * OVERRIDE_REASON_BYTES,
            "{} bytes",
            line.len()
        );
        assert!(line.ends_with("[truncated]"));
        Ok(())
    }
}
