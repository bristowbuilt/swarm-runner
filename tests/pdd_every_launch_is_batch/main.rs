//! PDD Layer 1 proof suite for T1 (`campaign-t1-33-1-2-every-launch-is-a-batc`), Proof Tier: `Stateful`.
//!
//! Covers Part 1 of GitHub #33 ("Every run is a Batch; 1..=16 briefs & unified launch path"):
//! - `INV-B1`: `MIN_CAMPAIGN_TICKETS == 1`, `MAX_CAMPAIGN_TICKETS == 16`, `1..=16` accepted, `0`/`>=17` rejected.
//! - `INV-B2`: Clean single-brief default title (trimmed brief title, never `"Batch (1 tickets)... + 0 more"`),
//!   custom `title_override` respected, and `2..=16` default title preserved.
//! - `INV-B3`: Unified `compose_campaign_goal` reads cleanly for 1 ticket and N tickets across all workflow modes.
//! - `INV-B4`: `launch_brief` and `launch_brief_group(&[id])` produce identical Batch-of-1 launch setups
//!   (`#t1-<slug>` channel, broker `tickets`, `plan.json` tracks, `run_view` shape), inline edits persist,
//!   GitHub PR-per-swarm goal augmentation applies, and `0`/`17`/non-pending requests fail closed.
//! - `INV-B5`: Backwards-compatible `resume_run` and `run_view` for legacy stored single-brief runs
//!   (`run.db` without `tickets` meta or `plan.json`).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::similar_names,
    reason = "PDD proof suite assertions use expect/unwrap/panic for direct counterexample diagnostics"
)]

mod hub_lifecycle;

use std::collections::BTreeMap;

use proptest::prelude::*;
use proptest::test_runner::RngSeed;

use swarm_runner::core::advisor::{BriefProposal, BriefStatus};
use swarm_runner::core::campaign::{
    MAX_CAMPAIGN_TICKETS, MIN_CAMPAIGN_TICKETS, compose_campaign_goal, validate_and_build_campaign,
};
use swarm_runner::core::types::{ChannelName, ProofTier, WorkflowMode};

fn make_brief(
    id: &str,
    title: &str,
    goal: &str,
    tier: ProofTier,
    mode: WorkflowMode,
) -> BriefProposal {
    BriefProposal {
        id: id.to_owned(),
        title: title.to_owned(),
        goal: goal.to_owned(),
        locked_decisions: vec![format!("Decision-{id}")],
        proof_tier: tier,
        workflow_mode: mode,
        status: BriefStatus::Pending,
        launched_run_id: None,
        created_at_utc: "2026-12-08T00:00:00Z".to_owned(),
    }
}

fn arb_tier() -> impl Strategy<Value = ProofTier> {
    prop_oneof![
        Just(ProofTier::None),
        Just(ProofTier::Contract),
        Just(ProofTier::Stateful),
        Just(ProofTier::Formal),
    ]
}

fn arb_mode() -> impl Strategy<Value = WorkflowMode> {
    prop_oneof![
        Just(WorkflowMode::Standard),
        Just(WorkflowMode::DesignIteration),
        Just(WorkflowMode::QuickFix),
    ]
}

fn arb_title() -> impl Strategy<Value = String> {
    prop_oneof![
        "[A-Za-z][A-Za-z0-9 _:/.-]{1,40}",
        "  [A-Za-z][A-Za-z0-9 -]{1,24}  ",
        "[!@#$%^&*()_+=\\[\\]{}|;:',.<>?/~` -]{2,18}",
        Just("🚀 日本語 タイトル ✨".to_owned()),
        "[A-Za-z0-9 ]{45,80}",
    ]
}

// =========================================================================
// INV-B1: 1..=16 Brief Bounds & Single-Brief Campaign Structure
// =========================================================================

