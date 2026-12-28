use super::*;
use crate::dto::LaunchRunRequest;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use std::sync::Arc;
use swarm_core::{
    controls::Actor,
    ids::RunId,
    rigour_contract::{ApprovalRef, FormalProofSpec},
    scheduler::RunSnapshot,
    types::Rigour,
};
use tower::ServiceExt as _;

type Test = Result<(), Box<dyn std::error::Error>>;
const D: &str = "marker-dispatch-0123456789abcdef0123456789";
const A: &str = "marker-private-a-0123456789abcdef0123456789";
const B: &str = "marker-private-b-0123456789abcdef0123456789";

fn relay(reference: &str) -> Value {
    json!({
        "workspace_id":"ws","repo_id":"repo","policy_version":"v1",
        "issue_uuid":"71a29442-b59a-4508-99cf-0865702f6301","brief_revision":"rev",
        "base_sha":"a".repeat(40),"correlation_id":"c","attempt":1,
        "run_id":"r","request_id":"12345678-1234-4321-8123-123456789abc",
        "decision_id":"d","action":"retry","revision":"b".repeat(40),
        "approved":true,"decision_ref":reference
    })
}

fn settings() -> Value {
    json!({
        "enabled":true,"workspace_id":"ws","repo_id":"repo",
        "policy":{"policy_version":"v1","max_retries":2,"max_concurrent":1,"actions":["retry"]},
        "dispatcher":{"principal":"dispatcher","token":D},
        "responders":[{"principal":"a","token":A},{"principal":"b","token":B}],
        "proofs":[
            {"channel":"private","sender":"a","recipient":"b","request":relay("ref-a")},
            {"channel":"private","sender":"b","recipient":"a","request":relay("ref-b")}
        ]
    })
}

