//! Full-Scope PDD proof suite for T3 (`campaign-t3-integrations-3-3-full-in-app`, Tier: Stateful).
//! INV-L1: `src/core/linear.rs` domain types, seeded `proptest` laws & validators.
//! INV-L2: Mock Linear GraphQL (raw `Authorization`, redaction) + `/api/repos/{id}/linear/*` + remote 401.
//! INV-L3: `SwarmHub::sync_linear_lifecycle_for_run` + resilience + no-op + Advisor MCP Linear tools.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::similar_names,
    reason = "PDD proof suite"
)]

use crate::isolated;
use std::collections::HashMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex, atomic::AtomicU8, atomic::Ordering};

use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::{Json, Router, extract::State, routing::post};
use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

use swarm_runner::adapters::advisor_mcp::advisor_tool_definitions;
use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::{AdvisorStore, SwarmHub};
use swarm_runner::adapters::hub_web::{PeerIpOverride, build_hub_router};
use swarm_runner::adapters::integrations::IntegrationEndpoints;
use swarm_runner::adapters::secrets::set_secret;
use swarm_runner::core::advisor::{
    BriefStatus, is_read_only_acp_tool_allowed, validate_brief_proposal,
};
use swarm_runner::core::integrations::{
    IntegrationProvider, LinearRepoBinding, RepoIntegrationsConfig,
};
use swarm_runner::core::linear::{
    CreateLinearCommentInput, CreateLinearIssueInput, LinearComment, LinearCycle, LinearIssue,
    LinearLabel, LinearProject, LinearTeam, LinearTeamMetadata, LinearUser, LinearWorkflowState,
    SwarmLifecycleEvent as Ev, UpdateLinearIssueInput, build_linear_brief_seed,
    format_linear_sync_comment, resolve_lifecycle_target_state, validate_create_linear_comment,
    validate_create_linear_issue, validate_update_linear_issue,
};

#[derive(Debug, Default)]
struct NoopExec;
impl TurnExecutor for NoopExec {
    fn execute_turn(&self, _r: TurnRequest) -> BoxTurnFuture<'_> {
        let o = TurnOutcome {
            session_id: Some("m".into()),
            final_text: "ok".into(),
            quota_exhausted: false,
        };
        Box::pin(async move { Ok(o) })
    }
}

fn init_git(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("README.md"), "# t3\n").unwrap();
    let cs = "init -q|config user.email t@t.io|config user.name T|add .|commit -q -m i";
    for c in cs.split('|') {
        let st = Command::new("git")
            .args(c.split(' '))
            .current_dir(dir)
            .status();
        assert!(st.unwrap().success());
    }
}

fn mk_bind(sync: bool, p: Option<&str>, r: Option<&str>, d: Option<&str>) -> LinearRepoBinding {
    let raw = json!({"team_id":"tm_eng","team_key":"ENG","team_name":"Engineering","project_id":"proj_1","project_name":"Hub","auto_sync_lifecycle":sync,"in_progress_state_id":p,"in_review_state_id":r,"done_state_id":d});
    serde_json::from_value(raw).unwrap()
}

type OptV = Option<Value>;
struct Client<'a>(&'a Router, IpAddr, &'a str);
impl Client<'_> {
    async fn req(&self, m: &str, u: &str, tok: Option<&str>, b: OptV) -> (StatusCode, String) {
        let mut rb = Request::builder().method(m).uri(u);
        rb = rb
            .header(header::HOST, self.2)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(t) = tok {
            rb = rb.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        let body = b.map_or_else(Body::empty, |v| Body::from(v.to_string()));
        let mut req = rb.body(body).unwrap();
        req.extensions_mut().insert(PeerIpOverride(self.1));
        let resp = self.0.clone().oneshot(req).await.unwrap();
        let sc = resp.status();
        let raw = to_bytes(resp.into_body(), 1 << 22).await.unwrap();
        (sc, String::from_utf8_lossy(&raw).into_owned())
    }
    async fn j(&self, m: &str, u: &str, b: OptV) -> (StatusCode, Value, String) {
        let (sc, raw) = self.req(m, u, None, b).await;
        (sc, serde_json::from_str(&raw).unwrap_or(Value::Null), raw)
    }
}

