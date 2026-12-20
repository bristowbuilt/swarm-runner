//! Billing/quota fault classification and repeat-stall `Reassign & Re-run` option ordering.

use swarm_core::controls::DecisionChoice;
use swarm_core::council::CouncilPlan;
use swarm_core::ports::TurnStatus;
use swarm_core::scheduler::{SchedulerAction, SchedulerEvent};
use swarm_core::types::{ModelFamily, Rigour, VerifierLens};

use crate::controls::approve_choice;
use crate::support::{
    R, adv, commit, fast_check, launch, member, merge_with, opened_card, owner_cancel_ticket,
    pass_final_checks, sha, snapshot, ticket, tid, tree, two_families,
};

fn fail_turn(
    snap: &mut swarm_core::scheduler::RunSnapshot,
    who: &str,
    step: &str,
    status: TurnStatus,
    error: &str,
    rerun: SchedulerAction,
) -> R<Vec<SchedulerAction>> {
    Ok(adv(
        snap,
        SchedulerEvent::TurnFailed {
            member: member(who)?,
            step: step.to_owned(),
            model: "provider/model-x".to_owned(),
            status,
            error: error.to_owned(),
            rerun,
        },
    )?)
}

fn builder_action(id: &str) -> R<SchedulerAction> {
    Ok(SchedulerAction::DispatchBuilder {
        ticket_id: tid(id)?,
    })
}

#[test]
fn http_402_and_billing_quota_keywords_on_non_quota_statuses_prefer_reassign() -> R {
    let cases = [
        (
            "http_402_in_error",
            TurnStatus::Failed("provider error".to_owned()),
            "HTTP 402 Payment Required",
        ),
        (
            "http_402_in_status_only",
            TurnStatus::Failed("status 402 from upstream".to_owned()),
            "",
        ),
        (
            "insufficient_balance_snake",
            TurnStatus::Failed("api error".to_owned()),
            "{\"error\":{\"code\":\"insufficient_balance\"}}",
        ),
        (
            "insufficient_balance_words",
            TurnStatus::Failed("api error".to_owned()),
            "Account has Insufficient Balance to complete request",
        ),
        (
            "quota_exceeded_on_timeout",
            TurnStatus::TimedOut,
            "Upstream returned: Quota Exceeded for workspace",
        ),
        (
            "billing_on_stalled",
            TurnStatus::Stalled,
            "Provider billing account requires attention",
        ),
        ("quota_exhausted_variant", TurnStatus::QuotaExhausted, ""),
    ];

    for (label, status, error) in cases {
        let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
        launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
        fail_turn(
            &mut snap,
            "build-t1",
            "turn-1",
            status,
            error,
            builder_action("t1")?,
        )?;

        let card = snap.pending_card().ok_or("expected pending card")?;
        let title_lower = card.title.to_ascii_lowercase();
        assert!(
            title_lower.contains("billing") || title_lower.contains("quota"),
            "case {label}: expected billing/quota wording in title, got: {}",
            card.title
        );
        assert_eq!(
            card.options.first().map(String::as_str),
            Some(DecisionChoice::OPTION_REASSIGN),
            "case {label}: expected OPTION_REASSIGN first, got {:?}",
            card.options
        );
        assert_eq!(
            card.options.get(1).map(String::as_str),
            Some(DecisionChoice::OPTION_RERUN),
            "case {label}: expected OPTION_RERUN second, got {:?}",
            card.options
        );
        assert_eq!(
            card.options
                .iter()
                .filter(|o| o.as_str() == DecisionChoice::OPTION_REASSIGN)
                .count(),
            1,
            "case {label}: OPTION_REASSIGN must not be duplicated: {:?}",
            card.options
        );
    }
    Ok(())
}

#[test]
fn ordinary_failed_turns_and_non_status_402_substrings_keep_rerun_first() -> R {
    let cases = [
        "connection reset by peer",
        "listening on port 4020 failed",
        "panic at line 1402 in main.rs",
        "commit a402bcdef01234567890 failed to checkout",
    ];
    for error in cases {
        let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
        launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
        fail_turn(
            &mut snap,
            "build-t1",
            "turn-1",
            TurnStatus::Failed(error.to_owned()),
            error,
            builder_action("t1")?,
        )?;

        let card = snap.pending_card().ok_or("expected pending card")?;
        assert_eq!(
            card.options.first().map(String::as_str),
            Some(DecisionChoice::OPTION_RERUN),
            "error '{error}' should keep OPTION_RERUN first: {:?}",
            card.options
        );
        assert_eq!(
            card.options.get(1).map(String::as_str),
            Some(DecisionChoice::OPTION_REASSIGN),
            "error '{error}' should keep OPTION_REASSIGN second: {:?}",
            card.options
        );
        assert!(
            !card.title.to_ascii_lowercase().contains("billing"),
            "ordinary failure should not have billing title: {}",
            card.title
        );
    }
    Ok(())
}

