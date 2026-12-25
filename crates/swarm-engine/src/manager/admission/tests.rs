use super::*;
use crate::{EngineOptions, execution::Call};
use std::{
    process::Command,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::Duration,
};
use swarm_checks::ProjectCheckRegistry;
use swarm_core::{ports::DriverKind, types::UsageMetrics};
use swarm_drivers::MockDriverExecutor;
use swarm_store::HubStore;
use tokio::sync::Notify;

type ResultTest<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

struct Fixture {
    engine: EngineManager,
    driver: Arc<MockDriverExecutor>,
    request: AdmitRunRequest,
    policy: Policy,
    dir: tempfile::TempDir,
    calls: AtomicUsize,
    stop: AtomicBool,
    denied: AtomicBool,
    prepared: Notify,
    cleaned: AtomicUsize,
    competitor: Option<Binding>,
}

impl Fixture {
    async fn new() -> ResultTest<Self> {
        let dir = tempfile::tempdir()?;
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join(".swarm/jigs/sh"))?;
        std::fs::write(repo.join(".swarm.toml"), "[project]\njigs=['sh']\n")?;
        std::fs::write(repo.join(".swarm/jigs/sh/check"), "#!/bin/sh\nexit 0\n")?;
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "core.autocrlf", "false"],
            &["config", "core.eol", "lf"],
            &["add", "."],
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.org",
                "commit",
                "--no-gpg-sign",
                "-qm",
                "base",
            ],
        ] {
            let status = Command::new("git").current_dir(&repo).args(args).status()?;
            assert!(status.success());
        }
        let mut opts = EngineOptions::new(dir.path().join("hub"));
        std::fs::create_dir_all(&opts.hub_home)?;
        std::fs::write(
            opts.hub_home.join("config.toml"),
            "[sandbox]\nmode='off'\n[models.default]\ndriver='claude_cli'\nprovider='anthropic'\nmodel='claude-sonnet'\n",
        )?;
        opts.available_drivers = Some(vec![DriverKind::ClaudeCli]);
        let driver = Arc::new(MockDriverExecutor::with_handler(|_| {
            Ok(MockDriverExecutor::completed(
                "session",
                "{}",
                UsageMetrics::default(),
            ))
        }));
        let engine =
            EngineManager::open(opts, Arc::clone(&driver) as _, ProjectCheckRegistry::new())
                .await?;
        let entry = engine.register_repo(&repo, None).await?;
        let request = serde_json::from_value(json!({"workspace_id":"ws","repo_id":entry.id,
            "issue_uuid":"71a29442-b59a-4508-99cf-0865702f6301","brief_revision":"one",
            "base_sha":swarm_git::tree::rev_parse_head(&repo).await?,"attempt":1,
            "correlation_id":"corr","policy_version":"v1","title":"test","goal":"build"}))?;
        let policy = serde_json::from_value(
            json!({"policy_version":"v1","max_retries":2,"actions":[],"max_concurrent":4}),
        )?;
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt as _;
            let meta = repo.metadata()?;
            (meta.dev(), meta.ino())
        };
        #[cfg(not(unix))]
        let identity = (0, 0);
        let slots = json!({"provider":1,"xcode":0,"simulator":0});
        std::fs::write(engine.options().hub_home.join("resources.json"),json!({"capacity":slots,"repos":{entry.id.as_str():{"policy":policy,"paths":["."],"slots":slots,"max_cost_usd":10,"mount":repo,"mount_identity":identity,"large_build":false,"prerequisites":[]}}}).to_string())?;
        Ok(Self {
            engine,
            driver,
            request,
            policy,
            dir,
            calls: AtomicUsize::default(),
            stop: AtomicBool::default(),
            denied: AtomicBool::default(),
            prepared: Notify::new(),
            cleaned: AtomicUsize::default(),
            competitor: None,
        })
    }

    fn hub(&self) -> &HubStore {
        &self.engine.shared.hub
    }

    async fn release_and_probe(&self, p: &AdmissionPermit) -> Result<(), EngineError> {
        self.engine.cleanup(p).await?;
        // Race a different key after scope release, before returning to admission.
        if let Some(other) = &self.competitor {
            assert!(matches!(
                self.hub().claim_admission(other.clone()).await,
                Err(StoreError::ConstraintViolation(_))
            ));
        }
        Ok(())
    }

    async fn restart(&mut self) -> ResultTest {
        self.engine.shutdown().await;
        self.engine = EngineManager::open(
            self.engine.shared.opts.clone(),
            Arc::clone(&self.driver) as _,
            ProjectCheckRegistry::new(),
        )
        .await?;
        Ok(())
    }

    async fn admit(&self, r: &AdmitRunRequest) -> Result<RunReply, EngineError> {
        let raw: Value = serde_json::from_slice(&std::fs::read(
            self.engine.options().hub_home.join("resources.json"),
        )?)?;
        let requirements = raw["repos"][self.request.context.repo_id.as_str()].clone();
        self.approve(r, "scope", requirements).await
    }

    async fn approve(
        &self,
        r: &AdmitRunRequest,
        resource: &str,
        requirements: Value,
    ) -> Result<RunReply, EngineError> {
        let scope = AuthenticatedScope {
            workspace_id: r.context.workspace_id.clone(),
            repo_id: r.context.repo_id.clone(),
            principal: "authenticated".into(),
            actions: vec![],
        };
        self.engine
            .admit_run_v1(
                &scope,
                r,
                &self.policy,
                resource,
                &requirements,
                (self, self),
            )
            .await
    }
}

