use std::collections::BTreeMap;

use swarm_core::controls::Actor;
use swarm_core::council::{CouncilRound, ReviewCoverage};
use swarm_core::error::CoreError;
use swarm_core::gates::{GateInput, ProofKind, ProofRecord, evaluate_completion_gate};
use swarm_core::ids::RunId;
use swarm_core::ports::CheckStatus;
use swarm_core::scheduler::{CoordinatorException, RunState, SchedulerAction, SchedulerEvent};
use swarm_core::spec::SpecState;
use swarm_core::ticket::{MAX_BATCH_TICKETS, MAX_TOTAL_TICKETS, TicketDag, TicketState};
use swarm_core::types::{ModelFamily, Rigour, VerifierLens};

use crate::support::{
    R, TS, adv, commit, fast_check, finish_ticket, launch, lock_spec, member, sha, signoff,
    snapshot, ticket, tid, tree, two_families,
};

#[test]
fn review_rejections_and_merge_conflicts_bounce_then_escalate() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/x.rs"], &[])?])?;
    commit(&mut snap, "t1", 'a')?;
    fast_check(&mut snap, "t1", 'a', CheckStatus::Passed)?;
    signoff(&mut snap, "t1", 'a', true)?;
    let bounced = adv(
        &mut snap,
        SchedulerEvent::MergeConflict {
            ticket_id: tid("t1")?,
            detail: "conflict in src/x.rs".to_owned(),
            check: None,
        },
    )?;
    assert_eq!(snap.tickets[0].state, TicketState::Building);
    assert_eq!(
        bounced,
        vec![SchedulerAction::DispatchBuilder {
            ticket_id: tid("t1")?
        }]
    );

    let mut last = Vec::new();
    for _ in 0..3 {
        commit(&mut snap, "t1", 'a')?;
        fast_check(&mut snap, "t1", 'a', CheckStatus::Passed)?;
        last = signoff(&mut snap, "t1", 'a', false)?;
    }
    assert!(matches!(
        last.as_slice(),
        [SchedulerAction::WakeCoordinatorException(
            CoordinatorException::ReviewRoundsExceeded { .. }
        )]
    ));
    Ok(())
}

#[test]
fn retry_rejects_idle_or_finished_tickets_and_preserves_locked_specs() -> R {
    let mut snap = snapshot(Rigour::Formal, &two_families(), &[])?;
    launch(
        &mut snap,
        vec![
            ticket("t1", &["src/a.rs"], &[])?,
            ticket("t2", &["src/b.rs"], &["t1"])?,
        ],
    )?;
    let retry = |snap: &mut _, id: &str| {
        adv(
            snap,
            SchedulerEvent::TicketRetried {
                ticket_id: tid(id)?,
                actor: Actor::Owner,
            },
        )
    };
    assert!(matches!(
        retry(&mut snap, "t2"),
        Err(CoreError::InvalidTransition { .. })
    ));

    lock_spec(&mut snap, "t1", "spec-1")?;
    commit(&mut snap, "t1", 'a')?;
    fast_check(&mut snap, "t1", 'a', CheckStatus::Passed)?;
    signoff(&mut snap, "t1", 'a', false)?;
    assert_eq!(snap.tickets[0].revision_count, 1);

    let retried = retry(&mut snap, "t1")?;
    assert_eq!(
        retried,
        vec![SchedulerAction::DispatchBuilder {
            ticket_id: tid("t1")?
        }]
    );
    let t1 = &snap.tickets[0];
    assert_eq!(t1.state, TicketState::Building);
    assert_eq!((t1.head_sha.clone(), t1.revision_count), (None, 0));
    assert_eq!(snap.specs[0].state, SpecState::Locked);

    snap.tickets[0].state = TicketState::Merged;
    assert!(matches!(
        retry(&mut snap, "t1"),
        Err(CoreError::InvalidTransition { .. })
    ));
    Ok(())
}