#[test]
fn first_stall_keeps_rerun_first_while_repeat_stall_prefers_reassign_and_notes_body() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;

    // First stall: OPTION_RERUN first, no repeat-stall note.
    let first_card_id = opened_card(&fail_turn(
        &mut snap,
        "build-t1",
        "turn-1",
        TurnStatus::Stalled,
        "no output for 300s",
        builder_action("t1")?,
    )?)?;
    let first_card = snap
        .pending_card()
        .ok_or("missing first stall card")?
        .clone();
    assert_eq!(
        first_card.options.first().map(String::as_str),
        Some(DecisionChoice::OPTION_RERUN)
    );
    assert_eq!(
        first_card.options.get(1).map(String::as_str),
        Some(DecisionChoice::OPTION_REASSIGN)
    );
    assert!(
        !first_card
            .body
            .to_ascii_lowercase()
            .contains("repeat stall"),
        "first stall should not mention repeat stall: {}",
        first_card.body
    );

    // Owner approves re-run; same member/lens/code_tree_oid stalls a second time.
    approve_choice(&mut snap, &first_card_id, DecisionChoice::OPTION_RERUN)?;
    let _second_card_id = opened_card(&fail_turn(
        &mut snap,
        "build-t1",
        "turn-2",
        TurnStatus::Stalled,
        "no output for 300s again",
        builder_action("t1")?,
    )?)?;
    let second_card = snap.pending_card().ok_or("missing second stall card")?;
    assert_eq!(
        second_card.options.first().map(String::as_str),
        Some(DecisionChoice::OPTION_REASSIGN),
        "repeat stall must place OPTION_REASSIGN first: {:?}",
        second_card.options
    );
    assert_eq!(
        second_card.options.get(1).map(String::as_str),
        Some(DecisionChoice::OPTION_RERUN),
        "repeat stall must place OPTION_RERUN second: {:?}",
        second_card.options
    );
    assert!(
        second_card
            .body
            .to_ascii_lowercase()
            .contains("repeat stall"),
        "repeat stall card body must note the repeat stall: {}",
        second_card.body
    );
    assert!(
        second_card.body.contains("no output for 300s again"),
        "repeat stall card body should preserve underlying error detail: {}",
        second_card.body
    );
    Ok(())
}

