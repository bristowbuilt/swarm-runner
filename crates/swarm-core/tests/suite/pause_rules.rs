//! Pause rules, environment-fault card dedup & re-run records, moot-step pruning, red-test
//! faults, and typed halt cards preserving owner pauses.

use swarm_core::gates::{DecisionStatus, ProofKind, ProofRecord, RUN_HALTED_GATE_ID};
use swarm_core::ids::SpecId;
use swarm_core::ports::{CheckStatus, TurnStatus};
use swarm_core::scheduler::{
    CoordinatorException, PauseReason, RunSnapshot, RunState, SchedulerAction, SchedulerEvent,
};
use swarm_core::spec::{RedTestEvidence, SpecState};
use swarm_core::ticket::TicketState;
use swarm_core::types::Rigour;

use crate::controls::approve_choice;
use crate::support::{
    R, SPEC_AUTHOR, TS, adv, commit, fast_check, launch, member, opened_card, owner_cancel_ticket,
    owner_paused, owner_resumed, owner_retry_ticket, red_ok, resolve, sha, signoff, snapshot,
    test_path, ticket, tid, tree, two_families,
};

fn missing_tool_proof(ticket: Option<&str>, kind: ProofKind, seed: char) -> R<ProofRecord> {
    Ok(ProofRecord {
        ticket_id: ticket.map(tid).transpose()?,
        kind,
        commit_sha: sha(seed)?,
        code_tree_oid: tree(seed)?,
        actor: member("broker")?,
        passed: false,
        status: CheckStatus::MissingTool,
        summary: "`cargo` not found".to_owned(),
        output: None,
        duration_ms: 0,
        env_keys: Vec::new(),
        inherited_from_baseline: false,
        created_at_utc: TS.to_owned(),
    })
}

fn pending_reruns(snap: &RunSnapshot) -> Vec<SchedulerAction> {
    snap.decisions
        .iter()
        .filter(|c| c.status == DecisionStatus::Pending)
        .flat_map(|c| c.reruns.iter().map(|r| r.action.clone()))
        .collect()
}

#[test]
fn two_checks_failing_on_one_cause_share_one_card_and_both_rerun() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(
        &mut snap,
        vec![
            ticket("t1", &["src/a.rs"], &[])?,
            ticket("t2", &["src/b.rs"], &[])?,
        ],
    )?;
    commit(&mut snap, "t1", '1')?;
    commit(&mut snap, "t2", '2')?;
    let card = opened_card(&fast_check(&mut snap, "t1", '1', CheckStatus::MissingTool)?)?;
    assert_eq!(
        fast_check(&mut snap, "t2", '2', CheckStatus::MissingTool)?,
        vec![]
    );
    assert_eq!(snap.decisions.len(), 1);
    assert!(snap.decisions[0].body.contains("fast_check:t2"));
    assert_eq!(
        resolve(&mut snap, &card, DecisionStatus::Approved, None)?,
        vec![
            SchedulerAction::ResumeRun,
            SchedulerAction::RunFastCheck {
                ticket_id: tid("t1")?,
                commit_sha: sha('1')?,
                uncached: false,
            },
            SchedulerAction::RunFastCheck {
                ticket_id: tid("t2")?,
                commit_sha: sha('2')?,
                uncached: false,
            },
        ]
    );
    assert_eq!(snap.state, RunState::Running);
    Ok(())
}

#[test]
fn results_that_arrive_during_a_pause_are_kept_and_their_work_waits() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(
        &mut snap,
        vec![
            ticket("t1", &["src/a.rs"], &[])?,
            ticket("t2", &["src/b.rs"], &[])?,
        ],
    )?;
    commit(&mut snap, "t1", '1')?;
    commit(&mut snap, "t2", '2')?;
    let card = opened_card(&fast_check(&mut snap, "t1", '1', CheckStatus::MissingTool)?)?;
    assert_eq!(
        fast_check(&mut snap, "t2", '2', CheckStatus::Passed)?,
        vec![]
    );
    assert_eq!(snap.tickets[1].state, TicketState::DiffReview);
    let mut snap: RunSnapshot = serde_json::from_str(&serde_json::to_string(&snap)?)?;
    let approved = resolve(&mut snap, &card, DecisionStatus::Approved, None)?;
    assert!(matches!(
        approved.as_slice(),
        [
            SchedulerAction::ResumeRun,
            SchedulerAction::DispatchVerifier { .. },
            SchedulerAction::RunFastCheck { .. }
        ]
    ));
    assert_eq!(snap.held, Vec::new());
    Ok(())
}

