//! PDD Layer 1 proof suite for T2 (`campaign-t2-33-2-2-add-a-ticket-to-a-runn`), Proof Tier: `Stateful`.
//!
//! Covers Part 2 of GitHub #33 ("Add a Ticket to a Running Batch: Endpoint, Guards & Advisor MCP"):
//! - `INV-A1`: Pure mid-run validation & all 5 refusal guards with plain-words messages offering to
//!   queue for the next run (16-ticket cap, final whole-run review/closing, mismatched proof tier
//!   or workflow mode, owned-path overlap with an unmerged ticket while allowing overlap with an
//!   already-merged ticket, and non-pending brief / unknown dependency).
//! - `INV-A2`: Deterministic `t<N+1>` ID, collision-free `t<N+1>-<slug>` channel (`ChannelName::parse`),
//!   `campaign-<channel>` spec ID, dependency resolution by `ticket_id` or `brief_id`, and `Ticket::new`.
//! - `INV-A3`: Pure `@coordinator` `#main` notice formatter wakes `@coordinator` (`parse_post_signals`)
//!   and includes ticket ID, brief ID, `#channel`, spec ID, dependencies, goal, and locked decisions.
//! - `INV-A4`: Atomic `SwarmBroker::append_ticket` and live `SwarmHub::add_ticket_to_running_batch`
//!   (channel, ticket append, `plan.json` track, `AdvisorStore` `Launched`, events, `#main` notice,
//!   coordinator wakeup, and independent builder/reviewer/merge lifecycle).
//! - `INV-A5`: Live refusal guards enforce zero side effects (tickets, channels, `plan.json`, brief
//!   status, and `#main` posts unchanged) and allow overlap once the conflicting ticket is merged.
//! - `INV-A6`: HTTP `POST /api/repos/{repo_id}/runs/{run_id}/tickets` (`200`/`409`/`400`/`404`) and
//!   fail-closed remote-auth `401` guard.
//! - `INV-A7`: Advisor MCP `add_ticket_to_batch` tool schema, `ADVISOR_MCP_TOOLS` whitelist,
//!   `compose_advisor_boot_context` documentation, live success/refusal calls, and `401` auth guard.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::similar_names,
    reason = "PDD proof suite assertions use expect/unwrap/panic for direct counterexample diagnostics"
)]

mod advisor_mcp;
mod core_props;
mod harness;
mod http_api;
mod live_guards;
mod live_lifecycle;

use swarm_runner::core::advisor::{BriefProposal, BriefStatus};
use swarm_runner::core::campaign::{
    AddTicketRefusal, BatchRunPhase, ExistingTicketContext, MAX_CAMPAIGN_TICKETS,
    RunningBatchContext, extract_brief_owned_paths, validate_add_ticket_to_batch,
};
use swarm_runner::core::types::{ProofTier, WorkflowMode};

pub(crate) fn assert_plain_words_refusal(msg: &str, context: &str) {
    assert!(
        !msg.trim().is_empty(),
        "{context}: refusal must be non-empty"
    );
    for forbidden in [
        "ProofTier::",
        "WorkflowMode::",
        "BriefStatus::",
        "BatchRunPhase::",
        "AddTicketRefusal::",
        "not yet implemented",
        "todo!",
    ] {
        assert!(
            !msg.contains(forbidden),
            "{context}: refusal leaked internal Rust/stub token '{forbidden}': {msg}"
        );
    }
    let lower = msg.to_ascii_lowercase();
    assert!(
        lower.contains("queue") && (lower.contains("next run") || lower.contains("next batch")),
        "{context}: refusal must offer in plain words to queue for the next run: {msg}"
    );
}

pub(crate) fn make_brief(
    id: &str,
    title: &str,
    goal: &str,
    decisions: Vec<String>,
    tier: ProofTier,
    mode: WorkflowMode,
    status: BriefStatus,
) -> BriefProposal {
    BriefProposal {
        id: id.to_owned(),
        title: title.to_owned(),
        goal: goal.to_owned(),
        locked_decisions: decisions,
        proof_tier: tier,
        workflow_mode: mode,
        status,
        launched_run_id: None,
        created_at_utc: "2026-12-08T00:00:00Z".to_owned(),
    }
}

