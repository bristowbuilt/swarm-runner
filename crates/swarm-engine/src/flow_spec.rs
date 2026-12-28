//! PDD spec stage: `@spec-author` writes failing tests -> mechanical red test -> 3-point
//! cross-family `@verifier(SpecReview)` (whose approval locks the spec in the scheduler).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;

use swarm_core::gates::ProofKind;
use swarm_core::ids::{CommitSha, MemberName, SpecId, TicketId};
use swarm_core::paths::{is_protected_swarm_config, normalize_repo_path, verify_owned_paths};
use swarm_core::ports::{CheckStatus, Fault};
use swarm_core::scheduler::{
    CoordinatorException, DiffReviewFollowup, SchedulerAction, SchedulerEvent,
};
use swarm_core::spec::{CriterionVerdict, RedTestEvidence, SpecRecord, SpecState, SpecVerdict};
use swarm_core::types::{RoleId, VerifierLens};
use swarm_git::tree::{changed_files_between, hash_spec_files};

use crate::context::{RunCtx, proof_record};
use crate::error::EngineError;
use crate::prompts::{
    SUBMIT_SPEC, SUBMIT_SPEC_VERDICT, SpecReply, SpecVerdictReply, reply_contract,
};
use crate::review_batches::run_verifier_batches;
use crate::review_contract::compose_ticket_contract_prompt;
use crate::review_input::ReviewPacket;
use crate::scenario_check::verify_ticket_scenario_tests;
use crate::supervisor::TurnSpec;
use crate::time::{now_utc, scoped_name, short_uuid};

/// Corrective spec-author turns after a scenario traceability rejection before @coordinator is woken.
const MAX_SPEC_TRACE_RETRIES: usize = 2;
/// Bounded follow-up turns for a spec reviewer that left hand-written files unreviewed.
const MAX_SPEC_COVERAGE_FOLLOWUPS: usize = 2;

pub(crate) fn spec_author_name(ticket: &TicketId) -> Result<MemberName, EngineError> {
    Ok(MemberName::parse(&scoped_name("spec", ticket.as_str()))?)
}

fn builder_family(
    ctx: &RunCtx,
    ticket_id: &TicketId,
) -> Result<swarm_core::types::ModelFamily, EngineError> {
    let builder = crate::flow_build::builder_name(ticket_id)?;
    let snapshot = ctx.snap();
    let pin = snapshot
        .active_model_reassignment(&builder, RoleId::Builder, None)
        .map(|r| crate::model_router::choice_for_reassignment(&ctx.config, &ctx.available, r));
    let request = crate::model_router::RouteRequest::author(RoleId::Builder, pin.as_ref());
    Ok(crate::model_router::route(&ctx.config, &ctx.available, &request)?.family)
}