type Sp = (String, String);
type MockData = (Vec<Value>, HashMap<String, Vec<Value>>, Vec<Sp>, Vec<Sp>);
type GqlRes = (StatusCode, Json<Value>);
struct MockLin(String, AtomicU8, Mutex<MockData>);

const FIX: &str = r##"{"states":[{"id":"st_todo","name":"Todo","type":"unstarted","color":"#94a3b8"},{"id":"st_prog","name":"In Progress","type":"started","color":"#f59e0b"},{"id":"st_rev","name":"In Review","type":"started","color":"#8b5cf6"},{"id":"st_done","name":"Done","type":"completed","color":"#22c55e"}],"issues":[{"id":"lin_iss_1","identifier":"ENG-101","title":"Fix sync race","description":"Handle retries","priority":2,"url":"https://linear.app/acme/issue/ENG-101","state":{"id":"st_todo","name":"Todo","type":"unstarted","color":"#94a3b8"},"assignee":{"id":"u_ada","name":"Ada","email":"ada@acme.test"},"cycle":{"id":"cyc_12","number":12,"name":"Cycle 12","startsAt":"2026-12-01","endsAt":"2026-12-14","isActive":true},"project":{"id":"proj_1","name":"Hub","state":"started"},"labels":{"nodes":[{"id":"lbl_bug","name":"bug","color":"#ef4444"}]},"createdAt":"2026-12-01T10:00:00Z","updatedAt":"2026-12-02T10:00:00Z"},{"id":"lin_iss_2","identifier":"ENG-102","title":"Add cycle filter","description":"Filter by cycle","priority":3,"url":"https://linear.app/acme/issue/ENG-102","state":{"id":"st_prog","name":"In Progress","type":"started","color":"#f59e0b"},"assignee":null,"cycle":null,"project":null,"labels":{"nodes":[{"id":"lbl_ui","name":"ui","color":"#3b82f6"}]},"createdAt":"2026-12-01T11:00:00Z","updatedAt":"2026-12-02T11:00:00Z"}],"c1":{"id":"cmt_1","body":"Initial triage note","createdAt":"2026-12-02T12:00:00Z","user":{"id":"u_ada","name":"Ada","email":"ada@acme.test"}},"cycles":[{"id":"cyc_12","number":12,"name":"Cycle 12","startsAt":"2026-12-01","endsAt":"2026-12-14","isActive":true}],"projects":[{"id":"proj_1","name":"Hub","state":"started"}],"labels":[{"id":"lbl_bug","name":"bug","color":"#ef4444"},{"id":"lbl_ui","name":"ui","color":"#3b82f6"}],"users":[{"id":"u_ada","name":"Ada","email":"ada@acme.test"}]}"##;

fn vs<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    let pick = |p: &&str| v.pointer(p).and_then(Value::as_str);
    keys.iter().find_map(pick).filter(|s| !s.trim().is_empty())
}

