//! One rule for work during a pause, and the environment-fault card's re-run record.

use swarm_core::controls::Actor;
use swarm_core::gates::{DecisionStatus, ProofKind, ProofRecord};
use swarm_core::ids::SpecId;
use swarm_core::ports::{CheckStatus, TurnStatus};
use swarm_core::scheduler::{
    CoordinatorException, PauseReason, RunSnapshot, RunState, SchedulerAction, SchedulerEvent,
};
use swarm_core::spec::SpecState;
use swarm_core::ticket::TicketState;
use swarm_core::types::Rigour;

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
    let tickets = vec![
        ticket("t1", &["src/a.rs"], &[])?,
        ticket("t2", &["src/b.rs"], &[])?,
    ];
    launch(&mut snap, tickets)?;
    commit(&mut snap, "t1", '1')?;
    commit(&mut snap, "t2", '2')?;
    let card = opened_card(&fast_check(&mut snap, "t1", '1', CheckStatus::MissingTool)?)?;
    // The second fault arrives during the pause: it joins the open card.
    assert_eq!(
        fast_check(&mut snap, "t2", '2', CheckStatus::MissingTool)?,
        vec![]
    );
    assert_eq!(snap.decisions.len(), 1);
    assert!(snap.decisions[0].body.contains("fast_check:t2"));
    let approved = resolve(&mut snap, &card, DecisionStatus::Approved, None)?;
    assert_eq!(
        approved,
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
    let tickets = vec![
        ticket("t1", &["src/a.rs"], &[])?,
        ticket("t2", &["src/b.rs"], &[])?,
    ];
    launch(&mut snap, tickets)?;
    commit(&mut snap, "t1", '1')?;
    commit(&mut snap, "t2", '2')?;
    let card = opened_card(&fast_check(&mut snap, "t1", '1', CheckStatus::MissingTool)?)?;
    assert_eq!(
        fast_check(&mut snap, "t2", '2', CheckStatus::Passed)?,
        vec![]
    );
    assert_eq!(snap.tickets[1].state, TicketState::DiffReview);
    // The held work survives a save and reload (it is part of the snapshot).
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
    assert_eq!(snap.tickets[0].state, TicketState::MergeQueued);
    assert_eq!(snap.tickets[0].revision_count, 0);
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
            commit_sha: sha('1')?
        }]
    );
    Ok(())
}

