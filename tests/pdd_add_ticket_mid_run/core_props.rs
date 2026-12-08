//! Seeded `proptest` suites for `INV-A1`, `INV-A2`, and `INV-A3`.

use proptest::prelude::*;
use proptest::test_runner::RngSeed;

use swarm_runner::core::advisor::BriefStatus;
use swarm_runner::core::campaign::{
    MAX_CAMPAIGN_TICKETS, format_mid_run_ticket_notice, paths_overlap, validate_add_ticket_to_batch,
};
use swarm_runner::core::mentions::parse_post_signals;
use swarm_runner::core::types::{ChannelName, ProofTier, WorkflowMode};

use crate::{active_ctx, assert_plain_words_refusal, make_brief};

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

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_A002_0033),
        ..ProptestConfig::default()
    })]

    /// INV-A1 Property: cap boundary (1..=15 allowed, 16..=20 refused), mode/tier compatibility,
    /// and plain-words queue-for-next-run refusal messages.
    #[test]
    fn inv_a1_cap_mode_tier_proptest(
        existing_n in 1usize..=20,
        run_tier in arb_tier(),
        brief_tier in arb_tier(),
        run_mode in arb_mode(),
        brief_mode in arb_mode(),
    ) {
        let ctx = active_ctx(existing_n, run_tier, run_mode);
        let brief = make_brief(
            "brief-cand",
            "Candidate Ticket",
            "Implement in `src/disjoint/feature.rs`.",
            vec!["Keep modular".to_owned()],
            brief_tier,
            brief_mode,
            BriefStatus::Pending,
        );
        let res = validate_add_ticket_to_batch(&ctx, &brief, &[], &[]);
        let should_allow = existing_n < MAX_CAMPAIGN_TICKETS
            && brief_mode == run_mode
            && brief_tier <= run_tier;
        if should_allow {
            let ticket = res.expect("compatible brief under 16-ticket cap must succeed");
            prop_assert_eq!(ticket.ticket_id, format!("t{}", existing_n + 1));
        } else {
            let err = res.expect_err("incompatible or capped brief must be refused");
            prop_assert!(err.is_conflict());
            assert_plain_words_refusal(&err.to_string(), "proptest guard");
        }
    }

    /// INV-A1 Property: `paths_overlap` is reflexive, symmetric, respects glob containment,
    /// and returns false for disjoint top-level directories.
    #[test]
    fn inv_a1_paths_overlap_symmetry_and_disjointness(
        dir_a in "[a-z]{3,8}",
        dir_b in "[a-z]{3,8}",
        file in "[a-z_]{3,10}\\.rs",
    ) {
        let p_a = format!("src/{dir_a}/{file}");
        let glob_a = format!("src/{dir_a}/**");
        prop_assert!(paths_overlap(&p_a, &p_a));
        prop_assert!(paths_overlap(&glob_a, &p_a));
        prop_assert!(paths_overlap(&p_a, &glob_a));
        if dir_a != dir_b {
            let p_b = format!("src/{dir_b}/{file}");
            let glob_b = format!("src/{dir_b}/**");
            prop_assert!(!paths_overlap(&p_a, &p_b));
            prop_assert!(!paths_overlap(&glob_a, &p_b));
            prop_assert!(!paths_overlap(&p_a, &glob_b));
            prop_assert!(!paths_overlap(&glob_a, &glob_b));
        }
    }

    /// INV-A2 Property: deterministic `t<N+1>` ID, valid collision-free channel even when the
    /// default channel is pre-occupied, `campaign-<channel>` spec ID, and clean `to_run_ticket()`.
    #[test]
    fn inv_a2_deterministic_id_collision_free_channel_and_spec_id(
        n in 1usize..=15,
        title in arb_title(),
        pre_occupy in any::<bool>(),
    ) {
        let mut ctx = active_ctx(n, ProofTier::Stateful, WorkflowMode::Standard);
        let brief = make_brief(
            "brief-next",
            &title,
            "Build isolated module in `src/isolated/work.rs`.",
            vec!["Keep pure".to_owned()],
            ProofTier::Stateful,
            WorkflowMode::Standard,
            BriefStatus::Pending,
        );
        let base = validate_add_ticket_to_batch(&ctx, &brief, &[], &[]).expect("base valid");
        let replay = validate_add_ticket_to_batch(&ctx, &brief, &[], &[]).expect("replay valid");
        prop_assert_eq!(&base, &replay);
        let expected_id = format!("t{}", n + 1);
        let expected_prefix = format!("{expected_id}-");
        prop_assert_eq!(&base.ticket_id, &expected_id);
        prop_assert!(base.channel.starts_with(&expected_prefix));
        prop_assert!(ChannelName::parse(&base.channel).is_ok());
        prop_assert_eq!(&base.spec_id, &format!("campaign-{}", base.channel));

        let run_tk = base.to_run_ticket();
        prop_assert_eq!(&run_tk.id, &expected_id);
        prop_assert_eq!(&run_tk.title, &base.title);
        prop_assert!(run_tk.builders.is_empty() && run_tk.reviewers.is_empty());
        prop_assert_eq!(run_tk.merged_sha, None);

        if pre_occupy {
            ctx.existing_channels.push(base.channel.clone());
            let avoided = validate_add_ticket_to_batch(&ctx, &brief, &[], &[])
                .expect("pre-occupied channel must be disambiguated cleanly");
            prop_assert_ne!(&avoided.channel, &base.channel);
            prop_assert!(avoided.channel.starts_with(&expected_prefix));
            prop_assert!(ChannelName::parse(&avoided.channel).is_ok());
            prop_assert!(!ctx.existing_channels.contains(&avoided.channel));
            prop_assert_eq!(&avoided.spec_id, &format!("campaign-{}", avoided.channel));
        }
    }

    /// INV-A3 Property: `format_mid_run_ticket_notice` wakes `@coordinator` via `parse_post_signals`
    /// and includes ticket ID, brief ID, `#channel`, spec ID, dependencies, title, goal, and decisions.
    #[test]
    fn inv_a3_coordinator_notice_wakes_and_carries_full_ticket_metadata(
        n in 1usize..=14,
        tag in "[a-z0-9]{4,8}",
        has_dep in any::<bool>(),
        tier in arb_tier(),
        mode in arb_mode(),
    ) {
        let ctx = active_ctx(n, tier, mode);
        let decision = format!("Decision-{tag}: keep deterministic");
        let brief = make_brief(
            &format!("brief-{tag}"),
            &format!("Mid-Run Task {tag}"),
            &format!("Deliver {tag} cleanly without breaking existing tickets."),
            vec![decision.clone()],
            tier,
            mode,
            BriefStatus::Pending,
        );
        let deps = if has_dep { vec!["t1".to_owned()] } else { Vec::new() };
        let ticket = validate_add_ticket_to_batch(&ctx, &brief, &deps, &[]).expect("valid ticket");

        let notice = format_mid_run_ticket_notice(&ticket);
        prop_assert_eq!(&notice, &format_mid_run_ticket_notice(&ticket));

        let signals = parse_post_signals(&notice);
        prop_assert!(
            signals.addressed_members.iter().any(|m| m == "coordinator"),
            "notice must address @coordinator on a line start: {notice}"
        );
        prop_assert!(!signals.informational, "notice must wake coordinator, not be informational");
        prop_assert!(!signals.is_done(), "notice must never contain [done]");
        prop_assert!(!signals.mentions_all, "notice must address @coordinator only, not @all");

        let hash_chan = format!("#{}", ticket.channel);
        prop_assert!(notice.contains(&ticket.ticket_id));
        prop_assert!(notice.contains(&ticket.brief_id));
        prop_assert!(notice.contains(&hash_chan));
        prop_assert!(notice.contains(&ticket.spec_id));
        prop_assert!(notice.contains(&ticket.title));
        prop_assert!(notice.contains(&ticket.goal));
        prop_assert!(notice.contains(&decision));
        if has_dep {
            prop_assert!(notice.contains("t1"));
        } else {
            prop_assert!(notice.to_ascii_lowercase().contains("none"));
        }
    }
}
