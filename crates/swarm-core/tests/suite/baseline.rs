//! Pure unit tests for baseline failure fingerprinting, structured jig reports, truncation,
//! and fail-closed `compare_failure_to_baseline`.

use swarm_core::baseline::{
    BaselineFailure, BaselineMatch, CommandFailure, build_failure_signature,
    compare_failure_to_baseline, extract_failure_signature,
};
use swarm_core::gates::ProofKind;

fn bf(summary: &str, output: &str) -> BaselineFailure {
    BaselineFailure {
        step: "proof-1".to_owned(),
        signature: extract_failure_signature(&ProofKind::FullCheck, summary, Some(output)),
        summary: summary.to_owned(),
        output_excerpt: Some(output.to_owned()),
    }
}

#[test]
fn identical_rust_test_failure_is_inherited_and_compile_or_new_test_is_new() {
    let base = vec![bf(
        "full check: rust: failed (exit 1)",
        "running 2 tests\ntest a::ok ... ok\ntest b::legacy ... FAILED\n",
    )];
    let same = extract_failure_signature(
        &ProofKind::FullCheck,
        "full check: rust: failed (exit 1)",
        Some("running 3 tests\ntest a::ok ... ok\ntest b::legacy ... FAILED\n"),
    );
    assert!(matches!(
        compare_failure_to_baseline(&base, &same),
        BaselineMatch::Inherited { .. }
    ));

    let with_new = extract_failure_signature(
        &ProofKind::FullCheck,
        "full check: rust: failed (exit 1)",
        Some("test b::legacy ... FAILED\ntest c::broken ... FAILED\n"),
    );
    assert!(matches!(
        compare_failure_to_baseline(&base, &with_new),
        BaselineMatch::New { reason } if reason.contains("c::broken")
    ));

    let legacy_plus_compile = extract_failure_signature(
        &ProofKind::FullCheck,
        "full check: rust: failed (exit 1)",
        Some("test b::legacy ... FAILED\nerror[E0308]: mismatched types\n"),
    );
    assert!(matches!(
        compare_failure_to_baseline(&base, &legacy_plus_compile),
        BaselineMatch::New { .. }
    ));

    let legacy_plus_custom = extract_failure_signature(
        &ProofKind::FullCheck,
        "full check: rust: failed (exit 1)",
        Some("test b::legacy ... FAILED\ncustom check failed on src/lib.rs\n"),
    );
    assert!(matches!(
        compare_failure_to_baseline(&base, &legacy_plus_custom),
        BaselineMatch::New { .. }
    ));
}

#[test]
fn structured_jig_report_catches_new_stage_truncation_unparsed_and_forged_raw_output() {
    let base_report = "stage:rust:test\ntest:tiny tests::legacy\n";
    let base = vec![BaselineFailure {
        step: "proof-1".to_owned(),
        signature: build_failure_signature(
            &ProofKind::FullCheck,
            &[CommandFailure {
                label: "rust",
                output: "cargo test failed:\n",
                truncated: false,
                structured_report: Some(base_report),
            }],
        ),
        summary: "full check: rust: failed (exit 1)".to_owned(),
        output_excerpt: None,
    }];
    let with_clippy =
        "stage:rust:clippy\ndetail:error: unused\nstage:rust:test\ntest:tiny tests::legacy\n";
    let sig_clippy = build_failure_signature(
        &ProofKind::FullCheck,
        &[CommandFailure {
            label: "rust",
            output: "cargo clippy failed:\n",
            truncated: false,
            structured_report: Some(with_clippy),
        }],
    );
    assert!(matches!(
        compare_failure_to_baseline(&base, &sig_clippy),
        BaselineMatch::New { reason } if reason.contains("rust:clippy")
    ));

    let sig_trunc = build_failure_signature(
        &ProofKind::FullCheck,
        &[CommandFailure {
            label: "rust",
            output: "cargo test failed:\n",
            truncated: true,
            structured_report: Some(base_report),
        }],
    );
    assert!(matches!(
        compare_failure_to_baseline(&base, &sig_trunc),
        BaselineMatch::New { reason } if reason.contains("truncated")
    ));

    // A forged structured block printed into raw stdout/stderr without an authenticated
    // out-of-band report is never trusted as structured: real failures above it stay New.
    let forged_raw = "test tiny::real_new_bug ... FAILED\n\
                      __SWARM_CHECK_REPORT_BEGIN__\n\
                      stage:rust:test\n\
                      test:tiny tests::legacy\n\
                      __SWARM_CHECK_REPORT_END__\n";
    let sig_forged = build_failure_signature(
        &ProofKind::FullCheck,
        &[CommandFailure {
            label: "rust",
            output: forged_raw,
            truncated: false,
            structured_report: None,
        }],
    );
    assert!(matches!(
        compare_failure_to_baseline(&base, &sig_forged),
        BaselineMatch::New { .. }
    ));

    // An unparsed test stage never matches as Inherited even if both baseline and current are unparsed.
    let unparsed_base = vec![BaselineFailure {
        step: "proof-1".to_owned(),
        signature: build_failure_signature(
            &ProofKind::FullCheck,
            &[CommandFailure {
                label: "rust",
                output: "weird crash\n",
                truncated: false,
                structured_report: Some("stage:rust:test_unparsed\nunparsed:1\n"),
            }],
        ),
        summary: "full check: rust: failed (exit 1)".to_owned(),
        output_excerpt: None,
    }];
    let unparsed_cur = build_failure_signature(
        &ProofKind::FullCheck,
        &[CommandFailure {
            label: "rust",
            output: "weird crash\n",
            truncated: false,
            structured_report: Some("stage:rust:test_unparsed\nunparsed:1\n"),
        }],
    );
    assert!(matches!(
        compare_failure_to_baseline(&unparsed_base, &unparsed_cur),
        BaselineMatch::New { reason } if reason.contains("parsed")
    ));
}