async fn mock_gql(State(st): State<Arc<MockLin>>, h: HeaderMap, Json(b): Json<Value>) -> GqlRes {
    let fail = st.1.load(Ordering::SeqCst);
    let bad_a = h.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) != Some(st.0.as_str());
    if bad_a || fail > 0 {
        let code = if bad_a {
            401
        } else {
            200 + u16::from(fail == 1) * 300
        };
        let e = json!({"errors":[{"message": format!("err {fail} {}", st.0)}]});
        return (StatusCode::from_u16(code).unwrap(), Json(e));
    }
    let (q, vars) = (b["query"].as_str().unwrap_or(""), &b["variables"]);
    let fx: Value = serde_json::from_str(FIX).unwrap();
    let s_arr = fx["states"].as_array().unwrap();
    let inp = vars.get("input").unwrap_or(vars);
    let mut d = st.2.lock().unwrap();
    let data = if q.contains("issueCreate") {
        let idx = d.0.len() + 1;
        let (id, ident) = (format!("lin_iss_{idx}"), format!("ENG-{}", 100 + idx));
        let p_st = |s: &&Value| s["id"] == inp["stateId"];
        let so = s_arr.iter().find(p_st).unwrap_or(&s_arr[0]);
        let iss = json!({"id":id,"identifier":ident,"title":inp["title"].as_str().unwrap_or(""),"description":inp["description"].as_str(),"priority":inp["priority"].as_u64().unwrap_or(0),"url":format!("https://linear.app/acme/issue/{ident}"),"state":so,"assignee":null,"cycle":null,"project":null,"labels":{"nodes":[]},"createdAt":"2026-12-04T00:00:00Z","updatedAt":"2026-12-04T00:00:00Z"});
        d.0.push(iss.clone());
        json!({"issueCreate":{"success":true,"issue":iss}})
    } else if q.contains("issueUpdate") {
        let id = vs(vars, &["/id", "/issueId"]).unwrap_or("lin_iss_1");
        let ns = inp["stateId"].as_str().unwrap_or("").to_owned();
        d.2.push((id.into(), ns.clone()));
        let mut out = Value::Null;
        if let Some(iss) = d.0.iter_mut().find(|i| i["id"] == id) {
            if !inp["title"].is_null() {
                iss["title"] = inp["title"].clone();
            }
            if let Some(so) = s_arr.iter().find(|s| s["id"] == ns) {
                iss["state"] = so.clone();
            }
            out = iss.clone();
        }
        json!({"issueUpdate":{"success":true,"issue":out}})
    } else if q.contains("commentCreate") {
        let iid = vs(vars, &["/input/issueId", "/issueId"]).unwrap_or("lin_iss_1");
        let body = vs(vars, &["/input/body", "/body"]).unwrap_or("");
        d.3.push((iid.into(), body.into()));
        let cid = format!("cmt_{}", d.3.len() + 1);
        let cmt = json!({"id":cid,"body":body,"createdAt":"2026-12-04T00:05:00Z","user":{"id":"u_ada","name":"Ada","email":"ada@acme.test"}});
        d.1.entry(iid.into()).or_default().push(cmt.clone());
        json!({"commentCreate":{"success":true,"comment":cmt}})
    } else if q.contains("issue(") {
        let id = vs(vars, &["/id", "/issueId"]).unwrap_or("lin_iss_1");
        let eq = |i: &&Value| i["id"] == id;
        let mut iss = d.0.iter().find(eq).cloned().unwrap_or(Value::Null);
        iss["comments"] = json!({"nodes": d.1.get(id).cloned().unwrap_or_default()});
        json!({"issue":iss})
    } else if q.contains("issues") {
        let sf = vs(vars, &["/stateId", "/filter/state/id/eq"]);
        let cf = vs(vars, &["/cycleId", "/filter/cycle/id/eq"]);
        let ok_s = |i: &&Value| sf.is_none_or(|s| i["state"]["id"] == s);
        let ok_c = |i: &&Value| cf.is_none_or(|c| i["cycle"]["id"] == c);
        let flt: Vec<Value> = d.0.iter().filter(|i| ok_s(i) && ok_c(i)).cloned().collect();
        json!({"issues":{"nodes":flt},"team":{"id":"tm_eng","key":"ENG","name":"Engineering","issues":{"nodes":flt}}})
    } else {
        json!({"team":{"id":"tm_eng","key":"ENG","name":"Engineering","states":{"nodes":fx["states"]},"cycles":{"nodes":fx["cycles"]},"projects":{"nodes":fx["projects"]},"labels":{"nodes":fx["labels"]},"members":{"nodes":fx["users"]}},"users":{"nodes":fx["users"]},"cycles":{"nodes":fx["cycles"]}})
    };
    (StatusCode::OK, Json(json!({"data": data})))
}

