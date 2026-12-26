//! Parked missing-inventory restart cleanup, fail-closed boundaries, and
//! restored-inventory recovery with lease fence rotation.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use swarm_checks::{FormalCheck, FormalToolchain, ProjectCheckRegistry};
use swarm_core::{
    controls::Actor,
    ids::RunId,
    ports::{DriverKind, TurnOutcome, TurnRequest, TurnStatus},
    rigour_contract::{ApprovalRef, FormalProofSpec},
    scheduler::RunState,
    types::{Rigour, UsageMetrics},
};
use swarm_drivers::{BoxFuture, DriverError, DriverExecutor, MockDriverExecutor};
use swarm_engine::{
    EngineError, EngineManager, EngineOptions,
    execution::{
        Action, Admission, AdmissionPermit, AdmitRunRequest, AuthenticatedScope, Call, Decisions,
        ExecutionSnapshotRequest, ExecutionState, Pending, Policy, RecoverRunRequest,
        ResourceLifecycle, RunReply,
    },
};
use swarm_store::{
    HubRepoEntry, RunStore,
    execution::{Binding, Reservation},
};
use tempfile::TempDir;
use tokio::sync::{Notify, watch};

use crate::common::{Res, commit_all, git, write};

const ISSUE: &str = "71a29442-b59a-4508-99cf-0865702f6301";
const SH: &str = "#!/bin/sh\nexit 0\n";
const TWO_FAMILIES: &str = "[sandbox]\nmode = \"off\"\n\n\
[models.default]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"claude-sonnet\"\n\n\
[models.roles.verifier]\ndriver = \"acp\"\nprovider = \"antigravity\"\nmodel = \"gemini-pro\"\n";
const TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy)]
enum Mode {
    Block,
    Quota,
}

struct Driver {
    mode: Mode,
    started: AtomicUsize,
    notify: Notify,
}

impl Driver {
    fn new(mode: Mode) -> Arc<Self> {
        Arc::new(Self {
            mode,
            started: AtomicUsize::new(0),
            notify: Notify::new(),
        })
    }
    fn count(&self) -> usize {
        self.started.load(Ordering::SeqCst)
    }
    async fn wait_started(&self, min: usize) -> Res<()> {
        tokio::time::timeout(TIMEOUT, async {
            while self.count() < min {
                self.notify.notified().await;
            }
        })
        .await?;
        Ok(())
    }
}

impl DriverExecutor for Driver {
    fn execute_turn<'a>(
        &'a self,
        _req: &'a TurnRequest,
        _timeout: Duration,
        mut cancel: watch::Receiver<bool>,
    ) -> BoxFuture<'a, Result<TurnOutcome, DriverError>> {
        Box::pin(async move {
            self.started.fetch_add(1, Ordering::SeqCst);
            self.notify.notify_waiters();
            if matches!(self.mode, Mode::Quota) {
                let mut out = MockDriverExecutor::quota_exhausted();
                out.usage.cost_usd = Some(0.01);
                return Ok(out);
            }
            let _ = cancel.wait_for(|c| *c).await;
            Ok(TurnOutcome {
                session_id: None,
                final_text: String::new(),
                status: TurnStatus::Cancelled,
                usage: UsageMetrics::default(),
                error: Some("cancelled".to_owned()),
            })
        })
    }
}

struct ScopedAdmission<'a> {
    engine: &'a EngineManager,
    policy: &'a Policy,
    /// When set, `prepare` deletes `resources.json` and `revalidate` succeeds so
    /// `launch::launch`'s own floor gate is directly exercised without inventory.
    drop_inventory: Option<(PathBuf, AtomicBool)>,
}

