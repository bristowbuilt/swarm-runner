//! Bounded council fix round: repairs confirmed findings (see `council_repairs`) subject to the
//! path fence, and lands them through the speculative merge train.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::sync::Arc;

use swarm_core::council::{
    CouncilFinding, CouncilRound, CouncilStatus, RepairFailure, confirmed_blocking_blind_summary,
};
use swarm_core::gates::ProofRecord;
use swarm_core::ids::CommitSha;
use swarm_core::paths::{
    normalize_repo_path, paths_overlap, verify_builder_paths, verify_protected_check_paths,
};
use swarm_core::ports::Fault;
use swarm_core::scheduler::SchedulerEvent;
use swarm_git::tree::changed_files_between;

use crate::context::{RunCtx, lock};
use crate::council::{active_round, describe};
use crate::council_repairs::{Fixer, Repair};
use crate::error::EngineError;
use crate::merge::{Landing, land, locked_spec_paths};
use crate::spec_locks::{lock_violations, locked_hashes_at, spec_locks};

const MAX_FIX_GOAL_CHARS: usize = 800;

/// `StartCouncilFixRound`: one builder repairs the confirmed findings group by group in a
/// fresh worktree off the round's head; every repair must pass the path fence (no locked spec
/// file touched, no swarm config), and the accepted ones land together through the speculative
/// merge train like any ticket. With `head` (repairs already made, whose landing check could
/// not run) only the landing runs again. A repair that does not land leaves no fix head or
/// worktree behind: its commit and reason are saved before the worktree goes.
pub(crate) async fn fix(
    ctx: &Arc<RunCtx>,
    round_id: &str,
    confirmed: &[u64],
    head: Option<&CommitSha>,
    bounce_feedback: Option<&str>,
) -> Result<(), EngineError> {
    let Some(round) = active_round(ctx, round_id) else {
        return Ok(());
    };
    let fixer = Fixer::new(ctx, &round)?;
    let mut done = Repair {
        head: round.head_sha.clone(),
        finding_ids: Vec::new(),
    };
    let landed = if let Some(head) = head {
        done.head = head.clone();
        done.finding_ids = confirmed.to_vec();
        land_fix(ctx, head).await.map(Some)
    } else {
        fix_round(ctx, &fixer, confirmed, bounce_feedback, &mut done).await
    };
    let repaired = done.head != round.head_sha;
    if !matches!(landed, Ok(Some(Landing::Landed(..)))) {
        lock(&ctx.fix_heads).retain(|h| *h != done.head);
    }
    let (event, err) = match landed {
        Ok(Some(Landing::Landed(run_root, check))) => {
            let event = SchedulerEvent::CouncilFixMerged {
                round_id: round_id.to_owned(),
                run_root,
                check,
                repaired: done.finding_ids,
            };
            (Some(event), None)
        }
        Ok(Some(Landing::Bounced(detail, check))) => {
            if repaired {
                let failure = landing_failure(check.as_ref());
                fixer
                    .reject(&done.finding_ids, failure, &detail, Some(&done.head))
                    .await?;
            }
            let event = SchedulerEvent::CouncilFixBounced {
                round_id: round_id.to_owned(),
                detail,
                head: repaired.then_some(done.head),
                check,
            };
            (Some(event), None)
        }
        Ok(None) => {
            let reason = "the pass stopped before every repair was finished";
            fixer.keep_unfinished(&done, reason).await?;
            (None, None)
        }
        Err(err) => {
            fixer.keep_unfinished(&done, &err.to_string()).await?;
            (None, Some(err))
        }
    };
    // Remove the fix worktree before emitting the landing event so `git worktree prune` does
    // not overlap the `RunFinalChecks` worktree creation and `fix:<round>` leaves `inflight`
    // right behind the event.
    if let Err(cleanup_err) = fixer.remove_worktree().await {
        tracing::debug!(err = %cleanup_err, "fix worktree cleanup failed");
    }
    if let Some(event) = event {
        ctx.send(event);
    }
    err.map_or(Ok(()), Err)
}

