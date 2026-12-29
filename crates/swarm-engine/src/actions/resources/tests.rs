use super::{Binding, Bundle, File, HubStore, Path, dispatch, guard};
use crate::execution::{
    Admission, AdmissionPermit, AdmitRunRequest as AdmitReq, AuthenticatedScope as AuthScope, Call,
    ResourceLifecycle,
};
use crate::launch::{LaunchRequest, LaunchSpec};
use crate::{EngineError, EngineManager, EngineOptions, context::Msg, runtime::RunRuntime};
use fs4::fs_std::FileExt as _;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::{collections::BTreeSet, fs, sync::Arc};
use swarm_checks::{FormalCheck, FormalToolchain, ProjectCheckRegistry};
use swarm_core::rigour_contract::{ApprovalRef, BoundRigourMetadata, FormalProofSpec};
use swarm_core::scheduler::{RunSnapshot, RunState};
use swarm_core::{controls::Actor, ids::RunId, ports::DriverKind, types::Rigour};
use swarm_drivers::{DriverError, MockDriverExecutor};
use swarm_store::{HubRepoEntry, HubRunEntry, RunStore, execution::Reservation};
type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn policy() -> Value {
    json!({"policy_version":"v1","max_retries":1,"actions":[],"max_concurrent":5})
}
fn demand(home: &Path, path: &Path) -> TestResult<Value> {
    let meta = home.metadata()?;
    if !meta.is_dir() {
        return Err("resource mount must be a directory".into());
    }
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt as _;
        (meta.dev(), meta.ino())
    };
    #[cfg(not(unix))]
    let identity = (0, 0);
    Ok(
        json!({"policy":policy(),"slots":{"provider":1,"xcode":1,"simulator":1},
        "paths":[path],"mount":home,"mount_identity":identity,"max_cost_usd":10.0,"large_build":false,"prerequisites":[]}),
    )
}
#[test]
fn demand_requires_mount_directory() -> TestResult {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let mount = home.join("mount");
    assert!(demand(&mount, home).is_err());
    fs::write(&mount, "")?;
    assert!(demand(&mount, home).is_err());
    fs::remove_file(&mount)?;
    fs::create_dir(&mount)?;
    let bundle: Bundle = serde_json::from_value(demand(&mount, home)?)?;
    assert_eq!(bundle.mount, mount);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let meta = mount.metadata()?;
        assert_eq!(bundle.mount_identity, (meta.dev(), meta.ino()));
    }
    #[cfg(not(unix))]
    assert_eq!(bundle.mount_identity, (0, 0));
    Ok(())
}
fn inventory(home: &Path, repos: Value) -> TestResult<Value> {
    let mut config = json!({"capacity":{"xcode":4,"simulator":4,"provider":4}});
    config["repos"] = repos;
    write(home, &config)?;
    Ok(config)
}
fn write(home: &Path, config: &Value) -> TestResult {
    fs::write(home.join("resources.json"), serde_json::to_vec(config)?)?;
    Ok(())
}
async fn claim(hub: &HubStore, repo: &str, path: &Path, base: &str) -> TestResult<Binding> {
    let entry: HubRepoEntry = serde_json::from_value(
        json!({"id":repo,"name":repo,"path":path,"default_base_branch":"main","github_enabled":false,"created_at_utc":"now"}),
    )?;
    hub.register_repo(&entry).await?;
    let b = Binding {
        claim_key: repo.into(),
        run_id: serde_json::from_value(json!(format!("run-{repo}")))?,
        identity: json!({"repo_id":repo,"base_sha":base,"workspace_id":"ws","issue_uuid":"71a29442-b59a-4508-99cf-0865702f6301","brief_revision":"b","attempt":1,"correlation_id":"c","policy_version":"v1"}),
        policy: policy(),
    };
    let copy = b.clone();
    hub.execution_write(move |w| {
        w.claim(&copy, &swarm_store::execution::ExecutionState::default())
    })
    .await?;
    Ok(b)
}
#[cfg(unix)]
async fn state(hub: &HubStore, b: &Binding, state: &'static str) -> TestResult {
    let copy = b.clone();
    hub.execution_write(move |w| {
        w.update(&copy, |s| {
            s.projection = json!({"state":state});
            Ok(())
        })
    })
    .await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn overlapping_paths_pause_and_release() -> TestResult {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let hub = HubStore::open(home.join("hub.db")).await?;
    let a = home.join("src");
    let b = a.join("nested");
    let c = home.join("src2");
    fs::create_dir_all(&b)?;
    fs::create_dir(&c)?;
    let alias = home.join("alias");
    std::os::unix::fs::symlink(&a, &alias)?;
    let sha = "a".repeat(40);
    let first = claim(&hub, "first", &a, &sha).await?;
    let second = claim(&hub, "second", &b, &sha).await?;
    let third = claim(&hub, "third", &c, &sha).await?;
    inventory(
        home,
        json!({"first":demand(home,&alias)?,"second":demand(home,&b)?,"third":demand(home,&c)?}),
    )?;
    let (left, right) = tokio::join!(
        guard(&hub, home, &first, None, false),
        guard(&hub, home, &second, None, false)
    );
    assert_ne!(left.is_ok(), right.is_ok());
    let (winner, loser, lease) = if let Ok((lease, _)) = left {
        (&first, &second, lease)
    } else {
        (&second, &first, right?.0)
    };
    assert_eq!(hub.scoped_owner(loser.run_id.clone()).await?, None);
    state(&hub, winner, "paused").await?;
    let (rotated, _) = guard(&hub, home, winner, Some(lease.clone()), true).await?;
    assert!(rotated.fence > lease.fence);
    assert!(
        guard(&hub, home, winner, Some(lease.clone()), false)
            .await
            .is_err()
    );
    assert!(hub.finish_resources(lease).await.is_err());
    let lease = rotated;
    assert!(hub.finish_resources(lease.clone()).await.is_err());
    assert!(guard(&hub, home, loser, None, false).await.is_err());
    let mut cfg: Value = serde_json::from_slice(&fs::read(home.join("resources.json"))?)?;
    for slot in ["xcode", "simulator", "provider"] {
        cfg["capacity"][slot] = json!(1);
        write(home, &cfg)?;
        assert!(guard(&hub, home, &third, None, false).await.is_err());
        cfg["capacity"][slot] = json!(4);
    }
    write(home, &cfg)?;
    let (independent, _) = guard(&hub, home, &third, None, false).await?;
    state(&hub, winner, "completed").await?;
    hub.finish_resources(lease).await?;
    let (replacement, _) = guard(&hub, home, loser, None, false).await?;
    assert_eq!(replacement.run_id, loser.run_id);
    assert_eq!(hub.scoped_owner(winner.run_id.clone()).await?, None);
    assert_eq!(
        hub.scoped_owner(third.run_id.clone()).await?,
        Some(independent)
    );
    Ok(())
}

#[tokio::test]
async fn capacity_disk_mount_budget_and_lock() -> TestResult {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let hub = HubStore::open(home.join("hub.db")).await?;
    let b = claim(&hub, "repo", home, &"a".repeat(40)).await?;
    let mut req = demand(home, home)?;
    #[cfg(unix)]
    {
        let mut unmounted = req.clone();
        unmounted["mount_identity"] = json!([0, 0]);
        inventory(home, json!({"repo":unmounted}))?;
        assert!(guard(&hub, home, &b, None, false).await.is_err());
        assert!(hub.scoped_owner(b.run_id.clone()).await?.is_none());
    }
    let lock = home.join("lock");
    let file = File::create(&lock)?;
    req["build_lock"] = json!(lock);
    let config = inventory(home, json!({"repo":req}))?;
    assert!(file.try_lock_exclusive()?);
    assert!(guard(&hub, home, &b, None, false).await.is_err());
    assert_eq!(hub.scoped_owner(b.run_id.clone()).await?, None);
    fs4::fs_std::FileExt::unlock(&file)?;
    let (lease, handle) = guard(&hub, home, &b, None, false).await?;
    assert!(!file.try_lock_exclusive()?);
    drop(handle);
    let renew = || guard(&hub, home, &b, Some(lease.clone()), false);
    for slot in ["provider", "simulator", "xcode"] {
        let mut bad = config.clone();
        bad["capacity"][slot] = json!(0);
        write(home, &bad)?;
        assert!(renew().await.is_err());
    }
    let mut bad = config.clone();
    bad["capacity"]
        .as_object_mut()
        .ok_or("capacity")?
        .remove("provider");
    write(home, &bad)?;
    assert!(renew().await.is_err());
    for (key, value) in [
        ("mount", json!(home.join("missing"))),
        ("max_cost_usd", json!(0)),
    ] {
        let mut bad = config.clone();
        bad["repos"]["repo"][key] = value;
        write(home, &bad)?;
        assert!(renew().await.is_err());
    }
    write(home, &config)?;
    assert!(file.try_lock_exclusive()?);
    assert!(renew().await.is_err());
    fs4::fs_std::FileExt::unlock(&file)?;
    drop(file);
    renew().await?;
    let run: swarm_store::HubRunEntry = serde_json::from_value(json!({
        "id":b.run_id,"repo_id":"repo","title":"test","goal":"build","rigour":"standard",
        "state":"running","base_branch":"main","base_sha":b.identity["base_sha"],
        "run_branch":"build","run_root_path":home,"max_cost_usd":5.0,"max_turns_per_worker":10,
        "total_input_tokens":10,"total_output_tokens":10,"total_cost_usd":5.0,
        "created_at_utc":"now","updated_at_utc":"now"
    }))?;
    hub.create_run(&run).await?;
    assert!(renew().await.is_err());
    hub.update_run_budget(&b.run_id, Some(6.0), 10, "later")
        .await?;
    renew().await?;

    assert!(hub.retain_paused_resources(lease.clone()).await.is_err());
    hub.update_run_state(&b.run_id, RunState::Paused, "paused")
        .await?;
    hub.retain_paused_resources(lease.clone()).await?;
    let parked = hub
        .scoped_owner(b.run_id.clone())
        .await?
        .ok_or("missing parked lease")?;
    hub.execution_write(move |w| w.revalidate(&parked, chrono::Utc::now().timestamp_millis()))
        .await?;
    assert!(hub.finish_resources(lease.clone()).await.is_err());
    hub.update_run_state(&b.run_id, RunState::Running, "resume")
        .await?;
    renew().await?;
    let mut bundle: Bundle = serde_json::from_value(req)?;
    bundle.large_build = true;
    assert!(bundle.preflight(home, |_| Ok(49_999_999_999)).is_err());
    bundle.preflight(home, |_| Ok(50_000_000_000))?;
    Ok(())
}

fn git(root: &Path, args: &[&str]) -> TestResult<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8(out.stdout)?.trim().into())
}

