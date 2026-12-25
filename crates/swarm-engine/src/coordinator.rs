//! `@coordinator`: kickoff planning and exception resolution only. Its decisions become
//! ordinary scheduler events (or an owner decision card); it can never advance a routine
//! ticket or waive a gate.

use std::fmt::Write as _;
use std::sync::Arc;

use crate::context::{RunCtx, clip};
use crate::error::EngineError;
use crate::plan_gate::{
    format_planning_guidance, format_spec_brief_section, review_plan,
    validate_plan_brief_and_paths, validate_proposed_tickets,
};
use crate::prompts::{
    ExceptionReply, PlanReply, PlanReviewReply, PlanReviewVerdict, PlanTicket, SUBMIT_PLAN,
    parse_reply, reply_contract,
};
use crate::spec_grounding::ground_spec_brief;
use crate::supervisor::TurnSpec;
use swarm_core::gates::ProofRecord;
use swarm_core::ids::{MemberName, TicketId};
use swarm_core::ports::CheckStatus;
use swarm_core::scheduler::{
    Actor, CoordinatorException, RunSnapshot, RunState, SchedulerAction, SchedulerEvent,
};
use swarm_core::spec::{SpecState, SpecVerdict};
use swarm_core::ticket::{Ticket, TicketDag, TicketState};
use swarm_core::types::RoleId;

/// Planning attempts before the run reports an error.
const PLAN_ATTEMPTS: usize = 2;
/// Bytes of a rejection shown to `@coordinator`.
const REJECTION_BYTES: usize = 8 * 1024;

fn turn(ctx: &RunCtx, step: SchedulerAction) -> TurnSpec {
    TurnSpec::new(
        MemberName::coordinator(),
        RoleId::Coordinator,
        ctx.workspaces.run_root_path().to_path_buf(),
        step,
    )
}

fn tickets(plan: Vec<PlanTicket>) -> Vec<Ticket> {
    plan.into_iter().map(PlanTicket::into_ticket).collect()
}

/// Renders recorded pre-existing baseline failures (when the owner proceeded past a red base)
/// as facts for `@coordinator`.
fn format_known_baseline_failures(failures: &[swarm_core::baseline::BaselineFailure]) -> String {
    if failures.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "\n## Known baseline failures (pre-existing on untouched base commit; owner chose to proceed)\n",
    );
    for f in failures {
        let _ = writeln!(out, "- [{}] {}", f.step, f.summary.trim());
        if !f.signature.failed_stages.is_empty() {
            let _ = writeln!(
                out,
                "  failing stages: {}",
                f.signature.failed_stages.join(", ")
            );
        }
        if !f.signature.failed_tests.is_empty() {
            let _ = writeln!(
                out,
                "  failing tests: {}",
                f.signature.failed_tests.join(", ")
            );
        } else if !f.signature.failed_commands.is_empty() {
            let _ = writeln!(
                out,
                "  failing commands: {}",
                f.signature.failed_commands.join(", ")
            );
        }
    }
    out
}

const GROUNDED_PLAN_EXAMPLE: &str = r#"{"tickets": [{"id": "t1", "title": "...", "goal": "...", "owned_paths": ["src/x.rs"], "depends_on": [], "covers_requirements": ["R1"], "must_haves": ["...", "..."], "reference_files": ["src/x.rs"], "wiring": ["..."], "acceptance_scenarios": ["...", "...", "..."]}]}"#;
const BASIC_PLAN_EXAMPLE: &str = r#"{"tickets": [{"id": "t1", "title": "...", "goal": "...", "owned_paths": ["src/x.rs"], "depends_on": [], "acceptance_scenarios": ["...", "...", "..."]}]}"#;