/// `DispatchSpecAuthor`: one spec-author turn, hub commit, test-path fence, `SpecSubmitted`.
/// The author may only write its declared test files, inside the ticket's owned paths, and
/// never `.swarm/**` or `.swarm.toml`.
pub(crate) async fn author(ctx: &Arc<RunCtx>, ticket_id: &TicketId) -> Result<(), EngineError> {
    let snap = ctx.snap();
    let ticket = ctx.ticket(ticket_id)?;
    let base = ticket
        .base_sha
        .clone()
        .or(snap.run_root_head.clone())
        .ok_or_else(|| EngineError::Conflict("ticket has no base".to_owned()))?;
    let worktree = ctx.ticket_worktree(ticket_id, Some(&base)).await?;
    let member = spec_author_name(ticket_id)?;
    let step = SchedulerAction::DispatchSpecAuthor {
        ticket_id: ticket_id.clone(),
    };
    let mut base_brief = compose_ticket_contract_prompt(&snap, &ticket);
    if snap.delivery_scope.is_some() {
        base_brief.push_str("\nWrite behavior tests independently, before implementation. Include a plausible wrong implementation the examples must reject, an adjacent behavior that must stay unchanged, and the relevant invalid, replay or paraphrased input. Test observable effects; avoid source-string assertions. Map each accepted scenario to its actual test symbol.\n");
    }
    let contract_example = if ticket.acceptance_scenarios.is_empty() {
        r#"{"test_paths": ["tests/feature_test.rs"], "non_goals": []}"#
    } else {
        r#"{"test_paths": ["tests/feature_test.rs"], "non_goals": [], "scenario_tests": [{"scenario": "<exact scenario>", "test": "<test symbol>"}]}"#
    };
    let enforce_scenarios =
        snap.requires_independent_spec() && !ticket.acceptance_scenarios.is_empty();
    let mut spec = TurnSpec::new(member.clone(), RoleId::SpecAuthor, worktree.clone(), step);
    spec.avoid_family = Some(builder_family(ctx, ticket_id)?);
    spec.ticket_id = Some(ticket_id.clone());
    spec.contract = reply_contract(SUBMIT_SPEC, contract_example);
    let mut trace_errors = Vec::new();
    for round in 0..=MAX_SPEC_TRACE_RETRIES {
        spec.brief.clone_from(&base_brief);
        if round > 0 && !trace_errors.is_empty() {
            let _ = write!(
                spec.brief,
                "\n## Scenario test traceability rejected your last submission\n\
                 Map every acceptance scenario to a real, non-hollow test in `test_paths`:\n- {}\n",
                trace_errors.join("\n- ")
            );
        }
        let Some(parsed) = ctx.run_turn_parsed::<SpecReply>(&spec).await? else {
            return Ok(());
        };
        let message = format!("spec({ticket_id}): failing tests");
        let commit = ctx.commit_or_head(&worktree, &member, &message).await?;
        let changed =
            changed_files_between(ctx.repo_path(), base.as_str(), commit.as_str()).await?;
        let problems = spec_fence(&changed, &parsed.test_paths, &ticket.owned_paths);
        if !problems.is_empty() {
            let detail = problems.join("; ");
            ctx.feedback(member.as_str(), &format!("spec rejected: {detail}"))
                .await;
            ctx.send(SchedulerEvent::CoordinatorExceptionRaised(
                CoordinatorException::SpecDispute {
                    ticket_id: ticket_id.clone(),
                    evidence: detail,
                },
            ));
            return Ok(());
        }
        if enforce_scenarios
            && let Err(errs) = verify_ticket_scenario_tests(
                &worktree,
                &parsed.test_paths,
                &ticket.acceptance_scenarios,
                &parsed.scenario_tests,
            )
            .and_then(|()| match &snap.approved_design {
                Some(design) => design.check_evidence(&ticket, &parsed.scenario_tests),
                None => Ok(()),
            })
        {
            trace_errors = errs;
            let body = format!("scenario traceability: {}", trace_errors.join("; "));
            ctx.feedback(member.as_str(), &body).await;
            continue;
        }
        ctx.send(SchedulerEvent::SpecSubmitted {
            ticket_id: ticket_id.clone(),
            spec_id: SpecId::parse(&format!("spec-{}", short_uuid(12)))?,
            author: member,
            commit_sha: commit,
            test_paths: parsed.test_paths,
            non_goals: parsed.non_goals,
        });
        return Ok(());
    }
    ctx.send(SchedulerEvent::CoordinatorExceptionRaised(
        CoordinatorException::SpecDispute {
            ticket_id: ticket_id.clone(),
            evidence: format!("scenario traceability: {}", trace_errors.join("; ")),
        },
    ));
    Ok(())
}

/// Spec-author fence violations (empty = clean).
fn spec_fence(changed: &[String], test_paths: &[String], owned_paths: &[String]) -> Vec<String> {
    if changed.is_empty() {
        return vec!["no test files were written".to_owned()];
    }
    let mut problems: Vec<String> = [
        verify_owned_paths(changed, test_paths),
        verify_owned_paths(changed, owned_paths),
        verify_owned_paths(test_paths, owned_paths),
    ]
    .into_iter()
    .filter_map(Result::err)
    .flatten()
    .map(|e| e.to_string())
    .collect();
    for path in changed.iter().chain(test_paths) {
        if normalize_repo_path(path).is_none_or(|p| is_protected_swarm_config(&p)) {
            problems.push(format!("{path}: spec authors never write swarm config"));
        }
    }
    problems.sort();
    problems.dedup();
    problems
}

fn find_spec(ctx: &RunCtx, spec_id: &SpecId) -> Result<SpecRecord, EngineError> {
    ctx.snap()
        .specs
        .into_iter()
        .find(|s| &s.id == spec_id)
        .ok_or_else(|| EngineError::NotFound(format!("spec '{spec_id}'")))
}