/// Why repairs that passed the fence did not land.
fn landing_failure(check: Option<&ProofRecord>) -> RepairFailure {
    match check {
        Some(check) if check.status.fault() == Some(Fault::Environment) => {
            RepairFailure::Infrastructure
        }
        Some(check) if !check.passed => RepairFailure::Defect,
        _ => RepairFailure::Validation,
    }
}

/// Lands a fix head through the merge train. It counts as reviewed from the moment it lands:
/// the next blind council round reviews it, and must pass before the run completes.
async fn land_fix(ctx: &RunCtx, head: &CommitSha) -> Result<Landing, EngineError> {
    lock(&ctx.fix_heads).push(head.clone());
    land(ctx, head, None).await
}

/// The fix turns, fence and landing; `None` when a turn did not finish.
async fn fix_round(
    ctx: &RunCtx,
    fixer: &Fixer<'_>,
    confirmed: &[u64],
    bounce_feedback: Option<&str>,
    done: &mut Repair,
) -> Result<Option<Landing>, EngineError> {
    let mut refused = Vec::new();
    let finished = fixer
        .repair_groups(confirmed, bounce_feedback, done, &mut refused)
        .await?;
    if !finished {
        return Ok(None);
    }
    if done.finding_ids.is_empty() {
        return Ok(Some(Landing::Bounced(refused.join("\n"), None)));
    }
    land_fix(ctx, &done.head).await.map(Some)
}

fn clip_chars(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    match trimmed.char_indices().nth(max_chars) {
        Some((idx, _)) => format!("{}…", trimmed[..idx].trim_end()),
        None => trimmed.to_owned(),
    }
}

pub(crate) fn format_fix_brief(
    goal: &str,
    non_goals: &[String],
    findings: &[&CouncilFinding],
    bounce_feedback: Option<&str>,
) -> String {
    let mut brief = format!(
        "Fix each confirmed root cause with the smallest correct change. Reproduce the failure \
         and identify the violated contract before editing. Change nothing the defects do not \
         require: every added line is reviewed again.\n\n\
         Broaden edits beyond the cited file only when you can demonstrate the same reachable \
         defect there. Similar names or implementation patterns alone are insufficient.\n\n\
         For each correction, add or preserve a regression check that reproduces the defect \
         and a neighboring valid-input check that must continue to pass. Preserve earlier \
         regression cases.\n\n\
         Stay within the path fence. Never edit frozen paths, locked spec test files, \
         protected checks, `.swarm.toml` or `.swarm/**`. Respect project line limits. Verify \
         the corrected production path and run the relevant checks.\n\n\
         Summarize the root causes fixed, regression evidence and any remaining constraint.\n\n{}",
        describe(findings)
    );
    let clipped_goal = clip_chars(goal, MAX_FIX_GOAL_CHARS);
    if !clipped_goal.is_empty() {
        let _ = write!(brief, "\n\n## Run goal\n{clipped_goal}");
    }
    let scoped_non_goals: Vec<&str> = non_goals
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if !scoped_non_goals.is_empty() {
        brief.push_str("\n\n## Non-goals (do not implement)\n");
        for item in scoped_non_goals {
            let _ = writeln!(brief, "- {}", clip_chars(item, 240));
        }
    }
    if let Some(feedback) = bounce_feedback {
        let _ = write!(
            brief,
            "\n\nYour previous fix attempt did not land: {feedback}\nAddress this failure in \
             this attempt."
        );
    }
    brief
}

