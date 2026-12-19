//! Fast cross-family `plan_review` gate auditing `@coordinator`'s proposed Diamond DAG
//! before tickets enter `WorkflowScheduler`.

use std::fmt::Write as _;

use swarm_core::config::PlanningConfig;
use swarm_core::ids::MemberName;
use swarm_core::scheduler::SchedulerAction;
use swarm_core::ticket::{Ticket, TicketDag};
use swarm_core::types::{RoleId, VerifierLens};

use crate::context::RunCtx;
use crate::error::EngineError;
use crate::prompts::{PlanReviewReply, PlanTicket, SUBMIT_PLAN_REVIEW, reply_contract};
use crate::supervisor::TurnSpec;

/// Renders `[planning]` (`integration_paths` + `notes`) from `.swarm.toml`, when present.
pub(crate) fn format_planning_guidance(planning: &PlanningConfig) -> String {
    let has_paths = !planning.integration_paths.is_empty();
    let notes = planning
        .notes
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty());
    if !has_paths && notes.is_none() {
        return String::new();
    }
    let mut out = String::from("\n## Repository planning guidance (`.swarm.toml` `[planning]`)\n");
    if has_paths {
        out.push_str(
            "Assign these shared integration / manifest paths to the final Integration Seam \
             ticket (never split across parallel feature slices):\n",
        );
        for path in &planning.integration_paths {
            let _ = writeln!(out, "- `{path}`");
        }
    }
    if let Some(notes) = notes {
        let _ = writeln!(out, "\nPlanning notes:\n{notes}");
    }
    out
}

/// Converts `@coordinator`'s raw `PlanTicket` list into a validated `TicketDag`.
pub(crate) fn validate_proposed_tickets(
    ctx: &RunCtx,
    plan: Vec<PlanTicket>,
) -> Result<TicketDag, EngineError> {
    let base = ctx.snap().run_root_head;
    let candidate: Vec<Ticket> = plan
        .into_iter()
        .map(|raw| {
            let mut ticket = raw.into_ticket();
            ticket.base_sha.clone_from(&base);
            ticket
        })
        .collect();
    Ok(TicketDag::new(candidate)?)
}

/// Runs one read-only cross-family `VerifierLens::PlanReview` turn auditing `tickets` against
/// the 5 Diamond DAG criteria. When `prior_feedback` is set, runs the bounded post-revision
/// verification pass checking that the revised DAG addressed the prior feedback.
pub(crate) async fn review_plan(
    ctx: &RunCtx,
    tickets: &[Ticket],
    prior_feedback: Option<&str>,
    step: SchedulerAction,
) -> Result<Option<PlanReviewReply>, EngineError> {
    let member = MemberName::parse("plan-review")?;
    let worktree = ctx.workspaces.run_root_path().to_path_buf();
    let mut turn = TurnSpec::new(member, RoleId::Verifier, worktree, step);
    turn.lens = Some(VerifierLens::PlanReview);
    if ctx.snap().healthy_families.len() >= 2 {
        turn.avoid_family = ctx.member_family(&MemberName::coordinator()).await?;
    }

    let mut brief = format!("# Plan Review\n\nRun goal:\n{}\n", ctx.goal.trim());
    brief.push_str(&format_planning_guidance(&ctx.config.planning));
    if let Some(prev) = prior_feedback {
        let _ = write!(
            brief,
            "\n## Follow-up Verification (Post-Revision)\n\
             The previous plan review requested revision:\n{prev}\n\n\
             Verify that this revised DAG resolves every point above without regressions.\n"
        );
    }
    let _ = write!(
        brief,
        "\n## Proposed Ticket DAG\n```json\n{}\n```\n\n\
         Audit this proposed DAG quickly (read-only; inspect top-level directories/manifests only \
         as needed) against all 5 criteria:\n\
         (a) Complete goal coverage (bullet-by-bullet traceability): verify every numbered/bulleted \
             requirement and UI section in the run goal is explicitly owned by a ticket; flag any \
             missing, deferred, or partially covered item.\n\
         (b) Parallel vertical feature slices with disjoint `owned_paths` and no unbuilt-interface \
             dependencies.\n\
         (c) No overloaded monolithic all-layer ticket.\n\
         (d) Shared app-shell / `[planning].integration_paths` / build-codegen manifests assigned \
             to a final Integration Seam ticket.\n\
         (e) 3-6 concrete user/failure/offline/lifecycle `acceptance_scenarios` per ticket, locking \
             relevant `.swarm/rules/*.md` architectural invariants into the owning tickets' \
             `acceptance_scenarios`.\n\
         Request `revise` if any goal bullet/UI section lacks clear ownership or any relevant \
         `.swarm/rules/*.md` invariant is missing from its owning ticket's `acceptance_scenarios`.\n",
        serde_json::to_string_pretty(tickets)?
    );
    turn.brief = brief;
    turn.contract = reply_contract(
        SUBMIT_PLAN_REVIEW,
        r#"{"verdict": "approve", "feedback": null}"#,
    );
    ctx.run_turn_parsed::<PlanReviewReply>(&turn).await
}
