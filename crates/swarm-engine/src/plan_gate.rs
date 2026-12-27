//! Fast cross-family `plan_review` gate auditing `@coordinator`'s proposed Diamond DAG
//! before tickets enter `WorkflowScheduler`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use swarm_core::config::PlanningConfig;
use swarm_core::ids::{MemberName, TicketId};
use swarm_core::paths::paths_overlap;
use swarm_core::scheduler::{RunState, SchedulerAction};
use swarm_core::spec_brief::{RunSpecBrief, validate_plan_against_brief};
use swarm_core::ticket::{Ticket, TicketDag};
use swarm_core::types::{RoleId, VerifierLens};

use crate::context::RunCtx;
use crate::error::EngineError;
use crate::prompts::{PlanReviewReply, PlanTicket, SUBMIT_PLAN_REVIEW};
use crate::spec_grounding::verify_paths_exist_on_base;
use crate::supervisor::TurnSpec;

pub(crate) const QUALITY_PLANNING: &str = r"
Plan each ticket around an observable behavior and a single writer. Keep the implementation,
its call site and regression examples together when they change one outcome. Split only at
a demonstrated ownership, rollback, risk or independently checkable dependency boundary.
Describe each handoff and the consumer that proves it. Name the existing store, adapter or
service to reuse. Reject a second implementation unless the approval explicitly needs it.
For each requirement include the normal outcome, a plausible incorrect result to reject,
and an adjacent behavior to preserve. Allocate concrete test paths inside the ticket's
approved scope. A blocked requirement must go back to review, never be dropped to fit.
";

fn immutable_paths(planning: &PlanningConfig, protected_check_paths: &[String]) -> String {
    let mut out = String::new();
    for (label, paths) in [
        (
            "Frozen paths (`frozen_paths`)",
            planning.frozen_paths.as_slice(),
        ),
        (
            "Protected check paths (`protected_check_paths`)",
            protected_check_paths,
        ),
    ] {
        if !paths.is_empty() {
            let _ = writeln!(
                out,
                "\n{label} — immutable, exclude from `owned_paths` and fence expansions:"
            );
            for path in paths {
                let _ = writeln!(out, "- `{path}`");
            }
        }
    }
    out
}

pub(crate) fn format_planning_guidance(
    planning: &PlanningConfig,
    protected_check_paths: &[String],
) -> String {
    let has_integration = !planning.integration_paths.is_empty();
    let immutable = immutable_paths(planning, protected_check_paths);
    let notes = planning
        .notes
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty());
    if !has_integration && immutable.is_empty() && notes.is_none() {
        return String::new();
    }
    let mut out = String::from(
        "\n## Repository planning guidance (`.swarm.toml` `[planning]` and `[checks]`)\n",
    );
    if has_integration {
        out.push_str("Integration paths (`integration_paths`):\n");
        for path in &planning.integration_paths {
            let _ = writeln!(out, "- `{path}`");
        }
    }
    out.push_str(&immutable);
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
    if let Some(design) = &snap.approved_design {
        design.check_plan(dag.tickets())?;
    }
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
/// the locked brief and repository guidance. When `prior_feedback` is set, runs the bounded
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
    brief.push_str(&format_planning_guidance(
        &ctx.config.planning,
        &ctx.protected_check_paths,
    ));
    brief.push_str(&format_spec_brief_section(ctx.snap().spec_brief.as_ref())?);
    if ctx.snap().delivery_scope.is_some() {
        brief.push_str(QUALITY_PLANNING);
    }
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
        "\n## Proposed Ticket DAG\n```json\n{}\n```\n",
        serde_json::to_string_pretty(tickets)?
    );
    turn.brief = brief;
    turn.contract = format!(
        "Call the MCP tool `{SUBMIT_PLAN_REVIEW}` or reply with only a JSON object matching this field schema:\n{}",
        crate::mcp_schema::tool_input_schema(SUBMIT_PLAN_REVIEW)
    );
    ctx.run_turn_parsed::<PlanReviewReply>(&turn).await
}

const APPEND_EXAMPLE: &str = r#"{"action": "append_tickets", "tickets": [{"id": "fix-export", "title": "Repair export", "goal": "Preserve rows on export", "owned_paths": ["src/export.rs", "tests/export.rs"], "depends_on": [], "acceptance_scenarios": ["All rows exported", "Invalid rows report errors", "Empty input preserves headers"]}]}"#;

pub(crate) fn exception_guidance(
    planning: &PlanningConfig,
    protected_check_paths: &[String],
    state: RunState,
    fence_requested: bool,
) -> (String, String) {
    let (actions, example) = match state {
        RunState::FinalVerification | RunState::BlindCouncil => (
            "append_tickets | request_gate_override | escalate",
            r#"{"action": "request_gate_override", "gate_id": "full_check_on_head", "reason": "..."}"#,
        ),
        _ => (
            "expand_ticket_fence | retry_ticket | respec_ticket | cancel_ticket | append_tickets | escalate",
            if fence_requested {
                r#"{"action": "expand_ticket_fence", "ticket_id": "t1", "add_paths": ["src/seam.rs"], "reason": "1-file compile seam"}"#
            } else {
                r#"{"action": "retry_ticket", "ticket_id": "t1"}"#
            },
        ),
    };
    let contract = format!(
        "Choose one allowed action: {actions}.\n\
         Call the corresponding MCP tool with its fields (omit `action`) or reply with only one JSON object including `action`.\n\
         When an override is allowed, `gate_id` is full_check_on_head, locked_spec_tests, project_check:<id>, or blind_council_passed.\n\
         Examples:\n{example}\n{APPEND_EXAMPLE}"
    );
    (immutable_paths(planning, protected_check_paths), contract)
}