impl Admission for Fixture {
    fn reserve<'a>(
        &'a self,
        _: &'a AuthenticatedScope,
        r: &'a AdmitRunRequest,
    ) -> Call<'a, AdmissionPermit> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let key = r.claim_key()?;
            let binding = self
                .hub()
                .execution_read(move |reader| reader.by_key(&key))
                .await?
                .ok_or_else(|| StoreError::ConstraintViolation("no claim".into()))?
                .binding;
            let reservation = self.engine.reserve_resources(&binding).await?;
            Ok(AdmissionPermit {
                binding,
                reservation,
                policy: self.policy.clone(),
                context: r.context.clone(),
            })
        })
    }
    fn revalidate<'a>(&'a self, p: &'a AdmissionPermit) -> Call<'a, ()> {
        self.engine.prepare(p)
    }
    fn release<'a>(&'a self, p: &'a AdmissionPermit) -> Call<'a, ()> {
        Box::pin(self.release_and_probe(p))
    }
}
impl ResourceLifecycle for Fixture {
    fn prepare<'a>(&'a self, _: &'a AdmissionPermit) -> Call<'a, ()> {
        Box::pin(async move {
            if self.stop.load(Ordering::SeqCst) {
                self.prepared.notify_one();
                std::future::pending::<()>().await;
            }
            if self.denied.load(Ordering::SeqCst) {
                return Err(EngineError::Conflict("resource unavailable".into()));
            }
            Ok(())
        })
    }
    fn cleanup<'a>(&'a self, p: &'a AdmissionPermit) -> Call<'a, ()> {
        Box::pin(async move {
            self.cleaned.fetch_add(1, Ordering::SeqCst);
            self.release_and_probe(p).await
        })
    }
}