// Import a tiny standalone landed branch without using the workspace index.
fn landed(root: &Path, files: &[(&str, &str)]) -> TestResult<String> {
    use std::{
        io::Write as _,
        process::{Command, Stdio},
    };
    fs::create_dir(root)?;
    git(root, &["init", "-b", "main"])?;
    let mut child = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().ok_or("stdin")?;
    writeln!(
        input,
        "commit refs/heads/main\ncommitter Test <test@example.com> 1700000000 +0000\ndata 4\ntest"
    )?;
    for (path, data) in files {
        writeln!(input, "M 100644 inline {path}\ndata {}\n{data}", data.len())?;
    }
    drop(input);
    assert!(child.wait()?.success());
    git(root, &["reset", "--hard", "HEAD"])?;
    git(root, &["rev-parse", "HEAD"])
}

#[tokio::test]
async fn landed_evidence_and_pin_must_stay_current() -> TestResult {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let hub = HubStore::open(home.join("hub.db")).await?;
    let prod = home.join("producer");
    let consumer = home.join("consumer");
    let sha = landed(&prod, &[("contract", "v1"), ("fixture", "example")])?;
    let hash = git(&prod, &["rev-parse", "HEAD:fixture"])?;
    let proof = json!({"producer":"producer","sha":sha,"contract":"contract","version":"v1","fixtures":{"fixture":hash},"pin":"pin"});
    let base = landed(&consumer, &[("pin", &proof.to_string())])?;
    claim(&hub, "producer", &prod, &sha).await?;
    let b = claim(&hub, "consumer", &consumer, &base).await?;
    let mut req = demand(home, &consumer)?;
    req["prerequisites"] = json!([proof]);
    let mut config = inventory(home, json!({"consumer":req}))?;
    for path in [prod.join("fixture"), consumer.join("pin")] {
        let original = fs::read(&path)?;
        fs::write(&path, "changed before admission")?;
        assert!(guard(&hub, home, &b, None, false).await.is_err());
        assert_eq!(hub.scoped_owner(b.run_id.clone()).await?, None);
        fs::write(path, original)?;
    }
    let lease = guard(&hub, home, &b, None, false).await?.0;
    let renew = || guard(&hub, home, &b, Some(lease.clone()), false);
    for path in [
        prod.join("contract"),
        prod.join("fixture"),
        consumer.join("pin"),
    ] {
        let orig = fs::read(&path)?;
        fs::write(&path, "changed")?;
        assert!(renew().await.is_err());
        fs::write(&path, orig)?;
        renew().await?;
    }
    config["repos"]["consumer"]["policy"]["max_retries"] = json!(2);
    write(home, &config)?;
    assert!(renew().await.is_err());
    config["repos"]["consumer"]["policy"] = policy();
    write(home, &config)?;
    renew().await?;
    // A new landed tip with the same tree invalidates the old proof.
    let tree = git(&prod, &["rev-parse", "HEAD^{tree}"])?;
    let new_tip = git(
        &prod,
        &[
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@example.com",
            "commit-tree",
            &tree,
            "-p",
            &sha,
            "-m",
            "new",
        ],
    )?;
    git(&prod, &["update-ref", "refs/heads/main", &new_tip])?;
    assert!(renew().await.is_err());
    Ok(())
}

