//! PDD Layer 1 proof suite for T2 ("Add a Ticket to a Running Batch: Endpoint, Guards & Advisor MCP").

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::similar_names,
    reason = "PDD proof suite assertions use expect/unwrap/panic for direct counterexample diagnostics"
)]

#[path = "../batch_support/mod.rs"]
mod batch_support;

mod advisor_mcp;
mod http_api;
mod live_guards;
mod live_lifecycle;

use proptest::prelude::*;
use proptest::test_runner::RngSeed;

use swarm_runner::core::advisor::{BriefProposal, BriefStatus};
use swarm_runner::core::campaign::{
    AddTicketRefusal, BatchRunPhase, ExistingTicketContext, MAX_CAMPAIGN_TICKETS,
    RunningBatchContext, extract_brief_owned_paths, format_mid_run_ticket_notice, paths_overlap,
    validate_add_ticket_to_batch,
};
use swarm_runner::core::mentions::parse_post_signals;
use swarm_runner::core::types::{ChannelName, ProofTier, WorkflowMode};

use batch_support::{arb_mode, arb_tier, arb_title, make_brief};

pub(crate) fn assert_plain_words_refusal(msg: &str, context: &str) {
    assert!(!msg.trim().is_empty(), "{context}: refusal empty");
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
            "{context}: leaked '{forbidden}': {msg}"
        );
    }
    let lower = msg.to_ascii_lowercase();
    assert!(
        !lower.contains("queue"),
        "{context}: must not mention queue: {msg}"
    );
    assert!(
        lower.contains("launch it after this run finishes"),
        "{context}: must say 'launch it after this run finishes': {msg}"
    );
}

fn active_ctx(count: usize, tier: ProofTier, mode: WorkflowMode) -> RunningBatchContext {
    RunningBatchContext {
        run_id: "run-20261208-0001".to_owned(),
        proof_tier: tier,
        workflow_mode: mode,
        phase: BatchRunPhase::Active,
        existing_tickets: (1..=count)
            .map(|i| ExistingTicketContext {
                ticket_id: format!("t{i}"),
                brief_id: Some(format!("brief-ex-{i}")),
                title: format!("Existing {i}"),
                channel: Some(format!("t{i}-existing-{i}")),
                merged: false,
                owned_paths: vec![format!("src/mod_{i}/**")],
            })
            .collect(),
    }
}

fn b(id: &str, goal: &str, tier: ProofTier, mode: WorkflowMode, st: BriefStatus) -> BriefProposal {
    make_brief(id, id, goal, vec![], tier, mode, st)
}