pub(crate) fn make_existing_ticket(
    ordinal: usize,
    merged: bool,
    owned_paths: Vec<String>,
) -> ExistingTicketContext {
    let tid = format!("t{ordinal}");
    let ch = format!("{tid}-existing-{ordinal}");
    ExistingTicketContext {
        ticket_id: tid,
        brief_id: Some(format!("brief-ex-{ordinal}")),
        title: format!("Existing Ticket {ordinal}"),
        channel: Some(ch),
        merged,
        owned_paths,
    }
}

pub(crate) fn active_ctx(count: usize, tier: ProofTier, mode: WorkflowMode) -> RunningBatchContext {
    let existing_tickets: Vec<_> = (1..=count)
        .map(|i| make_existing_ticket(i, false, vec![format!("src/mod_{i}/**")]))
        .collect();
    let existing_channels = existing_tickets
        .iter()
        .filter_map(|t| t.channel.clone())
        .collect();
    RunningBatchContext {
        run_id: "run-20261208-0001".to_owned(),
        proof_tier: tier,
        workflow_mode: mode,
        phase: BatchRunPhase::Active,
        existing_tickets,
        existing_channels,
    }
}

// =========================================================================
// INV-A1: Explicit Unit Tests for All 5 Refusal Guards & Path Extraction
// =========================================================================

#[test]
fn inv_a1_guard_1_sixteen_ticket_cap() {
    assert_eq!(MAX_CAMPAIGN_TICKETS, 16);
    let ctx = active_ctx(16, ProofTier::Stateful, WorkflowMode::Standard);
    let cand = make_brief(
        "brief-17",
        "Seventeenth Feature",
        "Implement feature in `src/extra.rs`.",
        vec![],
        ProofTier::Stateful,
        WorkflowMode::Standard,
        BriefStatus::Pending,
    );

    let err = validate_add_ticket_to_batch(&ctx, &cand, &[], &[])
        .expect_err("16-ticket batch must refuse a 17th ticket");
    assert!(err.is_conflict(), "ticket cap refusal must be a conflict");
    assert_eq!(
        err,
        AddTicketRefusal::TicketCapReached {
            current_count: 16,
            max_count: 16,
        }
    );
    let msg = err.to_string();
    assert_plain_words_refusal(&msg, "guard 1 cap");
    assert!(msg.contains("16"), "cap message must mention 16: {msg}");
}

#[test]
fn inv_a1_guard_2_final_whole_run_review_or_later() {
    let cand = make_brief(
        "brief-late",
        "Late Feature",
        "Update `src/late.rs`.",
        vec![],
        ProofTier::Stateful,
        WorkflowMode::Standard,
        BriefStatus::Pending,
    );

    for phase in [BatchRunPhase::FinalReview, BatchRunPhase::ClosingOrEnded] {
        let mut ctx = active_ctx(2, ProofTier::Stateful, WorkflowMode::Standard);
        ctx.phase = phase;
        let err = validate_add_ticket_to_batch(&ctx, &cand, &[], &[])
            .expect_err("final review or later must refuse new tickets");
        assert!(
            err.is_conflict(),
            "phase {phase:?} refusal must be conflict"
        );
        assert_eq!(err, AddTicketRefusal::RunInFinalReviewOrLater { phase });
        let msg = err.to_string();
        assert_plain_words_refusal(&msg, "guard 2 phase");
        let lower = msg.to_ascii_lowercase();
        assert!(
            lower.contains("final")
                || lower.contains("review")
                || lower.contains("closing")
                || lower.contains("ended")
                || lower.contains("finished")
                || lower.contains("stopped"),
            "phase message must explain review/closing state: {msg}"
        );
    }
}