/// `RunRedTestCheck`: lint, anti-hollow + must-fail evidence in the spec author's worktree, and
/// its step record. A run that could not run cleanly (an environment status) stops there: the
/// scheduler pauses on it and keeps the draft, and the author is not told it failed.
pub(crate) async fn red_test(
    ctx: &Arc<RunCtx>,
    ticket_id: &TicketId,
    spec_id: &SpecId,
    commit: &CommitSha,
) -> Result<(), EngineError> {
    let spec = find_spec(ctx, spec_id)?;
    let label = format!("red-{ticket_id}");
    let (check, commands, runs, outcomes) =
        crate::final_checks::in_check_worktree(ctx, &label, commit, |worktree| async move {
            let check = ctx.check_ctx(&worktree, commit).await?;
            let commands = ctx.spec_test_commands(&worktree, &spec.test_paths)?;
            let (mut runs, mut outcomes) = (Vec::new(), Vec::new());
            let since = ctx.ticket(ticket_id)?.base_sha.or(ctx.snap().run_root_head);
            let since = since.as_ref().unwrap_or(&ctx.base_sha);
            let style = ctx
                .checks
                .spec_style_failure(&check, since, &spec.test_paths);
            if let Some(lint) = style.await? {
                runs.push(RedTestEvidence {
                    compiled: false,
                    total_tests: 0,
                    failed_tests: 0,
                    non_hollow: true,
                    detail: format!(
                        "fix the style errors before these tests are locked: {}\n{}",
                        lint.summary,
                        lint.output_excerpt.as_deref().unwrap_or("")
                    ),
                });
                outcomes.push(lint);
                return Ok((check, commands, runs, outcomes));
            }
            for cmd in &commands {
                let (evidence, outcome) = ctx.checks.verify_red_test(&check, &spec, cmd).await?;
                let broken = outcome.status.fault() == Some(Fault::Environment);
                runs.push(evidence);
                outcomes.push(outcome);
                if broken {
                    break;
                }
            }
            Ok((check, commands, runs, outcomes))
        })
        .await?;
    let evidence = combine_red_tests(&commands, runs);
    let status = outcomes
        .iter()
        .map(|o| o.status)
        .filter(|s| s.fault() == Some(Fault::Environment))
        .fold(
            if evidence.is_valid_red_test() {
                CheckStatus::Passed
            } else {
                CheckStatus::Failed
            },
            CheckStatus::worst,
        );
    let combined =
        crate::final_checks::combine_outcomes(&check, ProofKind::RedTest, &outcomes, Some(status));
    let proof = proof_record(&combined, Some(ticket_id.clone()))?;
    if status == CheckStatus::Failed {
        let channel = spec_author_name(ticket_id)?;
        let body = format!("red test rejected: {}", evidence.detail);
        ctx.feedback(channel.as_str(), &body).await;
    }
    ctx.send(SchedulerEvent::RedTestEvaluated {
        ticket_id: ticket_id.clone(),
        spec_id: spec_id.clone(),
        evidence,
        check: Some(proof),
    });
    Ok(())
}

/// One red test per language: compiled and non-hollow only if every run was (and one ran),
/// test counts summed, details labelled by command when there are several.
fn combine_red_tests(commands: &[Vec<String>], runs: Vec<RedTestEvidence>) -> RedTestEvidence {
    let labelled = runs.len() > 1;
    let mut out = RedTestEvidence {
        compiled: !runs.is_empty(),
        total_tests: 0,
        failed_tests: 0,
        non_hollow: true,
        detail: String::new(),
    };
    let mut details = Vec::with_capacity(runs.len());
    for (cmd, run) in commands.iter().zip(runs) {
        out.compiled &= run.compiled;
        out.non_hollow &= run.non_hollow;
        out.total_tests = out.total_tests.saturating_add(run.total_tests);
        out.failed_tests = out.failed_tests.saturating_add(run.failed_tests);
        details.push(if labelled {
            format!("`{}`: {}", cmd.join(" "), run.detail)
        } else {
            run.detail
        });
    }
    out.detail = details.join("; ");
    out
}