impl Admission for ScopedAdmission<'_> {
    fn reserve<'a>(
        &'a self,
        _: &'a AuthenticatedScope,
        r: &'a AdmitRunRequest,
    ) -> Call<'a, AdmissionPermit> {
        Box::pin(async move {
            let key = r.claim_key()?;
            let binding = self
                .engine
                .hub()
                .execution_read(move |rd| rd.by_key(&key))
                .await?
                .ok_or_else(|| EngineError::Conflict("missing claim".into()))?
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
        if self.drop_inventory.is_some() {
            Box::pin(async { Ok(()) })
        } else {
            self.engine.prepare(p)
        }
    }
    fn release<'a>(&'a self, p: &'a AdmissionPermit) -> Call<'a, ()> {
        self.engine.cleanup(p)
    }
}

impl ResourceLifecycle for ScopedAdmission<'_> {
    fn prepare<'a>(&'a self, p: &'a AdmissionPermit) -> Call<'a, ()> {
        if let Some((path, dropped)) = &self.drop_inventory {
            let path = path.clone();
            Box::pin(async move {
                if path.exists() {
                    fs::remove_file(&path)?;
                    dropped.store(true, Ordering::SeqCst);
                }
                Ok(())
            })
        } else {
            self.engine.prepare(p)
        }
    }
    fn cleanup<'a>(&'a self, p: &'a AdmissionPermit) -> Call<'a, ()> {
        self.engine.cleanup(p)
    }
}

fn tla(name: &str) -> FormalProofSpec {
    FormalProofSpec::TlaPair {
        tla_path: format!(".swarm/formal/{name}.tla"),
        cfg_path: format!(".swarm/formal/{name}.cfg"),
    }
}

#[cfg(unix)]
fn chmod(path: &Path, mode: u32) -> Res<()> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}
#[cfg(not(unix))]
fn chmod(_path: &Path, _mode: u32) -> Res<()> {
    Ok(())
}

struct Rig {
    _tmp: TempDir,
    home: PathBuf,
    repo: PathBuf,
    tlc: PathBuf,
    repo_entry: HubRepoEntry,
    base_sha: String,
    driver: Arc<Driver>,
    engine: EngineManager,
}

impl Rig {
    async fn open(base_rigour: &str, mode: Mode) -> Res<Self> {
        let tmp = tempfile::tempdir()?;
        let (repo, home) = (tmp.path().join("repo"), tmp.path().join("hub"));
        fs::create_dir_all(&repo)?;
        fs::create_dir_all(&home)?;
        for cmd in "init -q -b main;config user.name O;config user.email o@e.org;config commit.gpgsign false;config core.autocrlf false;config core.eol lf".split(';') {
            git(&repo, &cmd.split(' ').collect::<Vec<_>>())?;
        }
        let toml = format!("[project]\njigs = [\"sh\"]\nrigour = \"{base_rigour}\"\n");
        for (rel, body) in [
            (".swarm.toml", toml.as_str()),
            (".swarm/jigs/sh/check", SH),
            (".swarm/formal/check", SH),
            (".swarm/formal/Model.tla", "---- MODULE Model ----\n====\n"),
            (".swarm/formal/Model.cfg", "INIT Init\n"),
            ("src/base.txt", "base\n"),
        ] {
            write(&repo, rel, body)?;
        }
        commit_all(&repo, "base")?;
        let base_sha = git(&repo, &["rev-parse", "HEAD"])?;
        let tlc = tmp.path().join("fake-tlc");
        fs::write(&tlc, SH)?;
        chmod(&tlc, 0o755)?;
        fs::write(home.join("config.toml"), TWO_FAMILIES)?;
        let driver = Driver::new(mode);
        let engine = Self::open_engine(&home, &tlc, Arc::clone(&driver)).await?;
        let repo_entry = engine.register_repo(&repo, None).await?;
        Ok(Self {
            _tmp: tmp,
            home,
            repo,
            tlc,
            repo_entry,
            base_sha,
            driver,
            engine,
        })
    }