#[test]
fn inv_a1_guard_3_mismatched_workflow_mode_and_proof_tier() {
    let ctx_std_none = active_ctx(1, ProofTier::None, WorkflowMode::Standard);

    let wrong_mode = make_brief(
        "brief-qf",
        "Quick Fix",
        "Patch `src/patch.rs`.",
        vec![],
        ProofTier::None,
        WorkflowMode::QuickFix,
        BriefStatus::Pending,
    );
    let mode_err = validate_add_ticket_to_batch(&ctx_std_none, &wrong_mode, &[], &[])
        .expect_err("mismatched workflow mode must be refused");
    assert!(mode_err.is_conflict());
    assert_eq!(
        mode_err,
        AddTicketRefusal::WorkflowModeMismatch {
            brief_mode: WorkflowMode::QuickFix,
            run_mode: WorkflowMode::Standard,
        }
    );
    let mode_msg = mode_err.to_string();
    assert_plain_words_refusal(&mode_msg, "guard 3 workflow mode");
    let mode_lower = mode_msg.to_ascii_lowercase();
    assert!(
        mode_lower.contains("mode") || mode_lower.contains("workflow"),
        "workflow mode message must mention mode: {mode_msg}"
    );

    let higher_tier = make_brief(
        "brief-st",
        "Stateful Feature",
        "Add `src/stateful.rs`.",
        vec![],
        ProofTier::Stateful,
        WorkflowMode::Standard,
        BriefStatus::Pending,
    );
    let tier_err = validate_add_ticket_to_batch(&ctx_std_none, &higher_tier, &[], &[])
        .expect_err("higher proof tier on none-tier run must be refused");
    assert!(tier_err.is_conflict());
    assert_eq!(
        tier_err,
        AddTicketRefusal::ProofTierMismatch {
            brief_tier: ProofTier::Stateful,
            run_tier: ProofTier::None,
        }
    );
    let tier_msg = tier_err.to_string();
    assert_plain_words_refusal(&tier_msg, "guard 3 proof tier");
    let tier_lower = tier_msg.to_ascii_lowercase();
    assert!(
        tier_lower.contains("proof") || tier_lower.contains("tier") || tier_lower.contains("pdd"),
        "proof tier message must mention proof tier: {tier_msg}"
    );

    let ctx_std_stateful = active_ctx(1, ProofTier::Stateful, WorkflowMode::Standard);
    let lower_tier = make_brief(
        "brief-ct",
        "Contract Feature",
        "Add `src/contract.rs`.",
        vec![],
        ProofTier::Contract,
        WorkflowMode::Standard,
        BriefStatus::Pending,
    );
    validate_add_ticket_to_batch(&ctx_std_stateful, &lower_tier, &[], &[])
        .expect("contract brief must fit inside a stateful run with matching mode");
}

#[test]
fn inv_a1_guard_4_owned_path_overlap_unmerged_refused_merged_allowed() {
    let mut ctx = active_ctx(1, ProofTier::Stateful, WorkflowMode::Standard);
    ctx.existing_tickets[0].owned_paths =
        vec!["src/core/campaign.rs".to_owned(), "src/core/".to_owned()];
    ctx.existing_tickets[0].merged = false;

    let overlapping = make_brief(
        "brief-ov",
        "Campaign Helper",
        "Refactor `src/core/campaign.rs` to add validation.",
        vec!["Keep public API stable".to_owned()],
        ProofTier::Stateful,
        WorkflowMode::Standard,
        BriefStatus::Pending,
    );
    let err = validate_add_ticket_to_batch(&ctx, &overlapping, &[], &[])
        .expect_err("overlap with unmerged ticket must be refused");
    assert!(err.is_conflict());
    assert!(
        matches!(
            &err,
            AddTicketRefusal::OwnedPathOverlap {
                conflicting_ticket_id,
                ..
            } if conflicting_ticket_id == "t1"
        ),
        "expected OwnedPathOverlap against t1, got: {err:?}"
    );
    let msg = err.to_string();
    assert_plain_words_refusal(&msg, "guard 4 overlap");
    assert!(
        msg.contains("t1") && msg.contains("src/core/campaign.rs"),
        "overlap message must name conflicting ticket and path: {msg}"
    );

    ctx.existing_tickets[0].owned_paths = vec!["src/adapters/hub/**".to_owned()];
    let plain_brief = make_brief(
        "brief-ov2",
        "Hub Change",
        "Adjust hub lifecycle.",
        vec![],
        ProofTier::Stateful,
        WorkflowMode::Standard,
        BriefStatus::Pending,
    );
    let glob_err = validate_add_ticket_to_batch(
        &ctx,
        &plain_brief,
        &[],
        &["src/adapters/hub/lifecycle/campaign.rs".to_owned()],
    )
    .expect_err("glob overlap with unmerged ticket must be refused");
    assert!(glob_err.is_conflict());
    assert_plain_words_refusal(&glob_err.to_string(), "guard 4 glob overlap");

    ctx.existing_tickets[0].merged = true;
    ctx.existing_tickets[0].owned_paths = vec!["src/core/campaign.rs".to_owned()];
    let ok = validate_add_ticket_to_batch(&ctx, &overlapping, &[], &[])
        .expect("overlap with an already-merged ticket must be allowed");
    assert_eq!(ok.ticket_id, "t2");
}

