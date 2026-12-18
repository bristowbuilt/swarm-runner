//! Scheduler-level authority, cap-enforcement, multi-choice approval, terminal supersession,
//! in-run coordinator actor, in-flight hint, and mixed final-check routing tests.

use swarm_core::controls::Actor;
use swarm_core::council::{AuditVerdict, FindingSeverity, ReviewCoverage};
use swarm_core::error::CoreError;
use swarm_core::gates::{BUDGET_TURN_CAP_GATE_ID, DecisionStatus};
use swarm_core::ids::DecisionCardId;
use swarm_core::ports::CheckStatus;
use swarm_core::scheduler::{
    PauseReason, RunSnapshot, RunState, SchedulerAction, SchedulerEvent, is_agent_resolvable_card,
};
use swarm_core::types::{BudgetConfig, ModelFamily, Rigour, UsageMetrics};

use crate::support::{
    Actions, R, TS, adv, audit, commit, fast_check, finding, finish_ticket, judge, launch, member,
    opened_card, owner_paused, owner_resumed, pass_final_checks, resolve, sha, snapshot, ticket,
    tid, tree, two_families,
};

fn resolve_full(
    snap: &mut RunSnapshot,
    card_id: &DecisionCardId,
    status: DecisionStatus,
    choice: Option<&str>,
    turns: Option<u32>,
    actor: &str,
) -> Result<Actions, CoreError> {
    adv(
        snap,
        SchedulerEvent::DecisionResolved {
            card_id: card_id.clone(),
            status,
            choice: choice.map(str::to_owned),
            note: None,
            new_max_cost_usd: None,
            new_max_turns_per_worker: turns,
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

pub(crate) fn approve_choice(
    snap: &mut RunSnapshot,
    card_id: &DecisionCardId,
    choice: &str,
) -> Result<Actions, CoreError> {
    resolve_full(
        snap,
        card_id,
        DecisionStatus::Approved,
        Some(choice),
        None,
        "owner",
    )
}

fn turn_usage(m: &str, cost_usd: Option<f64>, member_turns: u32) -> R<SchedulerEvent> {
    Ok(SchedulerEvent::TurnUsageRecorded {
        member: member(m)?,
        usage: UsageMetrics {
            cost_usd,
            ..UsageMetrics::default()
        },
        member_turns,
    })
}

fn running_with_budget(turns: u32, cost: Option<f64>, tids: &[&str]) -> R<RunSnapshot> {
    let mut snap = RunSnapshot::new(
        swarm_core::ids::RepoId::parse("repo-1")?,
        swarm_core::ids::RunId::parse("run-1")?,
        Rigour::Fast,
        sha('0')?,
        tree('0')?,
        two_families(),
        Vec::new(),
        BudgetConfig {
            max_cost_usd: cost,
            max_turns_per_worker: turns,
            ..BudgetConfig::default()
        },
    )?;
    let list = tids
        .iter()
        .map(|id| ticket(id, &[&format!("src/{id}.rs")], &[]))
        .collect::<Result<Vec<_>, CoreError>>()?;
    launch(&mut snap, list)?;
    Ok(snap)
}

#[test]
fn turn_cap_crossed_during_agent_pause_blocks_resume_and_refuses_agent_reject() -> R {
    // Agent pause/resume around every turn cannot evade turn cap (3) or 3x ceiling (9).
    let mut snap = running_with_budget(3, None, &["t1"])?;
    for turn in 1..=3 {
        let agent_pause = SchedulerEvent::OwnerPaused {
            actor: Actor::Agent,
        };
        adv(&mut snap, agent_pause)?;
        adv(&mut snap, turn_usage("build-t1", None, turn)?)?;
        let parked = SchedulerAction::DispatchBuilder {
            ticket_id: tid("t1")?,
        };
        adv(&mut snap, SchedulerEvent::ActionParked { action: parked })?;
        let res = adv(
            &mut snap,
            SchedulerEvent::OwnerResumed {
                actor: Actor::Agent,
            },
        );
        if turn < 3 {
            res?;
        } else {
            assert!(
                res.is_err(),
                "turn 3 during agent pause must open turn-cap card"
            );
        }
    }
    assert_eq!(snap.pause_reason, Some(PauseReason::BudgetExceeded));
    let card = snap.pending_card().ok_or("missing turn-cap card")?.clone();
    assert_eq!(card.gate_id.as_deref(), Some(BUDGET_TURN_CAP_GATE_ID));
    assert!(is_agent_resolvable_card(&snap, &card));

    // Agent can NEVER reject even an eligible turn-cap card; only owner can reject.
    let err = resolve_full(
        &mut snap.clone(),
        &card.id,
        DecisionStatus::Rejected,
        None,
        None,
        "agent",
    )
    .err()
    .ok_or("agent reject must fail")?;
    assert!(err.to_string().contains("owner-only"), "{err}");

    // Sibling turn under cap does not overwrite the tripped worker's card title.
    adv(&mut snap, turn_usage("build-t2", None, 1)?)?;
    assert!(
        snap.pending_card()
            .ok_or("card")?
            .title
            .contains("@build-t1")
    );
    Ok(())
}

#[test]
fn turn_cap_crossed_during_other_pause_or_backfill_blocks_dispatch() -> R {
    for owner_pause in [false, true] {
        let mut s = running_with_budget(3, None, &["t1", "t2"])?;
        if owner_pause {
            adv(&mut s, owner_paused())?;
        } else {
            commit(&mut s, "t2", 'b')?;
            fast_check(&mut s, "t2", 'b', CheckStatus::MissingTool)?;
        }
        adv(&mut s, turn_usage("build-t1", None, 3)?)?;
        let budget_card = s
            .decisions
            .iter()
            .find(|c| c.gate_id.as_deref() == Some(BUDGET_TURN_CAP_GATE_ID))
            .ok_or("missing turn-cap card during pause")?
            .id
            .clone();
        let lifted = if owner_pause {
            adv(&mut s, owner_resumed())?
        } else {
            let env_id = s.decisions[0].id.clone();
            resolve(&mut s, &env_id, DecisionStatus::Approved, None)?
        };
        assert_eq!(
            lifted,
            vec![SchedulerAction::PauseRun {
                reason: PauseReason::BudgetExceeded
            }]
        );
        assert_eq!(s.state, RunState::Paused);
        assert_eq!(s.pause_reason, Some(PauseReason::BudgetExceeded));
        let resumed = resolve_full(
            &mut s,
            &budget_card,
            DecisionStatus::Approved,
            None,
            Some(6),
            "agent",
        )?;
        assert_eq!(s.state, RunState::Running);
        assert!(resumed.contains(&SchedulerAction::ResumeRun));
    }

    let mut backfilled = running_with_budget(3, None, &["t1"])?;
    adv(&mut backfilled, owner_paused())?;
    let parked = SchedulerAction::DispatchBuilder {
        ticket_id: tid("t1")?,
    };
    adv(
        &mut backfilled,
        SchedulerEvent::ActionParked { action: parked },
    )?;
    backfilled.peak_member_turns = 3;
    let out = adv(&mut backfilled, owner_resumed())?;
    assert_eq!(backfilled.state, RunState::Paused);
    assert_eq!(backfilled.pause_reason, Some(PauseReason::BudgetExceeded));
    assert!(
        out.iter()
            .any(|a| matches!(a, SchedulerAction::OpenDecisionCard { .. }))
    );
    assert_eq!(backfilled.held.len(), 1);
    Ok(())
}

#[test]
fn multi_choice_cards_refuse_bare_approve() -> R {
    // 1. Baseline red card (2 approve choices): bare approve refused listing both choices.
    let mut base = snapshot(Rigour::Fast, &two_families(), &[])?;
    let launched = SchedulerEvent::RunLaunched {
        pre_split_tickets: Some(vec![ticket("t1", &["src/a.rs"], &[])?]),
    };
    adv(&mut base, launched)?;
    let card_id = opened_card(&adv(
        &mut base,
        SchedulerEvent::BaselineChecked {
            commit_sha: sha('0')?,
            code_tree_oid: tree('0')?,
            actor: member("broker")?,
            status: CheckStatus::Failed,
            summary: "tests failed".to_owned(),
            output: Some("test foo ... FAILED".to_owned()),
            duration_ms: 1,
            env_keys: Vec::new(),
            failure_signature: None,
            timestamp_utc: TS.to_owned(),
        },
    )?)?;
    let err = resolve(&mut base, &card_id, DecisionStatus::Approved, None)
        .err()
        .ok_or("bare approve on baseline red must fail")?;
    assert!(
        err.to_string().contains("Fix & Re-run Baseline")
            && err.to_string().contains("Proceed with Known Failures"),
        "{err}"
    );

    // 2. Incomplete-coverage council card also refuses bare approve.
    let mut inc = snapshot(Rigour::Standard, &two_families(), &[])?;
    launch(&mut inc, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    finish_ticket(&mut inc, "t1", "unused", '1')?;
    pass_final_checks(&mut inc)?;
    let rid = inc.council.as_ref().ok_or("c")?.id.clone();
    let cov = ReviewCoverage::from_submission(
        vec!["src/a.rs".to_owned()],
        Vec::new(),
        &["src/a.rs".to_owned()],
    );
    adv(
        &mut inc,
        SchedulerEvent::CouncilJudgeSubmitted {
            round_id: rid.clone(),
            judge: member("judge-1-1")?,
            judge_family: ModelFamily::Claude,
            findings: Vec::new(),
            coverage: None,
        },
    )?;
    let inc_card = opened_card(&adv(
        &mut inc,
        SchedulerEvent::CouncilJudgeSubmitted {
            round_id: rid,
            judge: member("judge-1-2")?,
            judge_family: ModelFamily::Gemini,
            findings: Vec::new(),
            coverage: Some(cov),
        },
    )?)?;
    let err = resolve(&mut inc, &inc_card, DecisionStatus::Approved, None)
        .err()
        .ok_or("bare approve on incomplete-coverage card must fail")?;
    assert!(err.to_string().contains("Re-run Judge"), "{err}");
    Ok(())
}

#[test]
fn surviving_findings_card_requires_choice_and_terminal_states_supersede_pending_cards() -> R {
    let mut snap = snapshot(Rigour::Standard, &two_families(), &[])?;
    snap.budget.max_cost_usd = Some(5.0);
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    finish_ticket(&mut snap, "t1", "unused", '1')?;
    pass_final_checks(&mut snap)?;
    snap.council.as_mut().ok_or("no council")?.max_fix_rounds = 0;
    judge(&mut snap, 0, vec![finding(FindingSeverity::P1, "src/a.rs")])?;
    judge(&mut snap, 1, vec![])?;
    let council_card = opened_card(&audit(&mut snap, 1, "auditor-1", AuditVerdict::Confirmed)?)?;
    let err = resolve(&mut snap, &council_card, DecisionStatus::Approved, None)
        .err()
        .ok_or("bare approve on surviving-findings card must fail")?;
    assert!(
        err.to_string().contains("Grant One More Fix Round")
            && err.to_string().contains("Waive Blind Council"),
        "{err}"
    );
    let cost_card = opened_card(&adv(&mut snap, turn_usage("judge-1-1", Some(10.0), 1)?)?)?;
    assert_eq!(
        snap.decisions
            .iter()
            .filter(|c| c.status == DecisionStatus::Pending)
            .count(),
        2
    );

    // Branch A: owner waives council -> Completed supersedes cost_card cleanly.
    let mut completed = snap.clone();
    approve_choice(&mut completed, &council_card, "Waive Blind Council")?;
    assert_eq!(completed.state, RunState::Completed);
    assert!(completed.pending_card().is_none());
    let cost_after = completed
        .decisions
        .iter()
        .find(|c| c.id == cost_card)
        .ok_or("cost")?;
    assert_eq!(cost_after.status, DecisionStatus::Rejected);
    assert_eq!(cost_after.resolution_choice.as_deref(), Some("superseded"));

    // Branch B: rejecting cost_card -> Cancelled supersedes council_card without waiving.
    let mut cancelled = snap.clone();
    resolve(&mut cancelled, &cost_card, DecisionStatus::Rejected, None)?;
    assert_eq!(cancelled.state, RunState::Cancelled);
    assert!(cancelled.pending_card().is_none());
    let council_after = cancelled
        .decisions
        .iter()
        .find(|c| c.id == council_card)
        .ok_or("cc")?;
    assert_eq!(council_after.status, DecisionStatus::Rejected);
    assert_eq!(
        council_after.resolution_choice.as_deref(),
        Some("superseded")
    );
    assert_eq!(cancelled.waived_checks(), Vec::new());
    Ok(())
}

#[test]
fn legacy_snapshot_without_initial_turn_cap_fails_closed_to_owner_only() -> R {
    let mut snap = running_with_budget(3, None, &["t1"])?;
    snap.budget.max_turns_per_worker = 300;
    snap.initial_max_turns_per_worker = None;
    let card_id = opened_card(&adv(&mut snap, turn_usage("build-t1", None, 300)?)?)?;
    let card = snap.pending_card().ok_or("card")?;
    assert!(!is_agent_resolvable_card(&snap, card));
    assert!(
        card.title.contains("owner approval required"),
        "{}",
        card.title
    );
    let err = resolve_full(
        &mut snap,
        &card_id,
        DecisionStatus::Approved,
        None,
        Some(900),
        "agent",
    )
    .err()
    .ok_or("legacy turn cap must be owner-only")?;
    assert!(err.to_string().contains("owner-only"), "{err}");
    resolve_full(
        &mut snap,
        &card_id,
        DecisionStatus::Approved,
        None,
        Some(350),
        "owner",
    )?;
    assert_eq!(snap.initial_max_turns_per_worker, None);
    opened_card(&adv(&mut snap, turn_usage("build-t1", None, 350)?)?)?;
    assert!(!is_agent_resolvable_card(
        &snap,
        snap.pending_card().ok_or("c2")?
    ));
    Ok(())
}

#[test]
fn in_run_coordinator_ticket_ops_apply_during_pauses_without_granting_owner_power() -> R {
    for mode in ["env_fault", "owner_pause", "turn_cap", "agent_pause"] {
        let mut snap = running_with_budget(3, None, &["t1", "t2"])?;
        commit(&mut snap, "t1", 'a')?;
        match mode {
            "env_fault" => {
                commit(&mut snap, "t2", 'b')?;
                fast_check(&mut snap, "t2", 'b', CheckStatus::MissingTool)?;
            }
            "owner_pause" => {
                adv(&mut snap, owner_paused())?;
            }
            "turn_cap" => {
                adv(&mut snap, turn_usage("build-t2", None, 3)?)?;
            }
            _ => {
                adv(
                    &mut snap,
                    SchedulerEvent::OwnerPaused {
                        actor: Actor::Agent,
                    },
                )?;
            }
        }
        let mut r_snap = snap.clone();
        let retry = SchedulerEvent::TicketRetried {
            ticket_id: tid("t1")?,
            actor: Actor::InRunCoordinator,
        };
        assert_eq!(adv(&mut r_snap, retry)?, Vec::new());
        assert!(r_snap.held.contains(&SchedulerAction::DispatchBuilder {
            ticket_id: tid("t1")?
        }));
        let cancel = SchedulerEvent::TicketCancelled {
            ticket_id: tid("t1")?,
            actor: Actor::InRunCoordinator,
        };
        assert_eq!(adv(&mut snap.clone(), cancel)?, Vec::new());
        if mode != "agent_pause" {
            let ext_retry = SchedulerEvent::TicketRetried {
                ticket_id: tid("t1")?,
                actor: Actor::Agent,
            };
            assert!(adv(&mut snap.clone(), ext_retry).is_err());
            let coord_resume = SchedulerEvent::OwnerResumed {
                actor: Actor::InRunCoordinator,
            };
            assert!(adv(&mut snap.clone(), coord_resume).is_err());
            let coord_cancel = SchedulerEvent::OwnerCancelled {
                actor: Actor::InRunCoordinator,
            };
            assert!(adv(&mut snap.clone(), coord_cancel).is_err());
        }
    }
    Ok(())
}

#[test]
fn mixed_final_batch_routes_work_failure_when_last_faulted_check_passes() -> R {
    use swarm_core::gates::ProofKind;
    use swarm_core::scheduler::{CoordinatorException, FinalCheckOutcome};
    let mut f = snapshot(Rigour::Fast, &two_families(), &["docs", "fmt", "lint"])?;
    launch(&mut f, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    finish_ticket(&mut f, "t1", "unused", '1')?;
    let mk = |kind: ProofKind, status: CheckStatus| -> R<FinalCheckOutcome> {
        Ok(FinalCheckOutcome {
            kind,
            commit_sha: f.run_root_head.clone().ok_or("head")?,
            new_run_root_head: None,
            code_tree_oid: f.code_tree_oid.clone().ok_or("tree")?,
            actor: member("broker")?,
            status,
            summary: format!("{status:?}"),
            output: (status == CheckStatus::Failed).then(|| "lint failed".to_owned()),
            duration_ms: 1,
            env_keys: Vec::new(),
            failure_signature: None,
            timestamp_utc: TS.to_owned(),
        })
    };
    let docs = ProofKind::ProjectCheck("docs".to_owned());
    let fmt = ProofKind::ProjectCheck("fmt".to_owned());
    let lint = ProofKind::ProjectCheck("lint".to_owned());
    let batch = vec![
        mk(ProofKind::FullCheck, CheckStatus::Passed)?,
        mk(docs.clone(), CheckStatus::MissingTool)?,
        mk(fmt.clone(), CheckStatus::MissingTool)?,
        mk(lint, CheckStatus::Failed)?,
    ];
    let card = opened_card(&adv(
        &mut f,
        SchedulerEvent::FinalChecksCompleted { results: batch },
    )?)?;
    approve_choice(&mut f, &card, "Approve & Re-run")?;
    assert_eq!(
        crate::support::final_check(&mut f, docs, CheckStatus::Passed)?,
        Vec::new()
    );
    let routed = crate::support::final_check(&mut f, fmt, CheckStatus::Passed)?;
    assert!(matches!(
        routed.as_slice(),
        [SchedulerAction::WakeCoordinatorException(CoordinatorException::FinalCheckFailed {
            check_id, ..
        })] if check_id == "lint"
    ));
    Ok(())
}