    async fn open_engine(home: &Path, tlc: &Path, driver: Arc<Driver>) -> Res<EngineManager> {
        let mut reg = ProjectCheckRegistry::new();
        let tc = FormalToolchain {
            tlc: Some(tlc.to_path_buf()),
            ..FormalToolchain::default()
        };
        reg.register(Arc::new(FormalCheck::with_toolchain(tc)))?;
        let mut opts = EngineOptions::new(home);
        opts.available_drivers = Some(vec![DriverKind::ClaudeCli, DriverKind::Acp]);
        opts.spec_test_command = Some(vec!["sh".into(), "-c".into(), "exit 0".into()]);
        opts.mcp_bridge_command = Some(vec!["/bin/false".into()]);
        Ok(EngineManager::open(opts, driver, reg).await?)
    }
    async fn restart(&mut self, mode: Mode) -> Res<()> {
        self.engine.shutdown().await;
        self.driver = Driver::new(mode);
        self.engine = Self::open_engine(&self.home, &self.tlc, Arc::clone(&self.driver)).await?;
        Ok(())
    }
    async fn drop_inv_and_restart(&mut self, mode: Mode) -> Res<Vec<u8>> {
        let saved = fs::read(self.inv_path())?;
        fs::remove_file(self.inv_path())?;
        self.restart(mode).await?;
        Ok(saved)
    }
    fn inv_path(&self) -> PathBuf {
        self.home.join("resources.json")
    }

    fn write_inv(&self, policy: &Policy, approvals: &Value, cap: u32) -> Res<Value> {
        #[cfg(unix)]
        let id = {
            use std::os::unix::fs::MetadataExt as _;
            let m = self.repo.metadata()?;
            (m.dev(), m.ino())
        };
        #[cfg(not(unix))]
        let id = (0_u64, 0_u64);
        let slots = json!({"provider":1,"xcode":0,"simulator":0});
        let rec = json!({"models":["anthropic/claude-sonnet","antigravity/gemini-pro"],
            "owned_paths":["src/**"],"max_cost_usd":10.0,"direct_principal":"dispatcher",
            "private_inbound":"r-in","private_outbound":"r-out"});
        let bundle = json!({"policy":policy,"paths":["."],"slots":slots,"max_cost_usd":10.0,
            "mount":self.repo,"mount_identity":id,"large_build":false,"prerequisites":[],
            "recovery":rec});
        let inv = json!({"capacity":{"provider":cap,"xcode":0,"simulator":0},
            "repos":{self.repo_entry.id.as_str():bundle},"approvals":approvals});
        fs::write(self.inv_path(), inv.to_string())?;
        Ok(bundle)
    }

    fn apr(&self, active: bool) -> Value {
        json!({"apr-1":{"approval_ref":"apr-1","repo_id":self.repo_entry.id,"workspace_id":"ws",
            "policy_version":"v1","base_sha":self.base_sha,"design_revision":"rev-1",
            "design_floor":"formal","formal_proof":tla("Model"),"active":active,
            "require_approval_ref":true}})
    }

    fn policy(min_rigour: Option<&str>, require_approval: bool) -> Res<Policy> {
        let mut raw =
            json!({"policy_version":"v1","max_retries":2,"actions":["retry"],"max_concurrent":1});
        if let Some(floor) = min_rigour {
            raw["minimum_rigour"] = json!(floor);
        }
        if require_approval {
            raw["require_approval_ref"] = json!(true);
        }
        Ok(serde_json::from_value(raw)?)
    }

    fn scope(&self) -> Res<AuthenticatedScope> {
        Ok(AuthenticatedScope {
            workspace_id: "ws".to_owned().try_into()?,
            repo_id: self.repo_entry.id.clone(),
            principal: "dispatcher".into(),
            actions: vec![Action::Retry],
        })
    }

    fn req(&self, attempt: u32, formal: bool, explicit_rigour: bool) -> Res<AdmitRunRequest> {
        let mut raw = json!({"workspace_id":"ws","repo_id":self.repo_entry.id,"issue_uuid":ISSUE,
            "brief_revision":"rev-brief","base_sha":self.base_sha,"attempt":attempt,
            "correlation_id":format!("corr-{attempt}"),"policy_version":"v1",
            "title":"Restart test","goal":"test parked restart"});
        if formal {
            raw["rigour"] = json!(Rigour::Formal);
            raw["approval_ref"] = json!("apr-1");
            raw["design_revision"] = json!("rev-1");
        } else if explicit_rigour {
            raw["rigour"] = json!(Rigour::Standard);
        }
        Ok(serde_json::from_value(raw)?)
    }

