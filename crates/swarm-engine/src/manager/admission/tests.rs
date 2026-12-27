mod lease_race;
use super::*;
use crate::{EngineOptions, execution::Call};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::Duration,
};
use swarm_checks::{FormalCheck, FormalToolchain, ProjectCheckRegistry};
use swarm_core::{
    ports::DriverKind,
    rigour_contract::{ApprovalRef, BoundRigourMetadata, FormalProofSpec},
    types::UsageMetrics,
};
use swarm_drivers::MockDriverExecutor;
use swarm_store::HubStore;
use tokio::sync::Notify;

type ResultTest<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
type Rec = swarm_store::execution::ExecutionRecord;
type Req = AdmitRunRequest;
type Scope = AuthenticatedScope;
type Permit = AdmissionPermit;
type Proof = FormalProofSpec;
const FM: Option<Rigour> = Some(Rigour::Formal);
const ST: Option<Rigour> = Some(Rigour::Standard);
const SH: &str = "#!/bin/sh\nexit 0\n";

#[derive(Default)]
struct State {
    calls: AtomicUsize,
    stop: AtomicBool,
    denied: AtomicBool,
    prepared: Notify,
    cleaned: AtomicUsize,
    competitor: Option<Binding>,
}
struct Fixture {
    engine: EngineManager,
    driver: Arc<MockDriverExecutor>,
    request: AdmitRunRequest,
    policy: Policy,
    dir: tempfile::TempDir,
    tlc: Option<PathBuf>,
    st: State,
}
fn tla(n: &str) -> Proof {
    Proof::TlaPair {
        tla_path: format!(".swarm/formal/{n}.tla"),
        cfg_path: format!(".swarm/formal/{n}.cfg"),
    }
}
fn checks(tlc: Option<&Path>) -> ResultTest<ProjectCheckRegistry> {
    let mut reg = ProjectCheckRegistry::new();
    if let Some(p) = tlc {
        let tc = FormalToolchain {
            tlc: Some(p.into()),
            ..Default::default()
        };
        reg.register(Arc::new(FormalCheck::with_toolchain(tc)))?;
    }
    Ok(reg)
}
fn seed_formal(dir: &Path, repo: &Path) -> ResultTest<PathBuf> {
    let (fm, bin) = (repo.join(".swarm/formal"), dir.join("fake-tlc"));
    fs::create_dir_all(&fm)?;
    fs::write(fm.join("check"), SH)?;
    for n in ["Model", "Alt"] {
        fs::write(
            fm.join(format!("{n}.tla")),
            format!("---- MODULE {n} ----\n====\n"),
        )?;
        fs::write(fm.join(format!("{n}.cfg")), "INIT Init\n")?;
    }
    fs::write(&bin, SH)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755))?;
    }
    Ok(bin)
}

