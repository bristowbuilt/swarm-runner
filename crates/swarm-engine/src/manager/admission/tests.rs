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
    _dir: tempfile::TempDir,
    calls: AtomicUsize,
    stop: AtomicBool,
    denied: AtomicBool,
    prepared: Notify,
    cleaned: AtomicUsize,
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
            _dir: dir,
            calls: AtomicUsize::default(),
            stop: AtomicBool::default(),
            denied: AtomicBool::default(),
            prepared: Notify::new(),
            cleaned: AtomicUsize::default(),
        })
    }

    fn hub(&self) -> &HubStore {
        &self.engine.shared.hub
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
        self.engine.cleanup(p)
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
    fn cleanup<'a>(&'a self, _: &'a AdmissionPermit) -> Call<'a, ()> {
        Box::pin(async move {
            self.cleaned.fetch_add(1, Ordering::SeqCst);
            Ok(())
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