#[test]
fn inv_a1_guards_cap_phase_mode_tier_overlap_and_inputs() {
    assert_eq!(MAX_CAMPAIGN_TICKETS, 16);
    let cand = b(
        "b-17",
        "Edit `src/extra.rs`.",
        ProofTier::Stateful,
        WorkflowMode::Standard,
        BriefStatus::Pending,
    );

    // Guard 1: 16-ticket cap
    let cap = validate_add_ticket_to_batch(
        &active_ctx(16, ProofTier::Stateful, WorkflowMode::Standard),
        &cand,
        &[],
    )
    .expect_err("cap");
    assert!(cap.is_conflict());
    assert_eq!(
        cap,
        AddTicketRefusal::TicketCapReached {
            current_count: 16,
            max_count: 16
        }
    );
    assert_plain_words_refusal(&cap.to_string(), "guard 1");

    // Guard 2: final review / closing
    for phase in [BatchRunPhase::FinalReview, BatchRunPhase::ClosingOrEnded] {
        let mut ctx = active_ctx(2, ProofTier::Stateful, WorkflowMode::Standard);
        ctx.phase = phase;
        let err = validate_add_ticket_to_batch(&ctx, &cand, &[]).expect_err("phase");
        assert!(err.is_conflict() && err == AddTicketRefusal::RunInFinalReviewOrLater { phase });
        assert_plain_words_refusal(&err.to_string(), "guard 2");
    }

    // Guard 3: mode & tier compatibility
    let ctx_none = active_ctx(1, ProofTier::None, WorkflowMode::Standard);
    let qf = b(
        "b-qf",
        "Patch `src/p.rs`.",
        ProofTier::None,
        WorkflowMode::QuickFix,
        BriefStatus::Pending,
    );
    let mode_err = validate_add_ticket_to_batch(&ctx_none, &qf, &[]).expect_err("mode");
    assert_eq!(
        mode_err,
        AddTicketRefusal::WorkflowModeMismatch {
            brief_mode: WorkflowMode::QuickFix,
            run_mode: WorkflowMode::Standard
        }
    );
    assert_plain_words_refusal(&mode_err.to_string(), "guard 3 mode");

    let tier_err = validate_add_ticket_to_batch(&ctx_none, &cand, &[]).expect_err("tier");
    assert_eq!(
        tier_err,
        AddTicketRefusal::ProofTierMismatch {
            brief_tier: ProofTier::Stateful,
            run_tier: ProofTier::None
        }
    );
    assert_plain_words_refusal(&tier_err.to_string(), "guard 3 tier");

    let ct = b(
        "b-ct",
        "Add `src/ct.rs`.",
        ProofTier::Contract,
        WorkflowMode::Standard,
        BriefStatus::Pending,
    );
    validate_add_ticket_to_batch(
        &active_ctx(1, ProofTier::Stateful, WorkflowMode::Standard),
        &ct,
        &[],
    )
    .expect("lower tier fits");

    // Guard 4: overlap unmerged refused, prefix refused, merged allowed
    let mut ctx = active_ctx(1, ProofTier::Stateful, WorkflowMode::Standard);
    ctx.existing_tickets[0].owned_paths = vec!["src/core/campaign.rs".into(), "src/core/".into()];
    let ov = b(
        "b-ov",
        "Refactor `src/core/campaign.rs`.",
        ProofTier::Stateful,
        WorkflowMode::Standard,
        BriefStatus::Pending,
    );
    let ov_err = validate_add_ticket_to_batch(&ctx, &ov, &[]).expect_err("overlap");
    assert!(
        ov_err.is_conflict()
            && matches!(&ov_err, AddTicketRefusal::OwnedPathOverlap { conflicting_ticket_id, .. } if conflicting_ticket_id == "t1")
    );
    assert_plain_words_refusal(&ov_err.to_string(), "guard 4");

    ctx.existing_tickets[0].owned_paths = vec!["src/adapters/hub/**".into()];
    let nested = b(
        "b-hub",
        "Edit `src/adapters/hub/lifecycle/campaign.rs`.",
        ProofTier::Stateful,
        WorkflowMode::Standard,
        BriefStatus::Pending,
    );
    assert!(
        validate_add_ticket_to_batch(&ctx, &nested, &[])
            .expect_err("prefix")
            .is_conflict()
    );

    ctx.existing_tickets[0].merged = true;
    ctx.existing_tickets[0].owned_paths = vec!["src/core/campaign.rs".into()];
    assert_eq!(
        validate_add_ticket_to_batch(&ctx, &ov, &[])
            .expect("merged ok")
            .ticket_id,
        "t2"
    );

    // Guard 5: non-pending brief & unknown dependencies
    let ctx2 = active_ctx(2, ProofTier::Stateful, WorkflowMode::Standard);
    for status in [BriefStatus::Launched, BriefStatus::Dismissed] {
        let np = b(
            "b-np",
            "Update `src/old.rs`.",
            ProofTier::Stateful,
            WorkflowMode::Standard,
            status,
        );
        let err = validate_add_ticket_to_batch(&ctx2, &np, &[]).expect_err("non-pending");
        assert!(
            !err.is_conflict()
                && err
                    == AddTicketRefusal::BriefNotPending {
                        brief_id: "b-np".into(),
                        status
                    }
        );
        assert_plain_words_refusal(&err.to_string(), "guard 5 status");
    }
    let pending = b(
        "b-new",
        "Update `src/new.rs`.",
        ProofTier::Stateful,
        WorkflowMode::Standard,
        BriefStatus::Pending,
    );
    for bad_dep in ["t99", "brief-missing", "b-new", "   "] {
        let err =
            validate_add_ticket_to_batch(&ctx2, &pending, &[bad_dep.into()]).expect_err("dep");
        assert!(!err.is_conflict() && matches!(err, AddTicketRefusal::UnknownDependency { .. }));
        assert_plain_words_refusal(&err.to_string(), "guard 5 dep");
    }
    let ok = validate_add_ticket_to_batch(
        &ctx2,
        &pending,
        &["t1".into(), "brief-ex-2".into(), "brief-ex-1".into()],
    )
    .expect("deps");
    assert_eq!(
        (ok.ticket_id.as_str(), ok.depends_on),
        ("t3", vec!["t1".into(), "t2".into()])
    );
}

