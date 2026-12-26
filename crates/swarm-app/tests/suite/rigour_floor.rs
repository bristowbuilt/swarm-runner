//! Formal binding verification tests for `.swarm/formal/RigourFloor.tla`:
//! - Q03-R1: `admission_enforces_floor_and_preserves_replay_binding`
//! - Q03-R2: `retry_recovery_and_replacement_never_lower_rigour`

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::http::{Method, header::AUTHORIZATION};
use serde_json::{Value, json};
use swarm_app::{
    AppService, HubHttpClient, HubMcpTarget, LaunchRunRequest, bind_loopback, build_router,
    serve_loopback,
};
use swarm_checks::{FormalCheck, FormalToolchain, ProjectCheckRegistry};
use swarm_core::{
    controls::Actor,
    ids::{DecisionCardId, RunId},
    ports::{DriverKind, TurnRequest},
    rigour_contract::{ApprovalRef, BoundRigourMetadata, FormalProofSpec},
    scheduler::{RunSnapshot, RunState},
    types::{Rigour, RoleId, UsageMetrics, VerifierLens},
};
use swarm_drivers::{DriverError, MockDriverExecutor};
use swarm_engine::execution::{AdmitRunRequest, ExecutionSnapshotReply, Identifier, Receipt};
use swarm_github::MockGithubClient;
use swarm_store::execution::Binding;
use tempfile::TempDir;

use crate::common::{Res, base_engine_opts, executable, git, mcp_call, wait_snapshot, write};
use crate::execution::stream;

const ISSUE: &str = "71a29442-b59a-4508-99cf-0865702f6301";
const FM: Option<&str> = Some("formal");
const ST: Option<&str> = Some("standard");
const A1: Option<(&str, &str)> = Some(("apr-1", "rev-1"));
const RB1: Option<(&str, &str)> = Some(("apr-rebuild-1", "rev-1"));
const ALL: u8 = 7; // bit 0: tlc, bit 1: two families, bit 2: spec_test_command
const TEST_CMD: &str = "n=0; for f in tests/*.sh; do [ -f \"$f\" ] && n=$((n+1)); done; \
echo \"1..$n\"; i=0; rc=0; for f in tests/*.sh; do [ -f \"$f\" ] || continue; i=$((i+1)); \
if sh \"$f\" >/dev/null 2>&1; then echo \"ok $i\"; else echo \"not ok $i\"; rc=1; fi; done; exit $rc";
const TWO_FAM: &str = "[sandbox]\nmode=\"off\"\n[budget]\nmax_cost_usd=10.0\n\
[models.default]\ndriver=\"claude_cli\"\nprovider=\"anthropic\"\nmodel=\"claude-sonnet\"\n\
[models.roles.verifier]\ndriver=\"acp\"\nprovider=\"antigravity\"\nmodel=\"gemini-pro\"\n";
const ONE_FAM: &str = "[sandbox]\nmode=\"off\"\n[budget]\nmax_cost_usd=10.0\n\
[models.default]\ndriver=\"claude_cli\"\nprovider=\"anthropic\"\nmodel=\"claude-sonnet\"\n";