const MODELS: &[(&str, &str)] = &[
    (".swarm/formal/Model.tla", "---- MODULE Model ----\n====\n"),
    (".swarm/formal/Model.cfg", "INIT Init\n"),
];
const SCRIPT: &[(&str, &str)] = &[(".swarm/formal/check", "#!/bin/sh\nexit 0\n")];
const BASE_CFG: &str = "[sandbox]\nmode=\"off\"\n[models.default]\ndriver=\"claude_cli\"\nprovider=\"anthropic\"\nmodel=\"claude-sonnet\"\n";
const VER_CFG: &str =
    "[models.roles.verifier]\ndriver=\"acp\"\nprovider=\"antigravity\"\nmodel=\"gemini-pro\"\n";

#[cfg(unix)]
fn chmod(p: &Path, m: u32) -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;
    Ok(fs::set_permissions(p, fs::Permissions::from_mode(m))?)
}
#[cfg(not(unix))]
#[allow(clippy::unnecessary_wraps, reason = "matches unix signature")]
fn chmod(_: &Path, _: u32) -> TestResult {
    Ok(())
}

struct Rig {
    _dir: tempfile::TempDir,
    repo: HubRepoEntry,
    sha: String,
    eng: EngineManager,
}
type FormalFixture = (Value, Value, Value, AdmissionPermit);
impl Rig {
    async fn new(r: Option<&str>, ex: &[(&str, &str)], c: (bool, bool, bool)) -> TestResult<Self> {
        let ((tlc, two, cmd), dir) = (c, tempfile::tempdir()?);
        let (home, rp) = (dir.path().join("hub"), dir.path().join("repo"));
        fs::create_dir_all(&home)?;
        let rline = r.map_or(String::new(), |v| format!("rigour=\"{v}\"\n"));
        let toml = format!("[project]\njigs=[\"sh\"]\n{rline}");
        let sh = "#!/bin/sh\nexit 0\n";
        let mut files = vec![(".swarm.toml", toml.as_str()), (".swarm/jigs/sh/check", sh)];
        files.extend_from_slice(ex);
        let sha = landed(&rp, &files)?;
        let ver = if two { VER_CFG } else { "" };
        fs::write(home.join("config.toml"), format!("{BASE_CFG}{ver}"))?;
        let mut tc = FormalToolchain::default();
        if tlc {
            let p = dir.path().join("fake-tlc");
            fs::write(&p, sh)?;
            chmod(&p, 0o755)?;
            tc.tlc = Some(p);
        }
        let mut checks = ProjectCheckRegistry::new();
        checks.register(Arc::new(FormalCheck::with_toolchain(tc)))?;
        let mut opts = EngineOptions::new(&home);
        opts.available_drivers =
            Some(vec![DriverKind::ClaudeCli, DriverKind::Acp][..=usize::from(two)].to_vec());
        opts.spec_test_command = cmd.then(|| vec!["sh".into(), "-c".into(), "exit 0".into()]);
        opts.mcp_bridge_command = Some(vec!["/bin/false".into()]);
        opts.resume_runs = false;
        let drv = Arc::new(MockDriverExecutor::with_handler(|_| {
            Err(DriverError::Protocol("hold".into()))
        }));
        let eng = EngineManager::open(opts, drv, checks).await?;
        let repo = eng.register_repo(&rp, None).await?;
        Ok(Self {
            _dir: dir,
            repo,
            sha,
            eng,
        })
    }
    fn spec(&self, rigour: Rigour) -> LaunchSpec {
        LaunchSpec {
            repo_id: self.repo.id.clone(),
            title: "t".into(),
            goal: "g".into(),
            rigour,
            max_cost_usd: None,
            opt_in_flags: BTreeSet::new(),
            models: None,
        }
    }
    fn res(&self, p: &Value, aprs: Value) -> TestResult<(Value, Value)> {
        let mut b = demand(Path::new(&self.repo.path), Path::new("."))?;
        (b["policy"], b["slots"]) = (p.clone(), json!({"provider":1,"xcode":0,"simulator":0}));
        let mut cfg = json!({"capacity":{"xcode":4,"simulator":4,"provider":4},"repos":{self.repo.id.as_str():b}});
        cfg["approvals"] = aprs;
        write(&self.eng.shared.opts.hub_home, &cfg)?;
        Ok((b, cfg))
    }
    fn apr(&self, id: &str, ws: Option<&str>, pf: Option<&FormalProofSpec>, act: bool) -> Value {
        json!({"approval_ref":id,"repo_id":self.repo.id.as_str(),"workspace_id":ws,"policy_version":"v1","base_sha":self.sha,"design_revision":"rev-1","design_floor":"formal","formal_proof":pf,"active":act,"require_approval_ref":true})
    }
    fn permit(&self, id: &str, p: &Value, pre: &Value, bnd: Value) -> TestResult<AdmissionPermit> {
        let ctx = json!({"workspace_id":"ws","repo_id":self.repo.id.as_str(),"issue_uuid":"71a29442-b59a-4508-99cf-0865702f6301","brief_revision":"b1","base_sha":self.sha,"attempt":1,"correlation_id":"c1","policy_version":"v1"});
        let run_id = RunId::parse(id)?;
        let raw_b = json!({"claim_key":format!("claim-{run_id}"),"run_id":run_id,"identity":ctx,"policy":{"resource":"scope","policy":p,"prerequisites":pre}});
        let mut binding: Binding = serde_json::from_value(raw_b)?;
        binding.set_rigour_binding(&serde_json::from_value::<BoundRigourMetadata>(bnd)?)?;
        let reservation = Reservation {
            resource: format!("scope:{run_id}"),
            run_id,
            fence: 1,
            expires_at: chrono::Utc::now().timestamp_millis() + 60_000,
        };
        Ok(AdmissionPermit {
            binding,
            context: serde_json::from_value(ctx)?,
            policy: serde_json::from_value(p.clone())?,
            reservation,
        })
    }
    async fn claim_b(&self, b: &Binding) -> Result<(), EngineError> {
        let (c, st) = (b.clone(), swarm_store::execution::ExecutionState::default());
        self.eng
            .shared
            .hub
            .execution_write(move |w| w.claim(&c, &st))
            .await?;
        Ok(())
    }
    async fn scoped(
        &self,
        p: &mut AdmissionPermit,
        r: Rigour,
        live: bool,
    ) -> TestResult<RunRuntime> {
        if live {
            self.claim_b(&p.binding).await?;
            p.reservation = self.eng.reserve_resources(&p.binding).await?;
        }
        let req = LaunchRequest {
            replacement: None,
            repo: self.repo.clone(),
            spec: self.spec(r),
            cli_override_reason: None,
            actor: Actor::Agent,
        };
        let g = ScopedGuard(live.then_some(&self.eng));
        Ok(crate::launch::launch(&self.eng.shared, req, Some((p, &g))).await?)
    }
    async fn launch(&self, r: Rigour, a: Actor) -> Result<RunId, EngineError> {
        self.eng.launch_run(self.spec(r), a).await
    }
    async fn no_ws(&self) -> TestResult {
        let s = &self.eng.shared;
        assert!(!s.opts.workspace_root.path().exists() && s.hub.list_runs(None).await?.is_empty());
        Ok(())
    }
    async fn deny(&self, r: Rigour) -> TestResult {
        assert!(self.launch(r, Actor::Agent).await.is_err());
        self.no_ws().await
    }
    async fn deny_res(&self, p: &Value, aprs: Value, r: Rigour) -> TestResult {
        self.res(p, aprs)?;
        self.deny(r).await
    }
    async fn deny_sc(&self, id: &str, p: &Value, pre: &Value, m: Value, r: Rigour) -> TestResult {
        let mut perm = self.permit(id, p, pre, m)?;
        assert!(self.scoped(&mut perm, r, false).await.is_err());
        self.no_ws().await
    }
    async fn guard_b(&self, b: &Binding, o: Option<Reservation>) -> TestResult<Reservation> {
        let s = &self.eng.shared;
        Ok(guard(&s.hub, &s.opts.hub_home, b, o, false).await?.0)
    }
    async fn load_run(&self, id: &RunId) -> TestResult<(HubRunEntry, RunStore, RunSnapshot)> {
        let e = self.eng.get_run(id).await?;
        let st = RunStore::open(self.eng.shared.run_db_dir(id).join("run.db")).await?;
        let snap = st.load_snapshot().await?.ok_or("missing snapshot")?;
        Ok((e, st, snap))
    }
    async fn check_resume(&self, e: &HubRunEntry, ok: bool) -> TestResult {
        match (ok, crate::launch::resume(&self.eng.shared, e).await) {
            (true, Ok(Some(rt))) => stop_rt(rt).await,
            (false, Err(_)) => {}
            _ => return Err("unexpected resume result".into()),
        }
        Ok(())
    }
    fn setup_formal(&self, id: &str, pf: &FormalProofSpec) -> TestResult<FormalFixture> {
        let p = fpol(pf, Some("apr-1"));
        let apr = self.apr("apr-1", Some("ws"), Some(pf), true);
        let (b, cfg) = self.res(&p, json!({"apr-1": apr}))?;
        let m = json!({"minimum_rigour":"formal","actual_rigour":"formal","approval_ref":"apr-1","design_revision":"rev-1","formal_proof":pf});
        Ok((p.clone(), apr, cfg, self.permit(id, &p, &b, m)?))
    }
}