#[test]
fn retry_without_locked_spec_restarts_spec_authoring() -> R {
    let mut snap = snapshot(Rigour::Formal, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    let retried = adv(
        &mut snap,
        SchedulerEvent::TicketRetried {
            ticket_id: tid("t1")?,
            actor: Actor::Owner,
        },
    )?;
    assert_eq!(
        retried,
        vec![SchedulerAction::DispatchSpecAuthor {
            ticket_id: tid("t1")?
        }]
    );

    let mut std_snap = snapshot(Rigour::Standard, &two_families(), &[])?;
    launch(&mut std_snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    let std_retried = adv(
        &mut std_snap,
        SchedulerEvent::TicketRetried {
            ticket_id: tid("t1")?,
            actor: Actor::Owner,
        },
    )?;
    assert_eq!(
        std_retried,
        vec![SchedulerAction::DispatchBuilder {
            ticket_id: tid("t1")?
        }]
    );
    Ok(())
}

#[test]
fn cancel_cascades_to_dependents_and_cancels_an_empty_run() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(
        &mut snap,
        vec![
            ticket("t1", &["src/a.rs"], &[])?,
            ticket("t2", &["src/b.rs"], &["t1"])?,
            ticket("t3", &["src/c.rs"], &["t2"])?,
        ],
    )?;
    let cancel = |snap: &mut _, id: &str| {
        adv(
            snap,
            SchedulerEvent::TicketCancelled {
                ticket_id: tid(id)?,
                actor: Actor::Owner,
            },
        )
    };
    let actions = cancel(&mut snap, "t1")?;
    assert_eq!(actions, vec![SchedulerAction::CancelRun]);
    assert!(
        snap.tickets
            .iter()
            .all(|t| t.state == TicketState::Cancelled)
    );
    assert_eq!(snap.state, RunState::Cancelled);
    Ok(())
}

#[test]
fn cancel_rejects_merged_tickets_and_finishes_when_rest_are_merged() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(
        &mut snap,
        vec![
            ticket("t1", &["src/a.rs"], &[])?,
            ticket("t2", &["src/b.rs"], &[])?,
            ticket("t3", &["src/c.rs"], &["t2"])?,
        ],
    )?;
    finish_ticket(&mut snap, "t1", "unused", '1')?;
    let cancel = |snap: &mut _, id: &str| {
        adv(
            snap,
            SchedulerEvent::TicketCancelled {
                ticket_id: tid(id)?,
                actor: Actor::Owner,
            },
        )
    };
    assert!(matches!(
        cancel(&mut snap, "t1"),
        Err(CoreError::InvalidTransition { .. })
    ));
    let actions = cancel(&mut snap, "t2")?;
    assert_eq!(snap.tickets[2].state, TicketState::Cancelled);
    assert_eq!(snap.state, RunState::FinalVerification);
    assert!(matches!(
        actions.as_slice(),
        [SchedulerAction::RunFinalChecks { .. }]
    ));
    Ok(())
}

#[test]
fn appends_reject_empty_batches_and_cancelled_deps_but_allow_fixes_after_a_full_batch() -> R {
    let mut snap = snapshot(Rigour::Tweak, &[ModelFamily::Claude], &[])?;
    let batch = (0..MAX_BATCH_TICKETS)
        .map(|i| ticket(&format!("t{i}"), &[&format!("src/f{i}.rs")], &[]))
        .collect::<Result<Vec<_>, _>>()?;
    launch(&mut snap, batch)?;
    for i in 0..MAX_BATCH_TICKETS {
        finish_ticket(&mut snap, &format!("t{i}"), "unused", 'a')?;
    }
    assert_eq!(snap.state, RunState::FinalVerification);

    let empty = adv(
        &mut snap,
        SchedulerEvent::TicketsAppended { tickets: vec![] },
    );
    assert!(matches!(empty, Err(CoreError::InvalidConfig(_))));
    let fix = adv(
        &mut snap,
        SchedulerEvent::TicketsAppended {
            tickets: vec![ticket("fix-1", &["src/f0.rs"], &[])?],
        },
    )?;
    assert_eq!(
        fix,
        vec![SchedulerAction::DispatchBuilder {
            ticket_id: tid("fix-1")?
        }]
    );

    let mut cancelled = ticket("c1", &["src/c.rs"], &[])?;
    cancelled.state = TicketState::Cancelled;
    let orphan = ticket("c2", &["src/d.rs"], &["c1"])?;
    assert!(matches!(
        TicketDag::new(vec![cancelled.clone(), orphan.clone()]),
        Err(CoreError::InvalidConfig(_))
    ));
    let mut cancelled_orphan = orphan;
    cancelled_orphan.state = TicketState::Cancelled;
    TicketDag::new(vec![cancelled, cancelled_orphan])?;
    Ok(())
}