fn save(home: &Path, settings: &Value) -> Test {
    let path = home.join("secrets.json");
    std::fs::write(&path, serde_json::to_vec(settings)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn session(token: &str) -> Result<HeaderMap, AppError> {
    select(
        (token == D).then(|| token.into()),
        (token != D).then(|| token.into()),
    )?
    .ok_or_else(denied)
}

#[tokio::test]
async fn fail_closed_rotation_and_legacy_authentication() -> Test {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let mut options = swarm_engine::EngineOptions::new(home);
    options.available_drivers = Some(vec![]);
    let app = Arc::new(AppService::open_live(options).await?);
    let router = crate::build_router(Arc::clone(&app));
    let headers = session(D)?;
    assert!(select(None, None)?.is_none());
    assert!(select(Some("".into()), None).is_err());
    assert!(select(Some(D.into()), Some(A.into())).is_err());
    assert!(app.execution_tools(&headers).is_err());
    for invalid in [
        json!({"bad":true}),
        {
            let mut s = settings();
            s["enabled"] = json!(false);
            s
        },
        {
            let mut s = settings();
            s["dispatcher"]["token"] = json!(A);
            s
        },
    ] {
        save(home, &invalid)?;
        assert!(app.execution_tools(&headers).is_err());
    }
    save(home, &settings())?;
    let owner = format!("Bearer {}", app.hub_token());
    for (path, authorization, status) in [
        ("/api/repos", owner.as_str(), StatusCode::OK),
        (
            "/api/execution/tools",
            owner.as_str(),
            StatusCode::UNAUTHORIZED,
        ),
        (
            "/api/execution/tools",
            headers[AUTHORIZATION].to_str()?,
            StatusCode::OK,
        ),
        (
            "/api/repos",
            headers[AUTHORIZATION].to_str()?,
            StatusCode::UNAUTHORIZED,
        ),
    ] {
        let req = Request::get(path)
            .header(AUTHORIZATION, authorization)
            .body(Body::empty())?;
        assert_eq!(router.clone().oneshot(req).await?.status(), status);
    }
    assert_eq!(app.execution_tools(&headers)?, DISPATCH);
    let mut snapshot = relay("ref");
    for field in [
        "action",
        "approved",
        "decision_ref",
        "decision_id",
        "revision",
        "request_id",
    ] {
        snapshot.as_object_mut().ok_or("object")?.remove(field);
    }
    let call = |v: &Value| {
        app.authorize_execution(
            &headers,
            ExecutionSnapshotRequest::NAME,
            v.to_string().as_bytes(),
        )
    };
    assert_eq!(call(&snapshot)?.0.principal, "dispatcher");
    let mut mismatch = snapshot.clone();
    mismatch["workspace_id"] = json!("other");
    assert!(call(&mismatch).is_err());
    let mut rotated = settings();
    rotated["dispatcher"]["token"] = json!("x".repeat(48));
    save(home, &rotated)?;
    assert!(call(&snapshot).is_err());
    assert!(app.execution_tools(&session(D)?).is_err());
    app.shutdown().await;
    Ok(())
}

#[test]
fn isolated_dispatcher_and_bidirectional_private_proofs() -> Test {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    save(home, &settings())?;
    let load = |headers: &HeaderMap| Verified::load(home, "owner", headers);
    let dispatch = session(D)?;
    for tool in [RelayDecisionRequest::NAME, "list_repos"] {
        assert!(
            load(&dispatch)?
                .authorize(tool, relay("ref-a").to_string().as_bytes())
                .is_err()
        );
    }
    for (token, principal, reference, other) in
        [(A, "a", "ref-a", "ref-b"), (B, "b", "ref-b", "ref-a")]
    {
        let headers = session(token)?;
        let verify = |body: Value| {
            load(&headers)?.authorize(RelayDecisionRequest::NAME, body.to_string().as_bytes())
        };
        assert_eq!(load(&headers)?.tools(), RELAY);
        assert_eq!(verify(relay(reference))?.0.principal, principal);
        assert!(verify(relay(other)).is_err());
        assert!(verify(relay("forged")).is_err());
        let mut changed = relay(reference);
        changed["approved"] = json!(false);
        assert!(verify(changed).is_err());
        assert!(
            load(&headers)?
                .authorize(AdmitRunRequest::NAME, b"{}")
                .is_err()
        );
        for key in [
            "x-swarm-actor",
            "x-swarm-sender",
            "x-swarm-channel",
            "cookie",
            "authorization",
        ] {
            let mut forged = headers.clone();
            forged.append(key, HeaderValue::from_static("owner"));
            assert!(load(&forged).is_err());
        }
    }
    for (field, value) in [("channel", "group"), ("recipient", "a"), ("sender", "b")] {
        let mut bad = settings();
        bad["proofs"][0][field] = json!(value);
        save(home, &bad)?;
        assert!(load(&session(A)?).is_err());
    }
    Ok(())
}

#[test]
fn redacted_credentials_and_revoked_reconnect() -> Test {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let headers = session(A)?;
    assert!(!format!("{headers:?}").contains("marker"));
    save(home, &settings())?;
    Verified::load(home, "owner", &headers)?;
    let mut revoked = settings();
    revoked["responders"][0]["token"] = json!("z".repeat(48));
    save(home, &revoked)?;
    for h in [headers, session(A)?] {
        let err = Verified::load(home, "owner", &h)
            .err()
            .ok_or("accepted revoked token")?;
        assert!(!format!("{err:?} {err}").contains("marker"));
    }
    let mut forged = HeaderMap::new();
    forged.insert("x-swarm-actor", HeaderValue::from_static(A));
    let err = crate::http_guards::caller_actor(&forged)
        .err()
        .ok_or("accepted actor")?;
    assert!(!format!("{err:?} {err}").contains("marker"));
    Ok(())
}

#[tokio::test]
async fn loopback_rechecks_private_proof_before_forwarding_grant() -> Test {
    use axum::{Extension, Router, middleware, routing::post};
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let mut options = swarm_engine::EngineOptions::new(home);
    options.available_drivers = Some(vec![]);
    let app = Arc::new(AppService::open_live(options).await?);
    let route = "/api/execution/relay_decision_v1";
    let router = Router::new()
        .route(
            route,
            post(
                |Extension((scope, policy)): Extension<(AuthenticatedScope, Policy)>,
                 headers: HeaderMap| async move {
                    assert!(!headers.contains_key(AUTHORIZATION));
                    assert_eq!(scope.actions, policy.actions);
                    scope.principal
                },
            ),
        )
        .layer(middleware::from_fn_with_state(
            Arc::clone(&app),
            super::super::require_token,
        ));
    let mut config = settings();
    save(home, &config)?;
    for (token, status) in [
        (D, StatusCode::UNAUTHORIZED),
        (B, StatusCode::UNAUTHORIZED),
        (A, StatusCode::OK),
        (A, StatusCode::UNAUTHORIZED),
    ] {
        let req = Request::post(route)
            .header(AUTHORIZATION, &session(token)?[AUTHORIZATION])
            .body(Body::from(relay("ref-a").to_string()))?;
        let response = router.clone().oneshot(req).await?;
        assert_eq!(response.status(), status);
        if status == StatusCode::OK {
            assert_eq!(axum::body::to_bytes(response.into_body(), 64).await?, "a");
            config["proofs"] = json!([]);
            save(home, &config)?;
        }
    }
    app.shutdown().await;
    Ok(())
}

type TestRes<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

struct Fixture {
    _tmp: tempfile::TempDir,
    home: std::path::PathBuf,
    repo_id: RepoId,
    base_sha: String,
    app: Arc<AppService>,
    router: axum::Router,
}

impl Fixture {
    async fn open(repo_rigour: Option<&str>) -> TestRes<Self> {
        use std::fs;
        use std::process::{Command, Stdio};
        use swarm_checks::{FormalCheck, FormalToolchain, ProjectCheckRegistry};
        use swarm_core::{ports::DriverKind, types::UsageMetrics};
        use swarm_drivers::MockDriverExecutor;
        use swarm_github::MockGithubClient;

        let tmp = tempfile::tempdir()?;
        let (repo, home) = (tmp.path().join("repo"), tmp.path().join("hub"));
        let rl = repo_rigour.map_or_else(String::new, |r| format!("rigour = \"{r}\"\n"));
        let toml = format!("[project]\njigs = [\"sh\"]\n{rl}");
        let sh = "#!/bin/sh\nexit 0\n";
        let cfg = "[sandbox]\nmode=\"off\"\n[budget]\nmax_cost_usd=5.0\n[models.default]\ndriver=\"claude_cli\"\nprovider=\"anthropic\"\nmodel=\"claude-sonnet\"\n[models.roles.verifier]\ndriver=\"acp\"\nprovider=\"antigravity\"\nmodel=\"gemini-pro\"\n";
        for (p, body) in [
            (repo.join(".swarm.toml"), toml.as_str()),
            (repo.join(".swarm/jigs/sh/check"), sh),
            (repo.join(".swarm/formal/check"), sh),
            (repo.join("base.txt"), "base\n"),
            (home.join("config.toml"), cfg),
        ] {
            if let Some(dir) = p.parent() {
                fs::create_dir_all(dir)?;
            }
            fs::write(p, body)?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let perm = fs::Permissions::from_mode(0o755);
            fs::set_permissions(repo.join(".swarm/formal/check"), perm)?;
        }
        for c in "init -q -b main;config user.name O;config user.email o@e.org;config commit.gpgsign false;config core.autocrlf false;config core.eol lf;add -A;commit -q -m base".split(';') {
            let st = Command::new("git").args(c.split(' ')).current_dir(&repo).stdin(Stdio::null()).status()?;
            assert!(st.success(), "git {c}");
        }
        let base_sha = swarm_git::tree::rev_parse_head(&repo)
            .await?
            .as_str()
            .to_owned();
        let mut opts = swarm_engine::EngineOptions::new(&home);
        opts.global_config_path = Some(home.join("config.toml"));
        opts.available_drivers = Some(vec![DriverKind::ClaudeCli, DriverKind::Acp]);
        opts.spec_test_command = Some(vec!["true".into()]);
        opts.mcp_bridge_command = Some(vec!["/bin/false".into()]);
        let drv = Arc::new(MockDriverExecutor::with_handler(|_| {
            Ok(MockDriverExecutor::completed(
                "s",
                "{}",
                UsageMetrics::default(),
            ))
        }));
        let mut checks = ProjectCheckRegistry::new();
        let fc = FormalCheck::with_toolchain(FormalToolchain::default());
        checks.register(Arc::new(fc))?;
        let gh = Arc::new(MockGithubClient::new());
        let app = Arc::new(AppService::open(opts, drv, checks, gh).await?);
        let repo_id = app.engine().register_repo(&repo, None).await?.id;
        let router = crate::build_router(Arc::clone(&app));
        Ok(Self {
            _tmp: tmp,
            home,
            repo_id,
            base_sha,
            app,
            router,
        })
    }

    fn write_scoped(&self, policy: &Value, approvals: &Value) -> TestRes {
        let cfg = json!({"enabled":true,"workspace_id":"ws","repo_id":self.repo_id,"policy":policy,"dispatcher":{"principal":"dispatcher","token":D},"responders":[{"principal":"a","token":A},{"principal":"b","token":B}],"proofs":[]});
        save(&self.home, &cfg).map_err(|e| e.to_string())?;
        self.write_res(policy, approvals)
    }

    fn write_res(&self, policy: &Value, approvals: &Value) -> TestRes {
        #[cfg(unix)]
        let id = {
            use std::os::unix::fs::MetadataExt as _;
            let m = self.home.metadata()?;
            (m.dev(), m.ino())
        };
        #[cfg(not(unix))]
        let id = (0_u64, 0_u64);
        let slots = json!({"provider":4,"xcode":0,"simulator":0});
        let bundle = json!({"policy":policy,"paths":["."],"slots":slots,"max_cost_usd":5,"mount":self.home,"mount_identity":id,"large_build":false,"prerequisites":[]});
        let inv =
            json!({"capacity":slots,"repos":{self.repo_id.as_str():bundle},"approvals":approvals});
        std::fs::write(self.home.join("resources.json"), inv.to_string())?;
        Ok(())
    }

    fn admit(&self, b: &str, rig: Option<&str>, apr: Option<&str>, rev: Option<&str>) -> Value {
        let mut p = json!({"workspace_id":"ws","repo_id":self.repo_id,"policy_version":"v1","issue_uuid":"71a29442-b59a-4508-99cf-0865702f6301","brief_revision":b,"base_sha":self.base_sha,"attempt":1,"correlation_id":"c","title":"T","goal":"G"});
        for (k, v) in [
            ("rigour", rig),
            ("approval_ref", apr),
            ("design_revision", rev),
        ] {
            if let Some(s) = v {
                p[k] = json!(s);
            }
        }
        p
    }

    fn apr(&self, id: &str, ws: Option<&str>, rev: &str, floor: &str, req: bool) -> Value {
        let mut v = json!({"approval_ref":id,"repo_id":self.repo_id,"policy_version":"v1","base_sha":self.base_sha,"design_revision":rev,"design_floor":floor,"active":true});
        if let Some(w) = ws {
            v["workspace_id"] = json!(w);
        }
        if floor == "formal" {
            v["formal_proof"] = json!({"kind":"base_script","script_path":".swarm/formal/check"});
        }
        if req {
            v["require_approval_ref"] = json!(true);
        }
        v
    }

    async fn scoped(&self, tok: &str, name: &str, args: Value) -> TestRes<Value> {
        let t = crate::HubMcpTarget::Local(Arc::clone(&self.app));
        let p = json!({"name":name,"arguments":args});
        let Ok(r) = crate::execution::message(&t, &session(tok)?, name.is_empty(), &p).await else {
            return Ok(Value::Null);
        };
        if name.is_empty() {
            return Ok(r["tools"].clone());
        }
        if r["isError"] == true {
            return Ok(Value::Null);
        }
        Ok(serde_json::from_str(
            r["content"][0]["text"].as_str().ok_or("text")?,
        )?)
    }

    async fn post(
        &self,
        uri: &str,
        auth: &str,
        actor: Option<&str>,
        b: &Value,
    ) -> TestRes<(StatusCode, Value)> {
        let mut req = Request::post(uri)
            .header(AUTHORIZATION, auth)
            .header("content-type", "application/json");
        if let Some(a) = actor {
            req = req.header("x-swarm-actor", a);
        }
        let resp = self
            .router
            .clone()
            .oneshot(req.body(Body::from(b.to_string()))?)
            .await?;
        let st = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await?;
        Ok((st, serde_json::from_slice(&bytes).unwrap_or(Value::Null)))
    }

    async fn mcp(&self, name: &str, args: Value) -> Result<Value, String> {
        let t = crate::HubMcpTarget::Local(Arc::clone(&self.app));
        let msg = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}});
        let r = crate::handle_hub_mcp_message(&t, &msg)
            .await
            .ok_or_else(|| "no reply".to_owned())?;
        let text = r["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        if r["result"]["isError"] == true {
            return Err(text);
        }
        serde_json::from_str(&text).map_err(|e| e.to_string())
    }

    async fn snap(&self, id: &RunId) -> TestRes<RunSnapshot> {
        Ok(self.app.engine().snapshot(id).await?)
    }

    async fn run_snap(&self, reply: &Value) -> TestRes<RunSnapshot> {
        let id = RunId::parse(reply["run_id"].as_str().ok_or("run_id")?)?;
        self.snap(&id).await
    }

    fn launch_req(
        &self,
        goal: &str,
        rigour: Rigour,
        max_cost_usd: Option<f64>,
    ) -> TestRes<LaunchRunRequest> {
        Ok(serde_json::from_value(
            json!({"repo_id":self.repo_id,"goal":goal,"rigour":rigour,"max_cost_usd":max_cost_usd}),
        )?)
    }

    async fn agent_http(&self, body: &Value) -> TestRes<(StatusCode, Value)> {
        let auth = format!("Bearer {}", self.app.hub_token());
        self.post("/api/runs", &auth, Some("agent"), body).await
    }

    async fn deny_agent(&self, body: &Value) -> TestRes<StatusCode> {
        assert!(self.mcp("launch_run", body.clone()).await.is_err());
        Ok(self.agent_http(body).await?.0)
    }

    async fn deny_admit(&self, tok: &str, body: Value) -> TestRes {
        assert!(self.scoped(tok, "admit_run_v1", body).await?.is_null());
        Ok(())
    }

    async fn release(&self, id: &RunId) -> TestRes {
        let hub = self.app.engine().hub();
        self.app.engine().cancel_run(id, Actor::Owner).await?;
        let now = || chrono::Utc::now().timestamp_millis();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !hub.execution_leases(id, now()).await?.is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            Ok::<_, swarm_store::StoreError>(())
        })
        .await??;
        Ok(())
    }
}

