//! Budget pause: a `DecisionCard`, the parked turn's session kept; raising the cap resumes the
//! same member warm.

use swarm_core::gates::{DecisionKind, DecisionStatus};
use swarm_core::ids::MemberName;
use swarm_core::scheduler::{PauseReason, RunState};
use swarm_core::ticket::TicketState;
use swarm_core::types::{Rigour, RoleId};
use swarm_engine::DecisionResolution;
use swarm_store::RunStore;

use crate::common::{Harness, Res, Script, WAIT};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn budget_pause_keeps_session_and_resumes_warm() -> Res<()> {
    let script = Script {
        cost_per_turn: 1.0,
        ..Script::default()
    };
    let h = Harness::new(true, script).await?;
    let run = h
        .engine
        .launch_run(
            &h.repo_entry.id,
            "budget",
            "tickets: a1",
            Rigour::Fast,
            Some(1.5),
            None,
        )
        .await?;
    // Kickoff spends 1.0, the builder's turn reaches 2.0 >= 1.5: paused mid-ticket.
    assert_eq!(h.engine.wait_for_run(&run, WAIT).await?, RunState::Paused);
    let snap = h.engine.snapshot(&run).await?;
    assert_eq!(snap.pause_reason, Some(PauseReason::BudgetExceeded));
    let ticket = &snap.tickets[0];
    assert_eq!(ticket.state, TicketState::Building);
    assert!(
        ticket.head_sha.is_none(),
        "the parked turn's output was not acted on"
    );
    let card = snap.decisions.last().ok_or("no decision card")?;
    assert_eq!(card.kind, DecisionKind::BudgetPause);
    assert_eq!(card.status, DecisionStatus::Pending);
    let hub_cards = h.engine.list_decisions(Some(&run)).await?;
    assert_eq!(hub_cards.len(), 1);
    assert_eq!(hub_cards[0].card.status, DecisionStatus::Pending);
    assert_eq!(h.engine.get_run(&run).await?.state, RunState::Paused);

    let store = RunStore::open(h.home.join("runs").join(run.as_str()).join("run.db")).await?;
    let builder = MemberName::parse("build-a1")?;
    let row = store
        .get_member(&builder)
        .await?
        .ok_or("builder not persisted")?;
    assert_eq!(row.record.session_id.as_deref(), Some("sess-build-a1"));

    // An owner resume cannot bypass the budget card.
    assert!(h.engine.resume_run(&run).await.is_err());
    let raise = DecisionResolution {
        approved: true,
        choice: Some("Raise cap".to_owned()),
        new_max_cost_usd: Some(100.0),
        ..DecisionResolution::default()
    };
    h.engine.resolve_decision(&run, &card.id, raise).await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );

    let turns: Vec<_> = h
        .requests_of(RoleId::Builder)
        .into_iter()
        .filter(|r| r.member == builder)
        .collect();
    assert_eq!(turns.len(), 2, "the parked turn, then the resumed one");
    assert_eq!(turns[0].session_id, None);
    assert_eq!(turns[1].session_id.as_deref(), Some("sess-build-a1"));
    let entry = h.engine.get_run(&run).await?;
    assert_eq!(entry.max_cost_usd, Some(100.0));
    let resolved = h.engine.list_decisions(Some(&run)).await?;
    assert_eq!(resolved[0].card.status, DecisionStatus::Approved);
    h.engine.shutdown().await;
    Ok(())
}