/// Asks `@coordinator` for a valid `TicketDag` (retrying once on malformed JSON, DAG errors,
/// or Stage 2 brief/path validation errors).
async fn propose_valid_dag(
    ctx: &RunCtx,
    revision: Option<(&[Ticket], &str)>,
    step: SchedulerAction,
) -> Result<Option<TicketDag>, EngineError> {
    let snap = ctx.snap();
    let enforce_brief = snap.rigour.requires_plan_review() && snap.spec_brief.is_some();
    let mut spec = turn(ctx, step);
    spec.coordinator_stage = Some(crate::prompt_slicing::CoordinatorStage::Planning);
    spec.contract = reply_contract(
        SUBMIT_PLAN,
        if enforce_brief {
            GROUNDED_PLAN_EXAMPLE
        } else {
            BASIC_PLAN_EXAMPLE
        },
    );
    let guidance = format_planning_guidance(&ctx.config.planning);
    let brief_section = format_spec_brief_section(snap.spec_brief.as_ref())?;
    let baseline_notes = format_known_baseline_failures(snap.known_baseline_failures());
    let mut problem = String::new();
    for _ in 0..PLAN_ATTEMPTS {
        let mut brief = format!("# Kickoff\n\nRun goal:\n{}\n", ctx.goal.trim());
        brief.push_str(&guidance);
        brief.push_str(&brief_section);
        brief.push_str(&baseline_notes);
        if enforce_brief {
            brief.push_str(
                "\nStage 2 requirements: cover every `RunSpecBrief.requirements` ID via \
                 `covers_requirements`, supply `>= 3` concrete `acceptance_scenarios` and `>= 2` \
                 `must_haves` per ticket, cite only real `reference_files` (or outputs owned by \
                 upstream `depends_on` tickets), declare `wiring` contracts, keep \
                 `[planning].integration_paths` on a final leaf ticket, and never overlap \
                 `[planning].frozen_paths` or protected check paths.\n",
            );
        }
        if let Some((prev_tickets, feedback)) = revision {
            let _ = write!(
                brief,
                "\n## Cross-family plan review requested 1 revision\n{feedback}\n\n\
                 Previous proposed DAG:\n```json\n{}\n```\n\
                 Revise the ticket DAG to address this feedback.\n",
                serde_json::to_string_pretty(prev_tickets)?
            );
        }
        if !problem.is_empty() {
            let _ = write!(brief, "\nYour previous plan was rejected: {problem}\n");
        }
        spec.brief = brief;
        let Some(reply) = ctx.run_turn(&spec).await? else {
            return Ok(None);
        };
        let validated = match parse_reply::<PlanReply>(reply.submission.as_ref(), &reply.text)
            .and_then(|plan| validate_proposed_tickets(ctx, plan.tickets))
        {
            Ok(dag) if enforce_brief => match validate_plan_brief_and_paths(ctx, &dag).await {
                Ok(()) => Ok(dag),
                Err(err) => Err(err),
            },
            other => other,
        };
        match validated {
            Ok(dag) => return Ok(Some(dag)),
            Err(err @ (EngineError::InvalidInput(_) | EngineError::Core(_))) => {
                problem = err.to_string();
            }
            Err(err) => return Err(err),
        }
    }
    Err(EngineError::InvalidInput(format!(
        "@coordinator produced no valid plan: {problem}"
    )))
}

/// Marker in `WakeCoordinatorKickoff::feedback` distinguishing a re-run of the post-revision
/// `plan_review` verification pass from a re-run of `@coordinator`'s revision turn.
pub(crate) const RECHECK_FEEDBACK_PREFIX: &str = "[plan_review_recheck]\n";

fn normalize_review_feedback(feedback: Option<&str>) -> String {
    feedback
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Revise the ticket DAG to satisfy all 6 plan_review criteria.")
        .to_owned()
}