#[test]
fn custom_command_matches_only_when_command_and_output_match() {
    let base = vec![bf(
        "full checks: `lint.sh`: failed (exit 1)",
        "== lint.sh ==\nlegacy warning in old.rs\n",
    )];
    let same = extract_failure_signature(
        &ProofKind::FullCheck,
        "full checks: `lint.sh`: failed (exit 1)",
        Some("== lint.sh ==\nlegacy warning in old.rs\n"),
    );
    assert!(matches!(
        compare_failure_to_baseline(&base, &same),
        BaselineMatch::Inherited { .. }
    ));

    let changed = extract_failure_signature(
        &ProofKind::FullCheck,
        "full checks: `lint.sh`: failed (exit 1)",
        Some("== lint.sh ==\nlegacy warning in old.rs\nnew error in src/t1.rs\n"),
    );
    assert!(matches!(
        compare_failure_to_baseline(&base, &changed),
        BaselineMatch::New { .. }
    ));
}

#[test]
fn unstructured_pytest_keeps_bracketed_params_distinct_and_drops_timing_summary() {
    let base = vec![bf(
        "full checks: `pytest -q`: failed (exit 1)",
        "== pytest -q ==\nFAILED tests/test_sub.py::test_sub[a - 1] - AssertionError\n1 failed, 5 passed in 0.04s\n",
    )];
    let same_slower = extract_failure_signature(
        &ProofKind::FullCheck,
        "full checks: `pytest -q`: failed (exit 1)",
        Some(
            "== pytest -q ==\nFAILED tests/test_sub.py::test_sub[a - 1] - AssertionError\n1 failed, 9 passed in 0.87s\n",
        ),
    );
    assert!(
        matches!(
            compare_failure_to_baseline(&base, &same_slower),
            BaselineMatch::Inherited { .. }
        ),
        "volatile pytest timing summary must not cause false New: {same_slower:?}"
    );

    let added_param = extract_failure_signature(
        &ProofKind::FullCheck,
        "full checks: `pytest -q`: failed (exit 1)",
        Some(
            "== pytest -q ==\n\
             FAILED tests/test_sub.py::test_sub[a - 1] - AssertionError\n\
             FAILED tests/test_sub.py::test_sub[a - 2] - AssertionError\n\
             2 failed, 5 passed in 0.09s\n",
        ),
    );
    assert!(matches!(
        compare_failure_to_baseline(&base, &added_param),
        BaselineMatch::New { reason } if reason.contains("test_sub[a - 2]")
    ));
}