impl Fixture {
    async fn open(formal: bool) -> ResultTest<Self> {
        let dir = tempfile::tempdir()?;
        let repo = dir.path().join("repo");
        fs::create_dir_all(repo.join(".swarm/jigs/sh"))?;
        let rl = if formal { "rigour='standard'\n" } else { "" };
        let toml = format!("[project]\njigs=['sh']\n{rl}");
        fs::write(repo.join(".swarm.toml"), toml)?;
        fs::write(repo.join(".swarm/jigs/sh/check"), SH)?;
        let tlc = formal.then(|| seed_formal(dir.path(), &repo)).transpose()?;
        let cmds = "init -q -b main;config core.autocrlf false;config core.eol lf;add .;-c user.name=T -c user.email=t@e.org commit --no-gpg-sign -qm base";
        for c in cmds.split(';') {
            let st = Command::new("git")
                .current_dir(&repo)
                .args(c.split(' '))
                .status()?;
            assert!(st.success());
        }
        let mut opts = EngineOptions::new(dir.path().join("hub"));
        fs::create_dir_all(&opts.hub_home)?;
        let v = if formal {
            "[models.roles.verifier]\ndriver='acp'\nprovider='antigravity'\nmodel='gemini-pro'\n"
        } else {
            ""
        };
        let cfg = format!(
            "[sandbox]\nmode='off'\n[models.default]\ndriver='claude_cli'\nprovider='anthropic'\nmodel='claude-sonnet'\n{v}"
        );
        fs::write(opts.hub_home.join("config.toml"), cfg)?;
        let ds = [DriverKind::ClaudeCli, DriverKind::Acp];
        opts.available_drivers = Some(ds[..=usize::from(formal)].to_vec());
        opts.spec_test_command = formal.then(|| vec!["sh".into(), "-c".into(), "exit 0".into()]);
        let ok = |_: &swarm_core::ports::TurnRequest| {
            Ok(MockDriverExecutor::completed(
                "session",
                "{}",
                UsageMetrics::default(),
            ))
        };
        let driver = Arc::new(MockDriverExecutor::with_handler(ok));
        let ch = checks(tlc.as_deref())?;
        let engine = EngineManager::open(opts, Arc::clone(&driver) as _, ch).await?;
        let entry = engine.register_repo(&repo, None).await?;
        let sha = swarm_git::tree::rev_parse_head(&repo).await?;
        let req = json!({"workspace_id":"ws","repo_id":entry.id,"issue_uuid":"71a29442-b59a-4508-99cf-0865702f6301","brief_revision":"one","base_sha":sha,"attempt":1,"correlation_id":"corr","policy_version":"v1","title":"test","goal":"build"});
        let request = serde_json::from_value(req)?;
        let pol = json!({"policy_version":"v1","max_retries":2,"actions":[],"max_concurrent":4});
        let policy = serde_json::from_value(pol)?;
        #[cfg(unix)]
        let id = {
            use std::os::unix::fs::MetadataExt as _;
            let m = repo.metadata()?;
            (m.dev(), m.ino())
        };
        #[cfg(not(unix))]
        let id = (0, 0);
        let slots = json!({"provider":1,"xcode":0,"simulator":0});
        let res = json!({"capacity":slots,"repos":{entry.id.as_str():{"policy":policy,"paths":["."],"slots":slots,"max_cost_usd":10,"mount":repo,"mount_identity":id,"large_build":false,"prerequisites":[]}}});
        let rpath = engine.options().hub_home.join("resources.json");
        fs::write(rpath, res.to_string())?;
        let st = State::default();
        Ok(Self {
            engine,
            driver,
            request,
            policy,
            dir,
            tlc,
            st,
        })
    }
    fn hub(&self) -> &HubStore {
        &self.engine.shared.hub
    }
    fn home(&self) -> &Path {
        &self.engine.options().hub_home
    }
    fn calls(&self) -> usize {
        self.st.calls.load(Ordering::SeqCst)
    }
    async fn stop(self) -> ResultTest {
        self.engine.shutdown().await;
        Ok(())
    }
    async fn claim(&self, r: &Req) -> ResultTest<Option<Rec>> {
        let key = r.claim_key()?;
        Ok(self.hub().execution_read(move |rd| rd.by_key(&key)).await?)
    }
    async fn runs(&self) -> ResultTest<usize> {
        Ok(self.hub().list_runs(None).await?.len())
    }
    async fn deny_conflict(&self, r: &Req) {
        assert!(matches!(self.admit(r).await, Err(EngineError::Conflict(_))));
    }
    async fn deny_v1(&self, ws: &str, r: &Req, p: &Policy, pre: &Value) -> ResultTest {
        let s = Scope {
            workspace_id: ws.to_owned().try_into()?,
            repo_id: r.context.repo_id.clone(),
            principal: "authenticated".into(),
            actions: vec![],
        };
        let e = &self.engine;
        let res = e.admit_run_v1(&s, r, p, "scope", pre, (self, self)).await;
        assert!(matches!(res, Err(EngineError::Conflict(_))), "{res:?}");
        Ok(())
    }
    async fn accept_lost_ack(&self, r: &Req) -> ResultTest<RunId> {
        let mut fut = Box::pin(self.admit(r));
        Ok(std::future::poll_fn(|cx| {
            let res = fut.as_mut().poll(cx);
            if let Ok(runs) = self.engine.runs.try_lock()
                && let Some(id) = runs.keys().next()
            {
                return std::task::Poll::Ready(Ok(id.clone()));
            }
            res.map(|rep| rep.map(|v| v.run_id))
        })
        .await?)
    }
    async fn cancel_restart(&mut self, id: &RunId) -> ResultTest {
        self.engine.cancel_run(id, Actor::Owner).await?;
        self.restart().await
    }
    async fn release_and_probe(&self, p: &Permit) -> Result<(), EngineError> {
        self.engine.cleanup(p).await?;
        // Race a different key after scope release, before returning to admission.
        if let Some(other) = &self.st.competitor {
            let res = self.hub().claim_admission(other.clone()).await;
            assert!(matches!(res, Err(StoreError::ConstraintViolation(_))));
        }
        Ok(())
    }
    async fn restart(&mut self) -> ResultTest {
        self.engine.shutdown().await;
        let (ch, opts) = (
            checks(self.tlc.as_deref())?,
            self.engine.shared.opts.clone(),
        );
        self.engine = EngineManager::open(opts, Arc::clone(&self.driver) as _, ch).await?;
        Ok(())
    }
    async fn admit(&self, r: &Req) -> Result<RunReply, EngineError> {
        let raw: Value = serde_json::from_slice(&fs::read(self.home().join("resources.json"))?)?;
        let req = raw["repos"][self.request.context.repo_id.as_str()].clone();
        self.approve(r, "scope", req).await
    }
    async fn approve(&self, r: &Req, res: &str, req: Value) -> Result<RunReply, EngineError> {
        let s = Scope {
            workspace_id: r.context.workspace_id.clone(),
            repo_id: r.context.repo_id.clone(),
            principal: "authenticated".into(),
            actions: vec![],
        };
        let e = &self.engine;
        e.admit_run_v1(&s, r, &self.policy, res, &req, (self, self))
            .await
    }
    fn apr(&self, id: &str, rev: &str, pf: &Proof, sup: Option<&str>) -> Value {
        json!({"approval_ref":id,"repo_id":self.request.context.repo_id,"workspace_id":"ws",
            "policy_version":"v1","base_sha":self.request.context.base_sha,"design_revision":rev,
            "design_floor":"formal","formal_proof":pf,"active":true,"supersedes_approval_ref":sup})
    }
    fn set_res(&self, pol: Option<&Policy>, aprs: Value, cap: u32) -> ResultTest<Value> {
        let p = self.home().join("resources.json");
        let mut cfg: Value = serde_json::from_slice(&fs::read(&p)?)?;
        let repo = self.request.context.repo_id.as_str();
        cfg["capacity"]["provider"] = json!(cap);
        cfg["repos"][repo]["policy"] = serde_json::to_value(pol.unwrap_or(&self.policy))?;
        cfg["approvals"] = aprs;
        fs::write(p, cfg.to_string())?;
        Ok(cfg["repos"][repo].clone())
    }
    fn req(&self, n: u32, r: Option<Rigour>, a: Option<(&str, &str)>) -> ResultTest<Req> {
        let mut req = self.request.clone();
        (req.context.attempt, req.rigour) = (n.try_into()?, r);
        req.approval_ref = a.map(|(x, _)| x.to_owned().try_into()).transpose()?;
        req.design_revision = a.map(|(_, y)| y.to_owned().try_into()).transpose()?;
        Ok(req)
    }
    fn freq(&self, n: u32, a: &str, rev: &str) -> ResultTest<Req> {
        self.req(n, FM, Some((a, rev)))
    }
    fn set_hub_rigour(&self, id: &RunId, r: &str) -> ResultTest {
        let conn = rusqlite::Connection::open(self.home().join("hub.db"))?;
        conn.execute("UPDATE runs SET rigour=?1 WHERE id=?2", [r, id.as_str()])?;
        Ok(())
    }
    async fn admit_formal(&self, r: &Req, apr: &str, pf: &Proof) -> ResultTest<RunId> {
        let rep = self.admit(r).await?;
        assert_ne!(rep.state, ExecutionState::Held);
        let e = self.hub().get_run(&rep.run_id).await?.ok_or("run")?;
        let s = self.engine.snapshot(&rep.run_id).await?;
        assert_eq!((e.rigour, s.rigour), (Rigour::Formal, Rigour::Formal));
        assert_eq!(s.minimum_rigour, FM);
        assert_eq!(s.approval_ref.as_ref().map(ApprovalRef::as_str), Some(apr));
        assert_eq!(s.formal_proof.as_ref(), Some(pf));
        Ok(rep.run_id)
    }
}