fn apr_ref(s: &RunSnapshot) -> Option<&str> {
    s.approval_ref.as_ref().map(ApprovalRef::as_str)
}

async fn assert_scoped_rejections(fx: &Fixture, pol: &Value, apr: &Value) -> TestRes {
    fx.write_scoped(pol, &json!({"apr-1":apr}))?;
    for bad in [
        fx.admit("b1", Some("formal"), None, Some("rev-1")),
        fx.admit("b2", Some("standard"), Some("apr-1"), Some("rev-1")),
        fx.admit("b3", Some("formal"), Some("apr-1"), Some("rev-wrong")),
        fx.admit("b4", Some("formal"), Some("apr-missing"), Some("rev-1")),
    ] {
        fx.deny_admit(D, bad).await?;
    }
    for (f, val) in [
        ("active", json!(false)),
        ("base_sha", json!("b".repeat(40))),
        ("workspace_id", json!("other")),
    ] {
        let mut bad = apr.clone();
        bad[f] = val;
        fx.write_scoped(pol, &json!({"apr-1":bad}))?;
        let p = fx.admit(f, Some("formal"), Some("apr-1"), Some("rev-1"));
        fx.deny_admit(D, p).await?;
    }
    let mut bad_pol = pol.clone();
    bad_pol["minimum_rigour"] = json!("fast");
    fx.write_scoped(pol, &json!({"apr-1":apr}))?;
    fx.write_res(&bad_pol, &json!({"apr-1":apr}))?;
    let p_pol = fx.admit("b-pol", Some("formal"), Some("apr-1"), Some("rev-1"));
    fx.deny_admit(D, p_pol).await
}