#[test]
fn ticket_dag_caps_total_tickets_including_finished_ones() -> R {
    let merged = |n: usize| {
        (0..n)
            .map(|i| {
                let mut t = ticket(&format!("m{i}"), &[&format!("src/m{i}.rs")], &[])?;
                t.state = TicketState::Merged;
                Ok(t)
            })
            .collect::<Result<Vec<_>, CoreError>>()
    };
    let mut at_cap = merged(MAX_TOTAL_TICKETS - 1)?;
    at_cap.push(ticket("fix", &["src/fix.rs"], &[])?);
    TicketDag::new(at_cap.clone())?;
    at_cap.push(ticket("fix-2", &["src/fix2.rs"], &[])?);
    assert!(matches!(
        TicketDag::new(at_cap),
        Err(CoreError::InvalidConfig(_))
    ));
    Ok(())
}

fn gate_proof(
    ticket_id: Option<&str>,
    kind: ProofKind,
    seed: char,
    tree_seed: char,
    passed: bool,
) -> R<ProofRecord> {
    Ok(ProofRecord {
        ticket_id: ticket_id.map(tid).transpose()?,
        kind,
        commit_sha: sha(seed)?,
        code_tree_oid: tree(tree_seed)?,
        actor: member("diff-rev-1")?,
        passed,
        status: if passed {
            CheckStatus::Passed
        } else {
            CheckStatus::Failed
        },
        summary: "proof".to_owned(),
        output: None,
        duration_ms: 0,
        env_keys: Vec::new(),
        inherited_from_baseline: false,
        created_at_utc: TS.to_owned(),
    })
}

fn passed_council(head_seed: char, tree_seed: char) -> R<CouncilRound> {
    let judges = vec![
        (member("judge-1-1")?, ModelFamily::Claude),
        (member("judge-1-2")?, ModelFamily::Gemini),
    ];
    let mut round = CouncilRound::new(
        "council-1".to_owned(),
        sha(head_seed)?,
        tree(tree_seed)?,
        0,
        1,
        judges.clone(),
        false,
    )?;
    for (name, family) in &judges {
        round.record_judge_submission(name, family, vec![], Some(ReviewCoverage::default()))?;
    }
    Ok(round)
}

fn two_ticket_run(
    rigour: Rigour,
    families: &[ModelFamily],
) -> R<swarm_core::scheduler::RunSnapshot> {
    let mut snap = snapshot(rigour, families, &[])?;
    let deps = vec![
        ticket("t1", &["src/core.rs"], &[])?,
        ticket("t2", &["src/ext.rs"], &["t1"])?,
    ];
    launch(&mut snap, deps)?;
    Ok(snap)
}

#[test]
fn standard_non_leaf_requires_diff_review_while_cancelled_dependents_and_tweak_skip() -> R {
    let merge_at = |id: &str, seed: char| -> R<SchedulerAction> {
        Ok(SchedulerAction::EnqueueMerge {
            ticket_id: tid(id)?,
            commit_sha: sha(seed)?,
        })
    };
    // 1. Standard foundation ticket requires DiffReview; reject bounces; approve enqueues merge.
    let mut std_snap = two_ticket_run(Rigour::Standard, &two_families())?;
    commit(&mut std_snap, "t1", '1')?;
    let dispatched = fast_check(&mut std_snap, "t1", '1', CheckStatus::Passed)?;
    let expect_rev = SchedulerAction::DispatchVerifier {
        ticket_id: tid("t1")?,
        lens: VerifierLens::DiffReview,
        commit_sha: sha('1')?,
        followup: None,
    };
    assert_eq!(std_snap.tickets[0].state, TicketState::DiffReview);
    assert_eq!(dispatched, vec![expect_rev]);
    let bounced = signoff(&mut std_snap, "t1", '1', false)?;
    assert_eq!(std_snap.tickets[0].state, TicketState::Building);
    assert_eq!(
        bounced,
        vec![SchedulerAction::DispatchBuilder {
            ticket_id: tid("t1")?
        }]
    );
    commit(&mut std_snap, "t1", '2')?;
    fast_check(&mut std_snap, "t1", '2', CheckStatus::Passed)?;
    assert_eq!(std_snap.tickets[0].state, TicketState::DiffReview);
    let queued = signoff(&mut std_snap, "t1", '2', true)?;
    assert_eq!(std_snap.tickets[0].state, TicketState::MergeQueued);
    assert_eq!(queued, vec![merge_at("t1", '2')?]);

    // 2. Standard ticket whose only dependent is Cancelled skips DiffReview.
    let mut cancelled_dep = two_ticket_run(Rigour::Standard, &two_families())?;
    let cancel_t2 = SchedulerEvent::TicketCancelled {
        ticket_id: tid("t2")?,
        actor: Actor::Owner,
    };
    adv(&mut cancelled_dep, cancel_t2)?;
    assert_eq!(cancelled_dep.tickets[1].state, TicketState::Cancelled);
    commit(&mut cancelled_dep, "t1", '3')?;
    let skipped = fast_check(&mut cancelled_dep, "t1", '3', CheckStatus::Passed)?;
    assert_eq!(cancelled_dep.tickets[0].state, TicketState::MergeQueued);
    assert_eq!(skipped, vec![merge_at("t1", '3')?]);

    // 3. Tweak non-leaf ticket with active dependent skips DiffReview directly to MergeQueued.
    let mut tweak_snap = two_ticket_run(Rigour::Tweak, &[ModelFamily::Claude])?;
    commit(&mut tweak_snap, "t1", '4')?;
    let tweak_queued = fast_check(&mut tweak_snap, "t1", '4', CheckStatus::Passed)?;
    assert_eq!(tweak_snap.tickets[0].state, TicketState::MergeQueued);
    assert_eq!(tweak_queued, vec![merge_at("t1", '4')?]);
    Ok(())
}