fn format_plan_review_feedback(reply: &PlanReviewReply) -> String {
    let mut parts = Vec::new();
    if let Some(fb) = reply.feedback.as_deref().map(str::trim)
        && !fb.is_empty()
    {
        parts.push(fb.to_owned());
    }
    let missing: Vec<&str> = reply
        .missing_requirements
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if !missing.is_empty() {
        parts.push(format!("Missing requirements: {}", missing.join(", ")));
    }
    let issues: Vec<&str> = reply
        .issues
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if !issues.is_empty() {
        parts.push(format!("Issues: {}", issues.join("; ")));
    }
    if parts.is_empty() {
        normalize_review_feedback(None)
    } else {
        parts.join("\n")
    }
}

async fn revise_draft(
    ctx: &RunCtx,
    draft: &[Ticket],
    prior: &str,
) -> Result<Option<Vec<Ticket>>, EngineError> {
    let step = SchedulerAction::WakeCoordinatorKickoff {
        draft: draft.to_vec(),
        feedback: Some(prior.to_owned()),
    };
    let Some(revised) = propose_valid_dag(ctx, Some((draft, prior)), step).await? else {
        return Ok(None);
    };
    Ok(Some(revised.into_tickets()))
}

async fn post_remaining_review_feedback(ctx: &RunCtx, remaining: &str) {
    let note = format!(
        "Plan review still requested non-blocking revisions after 1 bounded revision pass; \
         proceeding with the revised DAG.\nRemaining feedback:\n{remaining}"
    );
    if let Err(err) = ctx
        .store
        .post_message("owner", "hub", &note, &crate::time::now_utc())
        .await
    {
        tracing::warn!(
            run = %ctx.run_id,
            %err,
            "cannot post remaining plan_review feedback to the board"
        );
    }
}

/// `WakeCoordinatorKickoff`: in `Standard`/`Formal`, run Stage 1 `RunSpecBrief` grounding
/// (unless already locked on `snapshot.spec_brief`), propose & mechanically validate the DAG
/// (Stage 2), run the cross-family `plan_review` gate (at most 1 bounded revision pass + 1
/// bounded follow-up review pass), escalate blocking 2nd `Revise` replies via
/// `PlanReviewEscalated`, and otherwise submit `PlanSubmitted`. `Tweak`/`Fast` skip Stage 1,
/// brief validation, and `plan_review` entirely.
pub(crate) async fn kickoff(
    ctx: &Arc<RunCtx>,
    draft: Vec<Ticket>,
    feedback: Option<String>,
) -> Result<(), EngineError> {
    let requires_review = ctx.snap().rigour.requires_plan_review();
    if requires_review && draft.is_empty() && ctx.snap().spec_brief.is_none() {
        let Some(brief) = ground_spec_brief(ctx, SchedulerAction::kickoff()).await? else {
            return Ok(());
        };
        ctx.submit(SchedulerEvent::SpecBriefSubmitted { brief })
            .await?;
    }
    let draft = if draft.is_empty() {
        let step = SchedulerAction::kickoff();
        let Some(dag) = propose_valid_dag(ctx, None, step).await? else {
            return Ok(());
        };
        dag.into_tickets()
    } else {
        TicketDag::new(draft)?.into_tickets()
    };
    let final_tickets = if requires_review {
        let (revised, prior_feedback) = if let Some(fb) = feedback {
            if let Some(prior) = fb.strip_prefix(RECHECK_FEEDBACK_PREFIX) {
                (draft, prior.to_owned())
            } else {
                let Some(revised) = revise_draft(ctx, &draft, &fb).await? else {
                    return Ok(());
                };
                (revised, fb)
            }
        } else {
            let step = SchedulerAction::WakeCoordinatorKickoff {
                draft: draft.clone(),
                feedback: None,
            };
            let Some(review) = review_plan(ctx, &draft, None, step).await? else {
                return Ok(());
            };
            match review.verdict {
                PlanReviewVerdict::Approve => {
                    return ctx
                        .submit(SchedulerEvent::PlanSubmitted { tickets: draft })
                        .await;
                }
                PlanReviewVerdict::Revise => {
                    let prior = format_plan_review_feedback(&review);
                    let Some(revised) = revise_draft(ctx, &draft, &prior).await? else {
                        return Ok(());
                    };
                    (revised, prior)
                }
            }
        };
        let recheck_step = SchedulerAction::WakeCoordinatorKickoff {
            draft: revised.clone(),
            feedback: Some(format!("{RECHECK_FEEDBACK_PREFIX}{prior_feedback}")),
        };
        let Some(recheck) = review_plan(ctx, &revised, Some(&prior_feedback), recheck_step).await?
        else {
            return Ok(());
        };
        if recheck.verdict == PlanReviewVerdict::Revise {
            let remaining = format_plan_review_feedback(&recheck);
            if recheck.blocking.unwrap_or(true) {
                return ctx
                    .submit(SchedulerEvent::PlanReviewEscalated {
                        draft: revised,
                        feedback: remaining,
                    })
                    .await;
            }
            post_remaining_review_feedback(ctx, &remaining).await;
        }
        revised
    } else {
        draft
    };
    ctx.submit(SchedulerEvent::PlanSubmitted {
        tickets: final_tickets,
    })
    .await
}