#[test]
fn a_red_test_that_could_not_run_pauses_with_the_draft_kept() -> R {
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
    let paused = adv(
        &mut snap,
        SchedulerEvent::RedTestEvaluated {
            ticket_id: tid("t1")?,
            spec_id: SpecId::parse("spec-1")?,
            evidence: red_ok(),
            check: Some(missing_tool_proof(Some("t1"), ProofKind::RedTest, '5')?),
        },
    )?;
    let card = opened_card(&paused)?;
    assert_eq!(snap.specs[0].state, SpecState::Draft);
    assert_eq!(snap.tickets[0].revision_count, 0);
    let rerun = SchedulerAction::RunRedTestCheck {
        ticket_id: tid("t1")?,
        spec_id: SpecId::parse("spec-1")?,
        commit_sha: sha('5')?,
        test_paths: vec![path],
    };
    assert_eq!(
        resolve(&mut snap, &card, DecisionStatus::Approved, None)?,
        vec![SchedulerAction::ResumeRun, rerun]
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
    let failed = SchedulerEvent::TurnFailed {
        member: member("coordinator")?,
        step: "turn-7".to_owned(),
        model: "anthropic/claude".to_owned(),
        status: TurnStatus::QuotaExhausted,
        error: "usage limit reached".to_owned(),
        rerun: SchedulerAction::WakeCoordinatorException(exc.clone()),
    };
    let card = opened_card(&adv(&mut snap, failed)?)?;
    assert!(resolve(&mut snap, &card, DecisionStatus::Approved, None).is_err());
    assert_eq!(
        crate::authority_rules::approve_choice(&mut snap, &card, "Approve & Re-run")?,
        vec![
            SchedulerAction::ResumeRun,
            SchedulerAction::WakeCoordinatorException(exc)
        ]
    );
    Ok(())
}

#[test]
fn cancelling_or_retrying_a_ticket_drops_moot_card_steps_and_never_dead_ends() -> R {
    // Multi-step card (t1 + t2): cancelling t1 drops t1's step so approving still re-runs t2.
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
    assert_eq!(snap.decisions[0].reruns.len(), 2);

    adv(&mut snap, owner_cancel_ticket(tid("t1")?))?;
    assert_eq!(snap.decisions[0].status, DecisionStatus::Pending);
    assert_eq!(snap.decisions[0].reruns.len(), 1);
    let approved = resolve(&mut snap, &card, DecisionStatus::Approved, None)?;
    assert_eq!(
        approved,
        vec![
            SchedulerAction::ResumeRun,
            SchedulerAction::RunFastCheck {
                ticket_id: tid("t2")?,
                commit_sha: sha('2')?,
                uncached: false,
            }
        ]
    );

    // Single-step card (t2 only): retrying t2 supersedes the card and lifts the pause cleanly.
    let card2 = opened_card(&fast_check(&mut snap, "t2", '2', CheckStatus::MissingTool)?)?;
    assert_eq!(snap.state, RunState::Paused);
    let actions = adv(&mut snap, owner_retry_ticket(tid("t2")?))?;
    assert_eq!(snap.state, RunState::Running);
    assert!(snap.pending_card().is_none());
    let resolved = snap
        .decisions
        .iter()
        .find(|c| c.id == card2)
        .ok_or("missing card2")?;
    assert_eq!(resolved.status, DecisionStatus::Approved);
    assert_eq!(resolved.resolution_choice.as_deref(), Some("superseded"));
    assert_eq!(
        actions,
        vec![
            SchedulerAction::ResumeRun,
            SchedulerAction::DispatchBuilder {
                ticket_id: tid("t2")?,
            }
        ]
    );
    Ok(())
}

#[test]
fn owner_pause_survives_an_environment_fault_until_the_owner_resumes() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    commit(&mut snap, "t1", '1')?;
    adv(&mut snap, owner_paused())?;
    assert_eq!(snap.state, RunState::Paused);
    assert_eq!(snap.pause_reason, Some(PauseReason::OwnerRequested));

    // A fault arrives during the owner pause: opens a card without losing OwnerRequested.
    let card = opened_card(&fast_check(&mut snap, "t1", '1', CheckStatus::MissingTool)?)?;
    assert_eq!(snap.state, RunState::Paused);
    assert_eq!(snap.pause_reason, Some(PauseReason::OwnerRequested));

    // Approving the card holds the re-run and keeps the run owner-paused.
    let approved = resolve(&mut snap, &card, DecisionStatus::Approved, None)?;
    assert!(
        approved.is_empty(),
        "must not resume before OwnerResumed: {approved:?}"
    );
    assert_eq!(snap.state, RunState::Paused);
    assert_eq!(snap.pause_reason, Some(PauseReason::OwnerRequested));
    assert!(
        snap.held
            .iter()
            .any(|a| matches!(a, SchedulerAction::RunFastCheck { .. })),
        "re-run must wait in held: {:?}",
        snap.held
    );

    // Only OwnerResumed lifts the pause and releases the held re-run.
    let resumed = adv(&mut snap, owner_resumed())?;
    assert_eq!(snap.state, RunState::Running);
    assert_eq!(snap.pause_reason, None);
    assert_eq!(
        resumed,
        vec![
            SchedulerAction::ResumeRun,
            SchedulerAction::RunFastCheck {
                ticket_id: tid("t1")?,
                commit_sha: sha('1')?,
                uncached: false,
            }
        ]
    );
    Ok(())
}

#[test]
fn halt_card_survives_moot_pruning_and_preserves_owner_pause() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(
        &mut snap,
        vec![
            ticket("t1", &["src/a.rs"], &[])?,
            ticket("t2", &["src/b.rs"], &[])?,
        ],
    )?;
    adv(&mut snap, owner_paused())?;
    assert_eq!(snap.pause_reason, Some(PauseReason::OwnerRequested));

    // Halt arrives while owner-paused: opens a halt card (empty reruns) and preserves OwnerRequested.
    let halt_card = opened_card(&adv(
        &mut snap,
        SchedulerEvent::RunHalted {
            reason: "unexpected worker crash".to_owned(),
        },
    )?)?;
    assert_eq!(snap.pause_reason, Some(PauseReason::OwnerRequested));
    assert!(
        snap.decisions
            .iter()
            .any(|c| c.id == halt_card && c.reruns.is_empty())
    );

    // Cancelling a ticket must NEVER auto-resolve the halt card just because its reruns are empty.
    adv(&mut snap, owner_cancel_ticket(tid("t1")?))?;
    assert_eq!(snap.pending_card().map(|c| &c.id), Some(&halt_card));

    // Approving the halt card keeps OwnerRequested active until OwnerResumed.
    let after_approve = adv(
        &mut snap,
        SchedulerEvent::DecisionResolved {
            card_id: halt_card,
            status: DecisionStatus::Approved,
            choice: Some("Approve & Resume".to_owned()),
            note: None,
            new_max_cost_usd: None,
            new_max_turns_per_worker: None,
            reassignment: None,
            drop_judge: None,
            actor: Actor::Owner,
        },
    )?;
    assert_eq!(after_approve, Vec::new());
    assert_eq!(snap.state, RunState::Paused);
    assert_eq!(snap.pause_reason, Some(PauseReason::OwnerRequested));
    let resumed = adv(&mut snap, owner_resumed())?;
    assert_eq!(snap.state, RunState::Running);
    assert_eq!(resumed, vec![SchedulerAction::ResumeRun]);
    Ok(())
}