#[test]
fn a_missing_tool_at_merge_keeps_the_queue_place_sign_off_and_revision_count() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    commit(&mut snap, "t1", '1')?;
    fast_check(&mut snap, "t1", '1', CheckStatus::Passed)?;
    signoff(&mut snap, "t1", '1', true)?;
    let proofs = snap.proofs.len();
    let paused = adv(
        &mut snap,
        SchedulerEvent::MergeConflict {
            ticket_id: tid("t1")?,
            detail: "speculative fast check could not run".to_owned(),
            check: Some(missing_tool_proof(Some("t1"), ProofKind::FastCheck, '9')?),
        },
    )?;
    opened_card(&paused)?;
    assert_eq!(snap.pause_reason, Some(PauseReason::EnvironmentFault));
    assert_eq!(
        (snap.tickets[0].state, snap.tickets[0].revision_count),
        (TicketState::MergeQueued, 0)
    );
    assert_eq!(snap.proofs.len(), proofs + 1);
    assert!(
        snap.proofs
            .iter()
            .any(|p| p.kind == ProofKind::DiffSignoff && p.passed)
    );
    assert_eq!(
        pending_reruns(&snap),
        vec![SchedulerAction::EnqueueMerge {
            ticket_id: tid("t1")?,
            commit_sha: sha('1')?,
        }]
    );
    Ok(())
}

#[test]
fn red_test_fault_keeps_draft_while_hollow_red_test_supersedes_draft() -> R {
    let mut snap = snapshot(Rigour::Formal, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    let path = test_path("t1");
    adv(
        &mut snap,
        SchedulerEvent::SpecSubmitted {
            ticket_id: tid("t1")?,
            spec_id: SpecId::parse("spec-1")?,
            author: member(SPEC_AUTHOR)?,
            commit_sha: sha('5')?,
            test_paths: vec![path.clone()],
            non_goals: vec![],
        },
    )?;

    // Branch A: missing tool keeps draft and re-runs red test on approval.
    let mut fault = snap.clone();
    let card = opened_card(&adv(
        &mut fault,
        SchedulerEvent::RedTestEvaluated {
            ticket_id: tid("t1")?,
            spec_id: SpecId::parse("spec-1")?,
            evidence: red_ok(),
            check: Some(missing_tool_proof(Some("t1"), ProofKind::RedTest, '5')?),
        },
    )?)?;
    assert_eq!(
        (fault.specs[0].state, fault.tickets[0].revision_count),
        (SpecState::Draft, 0)
    );
    assert_eq!(
        resolve(&mut fault, &card, DecisionStatus::Approved, None)?,
        vec![
            SchedulerAction::ResumeRun,
            SchedulerAction::RunRedTestCheck {
                ticket_id: tid("t1")?,
                spec_id: SpecId::parse("spec-1")?,
                commit_sha: sha('5')?,
                test_paths: vec![path],
            },
        ]
    );

    // Branch B: hollow red test supersedes draft and bounces back to spec author.
    let bounced = adv(
        &mut snap,
        SchedulerEvent::RedTestEvaluated {
            ticket_id: tid("t1")?,
            spec_id: SpecId::parse("spec-1")?,
            evidence: RedTestEvidence {
                compiled: true,
                total_tests: 1,
                failed_tests: 0,
                non_hollow: true,
                detail: "nothing failed".to_owned(),
            },
            check: None,
        },
    )?;
    assert_eq!(snap.specs[0].state, SpecState::Superseded);
    assert_eq!(
        bounced,
        vec![SchedulerAction::DispatchSpecAuthor {
            ticket_id: tid("t1")?
        }]
    );
    Ok(())
}

#[test]
fn a_failed_coordinator_turn_reruns_its_own_exception() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    let exc = CoordinatorException::MergeConflictEscalated {
        ticket_id: tid("t1")?,
        detail: "conflict".to_owned(),
    };
    let card = opened_card(&adv(
        &mut snap,
        SchedulerEvent::TurnFailed {
            member: member("coordinator")?,
            step: "turn-7".to_owned(),
            model: "anthropic/claude".to_owned(),
            status: TurnStatus::QuotaExhausted,
            error: "usage limit reached".to_owned(),
            rerun: SchedulerAction::WakeCoordinatorException(exc.clone()),
        },
    )?)?;
    assert!(resolve(&mut snap, &card, DecisionStatus::Approved, None).is_err());
    assert_eq!(
        approve_choice(&mut snap, &card, "Approve & Re-run")?,
        vec![
            SchedulerAction::ResumeRun,
            SchedulerAction::WakeCoordinatorException(exc),
        ]
    );
    Ok(())
}