async fn apply_fence_expansion(
    ctx: &RunCtx,
    ticket_state: Option<TicketState>,
    ticket_id: swarm_core::ids::TicketId,
    add_paths: Vec<String>,
    reason: String,
) -> Result<(), EngineError> {
    let event = SchedulerEvent::TicketFenceExpanded {
        ticket_id: ticket_id.clone(),
        add_paths: add_paths.clone(),
        reason: reason.clone(),
        frozen_paths: ctx.config.planning.frozen_paths.clone(),
        protected_check_paths: ctx.protected_check_paths.clone(),
    };
    ctx.submit(event).await?;
    let target = if ticket_state == Some(TicketState::SpecAuthoring) {
        crate::flow_spec::spec_author_name(&ticket_id)?
    } else {
        crate::flow_build::builder_name(&ticket_id)?
    };
    let body = format!(
        "fence expanded (+[{}]): {}; continue and submit your build",
        add_paths.join(", "),
        reason.trim()
    );
    ctx.feedback(target.as_str(), &body).await;
    Ok(())
}

/// Why `ticket_id` was last sent back, and which files its builder may not touch: what tells a
/// retry from a respec.
pub(crate) fn rejection_evidence(snap: &RunSnapshot, ticket_id: &TicketId) -> String {
    let spec = snap.specs.iter().rev().find(|s| &s.ticket_id == ticket_id);
    let mut out = String::new();
    if let Some(s) = spec.filter(|s| s.state == SpecState::Locked) {
        let _ = writeln!(
            out,
            "\nLocked spec tests (the builder cannot edit them; an error in one needs \
             `respec_ticket`): {}",
            s.test_paths.join(", ")
        );
    }
    let reasons = spec
        .filter(|s| s.state == SpecState::Reviewing)
        .and_then(|s| s.verdict.as_ref())
        .map(SpecVerdict::revision_reasons)
        .filter(|r| !r.is_empty());
    let proof = || {
        let ours = |p: &&ProofRecord| p.ticket_id.as_ref() == Some(ticket_id);
        // Only the latest: behind a pass, an older failure is not why it came back.
        let p = snap.proofs.iter().rev().find(ours)?;
        let p = Some(p).filter(|p| p.status == CheckStatus::Failed)?;
        let output = p.output.as_deref().unwrap_or("");
        Some(format!("{}\n{output}", p.summary))
    };
    if let Some(why) = reasons.map(|r| r.join("\n")).or_else(proof) {
        // Tildes: the text may hold backtick fences of its own.
        let why = clip(why.trim(), REJECTION_BYTES);
        let _ = writeln!(out, "\n## Last rejection\n~~~~~\n{why}\n~~~~~");
    }
    out
}