/// `DispatchVerifier(SpecReview)`: a 3-point verdict from a family other than the author's,
/// with the same `reviewed_files` coverage tracking and bounded follow-ups as `DiffReview`.
pub(crate) async fn review(
    ctx: &Arc<RunCtx>,
    ticket_id: &TicketId,
    commit: &CommitSha,
    followup: Option<DiffReviewFollowup>,
) -> Result<(), EngineError> {
    let snap = ctx.snap();
    let spec = snap
        .specs
        .iter()
        .rev()
        .find(|s| &s.ticket_id == ticket_id && s.state == SpecState::Reviewing)
        .cloned()
        .ok_or_else(|| EngineError::NotFound(format!("reviewing spec for '{ticket_id}'")))?;
    let ticket = ctx.ticket(ticket_id)?;
    let worktree = ctx.ticket_worktree(ticket_id, Some(commit)).await?;
    let member = MemberName::parse(&scoped_name("specrev", ticket_id.as_str()))?;
    let step = SchedulerAction::DispatchVerifier {
        ticket_id: ticket_id.clone(),
        lens: VerifierLens::SpecReview,
        commit_sha: commit.clone(),
        followup: followup.clone(),
    };
    let mut turn = TurnSpec::new(member.clone(), RoleId::Verifier, worktree, step);
    turn.lens = Some(VerifierLens::SpecReview);
    turn.ticket_id = Some(ticket_id.clone());
    turn.avoid_family = ctx.member_family(&spec.author).await?;
    let mut brief = compose_ticket_contract_prompt(&snap, &ticket);
    let _ = write!(
        brief,
        "\n## Spec under review (commit {commit})\nTest files:\n- {}\nNon-goals:\n- {}\n",
        spec.test_paths.join("\n- "),
        spec.non_goals.join("\n- ")
    );
    if let Some(red) = &spec.red_test {
        let _ = write!(brief, "\nMechanical red-test evidence: {}\n", red.detail);
    }
    let from = ticket
        .base_sha
        .clone()
        .or(snap.run_root_head.clone())
        .unwrap_or_else(|| ctx.base_sha.clone());
    let packet = ReviewPacket::build(
        ctx.repo_path(),
        ctx.base_sha.as_str(),
        from.as_str(),
        commit.as_str(),
        &ctx.config.review.generated_patterns,
    )
    .await?;
    turn.contract = reply_contract(
        SUBMIT_SPEC_VERDICT,
        r#"{"correctness": "pass", "simplicity": "pass", "scope_fit": {"revise": "..."}, "reviewed_files": ["tests/x.rs"]}"#,
    );
    let Some(parsed) = run_spec_review_batches(ctx, &mut turn, &brief, &packet, followup).await?
    else {
        return Ok(());
    };
    let verdict = SpecVerdict {
        correctness: parsed.correctness,
        simplicity: parsed.simplicity,
        scope_fit: parsed.scope_fit,
        reviewer: member,
        reviewed_at_utc: now_utc(),
    };
    if !verdict.all_pass() {
        let body = format!("spec review: {}", verdict.revision_reasons().join("; "));
        ctx.feedback(spec.author.as_str(), &body).await;
    }
    let hashes = hash_spec_files(ctx.repo_path(), commit.as_str(), &spec.test_paths).await?;
    let file_hashes: BTreeMap<String, String> = hashes
        .into_iter()
        .map(|(path, oid)| (path, String::from(oid)))
        .collect();
    ctx.send(SchedulerEvent::SpecVerdictSubmitted {
        ticket_id: ticket_id.clone(),
        spec_id: spec.id,
        verdict,
        file_hashes,
    });
    Ok(())
}

