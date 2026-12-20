//! Mixed `EnvironmentFailure` + `CheckStatus::Failed` routing across `CheckStatus::worst`
//! and batched `FinalChecksCompleted` transitions (`DF-16`).

use swarm_core::gates::ProofKind;
use swarm_core::ports::CheckStatus;
use swarm_core::scheduler::{
    CoordinatorException, FinalCheckOutcome, PauseReason, RunState, SchedulerAction, SchedulerEvent,
};
use swarm_core::types::Rigour;

use crate::support::{R, TS, adv, finish_ticket, launch, member, snapshot, ticket, two_families};

fn final_outcome(
    snap: &swarm_core::scheduler::RunSnapshot,
    kind: ProofKind,
    status: CheckStatus,
    summary: &str,
    output: Option<&str>,
) -> R<FinalCheckOutcome> {
    let head = snap.run_root_head.clone().ok_or("missing run_root_head")?;
    let tree = snap.code_tree_oid.clone().ok_or("missing code_tree_oid")?;
    Ok(FinalCheckOutcome {
        kind,
        commit_sha: head,
        new_run_root_head: None,
        code_tree_oid: tree,
        actor: member("broker")?,
        status,
        summary: summary.to_owned(),
        output: output.map(str::to_owned),
        duration_ms: 10,
        env_keys: Vec::new(),
        failure_signature: None,
        timestamp_utc: TS.to_owned(),
    })
}

fn enter_final(checks: &[&str]) -> R<swarm_core::scheduler::RunSnapshot> {
    let mut snap = snapshot(Rigour::Fast, &two_families(), checks)?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    finish_ticket(&mut snap, "t1", "s1", 'a')?;
    assert_eq!(snap.stage(), RunState::FinalVerification);
    Ok(snap)
}

#[test]
fn check_status_worst_ranks_missing_tool_above_failed_above_env_failure_above_passed() {
    use CheckStatus::{EnvironmentFailure, Failed, MissingTool, Passed};
    let all = [Passed, EnvironmentFailure, Failed, MissingTool];
    for &a in &all {
        assert_eq!(a.worst(a), a);
    }
    let pairs = [
        (Passed, Passed, Passed),
        (Passed, EnvironmentFailure, EnvironmentFailure),
        (EnvironmentFailure, Passed, EnvironmentFailure),
        (Passed, Failed, Failed),
        (Failed, Passed, Failed),
        (Passed, MissingTool, MissingTool),
        (MissingTool, Passed, MissingTool),
        (EnvironmentFailure, Failed, Failed),
        (Failed, EnvironmentFailure, Failed),
        (EnvironmentFailure, MissingTool, MissingTool),
        (MissingTool, EnvironmentFailure, MissingTool),
        (Failed, MissingTool, MissingTool),
        (MissingTool, Failed, MissingTool),
    ];
    for (a, b, want) in pairs {
        assert_eq!(a.worst(b), want, "{a:?}.worst({b:?})");
    }
}

#[test]
fn final_checks_mixed_env_failure_and_code_failed_wakes_coordinator_with_env_note() -> R {
    let mut snap = enter_final(&["contract_and_ios_acceptance"])?;
    let results = vec![
        final_outcome(
            &snap,
            ProofKind::FullCheck,
            CheckStatus::EnvironmentFailure,
            "rust: environment failure (timed out and killed)",
            Some("hang output"),
        )?,
        final_outcome(
            &snap,
            ProofKind::ProjectCheck("contract_and_ios_acceptance".to_owned()),
            CheckStatus::Failed,
            "swift build failed",
            Some("error: value of type 'Store' has no member 'loadCachedRoster'"),
        )?,
    ];
    let actions = adv(&mut snap, SchedulerEvent::FinalChecksCompleted { results })?;

    assert_ne!(snap.state, RunState::Paused, "must not pause on env fault");
    assert_eq!(snap.pause_reason, None);
    assert_eq!(actions.len(), 1);
    let SchedulerAction::WakeCoordinatorException(CoordinatorException::FinalCheckFailed {
        check_id,
        detail,
    }) = &actions[0]
    else {
        return Err(format!("expected FinalCheckFailed, got {actions:?}").into());
    };
    assert_eq!(check_id, "contract_and_ios_acceptance");
    let code_pos = detail
        .find("loadCachedRoster")
        .ok_or("missing code error in detail")?;
    let env_pos = detail
        .find("Concurrent environment failure(s)")
        .ok_or("missing concurrent env note in detail")?;
    assert!(code_pos < env_pos, "code error must precede env note");
    assert!(detail.contains("`full_check`"), "{detail}");
    assert!(detail.contains("timed out and killed"), "{detail}");
    assert!(
        snap.proofs
            .iter()
            .any(|p| p.kind == ProofKind::FullCheck && p.status == CheckStatus::EnvironmentFailure)
            && snap.proofs.iter().any(|p| {
                p.kind == ProofKind::ProjectCheck("contract_and_ios_acceptance".to_owned())
                    && p.status == CheckStatus::Failed
            }),
        "both proofs must be recorded on the snapshot"
    );
    Ok(())
}

#[test]
fn final_checks_pure_env_failure_still_pauses_as_environment_fault() -> R {
    let mut snap = enter_final(&["gate-a"])?;
    let results = vec![
        final_outcome(
            &snap,
            ProofKind::FullCheck,
            CheckStatus::EnvironmentFailure,
            "timed out",
            None,
        )?,
        final_outcome(
            &snap,
            ProofKind::ProjectCheck("gate-a".to_owned()),
            CheckStatus::Passed,
            "ok",
            None,
        )?,
    ];
    let actions = adv(&mut snap, SchedulerEvent::FinalChecksCompleted { results })?;

    assert_eq!(snap.state, RunState::Paused);
    assert_eq!(snap.pause_reason, Some(PauseReason::EnvironmentFault));
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, SchedulerAction::OpenDecisionCard { .. })),
        "{actions:?}"
    );
    Ok(())
}

#[test]
fn final_checks_missing_tool_with_code_failed_still_pauses_as_environment_fault() -> R {
    let mut snap = enter_final(&["gate-a"])?;
    let results = vec![
        final_outcome(
            &snap,
            ProofKind::FullCheck,
            CheckStatus::MissingTool,
            "missing tool: xcodebuild",
            None,
        )?,
        final_outcome(
            &snap,
            ProofKind::ProjectCheck("gate-a".to_owned()),
            CheckStatus::Failed,
            "compile failed",
            Some("error: syntax error"),
        )?,
    ];
    let actions = adv(&mut snap, SchedulerEvent::FinalChecksCompleted { results })?;

    assert_eq!(snap.state, RunState::Paused);
    assert_eq!(snap.pause_reason, Some(PauseReason::EnvironmentFault));
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, SchedulerAction::OpenDecisionCard { .. })),
        "{actions:?}"
    );
    Ok(())
}
