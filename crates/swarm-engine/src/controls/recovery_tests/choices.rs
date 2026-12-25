use super::*;
use crate::manager_read::progress::pending;

#[tokio::test]
async fn current_card_offers_alternatives_but_consumes_once() -> Res {
    let dir = tempfile::tempdir()?;
    let hub = HubStore::open(dir.path().join("hub.db")).await?;
    let (mut b, mut request, mut snap) = fixture(Action::Retry)?;
    b.policy["actions"] = json!(["repair", "reassign", "retry"]);
    claim(&hub, &b).await?;
    let id = b.run_id.clone();
    let record = hub
        .execution_read(move |r| r.by_run(&id))
        .await?
        .ok_or("claim")?;
    let choices = pending(&snap, &record);
    assert_eq!(choices.len(), 3);
    for p in &choices {
        let guard = recovery::policy(&b, &request.context, p.action)?.guard(&b, &snap, p)?;
        ledger::issue(&hub, &b, p.clone(), guard).await?;
    }
    let binding = b.clone();
    let issued = hub.execution_read(move |r| r.checked(&binding)).await?;
    assert_eq!(issued.pending.len(), 3);
    request.action = Action::Repair;
    let op = Operation::new(&request, None, "service");
    let guard =
        recovery::policy(&b, &request.context, request.action)?.guard(&b, &snap, &op.pending)?;
    op.reserve(&hub, &b, &guard, true).await?;
    let work =
        WorkflowScheduler::advance(&mut snap, recovery::event(&op.pending, op.marker(), None))?;
    assert!(
        work.iter()
            .any(|a| matches!(a, SchedulerAction::DispatchBuilder { .. }))
    );
    let binding = b.clone();
    let consumed = hub.execution_read(move |r| r.checked(&binding)).await?;
    assert_eq!(consumed.pending.len(), 0);
    assert!(
        consumed
            .outcomes
            .contains_key(&format!("decision:{}", request.decision_id))
    );
    Ok(())
}

#[test]
fn council_only_offers_supported_fix_round() -> Res {
    let (binding, _, mut snap) = fixture(Action::ExtraFixRound)?;
    snap.decisions[0].options = vec!["Re-run Judges".into(), "Grant One More Fix Round".into()];
    let mut record = swarm_store::execution::ExecutionRecord {
        binding,
        state: swarm_store::execution::ExecutionState::default(),
    };
    record.binding.policy["policy"] = json!({"actions":["retry","extra_fix_round"]});
    let choices = pending(&snap, &record);
    assert_eq!(choices.len(), 1);
    assert_eq!(choices[0].action, Action::ExtraFixRound);
    record.binding.policy["policy"]["actions"] = json!(["retry"]);
    assert_eq!(pending(&snap, &record).len(), 0);
    Ok(())
}
