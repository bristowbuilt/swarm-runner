use swarm_core::controls::Actor;
use swarm_core::error::CoreError;
use swarm_core::ports::CheckStatus;
use swarm_core::scheduler::{CoordinatorException, RunState, SchedulerAction, SchedulerEvent};
use swarm_core::spec::SpecState;
use swarm_core::ticket::{MAX_BATCH_TICKETS, MAX_TOTAL_TICKETS, TicketDag, TicketState};
use swarm_core::types::{ModelFamily, Rigour};

use crate::support::{
    R, adv, commit, fast_check, finish_ticket, launch, lock_spec, signoff, snapshot, ticket, tid,
    two_families,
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
