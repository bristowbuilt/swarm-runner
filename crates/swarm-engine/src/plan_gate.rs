//! Fast cross-family `plan_review` gate auditing `@coordinator`'s proposed Diamond DAG
//! before tickets enter `WorkflowScheduler`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use swarm_core::config::PlanningConfig;
use swarm_core::ids::{MemberName, TicketId};
use swarm_core::paths::paths_overlap;
use swarm_core::scheduler::SchedulerAction;
use swarm_core::spec_brief::{RunSpecBrief, validate_plan_against_brief};
use swarm_core::ticket::{Ticket, TicketDag};
use swarm_core::types::{RoleId, VerifierLens};

use crate::context::RunCtx;
use crate::error::EngineError;
use crate::prompts::{PlanReviewReply, PlanTicket, SUBMIT_PLAN_REVIEW, reply_contract};
use crate::spec_grounding::verify_paths_exist_on_base;
use crate::supervisor::TurnSpec;

/// Renders `[planning]` (`integration_paths`, `frozen_paths`, + `notes`) from `.swarm.toml`.
pub(crate) fn format_planning_guidance(planning: &PlanningConfig) -> String {
    let has_integration = !planning.integration_paths.is_empty();
    let has_frozen = !planning.frozen_paths.is_empty();
    let notes = planning
        .notes
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty());
    if !has_integration && !has_frozen && notes.is_none() {
        return String::new();
    }
    let mut out = String::from("\n## Repository planning guidance (`.swarm.toml` `[planning]`)\n");
    if has_integration {
        out.push_str(
            "Assign these shared integration / manifest paths to the final Integration Seam \
             ticket (never split across parallel feature slices):\n",
        );
        for path in &planning.integration_paths {
            let _ = writeln!(out, "- `{path}`");
        }
    }
    if has_frozen {
        out.push_str("\nFrozen paths — NEVER include any of these in a ticket's `owned_paths`:\n");
        for path in &planning.frozen_paths {
            let _ = writeln!(out, "- `{path}`");
        }
    }
    if let Some(notes) = notes {
        let _ = writeln!(out, "\nPlanning notes:\n{notes}");
    }
    out
}

/// Renders the locked [`RunSpecBrief`] as JSON when present.
pub(crate) fn format_spec_brief_section(
    brief: Option<&RunSpecBrief>,
) -> Result<String, EngineError> {
    let Some(brief) = brief else {
        return Ok(String::new());
    };
    Ok(format!(
        "\n## Locked Run Spec Brief\n```json\n{}\n```\n",
        serde_json::to_string_pretty(brief)?
    ))
}

/// Collects every `owned_paths` entry across all direct and transitive upstream dependencies
/// of `ticket_id`.
fn upstream_owned_paths(tickets: &[Ticket], ticket_id: &TicketId) -> Vec<String> {
    let by_id: BTreeMap<&TicketId, &Ticket> = tickets.iter().map(|t| (&t.id, t)).collect();
    let mut visited = BTreeSet::new();
    let mut stack: Vec<&TicketId> = by_id
        .get(ticket_id)
        .map(|t| t.depends_on.iter().collect())
        .unwrap_or_default();
    let mut owned = Vec::new();
    while let Some(dep_id) = stack.pop() {
        if !visited.insert(dep_id) {
            continue;
        }
        if let Some(dep) = by_id.get(dep_id) {
            owned.extend(dep.owned_paths.iter().cloned());
            stack.extend(dep.depends_on.iter());
        }
    }
    owned
}

/// Validates `dag` mechanically against `snapshot.spec_brief`, `[planning]` rules,
/// protected check paths, and base-commit existence of `ticket.reference_files` (excluding
/// references owned by an upstream dependency ticket).
pub(crate) async fn validate_plan_brief_and_paths(
    ctx: &RunCtx,
    dag: &TicketDag,
) -> Result<(), EngineError> {
    let snap = ctx.snap();
    let Some(brief) = snap.spec_brief.as_ref() else {
        return Ok(());
    };
    validate_plan_against_brief(
        brief,
        dag.tickets(),
        &ctx.config.planning,
        &ctx.protected_check_paths,
    )?;

    let mut base_refs = Vec::new();
    for ticket in dag.tickets() {
        if ticket.reference_files.is_empty() {
            continue;
        }
        let upstream = upstream_owned_paths(dag.tickets(), &ticket.id);
        for rf in &ticket.reference_files {
            let trimmed = rf.trim();
            if trimmed.is_empty() {
                continue;
            }
            if upstream.iter().any(|owned| paths_overlap(owned, trimmed)) {
                continue;
            }
            base_refs.push(trimmed.to_owned());
        }
    }
    if !base_refs.is_empty() {
        verify_paths_exist_on_base(ctx.workspaces.run_root_path(), &ctx.base_sha, &base_refs)
            .await?;
    }
    Ok(())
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
/// the 6 spec-grounded Diamond DAG criteria. When `prior_feedback` is set, runs the bounded
/// post-revision verification pass checking that the revised DAG addressed the prior feedback.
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
    brief.push_str(&format_spec_brief_section(ctx.snap().spec_brief.as_ref())?);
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
         Audit this proposed DAG (read-only; spot-check cited `existing_patterns` and \
         `reference_files` as needed) against all 6 criteria:\n\
         (a) Complete goal coverage (bullet-by-bullet traceability): verify every numbered/bulleted \
             requirement, UI section, and locked `RunSpecBrief.requirements` ID is explicitly owned \
             via `covers_requirements`; flag any missing, deferred, or partially covered item in \
             `missing_requirements`.\n\
         (b) Invariant enforcement: verify every locked `RunSpecBrief.invariants` rule and relevant \
             `.swarm/rules/*.md` architectural invariant is captured in the owning tickets' \
             `must_haves` and `acceptance_scenarios`.\n\
         (c) Analog & reference-file grounding: spot-check cited `existing_patterns` and \
             `reference_files` to confirm they match real repo conventions.\n\
         (d) Parallel vertical feature slices with disjoint `owned_paths`, no overloaded monolithic \
             all-layer ticket, and no unbuilt-interface dependencies.\n\
         (e) Shared app-shell / `[planning].integration_paths` / build-codegen manifests assigned \
             to a final leaf Integration Seam ticket, with zero overlaps on `[planning].frozen_paths` \
             or protected check paths.\n\
         (f) 3-6 concrete user/failure/offline/lifecycle `acceptance_scenarios`, `>= 2` concrete \
             `must_haves`, explicit `wiring` contracts, and bidirectional flow symmetry across \
             every ticket.\n\
         Request `revise` with `\"blocking\": true` if any goal bullet/UI section lacks ownership, \
         any locked invariant/analog is dropped, or any criterion fails; set `\"blocking\": false` \
         only for minor non-blocking polish suggestions.\n",
        serde_json::to_string_pretty(tickets)?
    );
    turn.brief = brief;
    turn.contract = reply_contract(
        SUBMIT_PLAN_REVIEW,
        r#"{"verdict": "approve", "feedback": null, "blocking": false, "missing_requirements": [], "issues": []}"#,
    );
    ctx.run_turn_parsed::<PlanReviewReply>(&turn).await
}