async fn run_spec_review_batches(
    ctx: &Arc<RunCtx>,
    turn: &mut TurnSpec,
    brief: &str,
    packet: &ReviewPacket,
    followup: Option<DiffReviewFollowup>,
) -> Result<Option<SpecVerdictReply>, EngineError> {
    let manifest = packet.format_manifest();
    let Some(outcome) = run_verifier_batches::<SpecVerdictReply, _, _, _>(
        ctx,
        turn,
        packet,
        followup,
        MAX_SPEC_COVERAGE_FOLLOWUPS,
        |batch, idx, total| {
            let note = crate::review_batches::batch_note(idx, total, false);
            format!(
                "{brief}\n{manifest}\n## Spec diff{note}\n```diff\n{}```\n\nInclude \
                 `reviewed_files` with the exact repo-relative paths of every hand-written file \
                 you reviewed.\n",
                batch.render_diff()
            )
        },
        |batch, idx, total, missing| {
            let note = crate::review_batches::batch_note(idx, total, true);
            format!(
                "{brief}\n{manifest}\n## Spec diff{note}\nYour previous verdict missed \
                 these hand-written files: {}.\nReview them below and list them in \
                 `reviewed_files`:\n```diff\n{}```\n",
                missing.join(", "),
                batch.render_diff()
            )
        },
        |reply| (reply.reviewed_files.as_slice(), spec_reply_all_pass(reply)),
    )
    .await?
    else {
        return Ok(None);
    };
    let Some(mut reply) = outcome.last_reply else {
        let scope_fit = if packet.hand_written.is_empty() {
            CriterionVerdict::Pass
        } else {
            CriterionVerdict::Revise(
                "incomplete spec review: no verifier reply recorded".to_owned(),
            )
        };
        return Ok(Some(SpecVerdictReply {
            correctness: CriterionVerdict::Pass,
            simplicity: CriterionVerdict::Pass,
            scope_fit,
            reviewed_files: Vec::new(),
        }));
    };
    if spec_reply_all_pass(&reply) && !outcome.unreviewed.is_empty() {
        reply.scope_fit = CriterionVerdict::Revise(format!(
            "incomplete spec review: unreviewed hand-written file(s): {}",
            outcome.unreviewed.join(", ")
        ));
    }
    Ok(Some(reply))
}

const fn spec_reply_all_pass(reply: &SpecVerdictReply) -> bool {
    matches!(reply.correctness, CriterionVerdict::Pass)
        && matches!(reply.simplicity, CriterionVerdict::Pass)
        && matches!(reply.scope_fit, CriterionVerdict::Pass)
}

#[cfg(test)]
mod tests {
    use swarm_core::spec::RedTestEvidence;

    use super::{combine_red_tests, spec_fence};

    #[test]
    fn red_tests_across_languages_sum_counts_and_need_every_run_to_compile() {
        let ev = |compiled, total, failed, detail: &str| RedTestEvidence {
            compiled,
            total_tests: total,
            failed_tests: failed,
            non_hollow: true,
            detail: detail.to_owned(),
        };
        let cmds = vec![v(&["cargo", "test"]), v(&["swift", "test"])];
        let both = combine_red_tests(&cmds, vec![ev(true, 3, 1, "a"), ev(true, 2, 2, "b")]);
        assert_eq!(both, ev(true, 5, 3, "`cargo test`: a; `swift test`: b"));
        let broken = combine_red_tests(&cmds, vec![ev(true, 3, 1, "a"), ev(false, 0, 0, "b")]);
        assert!(!broken.compiled && !broken.is_valid_red_test());
        let one = combine_red_tests(&cmds[..1], vec![ev(true, 3, 1, "a")]);
        assert_eq!(one, ev(true, 3, 1, "a"));
        assert!(!combine_red_tests(&[], vec![]).compiled);
    }

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn spec_author_is_confined_to_its_tests_and_the_ticket() {
        let owned = v(&["src/a.*", "tests/a.sh"]);
        assert_eq!(
            spec_fence(&v(&["tests/a.sh"]), &v(&["tests/a.sh"]), &owned),
            Vec::<String>::new()
        );
        // A declared test outside the ticket.
        let outside = spec_fence(&v(&["tests/b.sh"]), &v(&["tests/b.sh"]), &owned);
        assert_ne!(outside, Vec::<String>::new());
        // An undeclared write.
        let stray = spec_fence(&v(&["tests/a.sh", "src/a.rs"]), &v(&["tests/a.sh"]), &owned);
        assert_ne!(stray, Vec::<String>::new());
        // Swarm config, even when the ticket explicitly owns it.
        let all = v(&["**", ".swarm/**", ".swarm.toml"]);
        for path in [".swarm/verify/check", ".swarm.toml"] {
            assert!(
                !spec_fence(&v(&[path]), &v(&[path]), &all).is_empty(),
                "{path}"
            );
        }
        assert!(
            !spec_fence(&[], &v(&["tests/a.sh"]), &owned).is_empty(),
            "nothing written"
        );
    }
}