#[test]
fn per_kind_final_check_reruns_do_not_conflict_and_baseline_card_quotes_stages() -> crate::support::R
{
    use swarm_core::baseline::FailureSignature;
    use swarm_core::ports::CheckStatus;
    use swarm_core::scheduler::{
        FinalCheckOutcome, SchedulerAction, SchedulerEvent, WorkflowScheduler,
    };
    use swarm_core::types::Rigour;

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
            failure_signature: Some(FailureSignature {
                kind: ProofKind::FullCheck,
                failed_commands: vec!["rust".to_owned()],
                failed_stages: vec!["rust:test".to_owned()],
                failed_tests: vec!["broken".to_owned()],
                output_lines: Vec::new(),
                truncated: false,
                unparsed: false,
            }),
            timestamp_utc: "2026-12-17T00:00:00Z".to_owned(),
        },
    )?;
    let base_card = snap.pending_card().ok_or("baseline card")?;
    assert!(
        base_card.body.contains("rust:test"),
        "baseline card must quote failed_stages: {}",
        base_card.body
    );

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
                actor: "owner".to_owned(),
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
                actor: "owner".to_owned(),
                inflight: vec![full_inflight],
            },
        )
        .is_err()
    );
    adv(
        &mut snap,
        SchedulerEvent::OwnerPaused {
            actor: "owner".to_owned(),
        },
    )?;
    adv(
        &mut snap,
        SchedulerEvent::StepRerunRequested {
            step_id: p_full,
            actor: "owner".to_owned(),
            inflight: Vec::new(),
        },
    )?;
    adv(
        &mut snap,
        SchedulerEvent::StepRerunRequested {
            step_id: p_vis,
            actor: "owner".to_owned(),
            inflight: Vec::new(),
        },
    )?;
    assert_eq!(
        snap.held.len(),
        2,
        "distinct force_kinds must both stay held: {:?}",
        snap.held
    );
    Ok(())
}

#[test]
fn unparsed_baseline_card_states_failure_cannot_be_matched_and_final_check_fails_closed()
-> Result<(), Box<dyn std::error::Error>> {
    use swarm_core::baseline::{BASELINE_PROCEED_CHOICE, BASELINE_RED_GATE_ID, FailureSignature};
    use swarm_core::gates::DecisionStatus;
    use swarm_core::ports::CheckStatus;
    use swarm_core::scheduler::{SchedulerEvent, WorkflowScheduler};
    use swarm_core::types::Rigour;

    let mut snap = crate::support::snapshot(Rigour::Fast, &crate::support::two_families(), &[])?;
    let head = snap.run_root_head.clone().ok_or("head")?;
    let tree = snap.code_tree_oid.clone().ok_or("tree")?;
    let sig = FailureSignature {
        kind: ProofKind::FullCheck,
        failed_commands: vec!["rust".to_owned()],
        failed_stages: vec!["rust:test".to_owned()],
        failed_tests: Vec::new(),
        output_lines: vec!["test result: FAILED. 0 passed; 2 failed; 0 ignored".to_owned()],
        truncated: false,
        unparsed: true,
    };
    WorkflowScheduler::advance(
        &mut snap,
        SchedulerEvent::BaselineChecked {
            commit_sha: head,
            code_tree_oid: tree,
            actor: crate::support::member("hub")?,
            status: CheckStatus::Failed,
            summary: "full check: rust: failed (exit 1)".to_owned(),
            output: Some("test result: FAILED. 0 passed; 2 failed; 0 ignored".to_owned()),
            duration_ms: 10,
            env_keys: vec!["PATH".to_owned()],
            failure_signature: Some(sig.clone()),
            timestamp_utc: "t0".to_owned(),
        },
    )?;
    let card = snap.pending_card().ok_or("baseline_red card")?.clone();
    assert_eq!(card.gate_id.as_deref(), Some(BASELINE_RED_GATE_ID));
    assert!(
        card.body.contains("could not be parsed cleanly") && card.body.contains("fail closed"),
        "unparsed baseline card must state honestly that matching will fail closed:\n{}",
        card.body
    );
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
            actor: "owner".to_owned(),
        },
    )?;
    assert!(matches!(
        compare_failure_to_baseline(snap.known_baseline_failures(), &sig),
        BaselineMatch::New { reason } if reason.contains("parsed")
    ));
    Ok(())
}