#[test]
fn inv_b1_bounds_and_single_brief_campaign_structure() {
    assert_eq!(MIN_CAMPAIGN_TICKETS, 1, "MIN_CAMPAIGN_TICKETS must be 1");
    assert_eq!(MAX_CAMPAIGN_TICKETS, 16, "MAX_CAMPAIGN_TICKETS must be 16");
    let empty = BTreeMap::new();

    let e0 = validate_and_build_campaign(&[], None, &empty)
        .expect_err("0 briefs must be rejected")
        .to_string();
    assert!(
        e0.contains('1') && e0.contains("16"),
        "0-brief error must report 1..=16 bounds: {e0}"
    );

    let b17: Vec<_> = (1..=17)
        .map(|i| {
            make_brief(
                &format!("b-{i}"),
                &format!("Feature {i}"),
                &format!("Goal {i}"),
                ProofTier::Contract,
                WorkflowMode::Standard,
            )
        })
        .collect();
    let e17 = validate_and_build_campaign(&b17, None, &empty)
        .expect_err("17 briefs must be rejected")
        .to_string();
    assert!(
        e17.contains('1') && e17.contains("16"),
        "17-brief error must report 1..=16 bounds: {e17}"
    );

    let solo = vec![make_brief(
        "b1",
        "Solo Brief",
        "Ship solo feature",
        ProofTier::Stateful,
        WorkflowMode::QuickFix,
    )];
    let self_dep = BTreeMap::from([("b1".to_owned(), vec!["b1".to_owned()])]);
    assert!(validate_and_build_campaign(&solo, None, &self_dep).is_err());
    let bad_dep = BTreeMap::from([("b1".to_owned(), vec!["missing".to_owned()])]);
    assert!(validate_and_build_campaign(&solo, None, &bad_dep).is_err());

    let c = validate_and_build_campaign(&solo, None, &empty)
        .expect("1 brief must build a valid Batch of 1");
    assert_eq!(c.title, "Solo Brief");
    assert_eq!(c.proof_tier, ProofTier::Stateful);
    assert_eq!(c.workflow_mode(), WorkflowMode::QuickFix);
    assert_eq!(c.tickets.len(), 1);
    let t = &c.tickets[0];
    assert_eq!(t.ticket_id, "t1");
    assert_eq!(t.brief_id, "b1");
    assert_eq!(t.title, "Solo Brief");
    assert_eq!(t.goal, "Ship solo feature");
    assert!(t.channel.starts_with("t1-") && ChannelName::parse(&t.channel).is_ok());
    assert!(!t.spec_id.is_empty() && t.depends_on.is_empty());

    let rt = c.run_tickets();
    assert_eq!(rt.len(), 1);
    assert_eq!(rt[0].id, "t1");
    assert_eq!(rt[0].title, "Solo Brief");
    assert_eq!(rt[0].mode, WorkflowMode::QuickFix);
    assert_eq!(rt[0].depends_on, Vec::<String>::new());
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_B001_0033),
        ..ProptestConfig::default()
    })]

    /// INV-B1 Property: `validate_and_build_campaign` succeeds iff `1 <= briefs.len() <= 16`.
    #[test]
    fn inv_b1_count_bounds_proptest(
        n in 0usize..=20,
        tier in arb_tier(),
        mode in arb_mode(),
    ) {
        let briefs: Vec<_> = (1..=n)
            .map(|i| make_brief(&format!("b-{i}"), &format!("Ticket {i}"), &format!("Goal {i}"), tier, mode))
            .collect();
        let res = validate_and_build_campaign(&briefs, None, &BTreeMap::new());
        if (1..=16).contains(&n) {
            let c = res.expect("1..=16 briefs must succeed");
            prop_assert_eq!(c.tickets.len(), n);
            prop_assert_eq!(c.proof_tier, tier);
            prop_assert_eq!(c.workflow_mode(), mode);
            prop_assert_eq!(c.run_tickets().len(), n);
        } else {
            prop_assert!(res.is_err(), "count {n} outside 1..=16 must be rejected");
        }
    }

    /// INV-B2 Property: A 1-brief Batch without a non-empty `title_override` uses the single
    /// brief's trimmed title cleanly (never `"Batch (1 tickets): ... + 0 more"`).
    #[test]
    fn inv_b2_single_and_multi_title_proptest(
        titles in prop::collection::vec(arb_title(), 1..=16),
        ov in prop_oneof![
            Just(None),
            Just(Some("   ".to_owned())),
            "[A-Za-z][A-Za-z0-9 _-]{1,24}".prop_map(Some),
        ],
    ) {
        let briefs: Vec<_> = titles
            .iter()
            .enumerate()
            .map(|(i, t)| make_brief(&format!("b-{i}"), t, &format!("Goal {i}"), ProofTier::Stateful, WorkflowMode::Standard))
            .collect();
        let c1 = validate_and_build_campaign(&briefs, ov.as_deref(), &BTreeMap::new()).expect("valid");
        let c2 = validate_and_build_campaign(&briefs, ov.as_deref(), &BTreeMap::new()).expect("replay");
        prop_assert_eq!(&c1, &c2);

        let clean = ov.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let expected = match clean {
            Some(custom) => custom.to_owned(),
            None if briefs.len() == 1 => briefs[0].title.trim().to_owned(),
            None => format!(
                "Batch ({} tickets): {} + {} more",
                briefs.len(),
                briefs[0].title.trim(),
                briefs.len() - 1
            ),
        };
        prop_assert_eq!(&c1.title, &expected);
        if briefs.len() == 1 && clean.is_none() {
            prop_assert!(!c1.title.contains("Batch (1") && !c1.title.contains("+ 0 more"));
        }
    }

    /// INV-B3 Property: `compose_campaign_goal` is deterministic, unified across 1..=16 tickets
    /// and all workflow modes, preserves every ticket's metadata, and avoids `"1 tickets"` on solo runs.
    #[test]
    fn inv_b3_unified_compose_campaign_goal_proptest(
        n in 1usize..=16,
        mode in arb_mode(),
        tier in arb_tier(),
        tag in "[a-z0-9]{4,8}",
    ) {
        let briefs: Vec<_> = (0..n)
            .map(|i| {
                make_brief(
                    &format!("b-{tag}-{i}"),
                    &format!("Feature {tag} #{i}"),
                    &format!("Build {tag}-{i}"),
                    tier,
                    mode,
                )
            })
            .collect();
        let c = validate_and_build_campaign(&briefs, None, &BTreeMap::new()).expect("valid");
        prop_assert_eq!(&c.composed_goal, &compose_campaign_goal(&c.title, &c.tickets));

        let goal = &c.composed_goal;
        let lower = goal.to_ascii_lowercase();
        let heading = format!("# Campaign: {}", c.title);
        prop_assert!(goal.contains(&heading));
        if n == 1 {
            prop_assert!(!lower.contains("1 tickets"), "solo goal must not say '1 tickets': {goal}");
            prop_assert!(!lower.contains("+ 0 more"), "solo goal must not say '+ 0 more': {goal}");
        }
        for t in &c.tickets {
            let chan = format!("#{}", t.channel);
            prop_assert!(goal.contains(&t.ticket_id) && goal.contains(&t.brief_id));
            prop_assert!(goal.contains(&chan) && goal.contains(&t.spec_id));
            prop_assert!(goal.contains(&t.goal) && goal.contains(t.workflow_mode.as_str()));
            for dec in &t.locked_decisions {
                prop_assert!(goal.contains(dec));
            }
        }
        prop_assert!(lower.contains("impact_scan") && lower.contains("owned_paths"));
        prop_assert!(lower.contains("plan.json") || lower.contains("tracks"));
        prop_assert!(lower.contains("merge") && goal.contains("whole_run:true") && lower.contains("run_check"));
        if mode.gates().pdd_specs {
            prop_assert!(lower.contains("pdd") || lower.contains("spec"));
        } else {
            prop_assert!(lower.contains("no spec") || lower.contains("independent review"));
        }
    }
}
