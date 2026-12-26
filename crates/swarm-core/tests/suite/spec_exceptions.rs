//! An owner-approved locked-test change is accepted exactly as approved, for the rest of its
//! run; every other difference from the lock is still tampering.

use std::collections::BTreeMap;

use swarm_core::council::{AuditVerdict, FindingSeverity};
use swarm_core::gates::{DecisionStatus, ProofKind, evaluate_completion_gate};
use swarm_core::ids::RunId;
use swarm_core::ports::CheckStatus;
use swarm_core::scheduler::{RunSnapshot, RunState, SchedulerAction, SchedulerEvent};
use swarm_core::spec::{SpecState, expected_locks};
use swarm_core::types::Rigour;

use crate::controls::approve_choice;
use crate::support::{
    R, adv, audit, commit, fast_check, finding, judge, launch, lock_spec, locked_hashes,
    merge_with, opened_card, pass_final_checks, resolve, round_id, run_root, signoff, snapshot,
    test_path, ticket, tree, two_families,
};

const GATE: &str = "locked_spec_tests";

fn drifted() -> BTreeMap<String, String> {
    BTreeMap::from([(test_path("t1"), "e".repeat(40))])
}

type Break = fn(&mut RunSnapshot) -> R;

/// Merged with `hashes` as its locked test files, waiting on the owner's `locked_spec_tests`
/// card.
fn asked(hashes: &BTreeMap<String, String>) -> R<RunSnapshot> {
    let mut snap = snapshot(Rigour::Formal, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    lock_spec(&mut snap, "t1", "spec-1")?;
    commit(&mut snap, "t1", '1')?;
    fast_check(&mut snap, "t1", '1', CheckStatus::Passed)?;
    signoff(&mut snap, "t1", '1', true)?;
    merge_with(&mut snap, "t1", '1', 0, hashes)?;
    let ask = SchedulerEvent::GateOverrideRequested {
        gate_id: GATE.to_owned(),
        reason: "the locked test moved with its module".to_owned(),
    };
    adv(&mut snap, ask)?;
    Ok(snap)
}

fn approve(snap: &mut RunSnapshot) -> R {
    let card = snap.pending_card().ok_or("no card")?.id.clone();
    resolve(snap, &card, DecisionStatus::Approved, None)?;
    Ok(())
}

/// Approves the drift, then lands a council repair that leaves the locked files at `hashes`.
fn repaired_with(
    approved: &BTreeMap<String, String>,
    hashes: &BTreeMap<String, String>,
) -> R<RunSnapshot> {
    let mut snap = asked(approved)?;
    approve(&mut snap)?;
    pass_final_checks(&mut snap)?;
    judge(&mut snap, 0, vec![finding(FindingSeverity::P1, "src/a.rs")])?;
    judge(&mut snap, 1, vec![])?;
    audit(&mut snap, 1, "auditor-1", AuditVerdict::Confirmed)?;
    let landed = SchedulerEvent::CouncilFixMerged {
        round_id: round_id(&snap)?,
        run_root: run_root('3', 0, 2, hashes)?,
        check: None,
        repaired: vec![1],
    };
    adv(&mut snap, landed)?;
    pass_final_checks(&mut snap)?;
    judge(&mut snap, 0, vec![])?;
    judge(&mut snap, 1, vec![])?;
    Ok(snap)
}

fn is_tampered(snap: &RunSnapshot) -> bool {
    evaluate_completion_gate(&snap.gate_input())
        .blockers
        .iter()
        .any(|b| b.code == GATE)
}

#[test]
fn approved_bytes_carry_through_a_council_repair_and_stay_a_reported_waiver() -> R {
    let snap = asked(&drifted())?;
    let body = &snap.pending_card().ok_or("no card")?.body;
    let listed = format!("- `{}` as blob `{}`", test_path("t1"), "e".repeat(40));
    assert!(body.contains(&listed), "{body}");

    let snap = repaired_with(&drifted(), &drifted())?;
    assert_eq!(snap.state, RunState::Completed);
    let gate = evaluate_completion_gate(&snap.gate_input());
    let waived: Vec<&str> = gate
        .approved_overrides
        .iter()
        .map(|(g, _)| g.as_str())
        .collect();
    assert_eq!(waived, [GATE]);
    let [pin] = snap.spec_exceptions.as_slice() else {
        return Err(format!("{:?}", snap.spec_exceptions).into());
    };
    assert_eq!(pin.approved_oid, Some("e".repeat(40)));
    assert_eq!(pin.code_tree_oid, tree('1')?);
    assert_eq!(pin.run_id, snap.run_id);
    Ok(())
}

#[test]
fn any_further_change_after_the_approval_is_rejected() -> R {
    let mutated = BTreeMap::from([(test_path("t1"), "f".repeat(40))]);
    // Even going back to the original lock is a change nobody approved.
    let original = locked_hashes(&asked(&drifted())?);
    for hashes in [mutated, original, BTreeMap::new()] {
        let snap = repaired_with(&drifted(), &hashes)?;
        assert_eq!(snap.state, RunState::Paused, "{hashes:?}");
        assert!(is_tampered(&snap), "{hashes:?}");
    }
    Ok(())
}

#[test]
fn an_approved_removal_must_stay_removed() -> R {
    let gone = BTreeMap::new();
    let snap = repaired_with(&gone, &gone)?;
    assert_eq!(snap.state, RunState::Completed);
    assert_eq!(snap.spec_exceptions[0].approved_oid, None);
    assert!(is_tampered(&repaired_with(&gone, &drifted())?));
    Ok(())
}

#[test]
fn unapproved_drift_has_no_exception() -> R {
    let snap = asked(&drifted())?;
    assert_eq!(snap.spec_exceptions, Vec::new());
    assert!(is_tampered(&snap));
    // A card the owner answers for another gate pins nothing.
    let mut other = asked(&drifted())?;
    other.decisions[0].gate_id = Some("full_check_on_head".to_owned());
    approve(&mut other)?;
    assert_eq!(other.spec_exceptions, Vec::new());
    // Nor does one opened on another tree, or that never listed this drift.
    let mut moved = asked(&drifted())?;
    moved.code_tree_oid = Some(tree('7')?);
    approve(&mut moved)?;
    assert_eq!(moved.spec_exceptions, Vec::new());
    let mut unseen = asked(&locked_hashes(&asked(&drifted())?))?;
    unseen.current_spec_file_hashes = drifted();
    approve(&mut unseen)?;
    assert_eq!(unseen.spec_exceptions, Vec::new());
    Ok(())
}

#[test]
fn an_exception_needs_its_own_run_card_tree_and_locked_spec() -> R {
    let snap = repaired_with(&drifted(), &drifted())?;
    assert!(!is_tampered(&snap));
    let breaks: [Break; 9] = [
        |s| {
            s.decisions[0].body.clear();
            Ok(())
        },
        |s| {
            s.spec_exceptions[0].head_sha = swarm_core::ids::CommitSha::parse(&"9".repeat(40))?;
            Ok(())
        },
        |s| {
            let new = "a".repeat(40);
            s.spec_exceptions[0].approved_oid = Some(new.clone());
            s.current_spec_file_hashes.insert(test_path("t1"), new);
            Ok(())
        },
        |s| {
            s.spec_exceptions[0].run_id = RunId::parse("run-2")?;
            Ok(())
        },
        |s| {
            s.decisions[0].run_id = RunId::parse("run-2")?;
            Ok(())
        },
        |s| {
            s.decisions[0].status = DecisionStatus::Rejected;
            Ok(())
        },
        |s| {
            s.decisions[0].code_tree_oid = Some(tree('9')?);
            Ok(())
        },
        |s| {
            s.decisions[0].gate_id = Some("full_check_on_head".to_owned());
            Ok(())
        },
        |s| {
            s.decisions.clear();
            Ok(())
        },
    ];
    for (n, tamper) in breaks.iter().enumerate() {
        let mut broken = snap.clone();
        tamper(&mut broken)?;
        assert!(is_tampered(&broken), "case {n}");
    }
    // A replaced spec starts from its own lock again.
    let mut spec = snap.specs[0].clone();
    spec.state = SpecState::Superseded;
    let expected = expected_locks(&spec, &snap.run_id, &snap.decisions, &snap.spec_exceptions);
    assert_eq!(
        expected[&test_path("t1")],
        spec.locked_hashes.get(&test_path("t1")).cloned()
    );
    Ok(())
}

#[test]
fn failing_locked_tests_are_not_excused_on_a_later_tree() -> R {
    let mut snap = repaired_with(&drifted(), &drifted())?;
    let current = snap.code_tree_oid.clone().ok_or("no tree")?;
    for proof in &mut snap.proofs {
        if proof.kind == ProofKind::SpecTests && proof.code_tree_oid == current {
            proof.passed = false;
        }
    }
    assert!(is_tampered(&snap));
    Ok(())
}

#[test]
fn waiving_the_council_or_an_environment_fault_pins_nothing() -> R {
    let mut snap = asked(&drifted())?;
    snap.decisions.clear();
    snap.state = snap.paused_from.take().ok_or("not paused")?;
    snap.pause_reason = None;
    let fault = crate::support::final_check(
        &mut snap,
        ProofKind::SpecTests,
        CheckStatus::EnvironmentFailure,
    )?;
    let card = opened_card(&fault)?;
    let actions = approve_choice(&mut snap, &card, "Waive Check")?;
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, SchedulerAction::CancelRun))
    );
    assert_eq!(snap.spec_exceptions, Vec::new());
    Ok(())
}