impl Admission for Fixture {
    fn reserve<'a>(&'a self, _: &'a Scope, r: &'a Req) -> Call<'a, Permit> {
        Box::pin(async move {
            self.st.calls.fetch_add(1, Ordering::SeqCst);
            let key = r.claim_key()?;
            let rec = self.hub().execution_read(move |rd| rd.by_key(&key)).await?;
            let binding = rec
                .ok_or_else(|| StoreError::ConstraintViolation("no claim".into()))?
                .binding;
            let reservation = self.engine.reserve_resources(&binding).await?;
            let (policy, context) = (self.policy.clone(), r.context.clone());
            Ok(Permit {
                binding,
                context,
                policy,
                reservation,
            })
        })
    }
    fn revalidate<'a>(&'a self, p: &'a Permit) -> Call<'a, ()> {
        self.engine.prepare(p)
    }
    fn release<'a>(&'a self, p: &'a Permit) -> Call<'a, ()> {
        Box::pin(self.release_and_probe(p))
    }
}
impl ResourceLifecycle for Fixture {
    fn prepare<'a>(&'a self, _: &'a Permit) -> Call<'a, ()> {
        Box::pin(async move {
            if self.st.stop.load(Ordering::SeqCst) {
                self.st.prepared.notify_one();
                std::future::pending::<()>().await;
            }
            if self.st.denied.load(Ordering::SeqCst) {
                return Err(EngineError::Conflict("resource unavailable".into()));
            }
            Ok(())
        })
    }
    fn cleanup<'a>(&'a self, p: &'a Permit) -> Call<'a, ()> {
        Box::pin(async move {
            self.st.cleaned.fetch_add(1, Ordering::SeqCst);
            self.release_and_probe(p).await
        })
    }
}