#[tokio::test]
async fn concurrent_standard_launch_binds_approval() -> ResultTest {
    let f = Fixture::new().await?;
    let r = &f.request;
    let (a, b) = tokio::join!(f.admit(r), f.admit(r));
    let id = a?.run_id;
    assert_eq!(id, b?.run_id);
    let runs = f.hub().list_runs(None).await?;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].id, id);
    assert_eq!(runs[0].rigour, Rigour::Standard);
    assert_eq!(runs[0].base_sha, r.context.base_sha);
    for field in ["title", "goal", "correlation_id", "repo_id"] {
        let mut changed = serde_json::to_value(r)?;
        changed[field] = json!("different");
        assert!(matches!(
            f.admit(&serde_json::from_value(changed)?).await,
            Err(EngineError::Conflict(_))
        ));
    }
    assert!(f.approve(r, "other", json!(["lint"])).await.is_err());
    assert!(f.approve(r, "scope", json!([])).await.is_err());
    assert_eq!(f.calls.load(Ordering::SeqCst), 1);
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.driver.requests().is_empty() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await?;
    f.engine.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn interrupted_claim_and_accepted_restart() -> ResultTest {
    let mut f = Fixture::new().await?;
    f.stop.store(true, Ordering::SeqCst);
    tokio::select! {
        ()=f.prepared.notified()=>{},
        result=f.admit(&f.request)=>return Err(format!("unexpected reply {result:?}").into()),
    }
    let key = f.request.claim_key()?;
    let before = f
        .hub()
        .execution_read(move |r| r.by_key(&key))
        .await?
        .ok_or("claim missing")?;
    f.restart().await?;
    f.stop.store(false, Ordering::SeqCst);
    let held = f.admit(&f.request).await?;
    assert_eq!(held.state, ExecutionState::Held);
    assert_eq!(held.run_id, before.binding.run_id);
    assert!(f.hub().scoped_owner(held.run_id.clone()).await?.is_none());
    let view = f
        .engine
        .refresh_execution(&f.request.context, &held.run_id)
        .await?;
    assert_eq!(view.state, ExecutionState::Held);
    assert_eq!(view.leases.len(), 0);
    assert_eq!(f.hub().list_runs(None).await?.len(), 0);
    assert_eq!(f.calls.load(Ordering::SeqCst), 1);
    f.engine.shutdown().await;

    let mut accepted = Fixture::new().await?;
    // Stop polling as soon as the accepted runtime is installed, before
    // delivering any reply to the client.
    let id = {
        let mut admission = Box::pin(accepted.admit(&accepted.request));
        std::future::poll_fn(|cx| {
            use std::task::Poll;
            let result = admission.as_mut().poll(cx);
            if let Ok(runs) = accepted.engine.runs.try_lock()
                && let Some(id) = runs.keys().next()
            {
                return Poll::Ready(Ok(id.clone()));
            }
            result.map(|reply| reply.map(|r| r.run_id))
        })
        .await?
    };
    accepted.restart().await?;
    let reply = accepted.admit(&accepted.request).await?;
    assert_eq!(reply.run_id, id);
    assert_ne!(reply.state, ExecutionState::Held);
    assert_eq!(accepted.engine.snapshot(&id).await?.run_id, id);
    assert_eq!(accepted.calls.load(Ordering::SeqCst), 1);
    assert_eq!(accepted.hub().list_runs(None).await?.len(), 1);
    accepted.engine.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn lost_reply_and_failed_preconditions() -> ResultTest {
    let f = Fixture::new().await?;
    let mut stale = f.request.clone();
    stale.context.policy_version = "old".to_string().try_into()?;
    assert!(f.admit(&stale).await.is_err());
    let mut wrong = f.request.clone();
    wrong.context.base_sha = swarm_core::ids::CommitSha::parse(&"b".repeat(40))?;
    wrong.context.attempt = 2.try_into()?;
    assert!(f.admit(&wrong).await.is_err());
    f.denied.store(true, Ordering::SeqCst);
    let mut denied = f.request.clone();
    denied.context.attempt = 3.try_into()?;
    assert!(f.admit(&denied).await.is_err());
    assert_eq!(f.cleaned.load(Ordering::SeqCst), 1);
    assert_eq!(f.hub().list_runs(None).await?.len(), 0);
    assert_eq!(f.driver.requests().len(), 0);
    f.denied.store(false, Ordering::SeqCst);
    let _ = f.admit(&f.request).await?;
    let runs = f.hub().list_runs(None).await?;
    assert_eq!(runs.len(), 1);
    assert_eq!(f.admit(&f.request).await?.run_id, runs[0].id);
    assert_eq!(f.hub().list_runs(None).await?.len(), 1);
    f.engine.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn denied_capacity_can_retry_same_binding() -> ResultTest {
    let f = Fixture::new().await?;
    let path = f.engine.options().hub_home.join("resources.json");
    let bytes = std::fs::read(&path)?;
    let mut config: Value = serde_json::from_slice(&bytes)?;
    config["capacity"]["provider"] = json!(0);
    std::fs::write(&path, config.to_string())?;
    assert!(f.admit(&f.request).await.is_err());
    let key = f.request.claim_key()?;
    let record = f
        .hub()
        .execution_read(move |r| r.by_key(&key))
        .await?
        .ok_or("binding")?;
    assert_eq!(f.hub().list_runs(None).await?.len(), 0);
    std::fs::write(path, bytes)?;
    let accepted = f.admit(&f.request).await?;
    assert_eq!(accepted.run_id, record.binding.run_id);
    assert_ne!(accepted.state, ExecutionState::Held);
    assert_eq!(f.hub().list_runs(None).await?.len(), 1);
    f.engine.shutdown().await;
    Ok(())
}

async fn parked(f: &Fixture) -> ResultTest<RunId> {
    let id = f.admit(&f.request).await?.run_id;
    f.engine.pause_run(&id, Actor::Owner).await?;
    assert_eq!(f.engine.snapshot(&id).await?.state, RunState::Paused);
    Ok(id)
}

#[tokio::test]
async fn delayed_release_cannot_drop_restarted_owner() -> ResultTest {
    use crate::runtime::fence;
    let mut f = Fixture::new().await?;
    let id = parked(&f).await?;
    let old = f.engine.live(&id).await?;
    let prior = fence::lease(&old)?;
    f.restart().await?;
    let current = f.engine.live(&id).await?;
    let next = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(token) = fence::lease(&current) {
                break token;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    assert!(next.fence > prior.fence);
    f.hub()
        .update_run_state(&id, RunState::Cancelled, "terminal")
        .await?;
    assert!(fence::release(&old).await.is_err());
    assert_eq!(f.hub().scoped_owner(id.clone()).await?, Some(next));
    fence::release(&current).await?;
    assert!(f.hub().scoped_owner(id).await?.is_none());
    f.engine.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn paused_heartbeat_retries_after_mirror_recovers() -> ResultTest {
    use crate::runtime::fence;
    let f = Fixture::new().await?;
    let id = parked(&f).await?;
    let ctx = f.engine.live(&id).await?;
    let before = f.hub().scoped_owner(id.clone()).await?.ok_or("lease")?;
    let mut reported = None;
    f.hub()
        .update_run_state(&id, RunState::Running, "lagging")
        .await?;
    fence::heartbeat(&ctx, &mut reported).await;
    assert_eq!(reported, Some(before.fence));
    f.hub()
        .update_run_state(&id, RunState::Paused, "caught up")
        .await?;
    tokio::time::sleep(Duration::from_millis(5)).await;
    fence::heartbeat(&ctx, &mut reported).await;
    let after = f.hub().scoped_owner(id).await?.ok_or("lease")?;
    assert_eq!(after.fence, before.fence);
    assert!(after.expires_at > before.expires_at);
    f.engine.shutdown().await;
    Ok(())
}

async fn verify_capacity(f: &Fixture, id: RunId) -> ResultTest {
    assert!(f.hub().scoped_owner(id).await?.is_none());
    let mut next = f.request.clone();
    next.context.attempt = 2.try_into()?;
    assert_ne!(f.admit(&next).await?.state, ExecutionState::Held);
    f.engine.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn stored_cancel_releases_after_failed_resume() -> ResultTest {
    let mut f = Fixture::new().await?;
    let id = parked(&f).await?;
    f.engine.shutdown().await;
    let repo = f.dir.path().join("repo");
    let offline = f.dir.path().join("offline");
    std::fs::rename(&repo, &offline)?;
    f.restart().await?;
    assert!(f.engine.live(&id).await.is_err());
    assert!(f.hub().scoped_owner(id.clone()).await?.is_some());
    f.engine.cancel_run(&id, Actor::Owner).await?;
    std::fs::rename(offline, repo)?;
    verify_capacity(&f, id).await
}

#[tokio::test]
async fn startup_reclaims_after_terminal_snapshot_reconciliation() -> ResultTest {
    let mut f = Fixture::new().await?;
    let id = parked(&f).await?;
    f.engine.shutdown().await;
    let store = f.engine.run_store(&id).await?;
    let mut snap = store.load_snapshot().await?.ok_or("snapshot")?;
    snap.state = RunState::Cancelled;
    store.save_snapshot(&snap).await?;
    assert_eq!(f.engine.get_run(&id).await?.state, RunState::Paused);
    f.restart().await?;
    assert_eq!(f.engine.get_run(&id).await?.state, RunState::Cancelled);
    verify_capacity(&f, id).await
}

async fn wait_for_stop(f: &Fixture, id: &RunId) -> ResultTest {
    tokio::time::timeout(Duration::from_secs(10), async {
        while f.engine.live(id).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn failed_restart_validation_allows_only_cleanup() -> ResultTest {
    let mut f = Fixture::new().await?;
    let id = parked(&f).await?;
    f.engine.shutdown().await;
    let path = f.engine.options().hub_home.join("resources.json");
    let inventory = std::fs::read(&path)?;
    std::fs::remove_file(&path)?;
    f.restart().await?;
    let ctx = f.engine.live(&id).await?;
    f.engine.cancel_run(&id, Actor::Owner).await?;
    assert!(crate::runtime::fence::lease(&ctx).is_err());
    wait_for_stop(&f, &id).await?;
    std::fs::write(path, inventory)?;
    verify_capacity(&f, id).await
}

#[tokio::test]
async fn live_cancel_releases_after_restart_owner_read_error() -> ResultTest {
    let mut f = Fixture::new().await?;
    let id = parked(&f).await?;
    f.engine.shutdown().await;
    let db = f.engine.options().hub_home.join("hub.db");
    let rename = |columns: &str| -> ResultTest {
        let sql = format!("ALTER TABLE execution_bundles RENAME COLUMN {columns}");
        rusqlite::Connection::open(&db)?.execute(&sql, [])?;
        Ok(())
    };
    rename("deadline TO offline")?;
    f.restart().await?;
    let ctx = f.engine.live(&id).await?;
    assert!(f.hub().scoped_owner(id.clone()).await.is_err());
    // Wait for the loop to process an event after its failed attach.
    f.engine.pause_run(&id, Actor::Owner).await?;
    assert!(crate::runtime::fence::lease(&ctx).is_err());
    rename("offline TO deadline")?;
    assert!(f.hub().scoped_owner(id.clone()).await?.is_some());
    f.engine.cancel_run(&id, Actor::Owner).await?;
    wait_for_stop(&f, &id).await?;
    assert_eq!(ctx.snap().state, RunState::Cancelled);
    verify_capacity(&f, id).await
}

#[tokio::test]
async fn replacement_requires_matching_terminal_checkpoint() -> ResultTest {
    let mut f = Fixture::new().await?;
    let id = parked(&f).await?;
    let mut r = f.request.clone();
    r.context.attempt = 2.try_into()?;
    r.predecessor_run_id = Some(id.clone());
    assert!(matches!(f.admit(&r).await, Err(EngineError::Conflict(_))));
    f.engine.cancel_run(&id, Actor::Owner).await?;
    f.restart().await?;
    for (key, value) in [
        ("workspace_id", "other"),
        ("repo_id", "other"),
        ("predecessor_run_id", "missing"),
        ("issue_uuid", "81a29442-b59a-4508-99cf-0865702f6301"),
    ] {
        let mut bad = serde_json::to_value(&r)?;
        bad[key] = json!(value);
        assert!(
            matches!(
                f.admit(&serde_json::from_value(bad)?).await,
                Err(EngineError::Conflict(_))
            ),
            "{key}"
        );
    }
    assert_eq!(f.calls.load(Ordering::SeqCst), 1);
    // Move the WAL and shared memory too, so SQLite cannot recover the original.
    let dir = f.engine.shared.run_db_dir(&id);
    let db = dir.join("run.db");
    let backup = dir.with_extension("backup");
    std::fs::rename(&dir, &backup)?;
    std::fs::create_dir(&dir)?;
    std::fs::write(&db, b"corrupt checkpoint")?;
    let mut competitor = r.clone();
    competitor.context.attempt = 3.try_into()?;
    f.competitor = Some(Binding {
        claim_key: competitor.claim_key()?,
        run_id: RunId::parse("competitor")?,
        identity: serde_json::to_value(&competitor.context)?,
        policy: json!({"predecessor_run_id":id}),
    });
    let result = f.admit(&r).await;
    assert!(
        matches!(result, Err(EngineError::Conflict(_))),
        "{result:?}"
    );
    assert_eq!(f.hub().list_runs(None).await?.len(), 1);
    std::fs::remove_dir_all(&dir)?;
    std::fs::rename(backup, dir)?;
    f.denied.store(true, Ordering::SeqCst);
    assert!(matches!(f.admit(&r).await, Err(EngineError::Conflict(_))));
    f.denied.store(false, Ordering::SeqCst);
    f.competitor = None;
    assert!(matches!(
        f.admit(&competitor).await,
        Err(EngineError::Conflict(_))
    ));
    let next = f.admit(&r).await?;
    assert_ne!(next.state, ExecutionState::Held);
    assert_eq!(f.admit(&r).await?.run_id, next.run_id);
    r.predecessor_run_id = None;
    assert!(matches!(f.admit(&r).await, Err(EngineError::Conflict(_))));
    f.engine.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn inferred_batch_retries_without_rebinding() -> ResultTest {
    let mut f = Fixture::new().await?;
    let id = parked(&f).await?;
    f.engine.cancel_run(&id, Actor::Owner).await?;
    f.restart().await?;
    let mut r = f.request.clone();
    r.context.attempt = 2.try_into()?;
    r.issue_requirements = serde_json::from_value(
        json!({"71a29442-b59a-4508-99cf-0865702f6301":["a"],"81a29442-b59a-4508-99cf-0865702f6301":["b"]}),
    )?;
    let path = f.engine.options().hub_home.join("resources.json");
    let bytes = std::fs::read(&path)?;
    let mut config: Value = serde_json::from_slice(&bytes)?;
    config["capacity"]["provider"] = json!(0);
    std::fs::write(&path, config.to_string())?;
    assert!(f.admit(&r).await.is_err());
    let key = r.claim_key()?;
    let binding = f
        .hub()
        .execution_read(move |reader| reader.by_key(&key))
        .await?
        .ok_or("claim")?
        .binding;
    assert_eq!(binding.policy["predecessor_run_id"], json!(id));
    assert_eq!(
        binding.policy["issue_requirements"],
        json!(r.issue_requirements)
    );
    std::fs::write(path, bytes)?;
    let mut changed = r.clone();
    changed.predecessor_run_id = Some(id);
    assert!(matches!(
        f.admit(&changed).await,
        Err(EngineError::Conflict(_))
    ));
    changed = r.clone();
    changed.issue_requirements.clear();
    assert!(matches!(
        f.admit(&changed).await,
        Err(EngineError::Conflict(_))
    ));
    let accepted = f.admit(&r).await?;
    assert_ne!(accepted.state, ExecutionState::Held);
    assert_eq!(accepted.run_id, binding.run_id);
    f.restart().await?;
    assert_eq!(f.admit(&r).await?.run_id, accepted.run_id);
    assert_eq!(f.calls.load(Ordering::SeqCst), 3);
    f.engine.shutdown().await;
    Ok(())
}