async fn do_sync(h: &SwarmHub<NoopExec>, r: &str, bs: &[String], ev: Ev) {
    h.sync_linear_lifecycle_for_run(r, "run-sync-1", "C", bs, ev, "ok")
        .await;
}

#[test]
fn inv_l1_pure_core_isolation_types_and_validators() {
    let m: LinearTeamMetadata = serde_json::from_str(r##"{"team":{"id":"tm_eng","key":"ENG","name":"Engineering"},"states":[{"id":"st_p","name":"In Progress","state_type":"started","color":"#f59e0b"}],"cycles":[{"id":"c1","number":12,"name":"C12","starts_at":null,"ends_at":null,"is_active":true}],"projects":[{"id":"p1","name":"Hub","state":"started"}],"labels":[{"id":"l1","name":"bug","color":"#ef4444"}],"users":[{"id":"u1","name":"Ada","email":"a@b.c"}]}"##).unwrap();
    let _: (&LinearTeam, &LinearCycle, &LinearProject) = (&m.team, &m.cycles[0], &m.projects[0]);
    let _: (&LinearLabel, &LinearUser) = (&m.labels[0], &m.users[0]);
    let m2: LinearTeamMetadata = serde_json::from_value(json!(m)).unwrap();
    assert_eq!(m2, m);
    let cs = r#"{"id":"cm1","body":"hi","user_name":"Ada","created_at":"2026-12-04T00:00:00Z"}"#;
    let cm: LinearComment = serde_json::from_str(cs).unwrap();
    let cm2: LinearComment = serde_json::from_value(json!(cm)).unwrap();
    assert_eq!(cm2, cm);
    let pr = Some("https://github.com/a/b/pull/1".into());
    for ev in [Ev::Launched, Ev::Completed { pr_url: pr }, Ev::Stopped] {
        let back: Ev = serde_json::from_value(json!(ev)).unwrap();
        assert_eq!(back, ev);
    }
    let mut ci: CreateLinearIssueInput = serde_json::from_str(r#"{"team_id":"tm_eng","title":"Ship","description":"d","priority":2,"state_id":null,"assignee_id":null,"cycle_id":null,"project_id":null,"label_ids":[]}"#).unwrap();
    assert!(validate_create_linear_issue(&ci).is_ok());
    for (tid, t, pr) in [(" ", "Ship", 2), ("tm_eng", " ", 2), ("tm_eng", "Ship", 5)] {
        (ci.team_id, ci.title, ci.priority) = (tid.into(), t.into(), Some(pr));
        assert!(validate_create_linear_issue(&ci).is_err());
    }
    let mut ui: UpdateLinearIssueInput = serde_json::from_str(r#"{"title":null,"description":null,"priority":null,"state_id":null,"assignee_id":null,"cycle_id":null,"project_id":null,"label_ids":null}"#).unwrap();
    for (t, pr) in [(None, None), (Some(" "), None), (None, Some(5))] {
        (ui.title, ui.priority) = (t.map(Into::into), pr);
        assert!(validate_update_linear_issue(&ui).is_err());
    }
    (ui.title, ui.priority, ui.state_id) = (None, None, Some("st_d".into()));
    assert!(validate_update_linear_issue(&ui).is_ok());
    let cb = CreateLinearCommentInput { body: " ".into() };
    let co = CreateLinearCommentInput { body: "ok".into() };
    assert!(validate_create_linear_comment(&cb).is_err());
    assert!(validate_create_linear_comment(&co).is_ok());
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 128, failure_persistence: None, rng_seed: RngSeed::Fixed(0x5EED_11EA_0003), ..ProptestConfig::default() })]
    #[test]
    fn inv_l1_lifecycle_state_comment_seed_and_validator_laws(
        has_s in any::<bool>(), has_r in any::<bool>(), has_d in any::<bool>(),
        ov_m in 0u8..3u8, ev_k in 0u8..4u8, prio in 1u8..=4u8, bad_p in 5u8..=255u8,
        run_id in "run-[a-z0-9]{4,10}", title in "[A-Za-z0-9 ]{4,24}", sum in "[A-Za-z0-9 .,_-]{4,28}", lbl in "[a-z]{3,10}",
    ) {
        let mk = |id: &str, name: &str, st: &str| LinearWorkflowState { id: id.into(), name: name.into(), state_type: st.into(), color: "#111".into() };
        let mut st = vec![mk("st_todo", "Todo", "unstarted")];
        if has_s { st.push(mk("st_s1", "In Progress", "started")); }
        if has_r { st.push(mk("st_r1", "in review", "started")); }
        if has_d { st.push(mk("st_d1", "Done", "completed")); } st.push(mk("st_ov", "Custom", "started"));
        let ov = match ov_m { 0 => None, 1 => Some("st_ov"), _ => Some("st_ghost") }; let b = mk_bind(true, ov, ov, ov);
        let pr = "https://github.com/acme/demo/pull/42".to_owned();
        let ev = match ev_k { 0 => Ev::Launched, 1 => Ev::Completed { pr_url: Some(pr) }, 2 => Ev::Completed { pr_url: None }, _ => Ev::Stopped };
        let has = |o: &Option<String>| o.as_ref().filter(|x| st.iter().any(|s| &s.id == *x)).cloned();
        let by_t = |t: &str| st.iter().find(|s| s.state_type.eq_ignore_ascii_case(t)).map(|s| s.id.clone());
        let rev = || st.iter().find(|s| s.name.trim().eq_ignore_ascii_case("in review")).map(|s| s.id.clone());
        let exp = match &ev {
            Ev::Launched => has(&b.in_progress_state_id).or_else(|| by_t("started")),
            Ev::Completed { pr_url: Some(_) } => has(&b.in_review_state_id).or_else(rev).or_else(|| has(&b.done_state_id)).or_else(|| by_t("completed")),
            Ev::Completed { pr_url: None } => has(&b.done_state_id).or_else(|| by_t("completed")),
            Ev::Stopped => None,
        };
        let got = resolve_lifecycle_target_state(&st, &b, &ev); prop_assert_eq!(got.clone(), exp);
        let sr = resolve_lifecycle_target_state(&st, &b, &Ev::Stopped); prop_assert_eq!(sr, None);
        if let Some(ref id) = got { let ok_id = st.iter().any(|s| &s.id == id); prop_assert!(ok_id); }
        let c1 = format_linear_sync_comment(&run_id, &title, &ev, &sum); prop_assert_eq!(&c1, &format_linear_sync_comment(&run_id, &title, &ev, &sum));
        let ok_c = c1.contains(run_id.trim()) && c1.contains(title.trim()) && c1.contains(sum.trim()); prop_assert!(ok_c);
        if let Ev::Completed { pr_url: Some(ref u) } = ev { prop_assert!(c1.contains(u.as_str())); }
        let (cl, cc, cs) = (format_linear_sync_comment(&run_id, &title, &Ev::Launched, &sum), format_linear_sync_comment(&run_id, &title, &Ev::Completed { pr_url: None }, &sum), format_linear_sync_comment(&run_id, &title, &Ev::Stopped, &sum));
        prop_assert!(cl != cc && cc != cs && cl != cs);
        let mut iss: LinearIssue = serde_json::from_str(r#"{"id":"lin_p","identifier":"ENG-77","title":"t","description":"d","priority":1,"url":"https://linear.app/acme/issue/ENG-77","state":null,"assignee":null,"cycle":null,"project":null,"labels":[],"created_at":"2026-12-04T00:00:00Z","updated_at":"2026-12-04T00:00:00Z"}"#).unwrap();
        iss.title = title.clone(); iss.description = Some(sum.clone()); iss.priority = prio; iss.labels = vec![LinearLabel { id: "l1".into(), name: lbl.clone(), color: "#111".into() }];
        let (bt, bg, bd) = build_linear_brief_seed(&iss); prop_assert_eq!((bt.clone(), bg.clone(), bd.clone()), build_linear_brief_seed(&iss));
        prop_assert!(validate_brief_proposal(&bt, &bg).is_ok());
        let ok_s = bt.contains("ENG-77") && bt.contains(title.trim()) && bg.contains("ENG-77") && bg.contains(sum.trim()) && bg.contains(&iss.url) && bg.contains(&lbl); prop_assert!(ok_s);
        let dj = bd.join("\n"); prop_assert!(!bd.is_empty() && dj.contains("ENG-77") && dj.contains(&iss.url));
        let alt = if prio == 1 { 4 } else { 1 }; let alt_iss = LinearIssue { priority: alt, ..iss }; prop_assert_ne!((bt, bg, bd), build_linear_brief_seed(&alt_iss));
        let mut ci: CreateLinearIssueInput = serde_json::from_str(r#"{"team_id":"tm_1","title":"T","description":null,"priority":2,"state_id":null,"assignee_id":null,"cycle_id":null,"project_id":null,"label_ids":[]}"#).unwrap();
        ci.priority = Some(bad_p); let is_b = validate_create_linear_issue(&ci).is_err(); ci.priority = Some(prio); let is_g = validate_create_linear_issue(&ci).is_ok(); prop_assert!(is_b && is_g);
    }
}

#[tokio::test]
async fn inv_l2_l3_routes_crud_import_autosync_resilience_and_mcp() {
    if !isolated::rerun(
        "pdd_linear_integration::inv_l2_l3_routes_crud_import_autosync_resilience_and_mcp",
    ) {
        return;
    }
    let lin_s = "lin_api_T3MockLinearSecret777333";
    let fx: Value = serde_json::from_str(FIX).unwrap();
    let iss0 = fx["issues"].as_array().unwrap().clone();
    let cmts = HashMap::from([("lin_iss_1".into(), vec![fx["c1"].clone()])]);
    let md = Mutex::new((iss0, cmts, vec![], vec![]));
    let mock = Arc::new(MockLin(lin_s.into(), AtomicU8::new(0), md));
    let m_app = Router::new()
        .route("/graphql", post(mock_gql))
        .with_state(Arc::clone(&mock));
    let ba = SocketAddr::from(([127, 0, 0, 1], 0));
    let ln = tokio::net::TcpListener::bind(ba).await.unwrap();
    let addr = ln.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(ln, m_app).await;
    });
    let tmp = TempDir::new().unwrap();
    let (home, repo_dir) = (tmp.path().join("hub"), tmp.path().join("repo"));
    init_git(&repo_dir);
    let hub = Arc::new(SwarmHub::open(home.clone(), Arc::new(NoopExec)).unwrap());
    let ep = IntegrationEndpoints::new("http://127.0.0.1:9", format!("http://{addr}/graphql"));
    hub.set_integration_endpoints(ep);
    let reg = hub.register_repo(&repo_dir).unwrap();
    let app = build_hub_router(Arc::clone(&hub));
    let lo = Client(&app, IpAddr::V4(Ipv4Addr::LOCALHOST), "127.0.0.1:7742");
    let b = format!("/api/repos/{}/linear", reg.id);
    let (um, ui) = (format!("{b}/metadata"), format!("{b}/issues"));
    let ui1 = format!("{ui}/lin_iss_1");
    let uc = format!("{ui1}/comments");
    let (ok, cr) = (StatusCode::OK, StatusCode::CREATED);
    let (bad, pre) = (StatusCode::BAD_REQUEST, StatusCode::PRECONDITION_FAILED);
    let s0 = lo.j("GET", &um, None).await.0;
    assert!(s0 == bad || s0 == pre);
    set_secret(&home, "LINEAR_API_KEY", lin_s).unwrap();
    let s1 = lo.j("GET", &ui, None).await.0;
    assert!(s1 == bad || s1 == pre);
    let store = AdvisorStore::open(&repo_dir).unwrap();
    let save_b = |sync| {
        let lin = mk_bind(sync, Some("st_prog"), Some("st_rev"), Some("st_done"));
        let cfg = RepoIntegrationsConfig {
            github: None,
            linear: Some(lin),
        };
        store.save_repo_integrations(&cfg).unwrap();
    };
    save_b(true);
    let (sc, mv, _) = lo.j("GET", &um, None).await;
    assert!(sc == ok && mv["team"]["key"] == json!("ENG"));
    for k in "states|cycles|projects|labels|users".split('|') {
        assert!(!mv[k].as_array().unwrap().is_empty(), "missing {k}");
    }
    let (sc, lv, _) = lo.j("GET", &ui, None).await;
    assert!(sc == ok && lv["issues"].as_array().unwrap().len() == 2);
    let (_, fv, _) = lo.j("GET", &format!("{ui}?state_id=st_prog"), None).await;
    let fl = fv["issues"].as_array().unwrap();
    assert!(fl.len() == 1 && fl[0]["identifier"] == json!("ENG-102"));
    let (sc, dv, _) = lo.j("GET", &ui1, None).await;
    assert!(sc == ok && dv["issue"]["identifier"] == json!("ENG-101"));
    assert_eq!(dv["comments"][0]["body"], json!("Initial triage note"));
    assert!(
        !dv["metadata"]["states"].as_array().unwrap().is_empty(),
        "missing states"
    );
    let bads = [
        ("POST", ui.as_str(), json!({"title":" ","priority":9})),
        ("PATCH", ui1.as_str(), json!({"priority":8})),
        ("POST", uc.as_str(), json!({"body":" "})),
    ];
    for (m, u, body) in bads {
        assert_eq!(lo.j(m, u, Some(body)).await.0, bad);
    }
    let pn = json!({"title":"New","description":"D","priority":2});
    let (sc, cv, _) = lo.j("POST", &ui, Some(pn)).await;
    assert!((sc == ok || sc == cr) && cv["issue"]["identifier"] == json!("ENG-103"));
    assert_eq!(mock.2.lock().unwrap().0.len(), 3);
    let uo = json!({"title":"Fix v2","state_id":"st_prog"});
    let (sc, uv, _) = lo.j("PATCH", &ui1, Some(uo)).await;
    assert!(sc == ok && uv["issue"]["title"] == json!("Fix v2"));
    let (sc, cmv, _) = lo.j("POST", &uc, Some(json!({"body":"Triaged"}))).await;
    assert!((sc == ok || sc == cr) && cmv["comment"]["body"] == json!("Triaged"));
    let (sc, sav, _) = lo.j("POST", &format!("{ui1}/send-to-advisor"), None).await;
    assert!(sc == ok && sav["link"]["key"] == json!("ENG-101"));
    let ext = store.find_issue_link_by_external(IntegrationProvider::Linear, "lin_iss_1");
    assert!(ext.unwrap().is_some());
    let msgs = store.list_messages(20).unwrap();
    assert!(msgs.iter().any(|m| m.content.contains("ENG-101")));
    let u_cb = format!("{ui}/lin_iss_2/create-brief");
    let (sc, cbv, _) = lo.j("POST", &u_cb, None).await;
    assert!(sc == ok || sc == cr);
    let bid = cbv["brief"]["id"].as_str().unwrap().to_owned();
    let prop = store.get_brief_proposal(&bid).unwrap();
    assert_eq!(prop.status, BriefStatus::Pending);
    let lnk_b = || store.find_issue_link_by_brief(&bid).unwrap().unwrap();
    assert_eq!(lnk_b().external_id, "lin_iss_2");
    let (_, enr, _) = lo.j("GET", &ui, None).await;
    let e_arr = enr["issues"].as_array().unwrap();
    let e2 = e_arr.iter().find(|i| i["id"] == "lin_iss_2").unwrap();
    assert_eq!(e2["link"]["brief_id"], json!(bid));
    mock.1.store(2, Ordering::SeqCst);
    let (ec, _, eraw) = lo.j("GET", &um, None).await;
    assert!(!ec.is_success() && !eraw.contains(lin_s));
    mock.1.store(0, Ordering::SeqCst);
    let last_u = || mock.2.lock().unwrap().2.last().cloned();
    let last_c = || mock.2.lock().unwrap().3.last().unwrap().1.clone();
    let cnts = || {
        let d = mock.2.lock().unwrap();
        (d.2.len(), d.3.len())
    };
    do_sync(&hub, &reg.id, std::slice::from_ref(&bid), Ev::Launched).await;
    assert_eq!(lnk_b().run_id.as_deref(), Some("run-sync-1"));
    assert_eq!(last_u(), Some(("lin_iss_2".into(), "st_prog".into())));
    assert!(last_c().contains("run-sync-1"));
    let pr = "https://github.com/acme/demo/pull/7".to_owned();
    let pr_ev = Ev::Completed {
        pr_url: Some(pr.clone()),
    };
    do_sync(&hub, &reg.id, &[], pr_ev).await;
    assert_eq!(last_u(), Some(("lin_iss_2".into(), "st_rev".into())));
    assert!(last_c().contains(&pr));
    let ev_done = Ev::Completed { pr_url: None };
    do_sync(&hub, &reg.id, &[], ev_done.clone()).await;
    assert_eq!(last_u(), Some(("lin_iss_2".into(), "st_done".into())));
    let pre_s = cnts();
    do_sync(&hub, &reg.id, &[], Ev::Stopped).await;
    assert_eq!(cnts(), (pre_s.0, pre_s.1 + 1));
    for mode in [1u8, 2u8] {
        mock.1.store(mode, Ordering::SeqCst);
        do_sync(&hub, &reg.id, &[], ev_done.clone()).await;
    }
    mock.1.store(0, Ordering::SeqCst);
    save_b(false);
    let c_before = cnts();
    do_sync(&hub, &reg.id, &[], ev_done).await;
    assert_eq!(cnts(), c_before);
    let defs = advisor_tool_definitions();
    let arr = defs.as_array().unwrap();
    for tool in "linear_list_issues|linear_get_issue|linear_list_cycles".split('|') {
        let ok_t = is_read_only_acp_tool_allowed(Some("other"), Some(tool));
        assert!(ok_t && arr.iter().any(|t| t["name"] == tool), "mcp: {tool}");
    }
    let tok = hub.advisor_token(&reg.id).unwrap();
    let mu = format!("/advisor-mcp/{}", reg.id);
    let (e_arg, g_arg) = (json!({}), json!({"issue_id":"lin_iss_1"}));
    let cases = [
        ("linear_list_issues", e_arg.clone(), "ENG-101"),
        ("linear_get_issue", g_arg, "Initial triage note"),
        ("linear_list_cycles", e_arg, "Cycle 12"),
    ];
    for (name, args, needle) in cases {
        let rpc = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}});
        let (mc, mr) = lo.req("POST", &mu, Some(&tok), Some(rpc)).await;
        assert!(mc == ok && !mr.contains(lin_s));
        let mv: Value = serde_json::from_str(&mr).unwrap();
        assert_eq!(mv["result"]["isError"], json!(false), "{name}: {mr}");
        let txt = mv["result"]["content"][0]["text"].as_str().unwrap();
        assert!(txt.contains(needle), "{name} missing '{needle}'");
    }
    let r_ok = hub.update_remote_settings(Some(true), Some("0.0.0.0"), false, None);
    assert!(r_ok.is_ok());
    let rip = IpAddr::V4(Ipv4Addr::new(100, 64, 0, 9));
    let rem = Client(&app, rip, "hub.tailnet.local:7742");
    let routes = "GET /metadata|GET /issues|GET /issues/lin_iss_1|POST /issues|PATCH /issues/lin_iss_1|POST /issues/lin_iss_1/comments|POST /issues/lin_iss_1/send-to-advisor|POST /issues/lin_iss_1/create-brief";
    for item in routes.split('|') {
        let (m, p) = item.split_once(' ').unwrap();
        let sc = rem.req(m, &format!("{b}{p}"), None, None).await.0;
        assert_eq!(sc, StatusCode::UNAUTHORIZED);
    }
    srv.abort();
}