#[test]
fn inv_a1_extract_brief_owned_paths_ignores_urls_routes_and_ratios() {
    let brief = make_brief(
        "brief-paths",
        "Parse Paths",
        "Edit `src/core/campaign.rs`, (src/adapters/hub/**), and `desktop/Cargo.toml`.\n\
         Expose POST /api/repos/{repo}/runs/{run}/tickets and see https://example.com/a/b.rs.\n\
         Part 2/2 handles 409/400/404 and skips ../escape.rs.",
        vec!["Touch tests/pdd_add_ticket_mid_run/main.rs cleanly".into()],
        ProofTier::Stateful,
        WorkflowMode::Standard,
        BriefStatus::Pending,
    );
    let paths = extract_brief_owned_paths(&brief);
    for expected in [
        "src/core/campaign.rs",
        "src/adapters/hub/**",
        "desktop/Cargo.toml",
        "tests/pdd_add_ticket_mid_run/main.rs",
    ] {
        assert!(
            paths.contains(&expected.to_owned()),
            "missing {expected}: {paths:?}"
        );
    }
    for noise in [
        "/api/repos",
        "https://example.com",
        "2/2",
        "409/400/404",
        "../escape.rs",
    ] {
        assert!(
            !paths
                .iter()
                .any(|p| p.contains(noise) || p.contains("..") || p.starts_with('/'))
        );
    }
    assert!(
        paths_overlap("src/core/**", "src/core/campaign.rs")
            && !paths_overlap("src/core/**", "src/adapters/hub/**")
    );
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_A002_0033),
        ..ProptestConfig::default()
    })]

    #[test]
    fn inv_a2_a3_deterministic_ticket_and_coordinator_notice(
        n in 1usize..=15,
        title in arb_title(),
        tag in "[a-z0-9]{4,8}",
        has_dep in any::<bool>(),
        tier in arb_tier(),
        mode in arb_mode(),
    ) {
        let ctx = active_ctx(n, tier, mode);
        let decision = format!("Decision-{tag}");
        let brief = make_brief(&format!("brief-{tag}"), &title, &format!("Deliver `src/isolated/{tag}.rs`."), vec![decision.clone()], tier, mode, BriefStatus::Pending);
        let deps = if has_dep { vec!["t1".into()] } else { Vec::new() };
        let ticket = validate_add_ticket_to_batch(&ctx, &brief, &deps).expect("valid");
        let expected_id = format!("t{}", n + 1);
        let expected_prefix = format!("{expected_id}-");
        prop_assert_eq!(&ticket.ticket_id, &expected_id);
        prop_assert!(ticket.channel.starts_with(&expected_prefix) && ChannelName::parse(&ticket.channel).is_ok());
        prop_assert_eq!(&ticket.spec_id, &format!("campaign-{}", ticket.channel));

        let notice = format_mid_run_ticket_notice(&ticket);
        let signals = parse_post_signals(&notice);
        let hash_ch = format!("#{}", ticket.channel);
        prop_assert!(signals.addressed_members.iter().any(|m| m == "coordinator") && !signals.informational && !signals.is_done());
        prop_assert!(notice.contains(&ticket.ticket_id) && notice.contains(&ticket.brief_id) && notice.contains(&hash_ch) && notice.contains(&decision));
    }
}
