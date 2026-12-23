use super::{Arc, Hub, HubMcpTarget, Res, Value, config, git, json, rpc, save, stream};
use crate::common::{base_engine_opts, register_and_launch, wait_snapshot};
use swarm_app::AppService;
use swarm_checks::ProjectCheckRegistry;
use swarm_core::{ports::DriverKind, scheduler::RunState, types::Rigour};
use swarm_drivers::MockDriverExecutor;
use swarm_engine::execution::ExecutionSnapshotReply;
use swarm_store::execution::Binding;

async fn reopen(h: &Hub, driver: Arc<MockDriverExecutor>) -> Res<Arc<AppService>> {
    let opts = base_engine_opts(&h.home, vec![DriverKind::ClaudeCli]);
    Ok(Arc::new(
        AppService::open(
            opts,
            driver,
            ProjectCheckRegistry::new(),
            Arc::clone(&h.github) as Arc<dyn swarm_github::GithubClient>,
        )
        .await?,
    ))
}

fn context(h: &Hub, repo: &str) -> Res<Value> {
    Ok(
        json!({"workspace_id":"ws","repo_id":repo,"policy_version":"v1","attempt":1,"issue_uuid":"71a29442-b59a-4508-99cf-0865702f6301","brief_revision":"rev","base_sha":git(&h.repo,&["rev-parse","HEAD"])?,"correlation_id":"c"}),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restart_page_gap_and_receipt() -> Res<()> {
    let mut h = Hub::new().await?;
    let id = register_and_launch(
        &h.service,
        &h.repo,
        false,
        "private-goal-123",
        Rigour::Tweak,
        None,
    )
    .await?
    .run_id;
    let state = h.wait_state(id.as_str(), RunState::is_terminal).await?;
    assert_eq!(state, RunState::Completed);
    let snap = h.service.engine().snapshot(&id).await?;
    let repo = snap.repo_id.to_string();
    let mut args = context(&h, &repo)?;
    let binding = Binding {
        claim_key: "evidence".into(),
        identity: args.clone(),
        run_id: id.clone(),
        policy: config(&repo)["policy"].clone(),
    };
    let original = Arc::clone(&h.service);
    let restored = restore(
        &mut h,
        &original,
        &binding,
        Arc::new(MockDriverExecutor::default()),
    )
    .await?;
    save(&h, &config(&repo))?;
    let target = HubMcpTarget::Local(Arc::clone(&restored));
    args["run_id"] = json!(id);
    let head = snap.run_root_head.ok_or("missing result")?;
    let base = restored.engine().get_run(&id).await?.base_sha;
    let mut page = args.clone();
    page["limit"] = json!(1);
    page["after_cursor"] = json!(0);
    let first = rpc(&target, "execution_events_v1", page.clone()).await?;
    assert_eq!(first["events"][0]["run_id"], json!(id));
    restored.shutdown().await;
    let service = reopen(&h, Arc::new(MockDriverExecutor::default())).await?;
    let target = HubMcpTarget::Local(Arc::clone(&service));
    assert_eq!(
        first,
        rpc(&target, "execution_events_v1", page.clone()).await?
    );
    page["after_cursor"] = first["next_cursor"].clone();
    let second = rpc(&target, "execution_events_v1", page.clone()).await?;
    assert_eq!(second["events"][0]["cursor"], 2);
    assert_ne!(
        first["events"][0]["event_id"],
        second["events"][0]["event_id"]
    );
    page["after_cursor"] = json!(i64::MAX);
    let gap = rpc(&target, "execution_events_v1", page.clone()).await?;
    assert_eq!(gap["gap"], true);
    assert_eq!(gap["events"], json!([]));
    let view = rpc(&target, "execution_snapshot_v1", args).await?;
    let snapshot: ExecutionSnapshotReply = serde_json::from_value(view.clone())?;
    let receipt = snapshot.receipt.as_ref().ok_or("no receipt")?;
    assert_eq!(receipt.base_sha, base);
    assert_eq!(receipt.result_sha, head);
    assert!(!receipt.landed);
    assert!(!snapshot.verified_delivery(&base, &head));
    let mut no_approval = snapshot.clone();
    let edited = no_approval.receipt.as_mut().ok_or("missing proof")?;
    edited.landed = true;
    edited.approved = false;
    assert!(!no_approval.verified_delivery(&base, &head));
    page["after_cursor"] = view["cursor"].clone();
    let resumed = rpc(&target, "execution_events_v1", page).await?;
    assert_eq!(resumed["gap"], false);
    assert_eq!(resumed["next_cursor"], view["cursor"]);
    for value in [first, second, view, resumed] {
        assert!(!value.to_string().contains("private-goal-123"));
    }
    service.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bounded_private_decision_replay() -> Res<()> {
    for http in [false, true] {
        for (sender, recipient, approved) in [
            ("a", "b", true),
            ("b", "a", false),
            ("dispatcher", "", true),
        ] {
            exercise_decision(sender, recipient, approved, http).await?;
        }
    }
    Ok(())
}

async fn exercise_decision(sender: &str, recipient: &str, approved: bool, http: bool) -> Res<()> {
    let (h, service, driver, binding) = paused_run().await?;
    let id = binding.run_id.clone();
    let snap = service.engine().snapshot(&id).await?;
    let mut args = binding.identity.clone();
    let mut settings = config(snap.repo_id.as_str());
    let engine = service.engine();
    let listener = swarm_app::bind_loopback(0).await?;
    let url = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(swarm_app::serve_loopback(Arc::clone(&service), listener));
    let target = if http {
        HubMcpTarget::Http(
            swarm_app::HubHttpClient::connect_scoped(&url, &h.home)
                .await?
                .ok_or("Hub unavailable")?,
        )
    } else {
        HubMcpTarget::Local(Arc::clone(&service))
    };
    save(&h, &settings)?;
    args["run_id"] = json!(id);
    let view: ExecutionSnapshotReply =
        serde_json::from_value(rpc(&target, "execution_snapshot_v1", args.clone()).await?)?;
    let pending = view.decisions.first().ok_or("pending action")?;
    assert_eq!(
        pending.decision_id,
        snap.pending_card().ok_or("no card")?.id
    );
    args["request_id"] = json!("12345678-1234-4321-8123-123456789abc");
    args["decision_id"] = json!(pending.decision_id);
    args["revision"] = json!(pending.revision);
    args["action"] = json!(pending.action);
    let (name, token) = if sender == "dispatcher" {
        (
            "recover_run_v1",
            format!("SwarmDispatcher {}", super::TOKEN),
        )
    } else {
        args["approved"] = json!(approved);
        args["decision_ref"] = json!("proof");
        settings["proofs"] =
            json!([{"channel":"private","sender":sender,"recipient":recipient,"request":args}]);
        (
            "relay_decision_v1",
            format!("SwarmPrivate {}", sender.repeat(40)),
        )
    };
    if sender != "dispatcher" {
        for channel in ["group", "ordinary"] {
            let mut invalid = settings.clone();
            invalid["proofs"][0]["channel"] = json!(channel);
            save(&h, &invalid)?;
            assert!(stream(&target, name, args.clone(), &token).await?.is_null());
        }
    }
    save(&h, &settings)?;
    let count = driver.requests().len();
    let mut stale = args.clone();
    stale["revision"] = json!("f".repeat(40));
    assert!(stream(&target, name, stale, &token).await?.is_null());
    assert_eq!(driver.requests().len(), count);
    assert_eq!(
        engine
            .snapshot(&id)
            .await?
            .pending_card()
            .ok_or("resolved early")?
            .id,
        pending.decision_id
    );
    let result = stream(&target, name, args.clone(), &token).await?;
    assert_eq!(result["run_id"], json!(id));
    assert_eq!(stream(&target, name, args, &token).await?, result);
    if approved {
        wait_snapshot(&service, &id, |s| {
            s.state == RunState::Paused
                && s.pending_card()
                    .is_some_and(|c| c.id != pending.decision_id)
        })
        .await?;
    }
    assert_eq!(driver.requests().len(), count + usize::from(approved));
    let ledger = engine
        .hub()
        .execution_read(move |r| r.checked(&binding))
        .await?;
    assert_eq!(
        ledger.retries.get("requested").copied().unwrap_or_default(),
        u32::from(approved)
    );
    server.abort();
    service.shutdown().await;
    Ok(())
}

// Rebuild a disposable Hub index from a synthetic worker's durable snapshot.
// A binding must precede its run row, and the original Hub must be stopped.
async fn restore(
    h: &mut Hub,
    source: &AppService,
    binding: &Binding,
    driver: Arc<MockDriverExecutor>,
) -> Res<Arc<AppService>> {
    let e = source.engine();
    let entry = e.get_run(&binding.run_id).await?;
    let repo = e.hub().get_repo(&entry.repo_id).await?.ok_or("repo")?;
    let snapshot = e.snapshot(&binding.run_id).await?;
    let root = e.options().workspace_root.clone();
    source.shutdown().await;
    let home = h.home.join("restored");
    let dir = home.join("runs").join(entry.id.as_str());
    std::fs::create_dir_all(&dir)?;
    std::fs::copy(
        h.home.join("owner-config.toml"),
        home.join("owner-config.toml"),
    )?;
    h.home = home;
    let hub = swarm_store::HubStore::open(h.home.join("hub.db")).await?;
    hub.register_repo(&repo).await?;
    hub.claim_admission(binding.clone()).await?;
    hub.create_run(&entry).await?;
    let store = swarm_store::RunStore::open(dir.join("run.db")).await?;
    store.save_snapshot(&snapshot).await?;
    for _ in 0..2 {
        store
            .append_event(
                &swarm_core::ports::DomainEvent::StepRerunRequested {
                    run_id: entry.id.clone(),
                    step_id: "private-goal-123".into(),
                    actor: "private-goal-123".into(),
                },
                "now",
            )
            .await?;
    }
    drop(store);
    drop(hub);
    let mut opts = base_engine_opts(&h.home, vec![DriverKind::ClaudeCli]);
    opts.workspace_root = root;
    Ok(Arc::new(
        AppService::open(
            opts,
            driver,
            ProjectCheckRegistry::new(),
            Arc::clone(&h.github) as Arc<dyn swarm_github::GithubClient>,
        )
        .await?,
    ))
}

async fn paused_run() -> Res<(Hub, Arc<AppService>, Arc<MockDriverExecutor>, Binding)> {
    let mut h = Hub::new().await?;
    h.shutdown().await;
    let driver = Arc::new(MockDriverExecutor::with_handler(|_| {
        let mut answer = MockDriverExecutor::quota_exhausted();
        answer.usage.cost_usd = Some(0.01);
        Ok(answer)
    }));
    let service = reopen(&h, Arc::clone(&driver)).await?;
    let id = register_and_launch(
        &service,
        &h.repo,
        false,
        "Recovery",
        Rigour::Standard,
        Some(10.0),
    )
    .await?
    .run_id;
    let snap = wait_snapshot(&service, &id, |s| s.state == RunState::Paused)
        .await?
        .snapshot;
    let repo = snap.repo_id.as_str();
    let args = context(&h, repo)?;
    let settings = config(repo);
    // Exercise the engine's recovery-format claim on a real paused scheduler.
    let mut policy = settings["policy"].clone();
    policy["recovery"] = json!({"models":["anthropic/claude-sonnet"],"owned_paths":["src/**"],"max_cost_usd":10,
 "direct_principal":"dispatcher","private_inbound":"a","private_outbound":"b"});
    let binding = Binding {
        claim_key: "fixture".into(),
        run_id: id.clone(),
        identity: args.clone(),
        policy,
    };
    let service = restore(&mut h, &service, &binding, Arc::clone(&driver)).await?;
    Ok((h, service, driver, binding))
}