struct ScopedGuard<'a>(Option<&'a EngineManager>);
impl Admission for ScopedGuard<'_> {
    fn reserve<'a>(&'a self, _: &'a AuthScope, _: &'a AdmitReq) -> Call<'a, AdmissionPermit> {
        Box::pin(async { Err(EngineError::Conflict("unused".into())) })
    }
    fn revalidate<'a>(&'a self, p: &'a AdmissionPermit) -> Call<'a, ()> {
        self.0.map_or(Box::pin(async { Ok(()) }), |e| e.prepare(p))
    }
    fn release<'a>(&'a self, p: &'a AdmissionPermit) -> Call<'a, ()> {
        self.0.map_or(Box::pin(async { Ok(()) }), |e| e.cleanup(p))
    }
}

fn tla(s: &str) -> FormalProofSpec {
    FormalProofSpec::TlaPair {
        tla_path: format!(".swarm/formal/{s}.tla"),
        cfg_path: format!(".swarm/formal/{s}.cfg"),
    }
}
fn pol(m: &str) -> Value {
    json!({"policy_version":"v1","max_retries":1,"minimum_rigour":m,"actions":[],"max_concurrent":4})
}
fn fpol(pf: &FormalProofSpec, def: Option<&str>) -> Value {
    let mut v = json!({"policy_version":"v1","max_retries":1,"minimum_rigour":"formal","formal_proof":pf,"require_approval_ref":true,"actions":[],"max_concurrent":4});
    if let Some(d) = def {
        v["default_approval_ref"] = json!(d);
    }
    v
}
fn tamper_snaps(orig: &RunSnapshot, alt: Option<FormalProofSpec>) -> [RunSnapshot; 4] {
    let mut out = std::array::from_fn(|_| orig.clone());
    (out[0].rigour, out[1].minimum_rigour) = (Rigour::Standard, Some(Rigour::Standard));
    (out[2].approval_ref, out[3].formal_proof) = (None, alt);
    out
}
fn assert_meta(s: &RunSnapshot, apr: &str, pf: &FormalProofSpec) {
    assert_eq!(s.minimum_rigour, Some(Rigour::Formal));
    assert_eq!(s.approval_ref.as_ref().map(ApprovalRef::as_str), Some(apr));
    assert_eq!(s.formal_proof.as_ref(), Some(pf));
}
async fn stop_rt(rt: RunRuntime) {
    rt.ctx.cancel.send_replace(true);
    drop(rt.ctx.tx.send(Msg::Shutdown));
    let _ = rt.task.await;
}