#[test]
fn inv_a1_guard_5_non_pending_brief_and_unknown_dependencies() {
    let ctx = active_ctx(2, ProofTier::Stateful, WorkflowMode::Standard);

    for status in [BriefStatus::Launched, BriefStatus::Dismissed] {
        let non_pending = make_brief(
            "brief-np",
            "Old Brief",
            "Update `src/old.rs`.",
            vec![],
            ProofTier::Stateful,
            WorkflowMode::Standard,
            status,
        );
        let err = validate_add_ticket_to_batch(&ctx, &non_pending, &[], &[])
            .expect_err("non-pending brief must be refused");
        assert!(!err.is_conflict(), "non-pending brief should map to 400");
        assert_eq!(
            err,
            AddTicketRefusal::BriefNotPending {
                brief_id: "brief-np".to_owned(),
                status,
            }
        );
        assert_plain_words_refusal(&err.to_string(), "guard 5 non-pending");
    }

    let pending = make_brief(
        "brief-new",
        "New Feature",
        "Update `src/new.rs`.",
        vec![],
        ProofTier::Stateful,
        WorkflowMode::Standard,
        BriefStatus::Pending,
    );
    for bad_dep in ["t99", "brief-missing", "brief-new", "   "] {
        let err = validate_add_ticket_to_batch(&ctx, &pending, &[bad_dep.to_owned()], &[])
            .expect_err("unknown/invalid dependency must be refused");
        assert!(!err.is_conflict(), "unknown dependency should map to 400");
        assert!(
            matches!(&err, AddTicketRefusal::UnknownDependency { .. }),
            "expected UnknownDependency for '{bad_dep}', got: {err:?}"
        );
        let msg = err.to_string();
        assert_plain_words_refusal(&msg, "guard 5 unknown dep");
        if !bad_dep.trim().is_empty() {
            assert!(
                msg.contains(bad_dep.trim()),
                "unknown dependency message must name '{bad_dep}': {msg}"
            );
        }
    }

    let ok = validate_add_ticket_to_batch(
        &ctx,
        &pending,
        &[
            "t1".to_owned(),
            "brief-ex-2".to_owned(),
            "brief-ex-1".to_owned(),
        ],
        &[],
    )
    .expect("valid ticket_id and brief_id deps must succeed");
    assert_eq!(ok.ticket_id, "t3");
    assert_eq!(ok.depends_on, vec!["t1".to_owned(), "t2".to_owned()]);
}

#[test]
fn inv_a1_extract_brief_owned_paths_ignores_urls_routes_and_ratios() {
    let brief = make_brief(
        "brief-paths",
        "Parse Paths",
        "Edit `src/core/campaign.rs`, (src/adapters/hub/**), and `desktop/Cargo.toml`.\n\
         Expose POST /api/repos/{repo}/runs/{run}/tickets and see https://example.com/a/b.rs.\n\
         Part 2/2 handles 409/400/404 and skips ../escape.rs.",
        vec!["Touch tests/pdd_add_ticket_mid_run/main.rs cleanly".to_owned()],
        ProofTier::Stateful,
        WorkflowMode::Standard,
        BriefStatus::Pending,
    );
    let paths = extract_brief_owned_paths(&brief);
    assert!(
        paths.contains(&"src/core/campaign.rs".to_owned()),
        "got: {paths:?}"
    );
    assert!(
        paths.contains(&"src/adapters/hub/**".to_owned()),
        "got: {paths:?}"
    );
    assert!(
        paths.contains(&"desktop/Cargo.toml".to_owned()),
        "got: {paths:?}"
    );
    assert!(
        paths.contains(&"tests/pdd_add_ticket_mid_run/main.rs".to_owned()),
        "got: {paths:?}"
    );
    for noise in [
        "/api/repos/{repo}/runs/{run}/tickets",
        "https://example.com/a/b.rs",
        "2/2",
        "409/400/404",
        "../escape.rs",
    ] {
        assert!(
            !paths
                .iter()
                .any(|p| p.contains(noise) || p.contains("..") || p.starts_with('/')),
            "must not extract non-repo token '{noise}': {paths:?}"
        );
    }
}
