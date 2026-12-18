//! Pure unit tests for structured baseline failure fingerprinting and exact fail-closed
//! `compare_failure_to_baseline`.

use swarm_core::baseline::{
    BASELINE_PROCEED_CHOICE, BASELINE_RED_GATE_ID, BaselineFailure, BaselineMatch, CommandFailure,
    FailureSignature, build_failure_signature, compare_failure_to_baseline,
};
use swarm_core::controls::Actor;
use swarm_core::gates::{DecisionStatus, ProofKind};
use swarm_core::ports::CheckStatus;
use swarm_core::scheduler::{
    FinalCheckOutcome, SchedulerAction, SchedulerEvent, WorkflowScheduler,
};
use swarm_core::types::Rigour;

fn sig(label: &str, report: Option<&str>, truncated: bool) -> FailureSignature {
    build_failure_signature(
        &ProofKind::FullCheck,
        &[CommandFailure {
            label,
            truncated,
            structured_report: report,
        }],
    )
}

fn bf(signature: FailureSignature) -> Vec<BaselineFailure> {
    vec![BaselineFailure {
        step: "proof-1".to_owned(),
        signature,
        summary: "full check: rust: failed (exit 1)".to_owned(),
        output_excerpt: None,
    }]
}

#[test]
fn structured_jig_report_exact_match_and_fail_closed_rules() {
    let base_report = "stage:rust:test\ntest:tiny tests::legacy\n";
    let base = bf(sig("rust", Some(base_report), false));

    // Identical structured report -> Inherited.
    let same = sig("rust", Some(base_report), false);
    assert!(matches!(
        compare_failure_to_baseline(&base, &same),
        BaselineMatch::Inherited { .. }
    ));

    // Added failing test -> New.
    let added_test = sig(
        "rust",
        Some("stage:rust:test\ntest:tiny tests::legacy\ntest:tiny tests::new_bug\n"),
        false,
    );
    assert!(matches!(
        compare_failure_to_baseline(&base, &added_test),
        BaselineMatch::New { reason } if reason.contains("tiny tests::new_bug")
    ));

    // Added stage (clippy/compile) -> New.
    let with_clippy = sig(
        "rust",
        Some("stage:rust:clippy\ndetail:error: unused\nstage:rust:test\ntest:tiny tests::legacy\n"),
        false,
    );
    assert!(matches!(
        compare_failure_to_baseline(&base, &with_clippy),
        BaselineMatch::New { reason } if reason.contains("rust:clippy")
    ));

    // Any difference in tests/details (even a different failing test set) -> New.
    let different = sig(
        "rust",
        Some("stage:rust:test\ntest:tiny tests::other\n"),
        false,
    );
    assert!(matches!(
        compare_failure_to_baseline(&base, &different),
        BaselineMatch::New { .. }
    ));

    // Truncated report -> New.
    let trunc = sig("rust", Some(base_report), true);
    assert!(matches!(
        compare_failure_to_baseline(&base, &trunc),
        BaselineMatch::New { reason } if reason.contains("truncated")
    ));

    // Missing report (custom `[checks]` or non-structured jig) -> unparsed -> New even if identical.
    let no_report = sig("custom", None, false);
    assert!(no_report.unparsed);
    assert!(matches!(
        compare_failure_to_baseline(&bf(no_report.clone()), &no_report),
        BaselineMatch::New { .. }
    ));

    // Malformed report line -> unparsed -> New.
    let malformed = sig("rust", Some("stage:rust:test\nnot-a-valid-record\n"), false);
    assert!(malformed.unparsed);
    assert!(matches!(
        compare_failure_to_baseline(&base, &malformed),
        BaselineMatch::New { .. }
    ));

    // Unparsed stage -> New even if both baseline and current are unparsed.
    let unparsed = sig(
        "rust",
        Some("stage:rust:test_unparsed\nunparsed:1\n"),
        false,
    );
    assert!(unparsed.unparsed);
    assert!(matches!(
        compare_failure_to_baseline(&bf(unparsed.clone()), &unparsed),
        BaselineMatch::New { .. }
    ));
}