type Prof = [&'static str; 3]; // [workspace, dispatcher, token]
const ENG: Prof = [
    "vorta-rebuild",
    "engineer",
    "vorta-rebuild-eng-0123456789abcdef",
];
const COACH: Prof = ["vorta-coach", "coach", "vorta-coach-disp-0123456789abcdef"];

struct Env {
    tmp: TempDir,
    home: PathBuf,
    repo_id: String,
    base_sha: String,
    mode: (u8, bool),
    driver: Arc<MockDriverExecutor>,
    svc: Arc<AppService>,
}

fn respond(req: &TurnRequest, ws: &Path) -> Result<String, DriverError> {
    let sc = r#"[{"scenario":"s1","test":"test_t1_s1"},{"scenario":"s2","test":"test_t1_s2"},{"scenario":"s3","test":"test_t1_s3"}]"#;
    let spec = "check() { grep -q done-t1 src/t1.txt; }\ntest_t1_s1() { check; }\ntest_t1_s2() { check; }\ntest_t1_s3() { check; }\ntest_t1_s1\n";
    let files: Vec<String> = req
        .prompt
        .split_once("### Hand-written files to review")
        .into_iter()
        .flat_map(|(_, r)| {
            r.lines()
                .skip(1)
                .take_while(|l| !l.starts_with('#') && !l.trim().is_empty())
        })
        .filter_map(|l| Some(l.strip_prefix("- `")?.split_once('`')?.0.to_owned()))
        .collect();
    let rf = serde_json::to_string(&files).unwrap_or_else(|_| "[]".into());
    Ok(match (req.role, req.lens) {
        (RoleId::Coordinator, _) if req.prompt.contains("tool `submit_spec_brief`") => r#"{"requirements":[{"id":"R1","summary":"Deliver","source":"goal"}],"invariants":[{"id":"I1","rule":"Preserve floor","source":"goal"}],"existing_patterns":[],"non_goals":[]}"#.into(),
        (RoleId::Coordinator, _) => r#"{"tickets":[{"id":"t1","title":"Ticket t1","goal":"build t1","owned_paths":["src/t1.*","tests/t1.sh"],"covers_requirements":["R1"],"must_haves":["m1","m2"],"acceptance_scenarios":["s1","s2","s3"]}]}"#.into(),
        (RoleId::SpecAuthor, _) => {
            write(ws, "tests/t1.sh", spec).map_err(|e| DriverError::Protocol(e.to_string()))?;
            format!(r#"{{"test_paths":["tests/t1.sh"],"scenario_tests":{sc}}}"#)
        }
        (RoleId::Builder, _) => {
            write(ws, "src/t1.txt", "done-t1\n").map_err(|e| DriverError::Protocol(e.to_string()))?;
            if !ws.join("tests/t1.sh").exists() {
                write(ws, "tests/t1.sh", spec).map_err(|e| DriverError::Protocol(e.to_string()))?;
            }
            format!(r#"{{"summary":"built","scenario_tests":{sc}}}"#)
        }
        (RoleId::Verifier, Some(VerifierLens::PlanReview)) => r#"{"verdict":"approve"}"#.into(),
        (RoleId::Verifier, Some(VerifierLens::SpecReview)) => format!(r#"{{"correctness":"pass","simplicity":"pass","scope_fit":"pass","reviewed_files":{rf}}}"#),
        (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => format!(r#"{{"findings":[],"reviewed_files":{rf}}}"#),
        _ => format!(r#"{{"approved":true,"summary":"ok","reviewed_files":{rf}}}"#),
    })
}

fn driver(quota: bool) -> Arc<MockDriverExecutor> {
    Arc::new(MockDriverExecutor::with_handler(move |req| {
        if quota {
            let mut r = MockDriverExecutor::quota_exhausted();
            r.usage.cost_usd = Some(0.01);
            return Ok(r);
        }
        let txt = respond(req, Path::new(&req.workspace_path))?;
        let u = UsageMetrics {
            input_tokens: 100,
            output_tokens: 10,
            cost_usd: Some(0.01),
            ..UsageMetrics::default()
        };
        Ok(MockDriverExecutor::completed(
            &format!("sess-{}", req.member),
            &txt,
            u,
        ))
    }))
}

fn tla(n: &str) -> FormalProofSpec {
    FormalProofSpec::TlaPair {
        tla_path: format!(".swarm/formal/{n}.tla"),
        cfg_path: format!(".swarm/formal/{n}.cfg"),
    }
}

fn pol(min: Option<&str>, req_apr: bool, max_c: u32) -> Value {
    let mut v =
        json!({"policy_version":"v1","max_retries":2,"max_concurrent":max_c,"actions":["retry"]});
    if let Some(m) = min {
        v["minimum_rigour"] = json!(m);
    }
    if req_apr {
        v["require_approval_ref"] = json!(true);
    }
    v
}

async fn rpc(t: &HubMcpTarget, tok: &str, name: &str, args: Value) -> Res<Value> {
    stream(t, name, args, &format!("SwarmDispatcher {tok}")).await
}

fn check_snap(s: &RunSnapshot, r: Rigour, apr: Option<&str>) {
    assert_eq!((s.rigour, s.minimum_rigour), (r, Some(r)));
    assert_eq!(s.approval_ref.as_ref().map(ApprovalRef::as_str), apr);
}

impl Env {
    async fn open(rig: Option<&str>, models: &[&str], flags: u8, quota: bool) -> Res<Self> {
        let tmp = tempfile::tempdir()?;
        let (repo, home) = (tmp.path().join("repo"), tmp.path().join("hub"));
        let toml = format!(
            "[project]\njigs=[\"sh\"]\n{}",
            rig.map_or(String::new(), |r| format!("rigour=\"{r}\"\n"))
        );
        for (p, b) in [
            (".swarm.toml", toml.as_str()),
            (".swarm/jigs/sh/check", "#!/bin/sh\nexit 0\n"),
            ("src/base.txt", "base\n"),
        ] {
            write(&repo, p, b)?;
        }
        for n in models {
            let (p, b) = (
                format!(".swarm/formal/{n}.tla"),
                format!("---- MODULE {n} ----\n====\n"),
            );
            write(&repo, &p, &b)?;
            write(&repo, &format!(".swarm/formal/{n}.cfg"), "INIT Init\n")?;
        }
        for c in "init -q -b main;config user.name O;config user.email o@e.org;config commit.gpgsign false;config core.autocrlf false;config core.eol lf;add -A;commit -q -m base".split(';') {
            git(&repo, &c.split(' ').collect::<Vec<_>>())?;
        }
        let base_sha = git(&repo, &["rev-parse", "HEAD"])?;
        let cfg = if flags & 2 != 0 { TWO_FAM } else { ONE_FAM };
        write(&home, "owner-config.toml", cfg)?;
        if flags & 1 != 0 {
            let log = home.join("tlc.log").display().to_string();
            let sh = format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{log}'\nexit 0\n");
            executable(&home.join("fake-tlc"), &sh)?;
        }
        let drv = driver(quota);
        let svc = Self::open_svc(&home, flags, Arc::clone(&drv)).await?;
        let repo_id = svc
            .engine()
            .register_repo(&repo, None)
            .await?
            .id
            .to_string();
        Ok(Self {
            tmp,
            home,
            repo_id,
            base_sha,
            mode: (flags, quota),
            driver: drv,
            svc,
        })
    }

    async fn open_svc(home: &Path, f: u8, drv: Arc<MockDriverExecutor>) -> Res<Arc<AppService>> {
        let mut ds = vec![DriverKind::ClaudeCli];
        if f & 2 != 0 {
            ds.push(DriverKind::Acp);
        }
        let mut opts = base_engine_opts(home, ds);
        let sh = vec!["sh".into(), "-c".into(), TEST_CMD.into()];
        opts.spec_test_command = (f & 4 != 0).then_some(sh);
        let mut ch = ProjectCheckRegistry::new();
        let tlc = (f & 1 != 0).then(|| home.join("fake-tlc"));
        let tc = FormalToolchain {
            tlc,
            ..FormalToolchain::default()
        };
        ch.register(Arc::new(FormalCheck::with_toolchain(tc)))?;
        let gh = Arc::new(MockGithubClient::new());
        Ok(Arc::new(AppService::open(opts, drv, ch, gh).await?))
    }

    async fn restart(&mut self) -> Res<()> {
        self.svc.shutdown().await;
        self.driver = driver(self.mode.1);
        self.svc = Self::open_svc(&self.home, self.mode.0, Arc::clone(&self.driver)).await?;
        Ok(())
    }

    fn save_sec(&self, p: Prof, policy: &Value) -> Res<()> {
        let (ra, rb) = (format!("{}-a", p[1]), format!("{}-b", p[1]));
        let mut c = json!({"enabled":true,"workspace_id":p[0],"repo_id":self.repo_id,"proofs":[]});
        c["policy"] = policy.clone();
        c["dispatcher"] = json!({"principal":p[1],"token":p[2]});
        c["responders"] = json!([{"principal":ra,"token":format!("{ra}-tok-0123456789abcdef0123456789")},{"principal":rb,"token":format!("{rb}-tok-0123456789abcdef0123456789")}]);
        let path = self.home.join("secrets.json");
        std::fs::write(&path, c.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }

    fn save_res(&self, p: Prof, policy: &Value, aprs: &Value, cap: u32) -> Res<()> {
        #[cfg(unix)]
        let id = {
            use std::os::unix::fs::MetadataExt as _;
            let m = self.home.metadata()?;
            (m.dev(), m.ino())
        };
        #[cfg(not(unix))]
        let id = (0_u64, 0_u64);
        let (ra, rb) = (format!("{}-a", p[1]), format!("{}-b", p[1]));
        let slots = json!({"provider":1,"xcode":0,"simulator":0});
        let mut b =
            json!({"paths":["."],"max_cost_usd":10.0,"large_build":false,"prerequisites":[]});
        (b["policy"], b["slots"], b["mount"], b["mount_identity"]) =
            (policy.clone(), slots, json!(self.home), json!(id));
        b["recovery"] = json!({"models":["anthropic/claude-sonnet","antigravity/gemini-pro"],"owned_paths":["src/t1.*","tests/t1.sh","src/**"],"max_cost_usd":10.0,"direct_principal":p[1],"private_inbound":ra,"private_outbound":rb});
        let inv = json!({"capacity":{"provider":cap,"xcode":0,"simulator":0},"repos":{self.repo_id.as_str():b},"approvals":aprs});
        std::fs::write(self.home.join("resources.json"), inv.to_string())?;
        Ok(())
    }

    fn cfg(&self, p: Prof, policy: &Value, aprs: &Value, cap: u32) -> Res<()> {
        self.save_sec(p, policy)?;
        self.save_res(p, policy, aprs, cap)
    }

    fn apr(&self, id: &str, rev: &str, floor: &str, pf: Option<&FormalProofSpec>) -> Value {
        let mut v = json!({"approval_ref":id,"repo_id":self.repo_id,"workspace_id":ENG[0],"policy_version":"v1","active":true,"require_approval_ref":true});
        (v["base_sha"], v["design_revision"], v["design_floor"]) =
            (json!(self.base_sha), json!(rev), json!(floor));
        if let Some(p) = pf {
            v["formal_proof"] = json!(p);
        }
        v
    }

    fn ctx(&self, p: Prof, b: &str, n: u32) -> Value {
        let mut v = json!({"workspace_id":p[0],"repo_id":self.repo_id,"policy_version":"v1","attempt":n,"issue_uuid":ISSUE,"brief_revision":b});
        (v["base_sha"], v["correlation_id"]) =
            (json!(self.base_sha), json!(format!("corr-{b}-{n}")));
        v
    }

    fn req(&self, p: Prof, b: &str, rig: Option<&str>, apr: Option<(&str, &str)>) -> Value {
        let mut a = self.ctx(p, b, 1);
        (a["title"], a["goal"]) = (json!(format!("Run {b}")), json!("Deliver task"));
        if let Some(r) = rig {
            a["rigour"] = json!(r);
        }
        if let Some((id, rev)) = apr {
            (a["approval_ref"], a["design_revision"]) = (json!(id), json!(rev));
        }
        a
    }

    fn rep(
        &self,
        n: u32,
        rig: Option<&str>,
        apr: Option<(&str, &str)>,
        pred: Option<&RunId>,
    ) -> Value {
        let mut a = self.req(ENG, "rep", rig, apr);
        (a["attempt"], a["correlation_id"]) = (json!(n), json!(format!("corr-rep-{n}")));
        if let Some(id) = pred {
            a["predecessor_run_id"] = json!(id);
        }
        a
    }

    fn local(&self) -> HubMcpTarget {
        HubMcpTarget::Local(Arc::clone(&self.svc))
    }
    async fn scoped(&self, p: Prof, name: &str, args: Value) -> Res<Value> {
        rpc(&self.local(), p[2], name, args).await
    }
    async fn deny(&self, p: Prof, args: Value) -> Res<()> {
        assert!(self.scoped(p, "admit_run_v1", args).await?.is_null());
        Ok(())
    }
    async fn deny_rec(&self, args: Value) -> Res<()> {
        assert!(self.scoped(ENG, "recover_run_v1", args).await?.is_null());
        Ok(())
    }
    async fn admit(&self, p: Prof, args: Value) -> Res<RunId> {
        Ok(RunId::parse(
            self.scoped(p, "admit_run_v1", args).await?["run_id"]
                .as_str()
                .ok_or("id")?,
        )?)
    }
    async fn snap(&self, id: &RunId) -> Res<RunSnapshot> {
        Ok(self.svc.engine().snapshot(id).await?)
    }
    fn ws_exists(&self) -> bool {
        self.svc.engine().options().workspace_root.path().exists()
    }
    async fn runs(&self) -> Res<usize> {
        Ok(self.svc.engine().hub().list_runs(None).await?.len())
    }
    async fn claim(&self, id: &RunId) -> Res<Binding> {
        let id = id.clone();
        Ok(self
            .svc
            .engine()
            .hub()
            .execution_read(move |r| r.by_run(&id))
            .await?
            .ok_or("claim")?
            .binding)
    }
    async fn wait_done(&self, id: &RunId) -> Res<()> {
        assert_eq!(
            wait_snapshot(&self.svc, id, |s| s.state.is_terminal())
                .await?
                .snapshot
                .state,
            RunState::Completed
        );
        Ok(())
    }
    async fn mcp(&self, g: &str, r: &str) -> Result<Value, String> {
        mcp_call(
            &self.local(),
            "launch_run",
            json!({"repo_id":self.repo_id,"goal":g,"rigour":r}),
        )
        .await
    }

    async fn check_rcpt(
        &self,
        t: &HubMcpTarget,
        tok: &str,
        mut ctx: Value,
        r: Rigour,
        apr: &str,
    ) -> Res<Receipt> {
        let v: ExecutionSnapshotReply =
            serde_json::from_value(rpc(t, tok, "execution_snapshot_v1", ctx.take()).await?)?;
        let rcpt = v.receipt.ok_or("missing receipt")?;
        assert_eq!(
            (rcpt.minimum_rigour, rcpt.actual_rigour),
            (Some(r), Some(r))
        );
        assert_eq!(
            rcpt.approval_ref.as_ref().map(Identifier::as_str),
            Some(apr)
        );
        Ok(rcpt)
    }

    async fn paused_rec(
        &self,
        prof: Prof,
        brief: &str,
        id: &RunId,
        rid: &str,
    ) -> Res<(Value, DecisionCardId)> {
        wait_snapshot(&self.svc, id, |s| s.state == RunState::Paused).await?;
        let mut ctx = self.ctx(prof, brief, 1);
        ctx["run_id"] = json!(id);
        let raw = self
            .scoped(prof, "execution_snapshot_v1", ctx.clone())
            .await?;
        let view: ExecutionSnapshotReply = serde_json::from_value(raw)?;
        let pend = view.decisions.first().ok_or("pending")?.clone();
        ctx["request_id"] = json!(rid);
        ctx["decision_id"] = json!(pend.decision_id);
        ctx["revision"] = json!(pend.revision);
        ctx["action"] = json!(pend.action);
        Ok((ctx, pend.decision_id))
    }

    async fn http_agent(&self, body: &Value) -> Res<axum::http::StatusCode> {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt as _;
        let auth = format!("Bearer {}", self.svc.hub_token());
        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/runs")
            .header(AUTHORIZATION, auth)
            .header("x-swarm-actor", "agent")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))?;
        let router = build_router(Arc::clone(&self.svc));
        Ok(router.oneshot(req).await?.status())
    }

    async fn cancel_release(&self, id: &RunId) -> Res<()> {
        let h = self.svc.engine().hub();
        self.svc.engine().cancel_run(id, Actor::Owner).await?;
        let now = || chrono::Utc::now().timestamp_millis();
        tokio::time::timeout(Duration::from_secs(10), async {
            while !h.execution_leases(id, now()).await?.is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Ok::<_, swarm_store::StoreError>(())
        })
        .await??;
        Ok(())
    }
}

async fn q03_r1_formal_engineer_and_replay() -> Res<()> {
    let e = Env::open(ST, &["RigourFloor", "Unrelated"], ALL, false).await?;
    let (proof, alt) = (tla("RigourFloor"), tla("Unrelated"));
    let aprs = json!({"apr-rebuild-1": e.apr("apr-rebuild-1", "rev-1", "formal", Some(&proof)), "apr-rebuild-2": e.apr("apr-rebuild-2", "rev-2", "formal", Some(&alt))});
    e.cfg(ENG, &pol(ST, true, 2), &aprs, 1)?;
    write(
        &e.tmp.path().join("repo"),
        ".swarm.toml",
        "[project]\njigs=[\"sh\"]\nrigour=\"tweak\"\n",
    )?;
    for (r, a) in [(Some("fast"), None), (ST, RB1), (None, RB1)] {
        e.deny(ENG, e.req(ENG, "b0", r, a)).await?;
    }
    for rig in ["tweak", "fast", "standard", "formal"] {
        assert!(e.mcp("bypass", rig).await.is_err());
        let b = json!({"repo_id": e.repo_id, "goal": "bypass", "rigour": rig});
        assert!(e.http_agent(&b).await?.is_client_error());
    }
    assert!(!e.ws_exists() && e.runs().await? == 0);

    let lis = bind_loopback(0).await?;
    let url = format!("http://{}", lis.local_addr()?);
    let srv = tokio::spawn(serve_loopback(Arc::clone(&e.svc), lis));
    let cli = HubHttpClient::connect_scoped(&url, &e.home)
        .await?
        .ok_or("hub")?;
    let h = HubMcpTarget::Http(cli);
    let ok = e.req(ENG, "b1", FM, RB1);
    let first = rpc(&h, ENG[2], "admit_run_v1", ok.clone()).await?;
    let id = RunId::parse(first["run_id"].as_str().ok_or("id")?)?;
    assert_eq!(
        rpc(&h, ENG[2], "admit_run_v1", ok).await?["run_id"],
        first["run_id"]
    );
    for (r, a) in [
        (ST, RB1),
        (FM, Some(("apr-rebuild-2", "rev-2"))),
        (FM, Some(("apr-rebuild-1", "rev-2"))),
    ] {
        let bad = e.req(ENG, "b1", r, a);
        assert!(rpc(&h, ENG[2], "admit_run_v1", bad).await?.is_null());
    }
    assert_eq!(e.runs().await?, 1);
    e.wait_done(&id).await?;

    let exp = BoundRigourMetadata {
        minimum_rigour: Rigour::Formal,
        actual_rigour: Rigour::Formal,
        approval_ref: Some(ApprovalRef::try_from("apr-rebuild-1".to_owned())?),
        design_revision: Some("rev-1".to_owned()),
        formal_proof: Some(proof),
        supersedes_approval_ref: None,
    };
    assert_eq!(e.claim(&id).await?.rigour_binding()?, Some(exp));
    let mut sc = e.ctx(ENG, "b1", 1);
    sc["run_id"] = json!(id);
    let r = e
        .check_rcpt(&h, ENG[2], sc, Rigour::Formal, "apr-rebuild-1")
        .await?;
    assert!(r.approved);
    for n in ["full_check", "spec_tests", "project.formal"] {
        assert!(r.checks.iter().any(|c| c.name == n && c.status == "passed"));
    }
    let log = std::fs::read_to_string(e.home.join("tlc.log"))?;
    assert!(log.contains("RigourFloor.tla") && !log.contains("Unrelated.tla"));
    srv.abort();
    e.svc.shutdown().await;
    Ok(())
}

async fn q03_r1_standard_coach_and_owner_controls() -> Res<()> {
    let e = Env::open(ST, &[], 6, false).await?;
    let mut p = pol(ST, true, 2);
    let (mut ac, mut ag) = (
        e.apr("apr-coach-1", "rev-c1", "standard", None),
        e.apr("apr-global-std", "rev-g1", "standard", None),
    );
    ac["workspace_id"] = json!(COACH[0]);
    ag.as_object_mut().ok_or("obj")?.remove("workspace_id");
    let aprs = json!({"apr-coach-1": ac, "apr-global-std": ag});
    e.cfg(COACH, &p, &aprs, 2)?;
    let id = e
        .admit(
            COACH,
            e.req(COACH, "c1", ST, Some(("apr-coach-1", "rev-c1"))),
        )
        .await?;
    e.wait_done(&id).await?;
    let b = e.claim(&id).await?.rigour_binding()?.ok_or("bound")?;
    assert_eq!(
        (
            b.minimum_rigour,
            b.actual_rigour,
            b.approval_ref.as_ref().map(ApprovalRef::as_str)
        ),
        (Rigour::Standard, Rigour::Standard, Some("apr-coach-1"))
    );
    let mut sc = e.ctx(COACH, "c1", 1);
    sc["run_id"] = json!(id);
    let _ = e
        .check_rcpt(&e.local(), COACH[2], sc, Rigour::Standard, "apr-coach-1")
        .await?;

    p["default_approval_ref"] = json!("apr-global-std");
    e.cfg(COACH, &p, &aprs, 2)?;
    assert!(e.mcp("d", "fast").await.is_err());
    let ord_id = RunId::parse(
        e.mcp("ship", "standard").await?["run_id"]
            .as_str()
            .ok_or("ord")?,
    )?;
    check_snap(
        &e.snap(&ord_id).await?,
        Rigour::Standard,
        Some("apr-global-std"),
    );
    let smug =
        json!({"repo_id":e.repo_id,"goal":"g","rigour":"standard","cli_override_reason":"no"});
    assert!(mcp_call(&e.local(), "launch_run", smug).await.is_err());
    let cli_req: LaunchRunRequest = serde_json::from_value(
        json!({"repo_id":e.repo_id,"goal":"owner","rigour":"standard","max_cost_usd":25.0}),
    )?;
    let cli = e
        .svc
        .launch_run_with_cli_override(cli_req, "owner waiver".into())
        .await?;
    let cs = e.snap(&cli.run_id).await?;
    assert_eq!(
        (cs.cli_override_reason.as_deref(), cs.budget.max_cost_usd),
        (Some("owner waiver"), Some(25.0))
    );
    e.svc.shutdown().await;
    Ok(())
}

async fn q03_r1_formal_fail_closed_prerequisites() -> Res<()> {
    let (p, target) = (pol(None, true, 1), tla("RigourFloor"));
    let np = Env::open(None, &["Unrelated"], ALL, false).await?;
    assert!(np.mcp("g", "formal").await.is_err());
    let aprs = json!({"apr-noproof": np.apr("apr-noproof", "r1", "formal", None), "apr-missing": np.apr("apr-missing", "r1", "formal", Some(&target))});
    np.cfg(ENG, &p, &aprs, 1)?;
    for apr in ["apr-noproof", "apr-missing"] {
        np.deny(ENG, np.req(ENG, apr, FM, Some((apr, "r1"))))
            .await?;
    }
    assert!(!np.ws_exists() && np.runs().await? == 0);
    np.svc.shutdown().await;

    for flags in [6_u8, 3, 5] {
        let e = Env::open(None, &["RigourFloor"], flags, false).await?;
        e.cfg(
            ENG,
            &p,
            &json!({"apr-1": e.apr("apr-1", "r1", "formal", Some(&target))}),
            1,
        )?;
        e.deny(ENG, e.req(ENG, "fail", FM, Some(("apr-1", "r1"))))
            .await?;
        assert!(!e.ws_exists() && e.runs().await? == 0);
        e.svc.shutdown().await;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn admission_enforces_floor_and_preserves_replay_binding() -> Res<()> {
    q03_r1_formal_engineer_and_replay().await?;
    q03_r1_standard_coach_and_owner_controls().await?;
    q03_r1_formal_fail_closed_prerequisites().await?;
    Ok(())
}

async fn q03_r2_capacity_denial_and_lost_ack() -> Res<()> {
    let (proof, p) = (tla("RigourFloor"), pol(ST, true, 1));
    let e = Env::open(ST, &["RigourFloor"], ALL, true).await?;
    let aprs = json!({"apr-1": e.apr("apr-1", "rev-1", "formal", Some(&proof))});
    e.cfg(ENG, &p, &aprs, 0)?;
    let fm = e.req(ENG, "cap", FM, A1);
    e.deny(ENG, fm.clone()).await?;
    let key = serde_json::from_value::<AdmitRunRequest>(fm.clone())?.claim_key()?;
    let hub = e.svc.engine().hub();
    let rec = hub
        .execution_read(move |r| r.by_key(&key))
        .await?
        .ok_or("claim")?;
    assert_eq!(rec.state.outcomes["admission:denied"], json!(true));
    assert_eq!(
        rec.binding.rigour_binding()?.map(|b| b.actual_rigour),
        Some(Rigour::Formal)
    );
    assert_eq!(e.runs().await?, 0);

    e.cfg(ENG, &p, &aprs, 1)?;
    e.deny(ENG, e.req(ENG, "cap", ST, A1)).await?;
    assert_eq!(e.runs().await?, 0);
    let acc = e.scoped(ENG, "admit_run_v1", fm).await?;
    assert_eq!(
        (&acc["run_id"], acc["state"] != "held"),
        (&json!(rec.binding.run_id), true)
    );
    check_snap(
        &e.snap(&rec.binding.run_id).await?,
        Rigour::Formal,
        Some("apr-1"),
    );
    e.svc.shutdown().await;

    let mut lost = Env::open(ST, &["RigourFloor"], ALL, true).await?;
    let aprs = json!({"apr-1": lost.apr("apr-1", "rev-1", "formal", Some(&proof))});
    lost.cfg(ENG, &p, &aprs, 1)?;
    let req = lost.req(ENG, "lost", FM, A1);
    let key = serde_json::from_value::<AdmitRunRequest>(req.clone())?.claim_key()?;
    let reserved = {
        let mut fut = Box::pin(lost.scoped(ENG, "admit_run_v1", req.clone()));
        loop {
            let k = key.clone();
            tokio::select! {
                res = &mut fut => break RunId::parse(res?["run_id"].as_str().ok_or("id")?)?,
                rec = lost.svc.engine().hub().execution_read(move |r| r.by_key(&k)) => if let Some(r) = rec? { break r.binding.run_id; },
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        while lost.svc.engine().hub().get_run(&reserved).await?.is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok::<_, swarm_store::StoreError>(())
    })
    .await??;
    lost.restart().await?;
    let rep = lost.scoped(ENG, "admit_run_v1", req).await?;
    assert_eq!(
        (&rep["run_id"], rep["state"] != "held"),
        (&json!(reserved), true)
    );
    lost.deny(ENG, lost.req(ENG, "lost", ST, A1)).await?;
    check_snap(&lost.snap(&reserved).await?, Rigour::Formal, Some("apr-1"));
    lost.svc.shutdown().await;
    Ok(())
}

async fn q03_r2_scoped_and_legacy_recovery() -> Res<()> {
    let (proof, p) = (tla("RigourFloor"), pol(FM, true, 1));
    let e = Env::open(ST, &["RigourFloor"], ALL, true).await?;
    let aprs = json!({"apr-1": e.apr("apr-1", "rev-1", "formal", Some(&proof))});
    e.cfg(ENG, &p, &aprs, 1)?;
    let id = e.admit(ENG, e.req(ENG, "rec", FM, A1)).await?;
    let rid = "12345678-1234-4321-8123-123456789abc";
    let (rec, card) = e.paused_rec(ENG, "rec", &id, rid).await?;

    let mut wrong_ws = rec.clone();
    wrong_ws["workspace_id"] = json!(COACH[0]);
    e.deny_rec(wrong_ws).await?;
    e.save_sec(ENG, &pol(ST, true, 1))?;
    e.deny_rec(rec.clone()).await?;
    e.save_sec(ENG, &p)?;
    e.save_res(ENG, &p, &json!({}), 1)?;
    e.deny_rec(rec.clone()).await?;
    e.save_res(ENG, &p, &aprs, 1)?;

    let before = e.driver.requests().len();
    let recovered = e.scoped(ENG, "recover_run_v1", rec.clone()).await?;
    assert_eq!(recovered["run_id"], json!(id));
    assert_eq!(e.scoped(ENG, "recover_run_v1", rec).await?, recovered);
    wait_snapshot(&e.svc, &id, |s| {
        s.state == RunState::Paused && s.pending_card().is_some_and(|c| c.id != card)
    })
    .await?;
    assert_eq!(e.driver.requests().len(), before + 1);
    let s = e.snap(&id).await?;
    check_snap(&s, Rigour::Formal, Some("apr-1"));
    assert_eq!(s.formal_proof, Some(proof));
    e.svc.shutdown().await;

    let leg = Env::open(None, &[], 6, true).await?;
    leg.cfg(COACH, &pol(None, false, 1), &json!({}), 1)?;
    let leg_id = leg.admit(COACH, leg.req(COACH, "leg", None, None)).await?;
    let lrid = "22345678-1234-4321-8123-123456789abc";
    let (lrec, _) = leg.paused_rec(COACH, "leg", &leg_id, lrid).await?;
    assert_eq!(
        leg.scoped(COACH, "recover_run_v1", lrec).await?["run_id"],
        json!(leg_id)
    );
    assert_eq!(leg.snap(&leg_id).await?.rigour, Rigour::Standard);
    leg.svc.shutdown().await;
    Ok(())
}

async fn q03_r2_terminal_replacement() -> Res<()> {
    let (ma, mb) = (tla("ModelA"), tla("ModelB"));
    let mut e = Env::open(ST, &["ModelA", "ModelB"], ALL, true).await?;
    let mut a2 = e.apr("apr-2", "rev-2", "formal", Some(&mb));
    a2["supersedes_approval_ref"] = json!("apr-1");
    let aprs = json!({
        "apr-1": e.apr("apr-1", "rev-1", "formal", Some(&ma)),
        "apr-other": e.apr("apr-other", "rev-1", "formal", Some(&ma)),
        "apr-alt-proof": e.apr("apr-alt-proof", "rev-1", "formal", Some(&mb)),
        "apr-2": a2
    });
    e.cfg(ENG, &pol(ST, false, 1), &aprs, 1)?;
    let pred1 = e.admit(ENG, e.rep(1, FM, A1, None)).await?;
    e.cancel_release(&pred1).await?;
    e.restart().await?;

    let bad = [
        (ST, None),
        (FM, Some(("apr-other", "rev-1"))),
        (FM, Some(("apr-alt-proof", "rev-1"))),
    ];
    for (r, a) in bad {
        e.deny(ENG, e.rep(2, r, a, Some(&pred1))).await?;
    }
    assert_eq!(e.runs().await?, 1);

    let pred2 = e.admit(ENG, e.rep(2, FM, A1, Some(&pred1))).await?;
    assert_ne!(pred2, pred1);
    assert_eq!(e.snap(&pred2).await?.formal_proof, Some(ma));
    e.cancel_release(&pred2).await?;
    e.restart().await?;

    for (r, a) in bad {
        e.deny(ENG, e.rep(3, r, a, None)).await?;
    }
    assert_eq!(e.runs().await?, 2);

    let pred3 = e
        .admit(ENG, e.rep(3, FM, Some(("apr-2", "rev-2")), None))
        .await?;
    let b3 = e.claim(&pred3).await?;
    assert_eq!(b3.policy["predecessor_run_id"], json!(pred2));
    assert_eq!(b3.policy["inferred_predecessor"], json!(true));
    let s3 = e.snap(&pred3).await?;
    check_snap(&s3, Rigour::Formal, Some("apr-2"));
    assert_eq!(s3.formal_proof, Some(mb));
    e.svc.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retry_recovery_and_replacement_never_lower_rigour() -> Res<()> {
    q03_r2_capacity_denial_and_lost_ack().await?;
    q03_r2_scoped_and_legacy_recovery().await?;
    q03_r2_terminal_replacement().await?;
    Ok(())
}