#[tokio::test]
async fn concurrent_standard_launch_binds_approval() -> ResultTest {
    let f = Fixture::open(false).await?;
    let r = &f.request;
    let (a, b) = tokio::join!(f.admit(r), f.admit(r));
    let id = a?.run_id;
    assert_eq!(id, b?.run_id);
    let runs = f.hub().list_runs(None).await?;
    assert_eq!((runs.len(), &runs[0].id), (1, &id));
    assert_eq!(runs[0].rigour, Rigour::Standard);
    assert_eq!(runs[0].base_sha, r.context.base_sha);
    for field in ["title", "goal", "correlation_id", "repo_id"] {
        let mut changed = serde_json::to_value(r)?;
        changed[field] = json!("different");
        f.deny_conflict(&serde_json::from_value(changed)?).await;
    }
    assert!(f.approve(r, "other", json!(["lint"])).await.is_err());
    assert!(f.approve(r, "scope", json!([])).await.is_err());
    assert_eq!(f.calls(), 1);
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.driver.requests().is_empty() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await?;
    f.stop().await
}

#[tokio::test]
async fn interrupted_claim_and_accepted_restart() -> ResultTest {
    let mut f = Fixture::open(false).await?;
    f.st.stop.store(true, Ordering::SeqCst);
    tokio::select! {
        ()=f.st.prepared.notified()=>{},
        result=f.admit(&f.request)=>return Err(format!("unexpected reply {result:?}").into()),
    }
    let before = f.claim(&f.request).await?.ok_or("claim missing")?;
    f.restart().await?;
    f.st.stop.store(false, Ordering::SeqCst);
    let held = f.admit(&f.request).await?;
    assert_eq!(held.state, ExecutionState::Held);
    assert_eq!(held.run_id, before.binding.run_id);
    assert!(f.hub().scoped_owner(held.run_id.clone()).await?.is_none());
    let ctx = &f.request.context;
    let view = f.engine.refresh_execution(ctx, &held.run_id).await?;
    assert_eq!((view.state, view.leases.len()), (ExecutionState::Held, 0));
    assert_eq!((f.runs().await?, f.calls()), (0, 1));
    f.stop().await?;

    let mut acc = Fixture::open(false).await?;
    let id = acc.accept_lost_ack(&acc.request).await?;
    acc.restart().await?;
    let reply = acc.admit(&acc.request).await?;
    assert_eq!(reply.run_id, id);
    assert_ne!(reply.state, ExecutionState::Held);
    assert_eq!(acc.engine.snapshot(&id).await?.run_id, id);
    assert_eq!((acc.calls(), acc.runs().await?), (1, 1));
    acc.stop().await
}

#[tokio::test]
async fn lost_reply_and_failed_preconditions() -> ResultTest {
    let f = Fixture::open(false).await?;
    let mut stale = f.request.clone();
    stale.context.policy_version = "old".to_string().try_into()?;
    assert!(f.admit(&stale).await.is_err());
    let mut wrong = f.req(2, None, None)?;
    wrong.context.base_sha = swarm_core::ids::CommitSha::parse(&"b".repeat(40))?;
    assert!(f.admit(&wrong).await.is_err());
    f.st.denied.store(true, Ordering::SeqCst);
    assert!(f.admit(&f.req(3, None, None)?).await.is_err());
    assert_eq!(
        (f.st.cleaned.load(Ordering::SeqCst), f.runs().await?),
        (1, 0)
    );
    assert_eq!(f.driver.requests().len(), 0);
    f.st.denied.store(false, Ordering::SeqCst);
    let _ = f.admit(&f.request).await?;
    let runs = f.hub().list_runs(None).await?;
    assert_eq!(runs.len(), 1);
    assert_eq!(f.admit(&f.request).await?.run_id, runs[0].id);
    assert_eq!(f.runs().await?, 1);
    f.stop().await
}

