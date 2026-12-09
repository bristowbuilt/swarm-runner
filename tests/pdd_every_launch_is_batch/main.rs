//! PDD Layer 1 proof suite for T1 ("Every run is a Batch; 1..=16 briefs & unified launch path").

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
mod hub_lifecycle;

use std::collections::BTreeMap;

use proptest::prelude::*;
use proptest::test_runner::RngSeed;

use swarm_runner::core::advisor::BriefStatus;
use swarm_runner::core::campaign::{
    MAX_CAMPAIGN_TICKETS, MIN_CAMPAIGN_TICKETS, compose_campaign_goal, validate_and_build_campaign,
};
use swarm_runner::core::types::{ChannelName, ProofTier, WorkflowMode};

use batch_support::{arb_mode, arb_tier, arb_title, make_brief};

fn brief(
    id: &str,
    title: &str,
    goal: &str,
    tier: ProofTier,
    mode: WorkflowMode,
) -> swarm_runner::core::advisor::BriefProposal {
    make_brief(
        id,
        title,
        goal,
        vec![format!("Decision-{id}")],
        tier,
        mode,
        BriefStatus::Pending,
    )
}

#[test]
fn inv_b1_bounds_and_single_brief_campaign_structure() {
    assert_eq!((MIN_CAMPAIGN_TICKETS, MAX_CAMPAIGN_TICKETS), (1, 16));
    let empty = BTreeMap::new();

    let e0 = validate_and_build_campaign(&[], None, &empty)
        .expect_err("0 briefs rejected")
        .to_string();
    assert!(e0.contains('1') && e0.contains("16"), "{e0}");

    let b17: Vec<_> = (1..=17)
        .map(|i| {
            brief(
                &format!("b-{i}"),
                &format!("F{i}"),
                &format!("G{i}"),
                ProofTier::Contract,
                WorkflowMode::Standard,
            )
        })
        .collect();
    let e17 = validate_and_build_campaign(&b17, None, &empty)
        .expect_err("17 briefs rejected")
        .to_string();
    assert!(e17.contains('1') && e17.contains("16"), "{e17}");

    let solo = vec![brief(
        "b1",
        "Solo Brief",
        "Ship solo feature",
        ProofTier::Stateful,
        WorkflowMode::QuickFix,
    )];
    assert!(
        validate_and_build_campaign(
            &solo,
            None,
            &BTreeMap::from([("b1".into(), vec!["b1".into()])])
        )
        .is_err()
    );
    assert!(
        validate_and_build_campaign(
            &solo,
            None,
            &BTreeMap::from([("b1".into(), vec!["missing".into()])])
        )
        .is_err()
    );

    let c = validate_and_build_campaign(&solo, None, &empty).expect("1 brief valid");
    assert_eq!(c.title, "Solo Brief");
    assert_eq!(c.proof_tier, ProofTier::Stateful);
    assert_eq!(c.workflow_mode(), WorkflowMode::QuickFix);
    assert_eq!(c.tickets.len(), 1);
    let t = &c.tickets[0];
    assert_eq!(
        (t.ticket_id.as_str(), t.brief_id.as_str(), t.title.as_str()),
        ("t1", "b1", "Solo Brief")
    );
    assert!(t.channel.starts_with("t1-") && ChannelName::parse(&t.channel).is_ok());
    assert!(!t.spec_id.is_empty() && t.depends_on.is_empty());

    let rt = c.run_tickets();
    assert_eq!(rt.len(), 1);
    assert_eq!(
        (rt[0].id.as_str(), rt[0].mode),
        ("t1", WorkflowMode::QuickFix)
    );
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_B001_0033),
        ..ProptestConfig::default()
    })]

    #[test]
    fn inv_b1_count_bounds_proptest(n in 0usize..=20, tier in arb_tier(), mode in arb_mode()) {
        let briefs: Vec<_> = (1..=n)
            .map(|i| brief(&format!("b-{i}"), &format!("Ticket {i}"), &format!("Goal {i}"), tier, mode))
            .collect();
        let res = validate_and_build_campaign(&briefs, None, &BTreeMap::new());
        if (1..=16).contains(&n) {
            let c = res.expect("1..=16 valid");
            prop_assert_eq!((c.tickets.len(), c.proof_tier, c.workflow_mode(), c.run_tickets().len()), (n, tier, mode, n));
        } else {
            prop_assert!(res.is_err());
        }
    }

    #[test]
    fn inv_b2_single_and_multi_title_proptest(
        titles in prop::collection::vec(arb_title(), 1..=16),
        ov in prop_oneof![Just(None), Just(Some("   ".to_owned())), "[A-Za-z][A-Za-z0-9 _-]{1,24}".prop_map(Some)],
    ) {
        let briefs: Vec<_> = titles
            .iter()
            .enumerate()
            .map(|(i, t)| brief(&format!("b-{i}"), t, &format!("Goal {i}"), ProofTier::Stateful, WorkflowMode::Standard))
            .collect();
        let c1 = validate_and_build_campaign(&briefs, ov.as_deref(), &BTreeMap::new()).expect("valid");
        prop_assert_eq!(&c1, &validate_and_build_campaign(&briefs, ov.as_deref(), &BTreeMap::new()).expect("replay"));

        let clean = ov.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let expected = match clean {
            Some(custom) => custom.to_owned(),
            None if briefs.len() == 1 => briefs[0].title.trim().to_owned(),
            None => format!("Batch ({} tickets): {} + {} more", briefs.len(), briefs[0].title.trim(), briefs.len() - 1),
        };
        prop_assert_eq!(&c1.title, &expected);
    }

    #[test]
    fn inv_b3_unified_compose_campaign_goal_proptest(
        n in 1usize..=16,
        mode in arb_mode(),
        tier in arb_tier(),
        tag in "[a-z0-9]{4,8}",
    ) {
        let briefs: Vec<_> = (0..n)
            .map(|i| brief(&format!("b-{tag}-{i}"), &format!("Feature {tag} #{i}"), &format!("Build {tag}-{i}"), tier, mode))
            .collect();
        let c = validate_and_build_campaign(&briefs, None, &BTreeMap::new()).expect("valid");
        prop_assert_eq!(&c.composed_goal, &compose_campaign_goal(&c.title, &c.tickets));

        let goal = &c.composed_goal;
        let lower = goal.to_ascii_lowercase();
        let heading = format!("# Campaign: {}", c.title);
        prop_assert!(goal.contains(&heading));
        if n == 1 {
            prop_assert!(!lower.contains("1 tickets") && !lower.contains("+ 0 more"));
            prop_assert!(!goal.contains("whole_run:true"));
        } else {
            prop_assert!(goal.contains("whole_run:true"));
        }
        for t in &c.tickets {
            let hash_ch = format!("#{}", t.channel);
            prop_assert!(goal.contains(&t.ticket_id) && goal.contains(&t.brief_id));
            prop_assert!(goal.contains(&hash_ch) && goal.contains(&t.spec_id));
            prop_assert!(goal.contains(&t.goal) && goal.contains(t.workflow_mode.as_str()));
            for dec in &t.locked_decisions {
                prop_assert!(goal.contains(dec));
            }
        }
        prop_assert!(lower.contains("impact_scan") && lower.contains("owned_paths") && lower.contains("merge") && lower.contains("run_check"));
    }
}