#[test]
fn per_kind_final_check_reruns_do_not_conflict_and_baseline_card_quotes_stages() -> crate::support::R
{
    use crate::support::{
        adv, commit, fast_check, launch, member, merge_with, sha, snapshot, ticket, tree,
        two_families,
    };

    let mut snap = snapshot(Rigour::Standard, &two_families(), &["visual"])?;
    adv(
        &mut snap,
        SchedulerEvent::BaselineChecked {
            commit_sha: sha('0')?,
            code_tree_oid: tree('0')?,
            actor: member("hub")?,
            status: CheckStatus::Failed,
            summary: "rust jig failed".to_owned(),
            output: Some("test broken ... FAILED".to_owned()),
            duration_ms: 5,
            env_keys: vec!["PATH".to_owned()],
            failure_signature: Some(sig("rust", Some("stage:rust:test\ntest:broken\n"), false)),
            timestamp_utc: "2026-12-17T00:00:00Z".to_owned(),
        },
    )?;
    let base_card = snap.pending_card().ok_or("baseline card")?;
    assert!(base_card.body.contains("rust:test"));

    let mut snap = snapshot(Rigour::Standard, &two_families(), &["visual"])?;
    launch(&mut snap, vec![ticket("t1", &["src/*"], &[])?])?;
    commit(&mut snap, "t1", '1')?;
    fast_check(&mut snap, "t1", '1', CheckStatus::Passed)?;
    merge_with(&mut snap, "t1", '2', 0, &std::collections::BTreeMap::new())?;
    let (s2, t2, hub) = (sha('2')?, tree('2')?, member("hub")?);
    let fc = |kind: ProofKind| FinalCheckOutcome {
        kind,
        commit_sha: s2.clone(),
        new_run_root_head: None,
        code_tree_oid: t2.clone(),
        actor: hub.clone(),
        status: CheckStatus::Failed,
        summary: "failed".to_owned(),
        output: None,
        duration_ms: 1,
        env_keys: Vec::new(),
        failure_signature: None,
        timestamp_utc: "2026-12-17T00:00:01Z".to_owned(),
    };
    adv(
        &mut snap,
        SchedulerEvent::FinalChecksCompleted {
            results: vec![
                fc(ProofKind::FullCheck),
                fc(ProofKind::ProjectCheck("visual".to_owned())),
            ],
        },
    )?;
    let p_full = format!("proof-{}", snap.proofs.len() - 1);
    let p_vis = format!("proof-{}", snap.proofs.len());
    let full_inflight = SchedulerAction::RunFinalChecks {
        head_sha: sha('2')?,
        code_tree_oid: tree('2')?,
        required_project_checks: vec!["visual".to_owned()],
        force_kind: Some(ProofKind::FullCheck),
    };
    assert!(
        WorkflowScheduler::advance(
            &mut snap,
            SchedulerEvent::StepRerunRequested {
                step_id: p_vis.clone(),
                actor: Actor::Owner,
                inflight: vec![full_inflight.clone()],
            },
        )
        .is_ok()
    );
    assert!(
        WorkflowScheduler::advance(
            &mut snap,
            SchedulerEvent::StepRerunRequested {
                step_id: p_full.clone(),
                actor: Actor::Owner,
                inflight: vec![full_inflight],
            },
        )
        .is_err()
    );
    adv(
        &mut snap,
        SchedulerEvent::OwnerPaused {
            actor: Actor::Owner,
        },
    )?;
    for step_id in [p_full, p_vis] {
        adv(
            &mut snap,
            SchedulerEvent::StepRerunRequested {
                step_id,
                actor: Actor::Owner,
                inflight: Vec::new(),
            },
        )?;
    }
    assert_eq!(snap.held.len(), 2);
    Ok(())
}

#[test]
fn unparsed_baseline_card_states_failure_cannot_be_matched_and_final_check_fails_closed()
-> Result<(), Box<dyn std::error::Error>> {
    let mut snap = crate::support::snapshot(Rigour::Fast, &crate::support::two_families(), &[])?;
    let head = snap.run_root_head.clone().ok_or("head")?;
    let tree = snap.code_tree_oid.clone().ok_or("tree")?;
    let unparsed = FailureSignature::unparsed(ProofKind::FullCheck);
    WorkflowScheduler::advance(
        &mut snap,
        SchedulerEvent::BaselineChecked {
            commit_sha: head,
            code_tree_oid: tree,
            actor: crate::support::member("hub")?,
            status: CheckStatus::Failed,
            summary: "full check: custom: failed (exit 1)".to_owned(),
            output: Some("custom failure".to_owned()),
            duration_ms: 10,
            env_keys: vec!["PATH".to_owned()],
            failure_signature: Some(unparsed.clone()),
            timestamp_utc: "t0".to_owned(),
        },
    )?;
    let card = snap.pending_card().ok_or("baseline_red card")?.clone();
    assert_eq!(card.gate_id.as_deref(), Some(BASELINE_RED_GATE_ID));
    assert!(card.body.contains("could not be parsed cleanly"));
    WorkflowScheduler::advance(
        &mut snap,
        SchedulerEvent::DecisionResolved {
            card_id: card.id,
            status: DecisionStatus::Approved,
            choice: Some(BASELINE_PROCEED_CHOICE.to_owned()),
            note: None,
            new_max_cost_usd: None,
            new_max_turns_per_worker: None,
            reassignment: None,
            drop_judge: None,
            actor: Actor::Owner,
        },
    )?;
    assert!(matches!(
        compare_failure_to_baseline(snap.known_baseline_failures(), &unparsed),
        BaselineMatch::New { .. }
    ));
    Ok(())
}