/// `WakeCoordinatorException`: one decision, applied through the scheduler or the owner.
pub(crate) async fn exception(
    ctx: &Arc<RunCtx>,
    exc: CoordinatorException,
) -> Result<(), EngineError> {
    let _guard = ctx.exc_lock.lock().await;
    let snap = ctx.snap();
    if let CoordinatorException::FinalCheckFailed { check_id, .. } = &exc
        && snap.stage() != exc.expected_stage()
    {
        tracing::debug!(run = %ctx.run_id, %check_id, state = %snap.stage().as_str(), "stale check exception dropped");
        return Ok(());
    }
    let mut spec = turn(ctx, SchedulerAction::WakeCoordinatorException(exc.clone()));
    spec.coordinator_stage = Some(crate::prompt_slicing::CoordinatorStage::Exception);
    let mut brief = format!(
        "# Exception\n\n```json\n{}\n```\n\nRun state: {}\n\nRun goal:\n{}\n{}\n## Tickets\n",
        serde_json::to_string_pretty(&exc)?,
        snap.stage().as_str(),
        ctx.goal.trim(),
        format_known_baseline_failures(snap.known_baseline_failures())
    );
    for t in &snap.tickets {
        let _ = writeln!(
            brief,
            "- `{}` [{}] revisions={} owned={:?}: {}",
            t.id,
            t.state.as_str(),
            t.revision_count,
            t.owned_paths,
            t.title
        );
    }
    if let CoordinatorException::ReviewRoundsExceeded { ticket_id, .. } = &exc {
        brief.push_str(&rejection_evidence(&snap, ticket_id));
    }
    spec.brief = brief;
    let (actions, example) = match snap.stage() {
        RunState::FinalVerification | RunState::BlindCouncil => (
            "append_tickets | request_gate_override | escalate",
            r#"{"action": "request_gate_override", "gate_id": "...", "reason": "..."}"#,
        ),
        _ => {
            let ex = if matches!(exc, CoordinatorException::FenceExpansionRequested { .. }) {
                r#"{"action": "expand_ticket_fence", "ticket_id": "t1", "add_paths": ["src/seam.rs"], "reason": "1-file compile seam"}"#
            } else {
                r#"{"action": "retry_ticket", "ticket_id": "t1"}"#
            };
            (
                "expand_ticket_fence | retry_ticket | respec_ticket | cancel_ticket | append_tickets | escalate",
                ex,
            )
        }
    };
    spec.contract = reply_contract(actions, example);
    let Some(decision) = ctx.run_turn_parsed::<ExceptionReply>(&spec).await? else {
        return Ok(());
    };
    let event = match decision {
        ExceptionReply::RetryTicket { ticket_id } => SchedulerEvent::TicketRetried {
            ticket_id,
            actor: Actor::InRunCoordinator,
        },
        ExceptionReply::RespecTicket { ticket_id, reason } => {
            SchedulerEvent::TicketRespecced { ticket_id, reason }
        }
        ExceptionReply::ExpandTicketFence {
            ticket_id,
            add_paths,
            reason,
        } => {
            let ticket_state = snap
                .tickets
                .iter()
                .find(|t| t.id == ticket_id)
                .map(|t| t.state);
            return apply_fence_expansion(ctx, ticket_state, ticket_id, add_paths, reason).await;
        }
        ExceptionReply::CancelTicket { ticket_id } => SchedulerEvent::TicketCancelled {
            ticket_id,
            actor: Actor::InRunCoordinator,
        },
        ExceptionReply::AppendTickets { tickets: plan } => SchedulerEvent::TicketsAppended {
            tickets: tickets(plan),
        },
        ExceptionReply::RequestGateOverride { gate_id, reason } => {
            SchedulerEvent::GateOverrideRequested { gate_id, reason }
        }
        ExceptionReply::Escalate { reason } => {
            return Err(EngineError::Conflict(format!(
                "@coordinator escalated to the owner: {reason}"
            )));
        }
    };
    ctx.submit(event).await
}