fn resolve_budget_as(
    snap: &mut swarm_core::scheduler::RunSnapshot,
    card_id: &swarm_core::ids::DecisionCardId,
    status: DecisionStatus,
    new_max_cost_usd: Option<f64>,
    new_max_turns_per_worker: Option<u32>,
    actor: &str,
) -> Result<Vec<SchedulerAction>, swarm_core::error::CoreError> {
    adv(
        snap,
        SchedulerEvent::DecisionResolved {
            card_id: card_id.clone(),
            status,
            choice: None,
            note: None,
            new_max_cost_usd,
            new_max_turns_per_worker,
            reassignment: None,
            drop_judge: None,
            actor: if actor == "owner" {
                Actor::Owner
            } else {
                Actor::Agent
            },
        },
    )
}

#[test]
fn budget_card_authority_enforces_dual_cause_upgrade_and_legacy_fail_closed() -> R {
    use swarm_core::gates::{BUDGET_COST_CAP_GATE_ID, BUDGET_TURN_CAP_GATE_ID, DecisionKind};
    use swarm_core::types::UsageMetrics;

    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/**"], &[])?])?;
    snap.budget.max_turns_per_worker = 2;
    snap.budget.max_cost_usd = Some(5.0);

    // 1. Worker hits turn cap while under cost ceiling -> gate_id is budget_turn_cap.
    let turn_usage =
        |m: &str, cost: f64, turns: u32| -> Result<SchedulerEvent, Box<dyn std::error::Error>> {
            Ok(SchedulerEvent::TurnUsageRecorded {
                member: member(m)?,
                usage: UsageMetrics {
                    cost_usd: Some(cost),
                    ..UsageMetrics::default()
                },
                member_turns: turns,
            })
        };
    let ev1 = turn_usage("build-t1", 2.0, 2)?;
    adv(&mut snap, ev1)?;
    let card_id = snap.pending_card().ok_or("no turn card")?.id.clone();
    assert_eq!(
        snap.pending_card().and_then(|c| c.gate_id.as_deref()),
        Some(BUDGET_TURN_CAP_GATE_ID)
    );
    // Agent can never reject any card (even a pure turn-cap card below the 3x ceiling).
    let mut reject_clone = snap.clone();
    let reject_err = resolve_budget_as(
        &mut reject_clone,
        &card_id,
        DecisionStatus::Rejected,
        None,
        None,
        "agent",
    )
    .err()
    .ok_or("agent reject of turn-cap card must be refused")?;
    assert!(
        reject_err.to_string().contains("owner-only"),
        "{reject_err}"
    );
    assert_eq!(reject_clone.state, RunState::Paused);

    // 2. Legacy untagged BudgetPause (gate_id: None) fails closed for agent approve & reject.
    let mut legacy = snap.clone();
    legacy.decisions.last_mut().ok_or("no card")?.gate_id = None;
    for status in [DecisionStatus::Approved, DecisionStatus::Rejected] {
        let err = resolve_budget_as(&mut legacy, &card_id, status, None, Some(10), "agent")
            .err()
            .ok_or("legacy untagged budget card must refuse agent")?;
        assert!(err.to_string().contains("owner-only"), "{err}");
    }

    // 3. In-flight sibling turn pushes spend past max_cost_usd -> pending turn-cap card upgrades
    //    to budget_cost_cap (cost-cap rule wins: owner-only in both directions).
    let ev2 = turn_usage("build-t2", 4.0, 1)?;
    adv(&mut snap, ev2)?;
    let card = snap.pending_card().ok_or("no upgraded card")?;
    assert_eq!(card.kind, DecisionKind::BudgetPause);
    assert_eq!(card.gate_id.as_deref(), Some(BUDGET_COST_CAP_GATE_ID));
    for status in [DecisionStatus::Approved, DecisionStatus::Rejected] {
        let err = resolve_budget_as(&mut snap, &card_id, status, None, Some(10), "agent")
            .err()
            .ok_or("dual-cause budget card must refuse agent")?;
        assert!(err.to_string().contains("owner-only"), "{err}");
    }
    // Owner can approve by raising max_cost_usd (and optionally turns).
    resolve_budget_as(
        &mut snap,
        &card_id,
        DecisionStatus::Approved,
        Some(25.0),
        Some(10),
        "owner",
    )?;
    assert_eq!(snap.state, RunState::Running);
    assert_eq!(snap.budget.max_cost_usd, Some(25.0));
    assert_eq!(snap.budget.max_turns_per_worker, 10);
    Ok(())
}