#[tokio::test]
async fn denied_capacity_can_retry_same_binding() -> ResultTest {
    let f = Fixture::open(false).await?;
    f.set_res(None, json!({}), 0)?;
    assert!(f.admit(&f.request).await.is_err());
    let record = f.claim(&f.request).await?.ok_or("binding")?;
    assert_eq!(f.runs().await?, 0);
    f.set_res(None, json!({}), 1)?;
    let accepted = f.admit(&f.request).await?;
    assert_eq!(accepted.run_id, record.binding.run_id);
    assert_ne!(accepted.state, ExecutionState::Held);
    assert_eq!(f.runs().await?, 1);
    f.stop().await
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
    let mut f = Fixture::open(false).await?;
    let id = parked(&f).await?;
    let old = f.engine.live(&id).await?;
    let prior = fence::lease(&old)?;
    f.restart().await?;
    let cur = f.engine.live(&id).await?;
    let next = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(t) = fence::lease(&cur) {
                break t;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    assert!(next.fence > prior.fence);
    let h = f.hub();
    h.update_run_state(&id, RunState::Cancelled, "terminal")
        .await?;
    assert!(fence::release(&old).await.is_err());
    assert_eq!(h.scoped_owner(id.clone()).await?, Some(next));
    fence::release(&cur).await?;
    assert!(h.scoped_owner(id).await?.is_none());
    f.stop().await
}

#[tokio::test]
async fn paused_heartbeat_retries_after_mirror_recovers() -> ResultTest {
    use crate::runtime::fence;
    let f = Fixture::open(false).await?;
    let id = parked(&f).await?;
    let (ctx, h) = (f.engine.live(&id).await?, f.hub());
    let before = h.scoped_owner(id.clone()).await?.ok_or("lease")?;
    let mut reported = None;
    h.update_run_state(&id, RunState::Running, "lagging")
        .await?;
    fence::heartbeat(&ctx, &mut reported).await;
    assert_eq!(reported, Some(before.fence));
    h.update_run_state(&id, RunState::Paused, "caught up")
        .await?;
    tokio::time::sleep(Duration::from_millis(5)).await;
    fence::heartbeat(&ctx, &mut reported).await;
    let after = h.scoped_owner(id.clone()).await?.ok_or("lease")?;
    assert!(after.fence == before.fence && after.expires_at > before.expires_at);
    f.stop().await
}

async fn verify_capacity(f: Fixture, id: RunId) -> ResultTest {
    assert!(f.hub().scoped_owner(id).await?.is_none());
    let next = f.admit(&f.req(2, None, None)?).await?;
    assert_ne!(next.state, ExecutionState::Held);
    f.stop().await
}

async fn parked_down() -> ResultTest<(Fixture, RunId)> {
    let f = Fixture::open(false).await?;
    let id = parked(&f).await?;
    f.engine.shutdown().await;
    Ok((f, id))
}
#[tokio::test]
async fn stored_cancel_releases_after_failed_resume() -> ResultTest {
    let (mut f, id) = parked_down().await?;
    let (repo, offline) = (f.dir.path().join("repo"), f.dir.path().join("offline"));
    fs::rename(&repo, &offline)?;
    f.restart().await?;
    assert!(f.engine.live(&id).await.is_err());
    assert!(f.hub().scoped_owner(id.clone()).await?.is_some());
    f.engine.cancel_run(&id, Actor::Owner).await?;
    fs::rename(offline, repo)?;
    verify_capacity(f, id).await
}
#[tokio::test]
async fn startup_reclaims_after_terminal_snapshot_reconciliation() -> ResultTest {
    let (mut f, id) = parked_down().await?;
    let store = f.engine.run_store(&id).await?;
    let mut snap = store.load_snapshot().await?.ok_or("snapshot")?;
    snap.state = RunState::Cancelled;
    store.save_snapshot(&snap).await?;
    assert_eq!(f.engine.get_run(&id).await?.state, RunState::Paused);
    f.restart().await?;
    assert_eq!(f.engine.get_run(&id).await?.state, RunState::Cancelled);
    verify_capacity(f, id).await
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
    let (mut f, id) = parked_down().await?;
    let path = f.home().join("resources.json");
    let inventory = fs::read(&path)?;
    fs::remove_file(&path)?;
    f.restart().await?;
    let ctx = f.engine.live(&id).await?;
    f.engine.cancel_run(&id, Actor::Owner).await?;
    assert!(crate::runtime::fence::lease(&ctx).is_err());
    wait_for_stop(&f, &id).await?;
    fs::write(path, inventory)?;
    verify_capacity(f, id).await
}
#[tokio::test]
async fn live_cancel_releases_after_restart_owner_read_error() -> ResultTest {
    let (mut f, id) = parked_down().await?;
    let db = f.home().join("hub.db");
    let rename = |cols: &str| -> ResultTest {
        let sql = format!("ALTER TABLE execution_bundles RENAME COLUMN {cols}");
        rusqlite::Connection::open(&db)?.execute(&sql, [])?;
        Ok(())
    };
    rename("deadline TO offline")?;
    f.restart().await?;
    let ctx = f.engine.live(&id).await?;
    assert!(f.hub().scoped_owner(id.clone()).await.is_err());
    f.engine.pause_run(&id, Actor::Owner).await?;
    assert!(crate::runtime::fence::lease(&ctx).is_err());
    rename("offline TO deadline")?;
    assert!(f.hub().scoped_owner(id.clone()).await?.is_some());
    f.engine.cancel_run(&id, Actor::Owner).await?;
    wait_for_stop(&f, &id).await?;
    assert_eq!(ctx.snap().state, RunState::Cancelled);
    verify_capacity(f, id).await
}

#[tokio::test]
async fn replacement_requires_matching_terminal_checkpoint() -> ResultTest {
    let mut f = Fixture::open(false).await?;
    let id = parked(&f).await?;
    let mut r = f.req(2, None, None)?;
    r.predecessor_run_id = Some(id.clone());
    f.deny_conflict(&r).await;
    f.cancel_restart(&id).await?;
    for (k, v) in [
        ("workspace_id", "other"),
        ("repo_id", "other"),
        ("predecessor_run_id", "missing"),
        ("issue_uuid", "81a29442-b59a-4508-99cf-0865702f6301"),
    ] {
        let mut bad = serde_json::to_value(&r)?;
        bad[k] = json!(v);
        f.deny_conflict(&serde_json::from_value(bad)?).await;
    }
    assert_eq!(f.calls(), 1);
    let dir = f.engine.shared.run_db_dir(&id);
    let backup = dir.with_extension("backup");
    fs::rename(&dir, &backup)?;
    fs::create_dir(&dir)?;
    fs::write(dir.join("run.db"), b"corrupt checkpoint")?;
    let mut comp = r.clone();
    comp.context.attempt = 3.try_into()?;
    f.st.competitor = Some(Binding {
        claim_key: comp.claim_key()?,
        run_id: RunId::parse("competitor")?,
        identity: serde_json::to_value(&comp.context)?,
        policy: json!({"predecessor_run_id":id}),
    });
    f.deny_conflict(&r).await;
    assert_eq!(f.runs().await?, 1);
    fs::remove_dir_all(&dir)?;
    fs::rename(backup, dir)?;
    f.st.denied.store(true, Ordering::SeqCst);
    f.deny_conflict(&r).await;
    f.st.denied.store(false, Ordering::SeqCst);
    f.st.competitor = None;
    f.deny_conflict(&comp).await;
    let next = f.admit(&r).await?;
    assert_ne!(next.state, ExecutionState::Held);
    assert_eq!(f.admit(&r).await?.run_id, next.run_id);
    r.predecessor_run_id = None;
    f.deny_conflict(&r).await;
    f.stop().await
}

#[tokio::test]
async fn inferred_batch_retries_without_rebinding() -> ResultTest {
    let mut f = Fixture::open(false).await?;
    let id = parked(&f).await?;
    f.cancel_restart(&id).await?;
    let mut r = f.req(2, None, None)?;
    r.issue_requirements = serde_json::from_value(
        json!({"71a29442-b59a-4508-99cf-0865702f6301":["a"],"81a29442-b59a-4508-99cf-0865702f6301":["b"]}),
    )?;
    f.set_res(None, json!({}), 0)?;
    assert!(f.admit(&r).await.is_err());
    let b = f.claim(&r).await?.ok_or("claim")?.binding;
    assert_eq!(b.policy["predecessor_run_id"], json!(id));
    assert_eq!(b.policy["issue_requirements"], json!(r.issue_requirements));
    f.set_res(None, json!({}), 1)?;
    let mut ch = r.clone();
    ch.predecessor_run_id = Some(id);
    f.deny_conflict(&ch).await;
    ch = r.clone();
    ch.issue_requirements.clear();
    f.deny_conflict(&ch).await;
    let accepted = f.admit(&r).await?;
    assert_ne!(accepted.state, ExecutionState::Held);
    assert_eq!(accepted.run_id, b.run_id);
    f.restart().await?;
    assert_eq!(f.admit(&r).await?.run_id, accepted.run_id);
    assert_eq!(f.calls(), 3);
    f.stop().await
}

#[tokio::test]
async fn formal_scoped_admission_binds_rigour_and_preserves_prerequisites() -> ResultTest {
    let (mut f, pf) = (Fixture::open(true).await?, tla("Model"));
    let mut a1 = f.apr("apr-1", "rev-1", &pf, None);
    let mut other = f.apr("apr-o", "rx", &pf, None);
    a1["require_approval_ref"] = json!(true);
    (other["workspace_id"], other["design_floor"]) = (json!("other-ws"), json!("standard"));
    let pre = f.set_res(None, json!({"apr-1": a1, "apr-o": other}), 1)?;
    let r = f.freq(1, "apr-1", "rev-1")?;
    let id = f.admit_formal(&r, "apr-1", &pf).await?;
    let rec = f.claim(&r).await?.ok_or("claim")?;
    let raw = json!({"minimum_rigour":"formal","actual_rigour":"formal","approval_ref":"apr-1","design_revision":"rev-1","formal_proof":pf});
    let exp: BoundRigourMetadata = serde_json::from_value(raw)?;
    assert_eq!(rec.binding.rigour_binding()?, Some(exp));
    let p = serde_json::to_value(&f.policy)?;
    assert_eq!(rec.binding.policy["policy"], p);
    assert_eq!(rec.binding.policy["prerequisites"], pre);
    let mut extra = f.apr("apr-new", "r9", &pf, None);
    extra["workspace_id"] = json!("third-ws");
    let aprs = json!({"apr-1": a1, "apr-o": other, "apr-new": extra});
    f.set_res(None, aprs, 1)?;
    assert_eq!(f.admit(&r).await?.run_id, id);
    f.cancel_restart(&id).await?;
    f.set_hub_rigour(&id, "standard")?;
    f.deny_conflict(&r).await;
    f.set_hub_rigour(&id, "formal")?;
    assert_eq!(f.admit(&r).await?.run_id, id);
    f.stop().await
}

#[tokio::test]
async fn scoped_admission_rejects_downgrade_bad_approval_and_mutated_replay() -> ResultTest {
    let (f, m, alt) = (Fixture::open(true).await?, tla("Model"), tla("Alt"));
    let mut dead = f.apr("apr-dead", "rev-1", &m, None);
    let mut sha = f.apr("apr-sha", "rev-1", &m, None);
    (dead["active"], sha["base_sha"]) = (json!(false), json!("b".repeat(40)));
    let aprs = json!({"apr-1": f.apr("apr-1", "rev-1", &m, None), "apr-2": f.apr("apr-2", "rev-2", &alt, None), "apr-dead": dead, "apr-sha": sha});
    let pre = f.set_res(None, aprs.clone(), 1)?;
    for bad in [
        f.req(1, Some(Rigour::Fast), None)?,
        f.req(2, ST, Some(("apr-1", "rev-1")))?,
        f.req(3, None, Some(("apr-1", "rev-1")))?,
        f.freq(4, "apr-dead", "rev-1")?,
        f.freq(5, "apr-sha", "rev-1")?,
        f.freq(6, "apr-1", "rev-2")?,
        f.freq(7, "apr-missing", "rev-1")?,
    ] {
        assert!(f.admit(&bad).await.is_err() && f.claim(&bad).await?.is_none());
    }
    assert_eq!((f.calls(), f.runs().await?), (0, 0));
    assert!(!f.engine.shared.opts.workspace_root.path().exists());
    let ok = f.freq(10, "apr-1", "rev-1")?;
    let id = f.admit_formal(&ok, "apr-1", &m).await?;
    assert_eq!(f.admit(&ok).await?.run_id, id);
    for r in [
        f.req(10, ST, None)?,
        f.freq(10, "apr-2", "rev-2")?,
        f.freq(10, "apr-1", "rev-2")?,
    ] {
        f.deny_conflict(&r).await;
    }
    f.deny_v1("other-ws", &ok, &f.policy, &pre).await?;
    let mut alt_p = f.policy.clone();
    alt_p.max_retries = 9;
    f.deny_v1("ws", &ok, &alt_p, &pre).await?;
    let alt_pre = f.set_res(Some(&alt_p), aprs, 1)?;
    f.deny_v1("ws", &ok, &alt_p, &alt_pre).await?;
    assert_eq!((f.calls(), f.runs().await?), (1, 1));
    f.stop().await
}

#[tokio::test]
async fn capacity_denial_retry_and_lost_ack_restart_preserve_formal_mode() -> ResultTest {
    let (f, pf) = (Fixture::open(true).await?, tla("Model"));
    let aprs = json!({"apr-1": f.apr("apr-1", "rev-1", &pf, None)});
    f.set_res(None, aprs.clone(), 0)?;
    let r = f.freq(1, "apr-1", "rev-1")?;
    assert!(f.admit(&r).await.is_err());
    let rec = f.claim(&r).await?.ok_or("claim")?;
    assert_eq!(rec.state.outcomes["admission:denied"], json!(true));
    assert_eq!(rec.binding.rigour_binding()?.map(|b| b.actual_rigour), FM);
    assert_eq!(f.runs().await?, 0);
    f.set_res(None, aprs, 1)?;
    f.deny_conflict(&f.req(1, ST, None)?).await;
    let low = f.req(1, ST, Some(("apr-1", "rev-1")))?;
    assert!(f.admit(&low).await.is_err() && f.runs().await? == 0);
    assert_eq!(f.admit_formal(&r, "apr-1", &pf).await?, rec.binding.run_id);
    f.stop().await?;

    let mut lost = Fixture::open(true).await?;
    let a = json!({"apr-1": lost.apr("apr-1", "rev-1", &pf, None)});
    lost.set_res(None, a, 1)?;
    let lr = lost.freq(1, "apr-1", "rev-1")?;
    let id = lost.accept_lost_ack(&lr).await?;
    lost.restart().await?;
    assert_eq!(lost.admit_formal(&lr, "apr-1", &pf).await?, id);
    assert_eq!((lost.calls(), lost.runs().await?), (1, 1));
    lost.deny_conflict(&lost.req(1, ST, None)?).await;
    lost.stop().await
}

#[tokio::test]
async fn replacement_enforces_rigour_and_approval_continuity() -> ResultTest {
    let (mut f, m, alt) = (Fixture::open(true).await?, tla("Model"), tla("Alt"));
    let aprs = json!({"apr-1": f.apr("apr-1", "rev-1", &m, None), "apr-o": f.apr("apr-o", "rev-1", &m, None),
        "apr-r2": f.apr("apr-r2", "rev-2", &m, None), "apr-alt": f.apr("apr-alt", "rev-1", &alt, None),
        "apr-2": f.apr("apr-2", "rev-2", &alt, Some("apr-1"))});
    f.set_res(None, aprs, 1)?;
    let r1 = f.freq(1, "apr-1", "rev-1")?;
    let pred = f.admit_formal(&r1, "apr-1", &m).await?;
    f.cancel_restart(&pred).await?;
    let mut exp = f.req(2, ST, None)?;
    exp.predecessor_run_id = Some(pred.clone());
    f.deny_conflict(&exp).await;
    f.deny_conflict(&f.req(2, ST, None)?).await;
    for (a, rev) in [
        ("apr-o", "rev-1"),
        ("apr-r2", "rev-2"),
        ("apr-alt", "rev-1"),
    ] {
        let mut b = f.freq(2, a, rev)?;
        b.predecessor_run_id = Some(pred.clone());
        f.deny_conflict(&b).await;
    }
    let mut r2 = f.freq(2, "apr-1", "rev-1")?;
    r2.predecessor_run_id = Some(pred.clone());
    let store = f.engine.run_store(&pred).await?;
    let orig = store.load_snapshot().await?.ok_or("snapshot")?;
    let mut snaps: [_; 4] = std::array::from_fn(|_| orig.clone());
    (snaps[0].rigour, snaps[1].minimum_rigour) = (Rigour::Standard, ST);
    (snaps[2].approval_ref, snaps[3].formal_proof) = (None, Some(alt.clone()));
    for s in snaps {
        store.save_snapshot(&s).await?;
        f.deny_conflict(&r2).await;
        assert_eq!(f.runs().await?, 1);
    }
    store.save_snapshot(&orig).await?;
    f.set_hub_rigour(&pred, "standard")?;
    f.deny_conflict(&r2).await;
    f.set_hub_rigour(&pred, "formal")?;
    let next = f.admit_formal(&r2, "apr-1", &m).await?;
    f.cancel_restart(&next).await?;
    let r3 = f.freq(3, "apr-2", "rev-2")?;
    f.admit_formal(&r3, "apr-2", &alt).await?;
    f.stop().await
}