#[test]
fn repeat_stall_requires_same_member_lens_and_code_tree_oid() -> R {
    let mut snap = snapshot(Rigour::Standard, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;

    let spec_review = SchedulerAction::DispatchVerifier {
        ticket_id: tid("t1")?,
        lens: VerifierLens::SpecReview,
        commit_sha: sha('1')?,
        followup: None,
    };
    let diff_review = SchedulerAction::DispatchVerifier {
        ticket_id: tid("t1")?,
        lens: VerifierLens::DiffReview,
        commit_sha: sha('1')?,
        followup: None,
    };

    // Stall #1: verifier-1 on SpecReview at tree('0').
    let c1 = opened_card(&fail_turn(
        &mut snap,
        "verifier-1",
        "turn-1",
        TurnStatus::Stalled,
        "silent",
        spec_review.clone(),
    )?)?;
    approve_choice(&mut snap, &c1, DecisionChoice::OPTION_RERUN)?;

    // Different lens (DiffReview) on same member & tree -> NOT a repeat stall.
    let c2 = opened_card(&fail_turn(
        &mut snap,
        "verifier-1",
        "turn-2",
        TurnStatus::Stalled,
        "silent",
        diff_review,
    )?)?;
    assert_eq!(
        snap.pending_card()
            .and_then(|c| c.options.first())
            .map(String::as_str),
        Some(DecisionChoice::OPTION_RERUN),
        "different lens should not trigger repeat stall"
    );
    approve_choice(&mut snap, &c2, DecisionChoice::OPTION_RERUN)?;

    // Different member (verifier-2) on same SpecReview & tree -> NOT a repeat stall.
    let c3 = opened_card(&fail_turn(
        &mut snap,
        "verifier-2",
        "turn-3",
        TurnStatus::Stalled,
        "silent",
        spec_review.clone(),
    )?)?;
    assert_eq!(
        snap.pending_card()
            .and_then(|c| c.options.first())
            .map(String::as_str),
        Some(DecisionChoice::OPTION_RERUN),
        "different member should not trigger repeat stall"
    );
    approve_choice(&mut snap, &c3, DecisionChoice::OPTION_RERUN)?;

    // Different code_tree_oid on same member (verifier-1) & lens (SpecReview) -> NOT a repeat stall.
    snap.code_tree_oid = Some(tree('2')?);
    let c4 = opened_card(&fail_turn(
        &mut snap,
        "verifier-1",
        "turn-4",
        TurnStatus::Stalled,
        "silent",
        spec_review.clone(),
    )?)?;
    assert_eq!(
        snap.pending_card()
            .and_then(|c| c.options.first())
            .map(String::as_str),
        Some(DecisionChoice::OPTION_RERUN),
        "different code_tree_oid should not trigger repeat stall"
    );
    approve_choice(&mut snap, &c4, DecisionChoice::OPTION_RERUN)?;

    // Same member (verifier-1), same lens (SpecReview), same code_tree_oid (tree('2')) -> repeat stall!
    let _c5 = opened_card(&fail_turn(
        &mut snap,
        "verifier-1",
        "turn-5",
        TurnStatus::Stalled,
        "silent again",
        spec_review,
    )?)?;
    let card = snap.pending_card().ok_or("missing repeat stall card")?;
    assert_eq!(
        card.options.first().map(String::as_str),
        Some(DecisionChoice::OPTION_REASSIGN)
    );
    assert!(card.body.to_ascii_lowercase().contains("repeat stall"));
    Ok(())
}

#[test]
fn blind_council_judge_repeat_stall_matches_action_code_tree_oid() -> R {
    let mut snap = snapshot(Rigour::Standard, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    commit(&mut snap, "t1", '1')?;
    fast_check(&mut snap, "t1", '1', swarm_core::ports::CheckStatus::Passed)?;
    merge_with(&mut snap, "t1", 'a', 0, &std::collections::BTreeMap::new())?;
    pass_final_checks(&mut snap)?;
    let round_id = snap.council.as_ref().ok_or("no council")?.id.clone();

    let judge_action = |tree_ch: char| -> R<SchedulerAction> {
        Ok(SchedulerAction::StartBlindCouncil {
            round_id: round_id.clone(),
            plan: CouncilPlan::TwoJudgeCrossFamily(ModelFamily::Claude, ModelFamily::Gemini),
            judges: vec![(member("judge-1-1")?, ModelFamily::Claude)],
            head_sha: sha(tree_ch)?,
            code_tree_oid: tree(tree_ch)?,
            followup: None,
        })
    };

    let c1 = opened_card(&fail_turn(
        &mut snap,
        "judge-1-1",
        "turn-1",
        TurnStatus::Stalled,
        "judge silent",
        judge_action('a')?,
    )?)?;
    assert_eq!(
        snap.pending_card()
            .and_then(|c| c.options.first())
            .map(String::as_str),
        Some(DecisionChoice::OPTION_RERUN)
    );
    approve_choice(&mut snap, &c1, DecisionChoice::OPTION_RERUN)?;

    // Second stall on same judge & same action code_tree_oid ('a') triggers repeat stall.
    let _c2 = opened_card(&fail_turn(
        &mut snap,
        "judge-1-1",
        "turn-2",
        TurnStatus::Stalled,
        "judge silent again",
        judge_action('a')?,
    )?)?;
    let card = snap
        .pending_card()
        .ok_or("missing judge repeat stall card")?;
    assert_eq!(
        card.options.first().map(String::as_str),
        Some(DecisionChoice::OPTION_REASSIGN)
    );
    assert!(card.body.to_ascii_lowercase().contains("repeat stall"));
    Ok(())
}

#[test]
fn coalesced_card_promotes_reassign_on_quota_fault_and_reverts_when_pruned() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(
        &mut snap,
        vec![
            ticket("t1", &["src/a.rs"], &[])?,
            ticket("t2", &["src/b.rs"], &[])?,
        ],
    )?;

    // Ordinary failure on t1 opens card with OPTION_RERUN first.
    fail_turn(
        &mut snap,
        "build-t1",
        "turn-1",
        TurnStatus::Failed("socket closed".to_owned()),
        "socket closed",
        builder_action("t1")?,
    )?;
    assert_eq!(
        snap.pending_card()
            .and_then(|c| c.options.first())
            .map(String::as_str),
        Some(DecisionChoice::OPTION_RERUN)
    );

    // Coalesced HTTP 402 failure on t2 promotes OPTION_REASSIGN to first.
    let extra = fail_turn(
        &mut snap,
        "build-t2",
        "turn-2",
        TurnStatus::Failed("HTTP 402".to_owned()),
        "HTTP 402 insufficient_balance",
        builder_action("t2")?,
    )?;
    assert!(
        extra.is_empty(),
        "second fault should coalesce into open card"
    );
    let card = snap.pending_card().ok_or("missing coalesced card")?;
    assert_eq!(
        card.options.first().map(String::as_str),
        Some(DecisionChoice::OPTION_REASSIGN)
    );
    assert_eq!(
        card.options.get(1).map(String::as_str),
        Some(DecisionChoice::OPTION_RERUN)
    );

    // Cancelling t2 prunes the 402 step and restores OPTION_RERUN as first.
    adv(&mut snap, owner_cancel_ticket(tid("t2")?))?;
    let card_after = snap.pending_card().ok_or("missing card after prune")?;
    assert_eq!(
        card_after.options.first().map(String::as_str),
        Some(DecisionChoice::OPTION_RERUN)
    );
    Ok(())
}