    async fn admit(
        &self,
        req: &AdmitRunRequest,
        policy: &Policy,
        bundle: &Value,
    ) -> Result<RunId, EngineError> {
        let scope = self
            .scope()
            .map_err(|e| EngineError::Conflict(e.to_string()))?;
        let guard = ScopedAdmission {
            engine: &self.engine,
            policy,
            drop_inventory: None,
        };
        let reply = self
            .engine
            .admit_run_v1(&scope, req, policy, "scope", bundle, (&guard, &self.engine))
            .await?;
        assert_ne!(reply.state, ExecutionState::Held);
        Ok(reply.run_id)
    }

    async fn admit_and_pause(&self, formal: bool) -> Res<(Policy, Value, RunId, Binding)> {
        let policy = Self::policy(Some("standard"), formal)?;
        let aprs = if formal { self.apr(true) } else { json!({}) };
        let bundle = self.write_inv(&policy, &aprs, 1)?;
        let id = self
            .admit(&self.req(1, formal, true)?, &policy, &bundle)
            .await?;
        self.driver.wait_started(1).await?;
        let binding = self.binding(&id).await?;
        self.engine.pause_run(&id, Actor::Owner).await?;
        Ok((policy, bundle, id, binding))
    }

    async fn admit_quota_formal(&self) -> Res<(Policy, AdmitRunRequest, RunId, Binding, Pending)> {
        let policy = Self::policy(Some("standard"), true)?;
        let bundle = self.write_inv(&policy, &self.apr(true), 1)?;
        let req = self.req(1, true, true)?;
        let id = self.admit(&req, &policy, &bundle).await?;
        let pending = self.wait_paused_card(&id).await?;
        let binding = self.binding(&id).await?;
        Ok((policy, req, id, binding, pending))
    }

    async fn binding(&self, id: &RunId) -> Res<Binding> {
        let run_id = id.clone();
        Ok(self
            .engine
            .hub()
            .execution_read(move |r| r.by_run(&run_id))
            .await?
            .ok_or("missing binding")?
            .binding)
    }

    async fn owner(&self, id: &RunId) -> Res<Option<Reservation>> {
        Ok(self.engine.hub().scoped_owner(id.clone()).await?)
    }
    async fn resume(&self, id: &RunId) -> Result<(), EngineError> {
        self.engine.resume_run(id, Actor::Owner).await
    }
    async fn recover(&self, req: &RecoverRunRequest) -> Result<RunReply, EngineError> {
        let scope = self
            .scope()
            .map_err(|e| EngineError::Conflict(e.to_string()))?;
        self.engine.recover_run_v1(&scope, req).await
    }
    /// True iff `id` is live in `EngineManager::runs` (`restore_paused_scope`
    /// short-circuits `Ok(())` when present, and fails closed on `|| false`).
    async fn is_registered(&self, binding: &Binding) -> Res<bool> {
        let _ = self.engine.list_runs(None).await?;
        Ok(self
            .engine
            .restore_paused_scope(binding, || false)
            .await
            .is_ok())
    }

