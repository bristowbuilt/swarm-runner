use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn same_request_finishes_unsubmitted_claim_once() -> Res<()> {
    let f = Box::pin(paused_run(false, false)).await?;
    let b = f.binding.clone();
    let p = f.view.decisions.first().ok_or("missing decision")?;
    let mut args = f.args.clone();
    let request = "12345678-1234-4321-8123-123456789abc";
    args["request_id"] = json!(request);
    args["decision_id"] = json!(p.decision_id);
    args["revision"] = json!(p.revision);
    args["action"] = json!(p.action);
    let key = p.decision_id.to_string();
    let identity = json!({"request":args,"relay":null,"principal":"dispatcher"});
    let hub = f.service.engine().hub();
    // Recreate the durable boundary after reservation but before scheduler submission.
    hub.execution_write(move |w| {
        w.reserve(&b, &format!("execution-request:{request}"), 0, i64::MAX)?;
        w.update(&b, |state| {
            let guard = state.pending.remove(&key).ok_or_else(|| {
                swarm_store::StoreError::ConstraintViolation("missing guard".into())
            })?;
            state
                .outcomes
                .insert(format!("decision:{key}"), json!(request));
            state
                .outcomes
                .insert(request.into(), json!({"identity":identity,"guard":guard}));
            state.retries.insert("requested".into(), 1);
            Ok(())
        })
    })
    .await?;
    let count = f.driver.requests().len();
    let reply = rpc(&f.target, "recover_run_v1", args.clone()).await?;
    assert_eq!(reply["run_id"], json!(f.binding.run_id));
    wait_snapshot(&f.service, &f.binding.run_id, |s| {
        s.pending_card()
            .is_some_and(|card| card.id != p.decision_id)
    })
    .await?;
    assert_eq!(rpc(&f.target, "recover_run_v1", args).await?, reply);
    assert_eq!(f.driver.requests().len(), count + 1);
    f.server.abort();
    f.service.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropped_admission_response_still_installs_runtime() -> Res<()> {
    let h = Hub::new().await?;
    let engine = h.service.engine();
    let repo = engine.register_repo(&h.repo, None).await?.id;
    super::super::inventory(&h, repo.as_str())?;
    save(&h, &config(repo.as_str()))?;
    let target = HubMcpTarget::Local(Arc::clone(&h.service));
    let mut args = context(&h, repo.as_str())?;
    args["title"] = json!("Synthetic");
    args["goal"] = json!("interrupted");
    let req: swarm_engine::execution::AdmitRunRequest = serde_json::from_value(args.clone())?;
    let key = req.claim_key()?;
    let id = {
        let mut call = Box::pin(rpc(&target, "admit_run_v1", args.clone()));
        loop {
            let lookup = key.clone();
            tokio::select! {
                result=&mut call=>return Err(format!("unexpected completion {result:?}").into()),
                record=engine.hub().execution_read(move |r|r.by_key(&lookup))=>{
                    if let Some(record)=record? {break record.binding.run_id;}
                }
            }
        }
    };
    let reply = rpc(&target, "admit_run_v1", args).await?;
    assert_eq!(reply["run_id"], json!(id));
    assert_ne!(reply["state"], "held");
    assert_eq!(engine.snapshot(&id).await?.run_id, id);
    assert_eq!(engine.hub().list_runs(None).await?.len(), 1);
    h.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn missing_inventory_at_restart_recovers_without_another_restart() -> Res<()> {
    let f = Box::pin(paused_run(false, false)).await?;
    let id = &f.binding.run_id;
    let lease = f
        .service
        .engine()
        .hub()
        .scoped_owner(id.clone())
        .await?
        .ok_or("lease")?;
    f.server.abort();
    f.service.shutdown().await;
    let path = f.h.home.join("resources.json");
    let original = std::fs::read(&path)?;
    std::fs::remove_file(&path)?;
    let service = reopen(&f.h, Arc::clone(&f.driver)).await?;
    let target = HubMcpTarget::Local(Arc::clone(&service));
    let blocked = rpc(&target, "execution_snapshot_v1", f.args.clone()).await?;
    assert_eq!(blocked["state"], "paused");
    assert_eq!(blocked["decisions"], json!([]));
    std::fs::write(&path, original)?;
    let restored = rpc(&target, "execution_snapshot_v1", f.args.clone()).await?;
    assert_eq!(restored["decisions"], json!(f.view.decisions));
    wait_for_rotation(&service, &lease).await?;
    let repeat = rpc(&target, "execution_snapshot_v1", f.args).await?;
    assert_eq!(repeat["cursor"], restored["cursor"]);
    service.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn owner_resolution_replaces_issued_guard_on_next_pause() -> Res<()> {
    let f = Box::pin(paused_run(false, false)).await?;
    let engine = f.service.engine();
    let id = &f.binding.run_id;
    let first = &f.view.decisions.first().ok_or("first")?.decision_id;
    engine
        .resolve_decision(
            id,
            first,
            swarm_engine::DecisionResolution {
                approved: true,
                choice: Some("rerun".into()),
                ..swarm_engine::DecisionResolution::default()
            },
            swarm_core::controls::Actor::Owner,
        )
        .await?;
    let next = wait_snapshot(&f.service, id, |s| {
        s.pending_card().is_some_and(|c| c.id != *first)
    })
    .await?;
    let second = &next.snapshot.pending_card().ok_or("second")?.id;
    let view = rpc(&f.target, "execution_snapshot_v1", f.args).await?;
    assert_eq!(view["decisions"][0]["decision_id"], json!(second));
    let binding = f.binding;
    let state = engine
        .hub()
        .execution_read(move |r| r.checked(&binding))
        .await?;
    assert_eq!(state.pending.len(), 1);
    assert!(state.pending.contains_key(second.as_str()));
    f.server.abort();
    f.service.shutdown().await;
    Ok(())
}