/// What earlier landed fixes of this run already addressed, so a fresh fixer neither undoes
/// them nor patches the same spot again. Empty on the first fix.
pub(crate) fn format_fix_history(
    rounds: &[CouncilRound],
    current: &str,
    findings: &[&CouncilFinding],
) -> String {
    let mut out = String::new();
    let mut fixed_paths = BTreeSet::new();
    // A round stays `Fixing` in history only when its fix landed.
    for round in rounds
        .iter()
        .filter(|r| r.id != current && r.status == CouncilStatus::Fixing)
    {
        let _ = writeln!(out, "\n### Fix round {}", round.fix_round + 1);
        for item in confirmed_blocking_blind_summary(round) {
            let _ = writeln!(
                out,
                "- [{:?}] `{}`: {}",
                item.severity, item.file_path, item.summary
            );
            fixed_paths.insert(item.file_path);
        }
    }
    if out.is_empty() {
        return out;
    }
    let mut history = format!(
        "\n\n## Defects earlier fix rounds already addressed\n\
         Your fix must not bring any of these back.\n{out}"
    );
    let repeated: BTreeSet<&str> = findings
        .iter()
        .map(|f| f.file_path.trim())
        .filter(|path| fixed_paths.contains(*path))
        .collect();
    if !repeated.is_empty() {
        history.push_str("\n## Failing again after a fix\n");
        for path in repeated {
            let _ = writeln!(history, "- `{path}`");
        }
        history.push_str(
            "Patching did not hold here. Do not add another special case to the failing logic: \
             remove it or replace it with a simpler approach that settles both the earlier \
             defects and the current ones, while still meeting the run goal.\n",
        );
    }
    history
}

fn verify_frozen_paths(changed: &[String], frozen: &[String]) -> Vec<String> {
    let patterns: Vec<_> = frozen
        .iter()
        .filter_map(|raw| normalize_repo_path(raw).map(|path| (raw, path.to_ascii_lowercase())))
        .collect();
    let mut violations = Vec::new();
    for file in changed {
        let folded = file.to_ascii_lowercase();
        if let Some((raw, _)) = patterns
            .iter()
            .find(|(_, pattern)| paths_overlap(&folded, pattern))
        {
            violations.push(format!(
                "{file} overlaps [planning].frozen_paths entry '{raw}'"
            ));
        }
    }
    violations
}

/// Fence violations introduced by `from..head`, including frozen paths; every locked spec file
/// must also be as locked, or exactly as the owner approved it.
pub(crate) async fn fix_violations(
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
    violations.extend(verify_frozen_paths(
        &changed,
        &ctx.config.planning.frozen_paths,
    ));
    let hashes = locked_hashes_at(repo, &snap, head).await?;
    let locks = spec_locks(repo, &snap, head).await;
    let broken = lock_violations(&locks, &hashes).into_iter();
    violations.extend(broken.map(|file| format!("locked spec file {file}")));
    Ok(violations)
}

#[cfg(test)]
mod tests {
    use swarm_core::council::{AuditVerdict, CouncilFinding, FindingSeverity};
    use swarm_core::ids::MemberName;
    use swarm_core::types::ModelFamily;

    use super::{format_fix_brief, format_fix_history, verify_frozen_paths};

    #[test]
    fn frozen_paths_reject_exact_glob_and_ascii_case_variants() {
        let frozen = ["src/API.rs".to_owned(), "./Frozen//**".to_owned()];
        let changed = [
            "src/API.rs",
            "src/api.RS",
            "frozen/sub/file.rs",
            "src/free.rs",
        ]
        .map(str::to_owned);
        assert_eq!(
            verify_frozen_paths(&changed, &frozen),
            [
                "src/API.rs overlaps [planning].frozen_paths entry 'src/API.rs'",
                "src/api.RS overlaps [planning].frozen_paths entry 'src/API.rs'",
                "frozen/sub/file.rs overlaps [planning].frozen_paths entry './Frozen//**'",
            ]
        );
    }

    #[test]
    fn frozen_paths_allow_unrelated_files_and_similar_prefixes() {
        let changed = ["frozen_v2/a", "src/api.rs.bak", "src/lib.rs"].map(str::to_owned);
        let frozen = ["frozen/**".to_owned(), "src/api.rs".to_owned()];
        assert_eq!(verify_frozen_paths(&changed, &frozen), Vec::<String>::new());
        assert_eq!(verify_frozen_paths(&changed, &[]), Vec::<String>::new());
    }

    #[test]
    fn fix_prompt_pairs_builder_preamble_with_brief_and_locked_spec_hints()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::prompts::{BUILDER_PROMPT, PromptInput, compose_prompt};