    async fn wait_released(&self, id: &RunId) -> Res<()> {
        tokio::time::timeout(TIMEOUT, async {
            while self.engine.hub().scoped_owner(id.clone()).await?.is_some() {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            Ok::<_, swarm_store::StoreError>(())
        })
        .await??;
        Ok(())
    }

    async fn wait_paused_card(&self, id: &RunId) -> Res<Pending> {
        tokio::time::timeout(TIMEOUT, async {
            loop {
                let s = self.engine.snapshot(id).await?;
                if s.state == RunState::Paused && s.pending_card().is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            Ok::<_, EngineError>(())
        })
        .await??;
        let binding = self.binding(id).await?;
        let context = serde_json::from_value(binding.identity.clone())?;
        let snap_req = ExecutionSnapshotRequest {
            context,
            run_id: id.clone(),
        };
        let pending = self
            .engine
            .execution_snapshot_v1(&snap_req)
            .await?
            .decisions
            .into_iter()
            .next()
            .ok_or("missing card")?;
        self.engine.issue(&binding, pending.clone()).await?;
        Ok(pending)
    }
}

fn recover_req(
    req: &AdmitRunRequest,
    id: &RunId,
    rid: &str,
    p: &Pending,
) -> Res<RecoverRunRequest> {
    Ok(RecoverRunRequest {
        context: req.context.clone(),
        run_id: id.clone(),
        request_id: rid.to_owned().try_into()?,
        decision_id: p.decision_id.clone(),
        action: p.action,
        revision: p.revision.clone(),
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parked_scoped_restart_without_inventory_allows_owner_cancel_cleanup() -> Res<()> {
    for formal in [false, true] {
        let mut rig = Rig::open("standard", Mode::Block).await?;
        let (policy, bundle, id, binding) = rig.admit_and_pause(formal).await?;
        assert!(binding.policy.get("rigour_binding").is_some());
        assert_eq!(rig.engine.snapshot(&id).await?.state, RunState::Paused);
        assert!(rig.owner(&id).await?.is_some());

        let saved = rig.drop_inv_and_restart(Mode::Block).await?;
        assert!(
            rig.is_registered(&binding).await?,
            "parked run (formal={formal}) must register in EngineManager::runs"
        );
        assert_eq!(rig.engine.snapshot(&id).await?.state, RunState::Paused);

        rig.engine.cancel_run(&id, Actor::Owner).await?;
        rig.wait_released(&id).await?;
        assert_eq!(rig.engine.snapshot(&id).await?.state, RunState::Cancelled);
        assert_eq!(rig.engine.get_run(&id).await?.state, RunState::Cancelled);
        assert_eq!(rig.driver.count(), 0);

        fs::write(rig.inv_path(), saved)?;
        assert_ne!(
            rig.admit(&rig.req(2, formal, true)?, &policy, &bundle)
                .await?,
            id
        );
        rig.engine.shutdown().await;
    }
    Ok(())
}

async fn check_parked_and_invalid_restarts() -> Res<()> {
    // 1. Parked Formal restart without inventory blocks resume_run, issue, and recover_run_v1.
    let mut rig = Rig::open("standard", Mode::Quota).await?;
    let (fpol, freq, fid, fbinding, pending) = rig.admit_quota_formal().await?;
    let saved = rig.drop_inv_and_restart(Mode::Quota).await?;
    assert!(rig.is_registered(&fbinding).await?);
    assert!(rig.resume(&fid).await.is_err());
    assert!(rig.engine.issue(&fbinding, pending.clone()).await.is_err());
    let rreq = recover_req(
        &freq,
        &fid,
        "12345678-1234-4321-8123-123456789abc",
        &pending,
    )?;
    assert!(rig.recover(&rreq).await.is_err());
    assert_eq!(rig.engine.snapshot(&fid).await?.state, RunState::Paused);
    assert_eq!(rig.driver.count(), 0);

    // 2. Present-but-changed, revoked, and corrupt resources.json fail closed on restart.
    let mut changed = fpol.clone();
    changed.max_retries = 9;
    let _ = rig.write_inv(&changed, &rig.apr(true), 1)?;
    rig.restart(Mode::Quota).await?;
    assert!(!rig.is_registered(&fbinding).await?);

    let _ = rig.write_inv(&fpol, &rig.apr(false), 1)?;
    rig.restart(Mode::Quota).await?;
    assert!(!rig.is_registered(&fbinding).await?);

    fs::write(rig.inv_path(), b"{corrupt json")?;
    rig.restart(Mode::Quota).await?;
    assert!(!rig.is_registered(&fbinding).await?);

    // 3. Tampered snapshots fail closed on missing-inventory parked restart.
    fs::remove_file(rig.inv_path())?;
    let store = RunStore::open(rig.home.join("runs").join(fid.as_str()).join("run.db")).await?;
    let orig = store.load_snapshot().await?.ok_or("orig snap")?;
    let mut bad = [orig.clone(), orig.clone(), orig.clone()];
    (bad[0].rigour, bad[1].approval_ref, bad[2].formal_proof) = (Rigour::Standard, None, None);
    for tampered in bad {
        store.save_snapshot(&tampered).await?;
        rig.restart(Mode::Quota).await?;
        assert!(!rig.is_registered(&fbinding).await?);
    }
    store.save_snapshot(&orig).await?;
    rig.restart(Mode::Quota).await?;
    assert!(rig.is_registered(&fbinding).await?);
    fs::write(rig.inv_path(), saved)?;
    rig.engine.shutdown().await;
    Ok(())
}

async fn check_launch_active_and_floor_blocks() -> Res<()> {
    // 4. Fresh scoped launches (admit_run_v1 and launch::launch) fail closed without inventory.
    let lrig = Rig::open("standard", Mode::Block).await?;
    let spol = Rig::policy(Some("standard"), false)?;
    let sbundle = lrig.write_inv(&spol, &json!({}), 2)?;
    let saved_s = fs::read(lrig.inv_path())?;
    fs::remove_file(lrig.inv_path())?;
    assert!(
        lrig.admit(&lrig.req(1, false, true)?, &spol, &sbundle)
            .await
            .is_err()
    );

    fs::write(lrig.inv_path(), saved_s)?;
    let hook = ScopedAdmission {
        engine: &lrig.engine,
        policy: &spol,
        drop_inventory: Some((lrig.inv_path(), AtomicBool::new(false))),
    };
    let res = lrig
        .engine
        .admit_run_v1(
            &lrig.scope()?,
            &lrig.req(2, false, true)?,
            &spol,
            "scope",
            &sbundle,
            (&hook, &hook),
        )
        .await;
    let dropped = hook
        .drop_inventory
        .as_ref()
        .is_some_and(|(_, f)| f.load(Ordering::SeqCst));
    assert!(dropped && res.is_err());
    assert_eq!(lrig.engine.list_runs(None).await?.len(), 0);
    assert!(!lrig.engine.options().workspace_root.path().exists());
    lrig.engine.shutdown().await;

    // 5. Active (non-paused) restart fails closed when resources.json is absent.
    let mut arig = Rig::open("standard", Mode::Block).await?;
    let apol = Rig::policy(Some("standard"), false)?;
    let abundle = arig.write_inv(&apol, &json!({}), 1)?;
    let aid = arig
        .admit(&arig.req(1, false, true)?, &apol, &abundle)
        .await?;
    arig.driver.wait_started(1).await?;
    let abinding = arig.binding(&aid).await?;
    assert_eq!(arig.engine.snapshot(&aid).await?.state, RunState::Planning);
    let _ = arig.drop_inv_and_restart(Mode::Block).await?;
    assert!(!arig.is_registered(&abinding).await?);
    assert_eq!(arig.driver.count(), 0);
    arig.engine.shutdown().await;

    // 6. Tightened Hub secrets.json floor fails closed on missing-inventory parked restart.
    let mut hrig = Rig::open("standard", Mode::Block).await?;
    let (_, _, _, hbinding) = hrig.admit_and_pause(false).await?;
    let sec = hrig.home.join("secrets.json");
    let tight = json!({"enabled":true,"repo_id":hrig.repo_entry.id,
        "policy":Rig::policy(Some("formal"),false)?});
    fs::write(&sec, tight.to_string())?;
    chmod(&sec, 0o600)?;
    let _ = hrig.drop_inv_and_restart(Mode::Block).await?;
    assert!(!hrig.is_registered(&hbinding).await?);
    fs::remove_file(&sec)?;
    hrig.restart(Mode::Block).await?;
    assert!(hrig.is_registered(&hbinding).await?);
    hrig.engine.shutdown().await;

    // 7. Tightened base .swarm.toml floor fails closed even if DB/snapshot claim Standard.
    let mut brig = Rig::open("formal", Mode::Block).await?;
    let (_, _, bid, bbinding) = brig.admit_and_pause(true).await?;
    let _ = brig.drop_inv_and_restart(Mode::Block).await?;
    assert!(brig.is_registered(&bbinding).await?);
    brig.engine.shutdown().await;

    let mut down = bbinding.policy.clone();
    down["policy"] = serde_json::to_value(Rig::policy(None, false)?)?;
    down["rigour_binding"] = json!({"minimum_rigour":"standard","actual_rigour":"standard"});
    let conn = rusqlite::Connection::open(brig.home.join("hub.db"))?;
    conn.execute(
        "UPDATE runs SET rigour = 'standard' WHERE id = ?1",
        [bid.as_str()],
    )?;
    conn.execute(
        "UPDATE execution_claims SET policy_json = ?1 WHERE run_id = ?2",
        [down.to_string(), bid.to_string()],
    )?;
    drop(conn);
    let bstore = RunStore::open(brig.home.join("runs").join(bid.as_str()).join("run.db")).await?;
    let mut bsnap = bstore.load_snapshot().await?.ok_or("base snap")?;
    (bsnap.rigour, bsnap.minimum_rigour) = (Rigour::Standard, Some(Rigour::Standard));
    (bsnap.approval_ref, bsnap.formal_proof) = (None, None);
    bstore.save_snapshot(&bsnap).await?;
    brig.restart(Mode::Block).await?;
    assert!(!brig.is_registered(&brig.binding(&bid).await?).await?);
    brig.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn missing_inventory_blocks_dispatch_launch_active_restart_and_invalid_restart() -> Res<()> {
    Box::pin(check_parked_and_invalid_restarts()).await?;
    Box::pin(check_launch_active_and_floor_blocks()).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restored_inventory_resumes_and_recovers_parked_run_with_fence_rotation() -> Res<()> {
    // 1. Owner resume_run after restoring resources.json without another restart.
    let mut rig = Rig::open("standard", Mode::Block).await?;
    let (policy, _, id, binding) = rig.admit_and_pause(true).await?;
    let prior = rig.owner(&id).await?.ok_or("prior lease")?;
    let valid = rig.drop_inv_and_restart(Mode::Block).await?;
    assert!(rig.is_registered(&binding).await?);
    assert!(rig.resume(&id).await.is_err());

    let _ = rig.write_inv(&policy, &rig.apr(false), 1)?;
    assert!(rig.resume(&id).await.is_err());
    assert_eq!(rig.driver.count(), 0);

    fs::write(rig.inv_path(), &valid)?;
    rig.resume(&id).await?;
    rig.driver.wait_started(1).await?;
    let next = rig.owner(&id).await?.ok_or("rotated lease")?;
    crate::assert_fence_rotated(prior.fence, next.fence);
    let snap = rig.engine.snapshot(&id).await?;
    assert_eq!(
        (snap.rigour, snap.minimum_rigour),
        (Rigour::Formal, Some(Rigour::Formal))
    );
    assert_eq!(
        snap.approval_ref.as_ref().map(ApprovalRef::as_str),
        Some("apr-1")
    );
    assert_eq!(snap.formal_proof, Some(tla("Model")));
    rig.engine.shutdown().await;

    // 2. Parked recovery (recover_run_v1) after restoring resources.json without another restart.
    let mut rec = Rig::open("standard", Mode::Quota).await?;
    let (rpol, rreq, rid, rbinding, pending) = rec.admit_quota_formal().await?;
    let prior_rec = rec.owner(&rid).await?.ok_or("prior recovery lease")?;

    let valid_rec = rec.drop_inv_and_restart(Mode::Quota).await?;
    assert!(rec.is_registered(&rbinding).await?);
    let recover = recover_req(
        &rreq,
        &rid,
        "22345678-1234-4321-8123-123456789abc",
        &pending,
    )?;
    assert!(rec.recover(&recover).await.is_err());

    let _ = rec.write_inv(&rpol, &rec.apr(false), 1)?;
    assert!(rec.recover(&recover).await.is_err());
    assert_eq!(rec.driver.count(), 0);

    fs::write(rec.inv_path(), valid_rec)?;
    assert_eq!(rec.recover(&recover).await?.run_id, rid);
    rec.driver.wait_started(1).await?;
    let next_rec = rec.owner(&rid).await?.ok_or("rotated")?;
    crate::assert_fence_rotated(prior_rec.fence, next_rec.fence);
    assert_eq!(rec.engine.snapshot(&rid).await?.rigour, Rigour::Formal);
    rec.engine.shutdown().await;
    Ok(())
}

async fn admit_legacy_standard(
    rig: &Rig,
    attempt: u32,
    policy: &Policy,
    bundle: &Value,
) -> Res<(RunId, Binding)> {
    let req = rig.req(attempt, false, false)?;
    let run_id = RunId::parse(&format!("run-legacy-{attempt}"))?;
    let binding = Binding {
        claim_key: req.claim_key()?,
        run_id: run_id.clone(),
        identity: serde_json::to_value(&req.context)?,
        policy: json!({"title":req.title,"goal":req.goal,"policy":policy,
            "resource":"scope","prerequisites":bundle,"recovery":bundle["recovery"]}),
    };
    let hub = rig.engine.hub();
    let (b, _) = hub.claim_admission(binding).await?;
    hub.execution_write(move |w| {
        w.update(&b, |s| {
            s.outcomes.insert("admission:denied".into(), json!(true));
            Ok(())
        })
    })
    .await?;
    assert_eq!(rig.admit(&req, policy, bundle).await?, run_id);
    rig.driver.wait_started(1).await?;
    rig.engine.pause_run(&run_id, Actor::Owner).await?;
    let stored = rig.binding(&run_id).await?;
    assert!(stored.policy.get("rigour_binding").is_none());
    Ok((run_id, stored))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn legacy_standard_parked_restart_preserves_cleanup_and_restored_recovery() -> Res<()> {
    let mut rig = Rig::open("standard", Mode::Block).await?;
    let policy = Rig::policy(None, false)?;
    let bundle = rig.write_inv(&policy, &json!({}), 1)?;
    let (id, binding) = admit_legacy_standard(&rig, 1, &policy, &bundle).await?;

    let saved = rig.drop_inv_and_restart(Mode::Block).await?;
    assert!(rig.is_registered(&binding).await?);
    assert!(rig.resume(&id).await.is_err());
    rig.engine.cancel_run(&id, Actor::Owner).await?;
    rig.wait_released(&id).await?;
    assert_eq!(rig.engine.snapshot(&id).await?.state, RunState::Cancelled);

    fs::write(rig.inv_path(), &saved)?;
    let (id2, binding2) = admit_legacy_standard(&rig, 2, &policy, &bundle).await?;
    let prior = rig.owner(&id2).await?.ok_or("legacy prior lease")?;

    let _ = rig.drop_inv_and_restart(Mode::Block).await?;
    assert!(rig.is_registered(&binding2).await?);
    assert!(rig.resume(&id2).await.is_err());

    fs::write(rig.inv_path(), saved)?;
    rig.resume(&id2).await?;
    rig.driver.wait_started(1).await?;
    let next = rig.owner(&id2).await?.ok_or("legacy rotated")?;
    crate::assert_fence_rotated(prior.fence, next.fence);
    assert_eq!(rig.engine.snapshot(&id2).await?.rigour, Rigour::Standard);
    rig.engine.shutdown().await;
    Ok(())
}