#[test]
fn cancelling_or_retrying_a_ticket_prunes_and_rebuilds_card_body_without_dead_ending() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(
        &mut snap,
        vec![
            ticket("t1", &["src/a.rs"], &[])?,
            ticket("t2", &["src/b.rs"], &[])?,
        ],
    )?;
    commit(&mut snap, "t1", '1')?;
    commit(&mut snap, "t2", '2')?;
    let card = opened_card(&fast_check(&mut snap, "t1", '1', CheckStatus::MissingTool)?)?;
    fast_check(&mut snap, "t2", '2', CheckStatus::MissingTool)?;
    let step_t1 = snap.decisions[0].reruns[0].step.clone();
    let step_t2 = snap.decisions[0].reruns[1].step.clone();

    adv(&mut snap, owner_cancel_ticket(tid("t1")?))?;
    let after = snap.pending_card().ok_or("card")?;
    assert_eq!(
        (after.status, after.reruns.len()),
        (DecisionStatus::Pending, 1)
    );
    assert!(!after.body.contains(&step_t1) && after.body.contains(&step_t2));
    assert_eq!(
        resolve(&mut snap, &card, DecisionStatus::Approved, None)?,
        vec![
            SchedulerAction::ResumeRun,
            SchedulerAction::RunFastCheck {
                ticket_id: tid("t2")?,
                commit_sha: sha('2')?,
                uncached: false,
            },
        ]
    );

    let card2 = opened_card(&fast_check(&mut snap, "t2", '2', CheckStatus::MissingTool)?)?;
    let actions = adv(&mut snap, owner_retry_ticket(tid("t2")?))?;
    assert_eq!(snap.state, RunState::Running);
    assert!(snap.pending_card().is_none());
    let resolved = snap.decisions.iter().find(|c| c.id == card2).ok_or("c2")?;
    assert_eq!(
        (resolved.status, resolved.resolution_choice.as_deref()),
        (DecisionStatus::Approved, Some("superseded"))
    );
    assert_eq!(
        actions,
        vec![
            SchedulerAction::ResumeRun,
            SchedulerAction::DispatchBuilder {
                ticket_id: tid("t2")?
            },
        ]
    );
    Ok(())
}

#[test]
fn owner_pause_and_typed_halt_card_survive_faults_and_moot_pruning() -> R {
    // 1. Fault during owner pause emits matching OwnerRequested PauseRun and holds rerun until resume.
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    commit(&mut snap, "t1", '1')?;
    adv(&mut snap, owner_paused())?;
    let fault_actions = fast_check(&mut snap, "t1", '1', CheckStatus::MissingTool)?;
    let card = opened_card(&fault_actions)?;
    assert_eq!(snap.pause_reason, Some(PauseReason::OwnerRequested));
    assert!(fault_actions.contains(&SchedulerAction::PauseRun {
        reason: PauseReason::OwnerRequested
    }));
    assert_eq!(
        resolve(&mut snap, &card, DecisionStatus::Approved, None)?,
        Vec::new()
    );
    assert_eq!(
        (snap.state, snap.pause_reason),
        (RunState::Paused, Some(PauseReason::OwnerRequested))
    );
    assert_eq!(
        adv(&mut snap, owner_resumed())?,
        vec![
            SchedulerAction::ResumeRun,
            SchedulerAction::RunFastCheck {
                ticket_id: tid("t1")?,
                commit_sha: sha('1')?,
                uncached: false,
            },
        ]
    );

    // 2. Typed `run_halted` card survives fault + moot ticket cancel and preserves owner pause.
    let mut hsnap = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(
        &mut hsnap,
        vec![
            ticket("t1", &["src/a.rs"], &[])?,
            ticket("t2", &["src/b.rs"], &[])?,
        ],
    )?;
    adv(&mut hsnap, owner_paused())?;
    let halt_card = opened_card(&adv(
        &mut hsnap,
        SchedulerEvent::RunHalted {
            reason: "worker task crashed".to_owned(),
        },
    )?)?;
    assert_eq!(
        hsnap.pending_card().and_then(|c| c.gate_id.as_deref()),
        Some(RUN_HALTED_GATE_ID)
    );
    adv(
        &mut hsnap,
        SchedulerEvent::TurnFailed {
            member: member("build-t1")?,
            step: "turn-3".to_owned(),
            model: "a/b".to_owned(),
            status: TurnStatus::QuotaExhausted,
            error: "quota".to_owned(),
            rerun: SchedulerAction::DispatchBuilder {
                ticket_id: tid("t1")?,
            },
        },
    )?;
    adv(&mut hsnap, owner_cancel_ticket(tid("t1")?))?;
    assert_eq!(hsnap.pending_card().map(|c| &c.id), Some(&halt_card));
    assert_eq!(
        approve_choice(&mut hsnap, &halt_card, "Approve & Resume")?,
        Vec::new()
    );
    assert_eq!(
        (hsnap.state, hsnap.pause_reason),
        (RunState::Paused, Some(PauseReason::OwnerRequested))
    );
    assert_eq!(
        adv(&mut hsnap, owner_resumed())?,
        vec![SchedulerAction::ResumeRun]
    );
    Ok(())
}