#[tokio::test]
async fn ordinary_and_scoped_launch_enforce_trusted_floor_before_workspace_init() -> TestResult {
    let (pf, all, st, fm) = (
        tla("Model"),
        (true, true, true),
        Rigour::Standard,
        Rigour::Formal,
    );
    let (sp, fp) = (pol("standard"), pol("formal"));
    let rig = Rig::new(Some("standard"), MODELS, all).await?;
    let sec = rig.eng.shared.opts.hub_home.join("secrets.json");
    let sd = json!({"enabled":true,"workspace_id":"ws","repo_id":rig.repo.id.as_str(),"policy":fp,"dispatcher":{"principal":"disp","token":"a".repeat(32)},"responders":[{"principal":"r1","token":"b".repeat(32)},{"principal":"r2","token":"c".repeat(32)}],"proofs":[]});
    fs::write(&sec, serde_json::to_vec(&sd)?)?;
    chmod(&sec, 0o600)?;
    rig.deny(st).await?;
    fs::remove_file(&sec)?;
    let toml = Path::new(&rig.repo.path).join(".swarm.toml");
    fs::write(toml, "[project]\njigs=[\"sh\"]\nrigour=\"tweak\"\n")?;
    rig.deny(Rigour::Fast).await?;
    rig.deny_res(&fp, json!({}), st).await?;
    let mut ws = rig.apr("apr-ws", Some("ws"), Some(&pf), true);
    ws["require_approval_ref"] = json!(false);
    let aw = json!({"apr-ws": ws});
    rig.deny_res(&sp, aw.clone(), st).await?;
    rig.deny_res(&fpol(&pf, None), aw, fm).await?;
    let def = rig.apr("apr-default", None, Some(&pf), true);
    rig.res(&fpol(&pf, Some("apr-default")), json!({"apr-default": def}))?;
    let id = rig.launch(fm, Actor::Agent).await?;
    assert_meta(&rig.eng.snapshot(&id).await?, "apr-default", &pf);
    rig.eng.shutdown().await;
    let srig = Rig::new(Some("standard"), MODELS, all).await?;
    let (pb, _) = srig.res(&fp, json!({}))?;
    let m0 = json!({"minimum_rigour":"formal","actual_rigour":"formal"});
    srig.deny_sc("run-pol", &fp, &pb, m0, st).await?;
    let sapr = srig.apr("apr-scoped", Some("ws"), Some(&pf), true);
    let (sb, _) = srig.res(&sp, json!({"apr-scoped": sapr}))?;
    let m1 = json!({"minimum_rigour":"standard","actual_rigour":"standard","approval_ref":"apr-scoped","design_revision":"rev-1"});
    let m2 = json!({"minimum_rigour":"formal","actual_rigour":"formal","formal_proof":pf});
    srig.deny_sc("run-down", &sp, &sb, m1, st).await?;
    srig.deny_sc("run-miss", &sp, &sb, m2, fm).await?;
    let m3 = json!({"minimum_rigour":"formal","actual_rigour":"formal","approval_ref":"apr-scoped","design_revision":"rev-1","formal_proof":pf});
    let mut p_ok = srig.permit("run-ok", &sp, &sb, m3)?;
    let rt = srig.scoped(&mut p_ok, fm, true).await?;
    assert_meta(&rt.ctx.snap(), "apr-scoped", &pf);
    stop_rt(rt).await;
    srig.eng.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn formal_launch_fails_closed_before_workspace_init_when_proof_tool_approval_or_capability_missing()
-> TestResult {
    let (model, missing, all) = (tla("Model"), tla("Missing"), (true, true, true));
    let ok_p = fpol(&model, Some("apr-1"));
    let rig = Rig::new(None, MODELS, all).await?;
    let am = rig.apr("apr-1", None, Some(&missing), true);
    rig.deny_res(
        &fpol(&missing, Some("apr-1")),
        json!({"apr-1": am}),
        Rigour::Formal,
    )
    .await?;
    let bads = [
        ("active", json!(false)),
        ("base_sha", json!("b".repeat(40))),
        ("policy_version", json!("v2")),
    ];
    for (k, v) in bads {
        let mut bad = rig.apr("apr-1", None, Some(&model), true);
        bad[k] = v;
        rig.deny_res(&ok_p, json!({"apr-1": bad}), Rigour::Formal)
            .await?;
    }
    for caps in [
        (false, true, true),
        (true, true, false),
        (true, false, true),
    ] {
        let r = Rig::new(None, MODELS, caps).await?;
        let a = r.apr("apr-1", None, Some(&model), true);
        r.deny_res(&ok_p, json!({"apr-1": a}), Rigour::Formal)
            .await?;
        r.eng.shutdown().await;
    }
    let a = rig.apr("apr-1", None, Some(&model), true);
    rig.res(&ok_p, json!({"apr-1": a}))?;
    let id = rig.launch(Rigour::Formal, Actor::Agent).await?;
    assert_meta(&rig.eng.snapshot(&id).await?, "apr-1", &model);
    rig.eng.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn resume_revalidates_snapshot_hub_entry_and_binding_rigour() -> TestResult {
    let pf = tla("Model");
    let mut files = MODELS.to_vec();
    files.extend_from_slice(SCRIPT);
    let rig = Rig::new(Some("standard"), &files, (true, true, true)).await?;
    let (p, apr, _, mut permit) = rig.setup_formal("run-resume", &pf)?;
    let rt = rig.scoped(&mut permit, Rigour::Formal, true).await?;
    let id = rt.ctx.run_id.clone();
    stop_rt(rt).await;
    let (entry, store, orig) = rig.load_run(&id).await?;
    rig.check_resume(&entry, true).await?;
    let mut bad_e = entry.clone();
    bad_e.rigour = Rigour::Standard;
    rig.check_resume(&bad_e, false).await?;
    let alt: FormalProofSpec =
        serde_json::from_value(json!({"kind":"base_script","script_path":".swarm/formal/check"}))?;
    for bad in tamper_snaps(&orig, Some(alt)) {
        store.save_snapshot(&bad).await?;
        rig.check_resume(&entry, false).await?;
    }
    let apr2 = rig.apr("apr-2", Some("ws"), Some(&pf), true);
    rig.res(&p, json!({"apr-1": apr, "apr-2": apr2}))?;
    let mut swapped = orig.clone();
    swapped.approval_ref = Some(ApprovalRef::try_from("apr-2".to_owned())?);
    store.save_snapshot(&swapped).await?;
    rig.check_resume(&entry, false).await?;
    store.save_snapshot(&orig).await?;
    rig.check_resume(&entry, true).await?;
    let dead = rig.apr("apr-1", Some("ws"), Some(&pf), false);
    rig.res(&p, json!({"apr-1": dead}))?;
    rig.check_resume(&entry, false).await?;
    rig.res(&p, json!({"apr-1": apr}))?;
    rig.check_resume(&entry, true).await?;
    rig.eng.shutdown().await;
    let orig_rig = Rig::new(Some("formal"), SCRIPT, (false, true, true)).await?;
    let oid = orig_rig.launch(Rigour::Formal, Actor::Owner).await?;
    orig_rig.eng.shutdown().await;
    let (oe, os, osnap) = orig_rig.load_run(&oid).await?;
    let (mut ds, mut de) = (osnap.clone(), oe.clone());
    (ds.rigour, de.rigour) = (Rigour::Standard, Rigour::Standard);
    os.save_snapshot(&ds).await?;
    orig_rig.check_resume(&de, false).await?;
    os.save_snapshot(&osnap).await?;
    orig_rig.check_resume(&oe, true).await
}

#[tokio::test]
async fn inventory_approvals_preserve_prerequisites_and_guard_dispatch_revalidate_rigour()
-> TestResult {
    let (pf, all) = (tla("Model"), (true, true, true));
    let rig = Rig::new(Some("standard"), MODELS, all).await?;
    let (p, apr, cfg, permit) = rig.setup_formal("run-res-guard", &pf)?;
    let b = &permit.binding;
    rig.claim_b(b).await?;
    let before = cfg["repos"][rig.repo.id.as_str()].clone();
    assert_eq!(before, b.policy["prerequisites"]);
    let lease = rig.guard_b(b, None).await?;
    let mut other = rig.apr("apr-other", Some("other-ws"), None, true);
    (other["design_floor"], other["require_approval_ref"]) = (json!("standard"), json!(false));
    let (_, cfg2) = rig.res(&p, json!({"apr-1": apr, "apr-other": other}))?;
    let after = &cfg2["repos"][rig.repo.id.as_str()];
    assert_eq!((after, &after["policy"]), (&before, &b.policy["policy"]));
    rig.guard_b(b, Some(lease.clone())).await?;
    let dead = rig.apr("apr-1", Some("ws"), Some(&pf), false);
    rig.res(&p, json!({"apr-1": dead}))?;
    assert!(rig.guard_b(b, Some(lease.clone())).await.is_err());
    rig.res(&p, json!({"apr-1": apr}))?;
    let rv = json!({"id":b.run_id,"repo_id":rig.repo.id,"title":"t","goal":"g","rigour":"standard","state":"running","base_branch":"main","base_sha":rig.sha,"run_branch":"swarm/run-res-guard","run_root_path":rig.eng.shared.opts.hub_home,"max_cost_usd":10.0,"max_turns_per_worker":10,"total_input_tokens":0,"total_output_tokens":0,"created_at_utc":"now","updated_at_utc":"now"});
    let hub = &rig.eng.shared.hub;
    hub.create_run(&serde_json::from_value(rv)?).await?;
    assert!(rig.guard_b(b, Some(lease)).await.is_err());
    rig.eng.shutdown().await;
    let drig = Rig::new(Some("standard"), MODELS, all).await?;
    let (_, _, _, mut dp) = drig.setup_formal("run-dispatch", &pf)?;
    let rt = drig.scoped(&mut dp, Rigour::Formal, true).await?;
    let ctx = Arc::clone(&rt.ctx);
    stop_rt(rt).await;
    crate::runtime::fence::resume(&ctx).await?;
    dispatch(&ctx, async { Ok(()) }).await?;
    let orig = ctx.snap();
    for bad in tamper_snaps(&orig, None) {
        *ctx.snapshot.write().map_err(|e| e.to_string())? = bad;
        let ran = AtomicBool::new(false);
        let work = async {
            ran.store(true, Ordering::SeqCst);
            Ok(())
        };
        assert!(dispatch(&ctx, work).await.is_err() && !ran.load(Ordering::SeqCst));
    }
    drig.eng.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn cli_override_and_base_script_formal_launch_remain_intact() -> TestResult {
    let rig = Rig::new(None, SCRIPT, (false, true, true)).await?;
    let (e, f) = (&rig.eng, rig.spec(Rigour::Formal));
    let bad = e.launch_run_with_cli_override(f.clone(), "   ".into());
    assert!(matches!(bad.await, Err(EngineError::InvalidInput(_))));
    rig.no_ws().await?;
    let w = e.launch_run_with_cli_override(f, "waiver".into()).await?;
    let s = e.snapshot(&w).await?;
    assert_eq!(s.rigour, Rigour::Formal);
    assert_eq!(s.cli_override_reason.as_deref(), Some("waiver"));
    assert!(s.minimum_rigour.is_some());
    let oid = rig.launch(Rigour::Formal, Actor::Owner).await?;
    let os = e.snapshot(&oid).await?;
    assert_eq!((os.rigour, os.cli_override_reason), (Rigour::Formal, None));
    assert!(os.minimum_rigour.is_some());
    let tid = rig.launch(Rigour::Tweak, Actor::Owner).await?;
    assert_eq!(e.snapshot(&tid).await?.rigour, Rigour::Tweak);
    e.shutdown().await;
    Ok(())
}