#[tokio::test]
async fn scoped_execute_resolves_trusted_approvals_and_floor() -> TestRes {
    let fx = Fixture::open(None).await?;
    let apr = fx.apr("apr-1", Some("ws"), "rev-1", "formal", false);
    let pol = json!({"policy_version":"v1","max_retries":2,"minimum_rigour":"standard","require_approval_ref":true,"max_concurrent":2,"actions":["retry"]});
    assert_scoped_rejections(&fx, &pol, &apr).await?;

    fx.write_scoped(&pol, &json!({"apr-1":apr}))?;
    let ok = fx.admit("b-ok", Some("formal"), Some("apr-1"), Some("rev-1"));
    fx.deny_admit(A, ok.clone()).await?;
    let disp = format!("SwarmDispatcher {D}");
    let bad_h = fx
        .post("/api/execution/admit_run_v1", &disp, Some("owner"), &ok)
        .await?;
    assert_eq!(bad_h.0, StatusCode::UNAUTHORIZED);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let p = fx.home.join("secrets.json");
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644))?;
        fx.deny_admit(D, ok.clone()).await?;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600))?;
    }
    assert_eq!(fx.app.list_runs(None).await?.runs.len(), 0);

    let (st, reply) = fx
        .post("/api/execution/admit_run_v1", &disp, None, &ok)
        .await?;
    assert_eq!(st, StatusCode::OK, "{reply}");
    let id1 = RunId::parse(reply["run_id"].as_str().ok_or("run_id")?)?;
    let inv: Value = serde_json::from_slice(&std::fs::read(fx.home.join("resources.json"))?)?;
    let id_c = id1.clone();
    let rec = fx
        .app
        .engine()
        .hub()
        .execution_read(move |r| r.by_run(&id_c))
        .await?
        .ok_or("b")?;
    assert_eq!(
        rec.binding.policy["prerequisites"],
        inv["repos"][fx.repo_id.as_str()]
    );
    assert_eq!(rec.binding.policy["policy"], pol);
    let b = rec.binding.rigour_binding_or_legacy()?;
    assert_eq!(
        (b.minimum_rigour, b.actual_rigour),
        (Rigour::Formal, Rigour::Formal)
    );
    assert_eq!(
        b.approval_ref.as_ref().map(ApprovalRef::as_str),
        Some("apr-1")
    );
    assert_eq!(b.design_revision.as_deref(), Some("rev-1"));
    let proof = FormalProofSpec::BaseScript {
        script_path: ".swarm/formal/check".into(),
    };
    assert_eq!(b.formal_proof, Some(proof));
    let snap = fx.snap(&id1).await?;
    assert_eq!(
        (snap.rigour, snap.minimum_rigour, apr_ref(&snap)),
        (Rigour::Formal, Some(Rigour::Formal), Some("apr-1"))
    );
    fx.release(&id1).await?;

    let mut pol_def = pol.clone();
    pol_def["default_approval_ref"] = json!("apr-1");
    fx.write_scoped(&pol_def, &json!({"apr-1":apr}))?;
    let p_def = fx.admit("b-def", Some("formal"), None, Some("rev-1"));
    let s2 = fx
        .run_snap(&fx.scoped(D, "admit_run_v1", p_def).await?)
        .await?;
    assert_eq!(apr_ref(&s2), Some("apr-1"));
    fx.app.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn schema_advertises_optional_rigour_fields_and_preserves_legacy_admission() -> TestRes {
    let fx = Fixture::open(None).await?;
    let pol = json!({"policy_version":"v1","max_retries":2,"max_concurrent":1,"actions":["retry"]});
    fx.write_scoped(&pol, &json!({}))?;
    let tools = fx.scoped(D, "", json!({})).await?;
    let list = tools.as_array().ok_or("tools")?;
    let admit = list
        .iter()
        .find(|t| t["name"] == AdmitRunRequest::NAME)
        .ok_or("admit")?;
    let schema = &admit["inputSchema"];
    assert_eq!(schema["additionalProperties"], false);
    let req = schema["required"].as_array().ok_or("required")?;
    assert_eq!(req.len(), 10, "{req:?}");
    for k in "workspace_id repo_id issue_uuid brief_revision base_sha attempt correlation_id policy_version title goal".split(' ') {
        assert!(req.contains(&json!(k)), "missing {k}");
    }
    let props = schema["properties"].as_object().ok_or("properties")?;
    for k in ["rigour", "approval_ref", "design_revision"] {
        let prop = props
            .get(k)
            .ok_or_else(|| format!("missing optional '{k}'"))?;
        assert_eq!(prop["type"], "string", "{k}: {prop}");
        assert!(!req.contains(&json!(k)), "{k} must be optional");
    }
    if let Some(allowed) = props["rigour"].get("enum") {
        assert_eq!(allowed, &json!(["tweak", "fast", "standard", "formal"]));
    }
    let legacy = fx.admit("b-legacy", None, None, None);
    let dec: AdmitRunRequest = serde_json::from_value(legacy.clone())?;
    assert_eq!(
        (dec.rigour, dec.approval_ref, dec.design_revision),
        (None, None, None)
    );
    let mut bad = legacy.clone();
    bad["unexpected"] = json!(true);
    assert!(serde_json::from_value::<AdmitRunRequest>(bad.clone()).is_err());
    fx.deny_admit(D, bad).await?;
    let rep = fx.scoped(D, "admit_run_v1", legacy).await?;
    assert_eq!(fx.run_snap(&rep).await?.rigour, Rigour::Standard);
    fx.app.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn ordinary_agent_launch_enforces_trusted_floor_parity() -> TestRes {
    let fx = Fixture::open(Some("standard")).await?;
    let spec = crate::service_ops::launch_spec(fx.launch_req("Ship", Rigour::Formal, None)?)?;
    assert_eq!(spec.rigour, Rigour::Formal);
    assert!(crate::service_ops::launch_spec(fx.launch_req("  ", Rigour::Standard, None)?).is_err());

    let fast = json!({"repo_id":fx.repo_id,"goal":"d","rigour":"fast"});
    assert_eq!(fx.deny_agent(&fast).await?, StatusCode::PRECONDITION_FAILED);
    for k in ["approval_ref", "design_revision", "workspace_id"] {
        let arg = json!({"repo_id":fx.repo_id,"goal":"g","rigour":"standard",k:"x"});
        assert!(
            fx.mcp("launch_run", arg)
                .await
                .err()
                .ok_or(k)?
                .contains("unknown argument")
        );
    }

    let ws_apr = fx.apr("apr-ws", Some("ws"), "rev-ws", "formal", false);
    let pol = json!({"policy_version":"v1","max_retries":1,"minimum_rigour":"standard","require_approval_ref":true,"max_concurrent":2,"actions":["retry"]});
    fx.write_scoped(&pol, &json!({"apr-ws":ws_apr}))?;
    for r in ["standard", "formal"] {
        let b = json!({"repo_id":fx.repo_id,"goal":"g","rigour":r});
        assert!(fx.deny_agent(&b).await?.is_client_error());
    }
    let mut pol_ws = pol.clone();
    pol_ws["default_approval_ref"] = json!("apr-ws");
    fx.write_scoped(&pol_ws, &json!({"apr-ws":ws_apr}))?;
    let bf = json!({"repo_id":fx.repo_id,"goal":"g","rigour":"formal"});
    assert_eq!(fx.deny_agent(&bf).await?, StatusCode::CONFLICT);
    assert_eq!(fx.app.list_runs(None).await?.runs.len(), 0);

    let global = fx.apr("apr-g", None, "rev-g", "standard", true);
    let mut pol_g = pol.clone();
    pol_g["default_approval_ref"] = json!("apr-g");
    fx.write_scoped(&pol_g, &json!({"apr-g":global}))?;
    assert_eq!(fx.deny_agent(&fast).await?, StatusCode::PRECONDITION_FAILED);
    let std_b = json!({"repo_id":fx.repo_id,"goal":"ship","rigour":"standard"});
    let sm = fx
        .run_snap(&fx.mcp("launch_run", std_b.clone()).await?)
        .await?;
    assert_eq!(
        (sm.rigour, sm.minimum_rigour, apr_ref(&sm)),
        (Rigour::Standard, Some(Rigour::Standard), Some("apr-g"))
    );
    let (st, h_ok) = fx.agent_http(&std_b).await?;
    assert_eq!(st, StatusCode::OK, "{h_ok}");
    assert_eq!(apr_ref(&fx.run_snap(&h_ok).await?), Some("apr-g"));
    fx.app.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn owner_cli_override_and_actor_preserved_and_unreachable_from_mcp_or_scoped_tokens()
-> TestRes {
    let fx = Fixture::open(None).await?;
    let pol = json!({"policy_version":"v1","max_retries":1,"max_concurrent":1,"actions":["retry"]});
    fx.write_scoped(&pol, &json!({}))?;
    let req = fx.launch_req("Owner launch", Rigour::Fast, Some(20.0))?;
    assert!(
        fx.app
            .launch_run_with_cli_override(req.clone(), "  ".into())
            .await
            .is_err()
    );
    let cli = fx
        .app
        .launch_run_with_cli_override(req.clone(), "waiver".into())
        .await?;
    let s = fx.snap(&cli.run_id).await?;
    assert_eq!(
        (s.cli_override_reason.as_deref(), s.budget.max_cost_usd),
        (Some("waiver"), Some(20.0))
    );
    let owner = fx.app.launch_run(req.clone(), Actor::Owner).await?;
    assert_eq!(
        fx.snap(&owner.run_id).await?.budget.max_cost_usd,
        Some(20.0)
    );
    assert!(fx.app.launch_run(req, Actor::Agent).await.is_err());

    let mcp_tools = serde_json::to_string(&crate::tool_list())?;
    assert!(
        !mcp_tools.contains("launch_run_with_cli_override")
            && !mcp_tools.contains("cli_override_reason")
    );
    let g = json!({"repo_id":fx.repo_id,"goal":"g","rigour":"fast"});
    assert!(
        fx.mcp("launch_run_with_cli_override", g.clone())
            .await
            .is_err()
    );
    let mut smug_cli = g.clone();
    smug_cli["cli_override_reason"] = json!("w");
    let cli_err = fx.mcp("launch_run", smug_cli).await.err().ok_or("cli")?;
    assert!(cli_err.contains("unknown argument"), "{cli_err}");
    let mut over = g.clone();
    over["max_cost_usd"] = json!(20.0);
    let cap_err = fx.mcp("launch_run", over).await.err().ok_or("cap")?;
    assert!(cap_err.contains("ceiling"), "{cap_err}");
    let mut under = g.clone();
    under["max_cost_usd"] = json!(4.0);
    let ok_cap = fx.run_snap(&fx.mcp("launch_run", under).await?).await?;
    assert_eq!(ok_cap.budget.max_cost_usd, Some(4.0));
    for (tok, scheme) in [(D, "SwarmDispatcher"), (A, "SwarmPrivate")] {
        let list = fx.scoped(tok, "", json!({})).await?.to_string();
        assert!(!list.contains("launch_run") && !list.contains("cli_override"));
        assert!(
            fx.scoped(tok, "launch_run_with_cli_override", g.clone())
                .await?
                .is_null()
        );
        let auth = format!("{scheme} {tok}");
        assert_eq!(
            fx.post("/api/runs", &auth, None, &g).await?.0,
            StatusCode::UNAUTHORIZED
        );
    }
    let mut smug = fx.admit("b-smug", None, None, None);
    smug["cli_override_reason"] = json!("waive");
    fx.deny_admit(D, smug).await?;
    fx.app.shutdown().await;
    Ok(())
}