#[test]
fn completion_gate_enforces_diff_signoff_only_for_standard_non_leaf_tickets() -> R {
    let (run_id, head, code_tree) = (RunId::parse("run-1")?, sha('b')?, tree('1')?);
    let (empty_hashes, council) = (BTreeMap::new(), passed_council('b', '1')?);
    let full = gate_proof(None, ProofKind::FullCheck, 'b', '1', true)?;
    let full_only = std::slice::from_ref(&full);
    let mut t1 = ticket("t1", &["src/core.rs"], &[])?;
    t1.state = TicketState::Merged;
    t1.head_sha = Some(sha('a')?);
    t1.merged_sha = Some(head.clone());
    let mut t2 = ticket("t2", &["src/ext.rs"], &["t1"])?;
    t2.state = TicketState::Merged;
    t2.head_sha = Some(sha('c')?);
    t2.merged_sha = Some(head.clone());
    let eval = |rigour, tickets: &[swarm_core::ticket::Ticket], proofs: &[ProofRecord]| {
        evaluate_completion_gate(&GateInput {
            run_id: &run_id,
            rigour,
            tickets,
            specs: &[],
            proofs,
            council: (rigour == Rigour::Standard).then_some(&council),
            decisions: &[],
            required_project_checks: &[],
            current_head_sha: Some(&head),
            current_code_tree_oid: Some(&code_tree),
            current_spec_file_hashes: &empty_hashes,
            spec_exceptions: &[],
            unreviewed_commits: 0,
            changed_file_count: 1,
            cli_override_reason: None,
        })
    };
    let dag = [t1.clone(), t2.clone()];

    // Missing DiffSignoff on foundation ticket blocks Standard.
    let no_signoff = eval(Rigour::Standard, &dag, full_only);
    assert!(!no_signoff.passed);
    assert!(
        no_signoff
            .blockers
            .iter()
            .any(|b| b.code == "independent_ticket_signoff" && b.detail.contains("t1"))
    );

    // Stale SHA and superseded failing rerun both block Standard.
    let stale = [
        full.clone(),
        gate_proof(Some("t1"), ProofKind::DiffSignoff, 'd', '1', true)?,
    ];
    let superseded = [
        full.clone(),
        gate_proof(Some("t1"), ProofKind::DiffSignoff, 'a', '1', true)?,
        gate_proof(Some("t1"), ProofKind::DiffSignoff, 'a', '1', false)?,
    ];
    assert!(!eval(Rigour::Standard, &dag, &stale).passed);
    assert!(!eval(Rigour::Standard, &dag, &superseded).passed);

    // Passing DiffSignoff on t1.head_sha passes even with no signoff on leaf t2;
    // missing t1.head_sha still blocks Standard.
    let valid = [
        full.clone(),
        gate_proof(Some("t1"), ProofKind::DiffSignoff, 'a', '1', true)?,
    ];
    let mut headless = t1.clone();
    headless.head_sha = None;
    assert!(!eval(Rigour::Standard, &[headless, t2.clone()], &valid).passed);
    assert!(eval(Rigour::Standard, &dag, &valid).passed);

    // All dependents Cancelled (or Rigour::Tweak) pass without DiffSignoff.
    let mut t2_cancelled = t2;
    t2_cancelled.state = TicketState::Cancelled;
    assert!(eval(Rigour::Standard, &[t1, t2_cancelled], full_only).passed);
    assert!(eval(Rigour::Tweak, &dag, full_only).passed);
    Ok(())
}