        let brief = format_fix_brief("goal", &[], &[], None);
        let (preamble, _) = BUILDER_PROMPT
            .split_once("## Ticket Implementation")
            .ok_or("missing builder marker")?;
        let hints = [crate::prompt_slicing::JigPromptHint {
            source: swarm_checks::JigSource::BuiltIn,
            body: "#### Formal tests only\nFormal hint".to_owned(),
        }];
        for has_locked_spec in [false, true] {
            let prompt = compose_prompt(&PromptInput {
                role: swarm_core::types::RoleId::Builder,
                lens: None,
                coordinator_stage: None,
                builder_preamble_only: true,
                has_locked_spec,
                rules: &[],
                jig_hints: &hints,
                brief: &brief,
                contract: "submit",
            })?;
            assert!(prompt.starts_with(preamble));
            assert!(!prompt.contains("## Ticket Implementation"));
            assert!(prompt.contains(&format!("# Task\n\n{}", brief.trim())));
            assert_eq!(prompt.contains("Formal hint"), has_locked_spec);
        }
        Ok(())
    }

    #[test]
    fn fix_brief_asks_for_the_smallest_change_respects_fences_and_includes_audit_notes()
    -> Result<(), Box<dyn std::error::Error>> {
        let f = CouncilFinding {
            id: 4,
            judge_member: MemberName::parse("judge-1-1")?,
            judge_family: ModelFamily::OpenAi,
            severity: FindingSeverity::P1,
            file_path: "src/screen_a.rs".to_owned(),
            summary: "missing empty-state guard".to_owned(),
            auditor: None,
            audit_verdict: Some(AuditVerdict::Confirmed),
            audit_note: Some("panics on empty slice".to_owned()),
        };
        let brief = format_fix_brief(
            "Ship empty-state safety",
            &["Do not touch metrics endpoint".to_owned()],
            &[&f],
            None,
        );
        assert!(brief.starts_with(
            "Fix each confirmed root cause with the smallest correct change. Reproduce the failure and identify the violated contract before editing. Change nothing the defects do not require: every added line is reviewed again.

Broaden edits beyond the cited file only when you can demonstrate the same reachable defect there. Similar names or implementation patterns alone are insufficient.

For each correction, add or preserve a regression check that reproduces the defect and a neighboring valid-input check that must continue to pass. Preserve earlier regression cases.

Stay within the path fence. Never edit frozen paths, locked spec test files, protected checks, `.swarm.toml` or `.swarm/**`. Respect project line limits. Verify the corrected production path and run the relevant checks.

Summarize the root causes fixed, regression evidence and any remaining constraint.\n\n"
        ));
        assert!(!brief.contains("sibling"));
        assert!(brief.contains("panics on empty slice"));
        assert!(brief.contains("## Run goal\nShip empty-state safety"));
        assert!(brief.contains("## Non-goals (do not implement)\n- Do not touch metrics endpoint"));
        assert!(!brief.contains("previous fix attempt"));

        let bounced = format_fix_brief("", &[], &[&f], Some("clippy failed"));
        assert!(bounced.contains("previous fix attempt did not land: clippy failed"));
        assert!(!bounced.contains("## Run goal"));
        assert!(!bounced.contains("## Non-goals"));
        assert!(bounced.ends_with("Your previous fix attempt did not land: clippy failed\nAddress this failure in this attempt."));

        let mut prior = super::CouncilRound::new(
            "first".to_owned(),
            super::CommitSha::parse(&"a".repeat(40))?,
            swarm_core::ids::TreeOid::parse(&"b".repeat(40))?,
            0,
            3,
            vec![(f.judge_member.clone(), f.judge_family.clone())],
            true,
        )?;
        prior.status = super::CouncilStatus::Fixing;
        prior.findings.push(f.clone());
        let rounds = [prior];
        assert_eq!(format_fix_history(&rounds, "first", &[&f]), "");
        assert_eq!(
            format_fix_history(&rounds, "second", &[&f]),
            "\n\n## Defects earlier fix rounds already addressed\n\
             Your fix must not bring any of these back.\n\n### Fix round 1\n\
             - [P1] `src/screen_a.rs`: missing empty-state guard\n\n\
             ## Failing again after a fix\n- `src/screen_a.rs`\n\
             Patching did not hold here. Do not add another special case to the failing logic: \
             remove it or replace it with a simpler approach that settles both the earlier \
             defects and the current ones, while still meeting the run goal.\n"
        );
        Ok(())
    }
}
