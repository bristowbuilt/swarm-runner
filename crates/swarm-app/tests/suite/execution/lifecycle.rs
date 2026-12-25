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
            ("b", "a", true),
            ("dispatcher", "", true),
        ] {
            Box::pin(exercise_decision(sender, recipient, approved, http)).await?;
        }
    }
    Ok(())
}

async fn exercise_decision(sender: &str, recipient: &str, approved: bool, http: bool) -> Res<()> {
    let Fixture {
        h,
        service,
        driver,
        target,
        server,
        mut args,
        mut settings,
        binding,
        view,
    } = paused_run(http, sender == "dispatcher").await?;
    let engine = service.engine();
    let id = binding.run_id.clone();
    let snapshot_args = args.clone();
    let pending = view.decisions.first().ok_or("pending action")?;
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
    if sender == "dispatcher" {
        reject_drift(&h, &target, &args, &settings).await?;
    }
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
    assert_eq!(stream(&target, name, args.clone(), &token).await?, result);
    if approved {
        wait_snapshot(&service, &id, |s| {
            s.state == RunState::Paused
                && s.pending_card()
                    .is_some_and(|c| c.id != pending.decision_id)
        })
        .await?;
    }
    assert_eq!(driver.requests().len(), count + usize::from(approved));
    super::check_events(&target, snapshot_args, approved).await?;
    let ledger = engine
        .hub()
        .execution_read(move |r| r.checked(&binding))
        .await?;
    assert_eq!(
        ledger.retries.get("requested").copied().unwrap_or_default(),
        u32::from(approved)
    );
    reject_conflict(&h, &target, name, &args, &token, &settings).await?;
    let lease = engine
        .hub()
        .scoped_owner(id.clone())
        .await?
        .ok_or("lease")?;
    server.abort();
    service.shutdown().await;
    let restarted = reopen(&h, Arc::clone(&driver)).await?;
    let local = HubMcpTarget::Local(Arc::clone(&restarted));
    assert_eq!(stream(&local, name, args, &token).await?, result);
    assert_eq!(driver.requests().len(), count + usize::from(approved));
    wait_for_rotation(&restarted, &lease).await?;
    assert_eq!(driver.requests().len(), count + usize::from(approved));
    restarted.shutdown().await;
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

struct Fixture {
    h: Hub,
    service: Arc<AppService>,
    driver: Arc<MockDriverExecutor>,
    target: HubMcpTarget,
    server: tokio::task::AbortHandle,
    args: Value,
    settings: Value,
    binding: Binding,
    view: ExecutionSnapshotReply,
}

async fn paused_run(http: bool, with_proof: bool) -> Res<Fixture> {
    let h = Hub::new().await?;
    h.shutdown().await;
    let driver = Arc::new(MockDriverExecutor::with_handler(|_| {
        let mut answer = MockDriverExecutor::quota_exhausted();
        answer.usage.cost_usd = Some(0.01);
        Ok(answer)
    }));
    let service = reopen(&h, Arc::clone(&driver)).await?;
    let engine = service.engine();
    let repo = engine.register_repo(&h.repo, None).await?.id;
    super::inventory(&h, repo.as_str())?;
    if with_proof {
        install_proof(&h, &service, repo.as_str()).await?;
    }
    let settings = config(repo.as_str());
    let mut args = context(&h, repo.as_str())?;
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
    let mut admit = args.clone();
    admit["title"] = json!("Synthetic");
    admit["goal"] = json!("Recovery");
    let reply = rpc(&target, "admit_run_v1", admit).await?;
    let id = swarm_core::ids::RunId::parse(reply["run_id"].as_str().ok_or("admission")?)?;
    let snap = wait_snapshot(&service, &id, |s| s.state == RunState::Paused)
        .await?
        .snapshot;
    let run = id.clone();
    let binding = engine
        .hub()
        .execution_read(move |r| r.by_run(&run))
        .await?
        .ok_or("binding")?
        .binding;
    assert_ne!(driver.requests().len(), 0);
    args["run_id"] = json!(id);
    let view: ExecutionSnapshotReply =
        serde_json::from_value(rpc(&target, "execution_snapshot_v1", args.clone()).await?)?;
    assert_eq!(
        view.decisions.first().ok_or("pending action")?.decision_id,
        snap.pending_card().ok_or("no card")?.id
    );
    Ok(Fixture {
        h,
        service,
        driver,
        target,
        server: server.abort_handle(),
        args,
        settings,
        binding,
        view,
    })
}

async fn reject_conflict(
    h: &Hub,
    target: &HubMcpTarget,
    name: &str,
    args: &Value,
    token: &str,
    settings: &Value,
) -> Res<()> {
    let mut conflict = args.clone();
    conflict["request_id"] = json!("12345678-1234-4321-8123-123456789abd");
    if name == "relay_decision_v1" {
        conflict["approved"] = json!(args["approved"] == false);
        let mut changed = settings.clone();
        changed["proofs"][0]["request"] = conflict.clone();
        save(h, &changed)?;
    }
    assert!(stream(target, name, conflict, token).await?.is_null());
    save(h, settings)?;
    Ok(())
}

async fn install_proof(h: &Hub, service: &AppService, repo: &str) -> Res<()> {
    let producer = h.home.join("producer");
    crate::common::init_git_repo(&producer, None)?;
    std::fs::write(producer.join("contract"), "v1")?;
    std::fs::write(producer.join("fixture"), "fixture")?;
    git(&producer, &["add", "contract", "fixture"])?;
    git(&producer, &["commit", "-qm", "land"])?;
    let id = service.engine().register_repo(&producer, None).await?.id;
    let proof = json!({"producer":id,"sha":git(&producer,&["rev-parse","HEAD"])?,"contract":"contract","version":"v1",
        "fixtures":{"fixture":git(&producer,&["rev-parse","HEAD:fixture"])?},"pin":"pin"});
    std::fs::write(h.repo.join("pin"), proof.to_string())?;
    git(&h.repo, &["add", "pin"])?;
    git(&h.repo, &["commit", "-qm", "pin"])?;
    let path = h.home.join("resources.json");
    let mut cfg: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    cfg["repos"][repo]["prerequisites"] = json!([proof]);
    std::fs::write(path, cfg.to_string())?;
    Ok(())
}

async fn reject_drift(h: &Hub, target: &HubMcpTarget, args: &Value, settings: &Value) -> Res<()> {
    for path in [
        h.home.join("producer/fixture"),
        h.home.join("producer/contract"),
        h.repo.join("pin"),
    ] {
        let original = std::fs::read(&path)?;
        std::fs::write(&path, "changed")?;
        assert!(rpc(target, "recover_run_v1", args.clone()).await?.is_null());
        std::fs::write(path, original)?;
    }
    let mut changed = settings.clone();
    changed["policy"]["max_retries"] = json!(2);
    save(h, &changed)?;
    assert!(rpc(target, "recover_run_v1", args.clone()).await?.is_null());
    save(h, settings)
}

async fn wait_for_rotation(
    restarted: &AppService,
    lease: &swarm_store::execution::Reservation,
) -> Res<()> {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let next = restarted
                .engine()
                .hub()
                .scoped_owner(lease.run_id.clone())
                .await?
                .ok_or("reconnected")?;
            if next.fence > lease.fence {
                return Res::Ok(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resource_denial_preserves_fresh_recovery_until_capacity_returns() -> Res<()> {
    let f = Box::pin(paused_run(true, true)).await?;
    let engine = f.service.engine();
    let id = &f.binding.run_id;
    let count = f.driver.requests().len();
    let pending = f.view.decisions.first().ok_or("missing decision")?;
    let mut args = f.args.clone();
    args["request_id"] = json!("12345678-1234-4321-8123-123456789abc");
    args["decision_id"] = json!(pending.decision_id);
    args["revision"] = json!(pending.revision);
    args["action"] = json!(pending.action);
    let path = f.h.home.join("resources.json");
    let original = std::fs::read(&path)?;
    let mut config: Value = serde_json::from_slice(&original)?;
    config["capacity"]["provider"] = json!(0);
    std::fs::write(&path, config.to_string())?;
    let blocked = rpc(&f.target, "execution_snapshot_v1", f.args.clone()).await?;
    assert_eq!(blocked["state"], "paused");
    assert_eq!(blocked["decisions"], json!([]));
    assert_eq!(blocked["leases"], json!(f.view.leases));
    assert!(
        rpc(&f.target, "recover_run_v1", args.clone())
            .await?
            .is_null()
    );
    let binding = f.binding.clone();
    let state = engine
        .hub()
        .execution_read(move |r| r.checked(&binding))
        .await?;
    assert!(state.pending.contains_key(pending.decision_id.as_str()));
    assert!(!state.retries.contains_key("requested"));
    assert_eq!(engine.snapshot(id).await?.state, RunState::Paused);
    assert_eq!(f.driver.requests().len(), count);
    std::fs::write(path, original)?;
    let reply = rpc(&f.target, "recover_run_v1", args.clone()).await?;
    assert_eq!(reply["run_id"], json!(id));
    wait_snapshot(&f.service, id, |s| {
        s.state == RunState::Paused
            && s.pending_card()
                .is_some_and(|c| c.id != pending.decision_id)
    })
    .await?;
    assert_eq!(rpc(&f.target, "recover_run_v1", args).await?, reply);
    assert_eq!(f.driver.requests().len(), count + 1);
    f.server.abort();
    f.service.shutdown().await;
    Ok(())
}

mod interruption;
