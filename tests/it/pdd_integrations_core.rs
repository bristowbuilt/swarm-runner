//! Full-Scope PDD proof suite for T1 (`campaign-t1-integrations-1-3-core-binding`, Tier: Stateful).
//! INV-I1: `GITHUB_TOKEN`/`LINEAR_API_KEY` secrets, masking and redaction.
//! INV-I2: Seeded `proptest` + boundaries for URL parser, validators, prompt, precedence, JSON types.
//! INV-I3: Token resolution, `detect_github_origin`, `AdvisorStore` SQLite reopen/overwrite/lookups.
//! INV-I4: Offline Axum mock-HTTP (auth-checked), error redaction, repo auto-detect/save/400, 401.
//! INV-I5: Advisor MCP `integrations_status`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "PDD proof suite"
)]

use crate::isolated;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, atomic::AtomicBool, atomic::Ordering};

use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::{
    Json, Router,
    extract::State,
    routing::{get, post},
};
use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

use swarm_runner::adapters::advisor_mcp::advisor_tool_definitions;
use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::{AdvisorStore, SwarmHub};
use swarm_runner::adapters::hub_web::{PeerIpOverride, build_hub_router};
use swarm_runner::adapters::integrations::{
    GITHUB_API_BASE_ENV, IntegrationEndpoints, LINEAR_API_URL_ENV, detect_github_origin,
    github_auth_summary, linear_auth_summary, resolve_github_token, resolve_linear_token,
};
use swarm_runner::adapters::secrets::set_secret;
use swarm_runner::core::advisor::is_read_only_acp_tool_allowed;
use swarm_runner::core::integrations::{
    ExternalIssueLink, GitHubRepoBinding, IntegrationAuthSummary, IntegrationProvider,
    LinearRepoBinding, RepoIntegrationsConfig, TokenSource, format_issue_brief_prompt,
    parse_github_remote_url, resolve_token_precedence, validate_github_binding,
    validate_linear_binding,
};
use swarm_runner::core::secrets::{
    KNOWN_INTEGRATION_SECRET_KEYS, KNOWN_PROVIDER_SECRET_KEYS, mask_secret_value,
    redact_text_with_secrets, validate_secret_key,
};

const API_SET: &str = "/api/settings/integrations";
const API_GH: &str = "/api/settings/integrations/github/test";
const API_LIN: &str = "/api/settings/integrations/linear/test";

#[derive(Debug, Default)]
struct NoopExecutor;
impl TurnExecutor for NoopExecutor {
    fn execute_turn(&self, _req: TurnRequest) -> BoxTurnFuture<'_> {
        Box::pin(async move {
            Ok(TurnOutcome {
                session_id: Some("mock".to_owned()),
                final_text: "ok".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

fn mk_gh(owner: &str, repo: &str, branch: Option<&str>) -> GitHubRepoBinding {
    GitHubRepoBinding {
        owner: owner.to_owned(),
        repo: repo.to_owned(),
        pr_per_swarm: true,
        draft_pr_default: true,
        base_branch: branch.map(ToOwned::to_owned),
        auto_detected: false,
        ..Default::default()
    }
}

fn mk_lin(team_id: &str, key: &str, name: &str) -> LinearRepoBinding {
    LinearRepoBinding {
        team_id: team_id.to_owned(),
        team_key: key.to_owned(),
        team_name: name.to_owned(),
        project_id: Some("proj_1".to_owned()),
        project_name: Some("Hub".to_owned()),
        auto_sync_lifecycle: true,
        in_progress_state_id: Some("st_prog".to_owned()),
        in_review_state_id: Some("st_rev".to_owned()),
        done_state_id: Some("st_done".to_owned()),
    }
}

fn init_git_repo(dir: &Path, origin: Option<&str>) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("README.md"), "# t1\n").unwrap();
    let cmds =
        "init -q|config user.email t1@test.local|config user.name T1|add .|commit -q -m init";
    for c in cmds.split('|') {
        let st = Command::new("git")
            .args(c.split(' '))
            .current_dir(dir)
            .status();
        assert!(st.unwrap().success());
    }
    if let Some(url) = origin {
        let st = Command::new("git")
            .args(["remote", "add", "origin", url])
            .current_dir(dir)
            .status();
        assert!(st.unwrap().success());
    }
}

type OptV = Option<Value>;
struct Client<'a>(&'a Router, IpAddr, &'a str);
impl Client<'_> {
    async fn req(&self, m: &str, u: &str, tok: Option<&str>, b: OptV) -> (StatusCode, String) {
        let mut rb = Request::builder()
            .method(m)
            .uri(u)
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

    async fn json(&self, m: &str, u: &str, b: Option<Value>) -> (StatusCode, Value, String) {
        let (sc, raw) = self.req(m, u, None, b).await;
        (sc, serde_json::from_str(&raw).unwrap_or(Value::Null), raw)
    }
}

#[test]
fn inv_i1_integration_secrets_and_pure_core_isolation() {
    let expected = &["GITHUB_TOKEN", "LINEAR_API_KEY"];
    assert_eq!(KNOWN_INTEGRATION_SECRET_KEYS, expected);
    assert_eq!(KNOWN_PROVIDER_SECRET_KEYS.len(), 5);
    let gh = "ghp_SuperSecretIntegration987654";
    let lin = "lin_api_UltraSecretLinear123456";
    for (key, raw) in [("GITHUB_TOKEN", gh), ("LINEAR_API_KEY", lin)] {
        assert_eq!(validate_secret_key(key), Ok(key.to_owned()));
        let masked = mask_secret_value(raw);
        assert!(masked != raw && !masked.contains(raw));
        let out = redact_text_with_secrets(&format!("err {raw} retry={raw}"), &[gh, lin]);
        assert!(!out.contains(raw) && out.contains("[REDACTED]"));
    }
}

#[test]
fn inv_i2_core_boundaries_types_and_precedence() {
    assert_eq!(json!(IntegrationProvider::GitHub), json!("github"));
    assert_eq!(json!(IntegrationProvider::Linear), json!("linear"));
    assert_eq!(json!(TokenSource::GhCli), json!("gh_cli"));
    let p1 = parse_github_remote_url("git@github.com:acme/swarm.runner.git");
    assert_eq!(p1, Some(("acme".to_owned(), "swarm.runner".to_owned())));
    let p2 = parse_github_remote_url("https://github.com/acme/v1.0/");
    assert_eq!(p2, Some(("acme".to_owned(), "v1.0".to_owned())));
    let bad_urls = "| |https://gitlab.com/a/b.git|git@evilgithub.com:a/b.git|https://github.com.evil.com/a/b|https://github.com/../s|https://github.com/a/..|https://github.com/a/b..c|https://github.com/a/b/c|https://github.com/-a/b|https://github.com/a-/b|https://github.com/a--b/c|https://github.com/a/b\nc";
    for bad in bad_urls.split('|') {
        assert_eq!(parse_github_remote_url(bad), None, "must reject {bad:?}");
    }
    let (va, en, gc) = (TokenSource::Vault, TokenSource::Env, TokenSource::GhCli);
    let r = resolve_token_precedence;
    assert_eq!(r(Some("v"), Some("e"), Some("g")), Some(("v".into(), va)));
    assert_eq!(r(Some(" "), Some("e"), Some("g")), Some(("e".into(), en)));
    assert_eq!(r(None, Some(""), Some("g")), Some(("g".into(), gc)));
    assert_eq!(r(None, None, Some(" ")), None);

    let cfg = RepoIntegrationsConfig {
        github: Some(mk_gh("acme", "swarm-runner", Some("main"))),
        linear: Some(mk_lin("team_1", "ENG", "Engineering")),
    };
    let rt: RepoIntegrationsConfig = serde_json::from_value(json!(cfg)).unwrap();
    assert_eq!(rt, cfg);
    assert!(validate_github_binding(cfg.github.as_ref().unwrap()).is_ok());
    assert!(validate_linear_binding(cfg.linear.as_ref().unwrap()).is_ok());
    for br in ["", "  ", "feat bad", "../main", "main\nx"] {
        assert!(validate_github_binding(&mk_gh("acme", "demo", Some(br))).is_err());
    }
    assert!(validate_github_binding(&mk_gh("acme", "..", None)).is_err());
    for (t, k, n) in [("  ", "ENG", "Eng"), ("t1", "", "Eng"), ("t1", "ENG", "  ")] {
        assert!(validate_linear_binding(&mk_lin(t, k, n)).is_err());
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_1A7E_0001),
        ..ProptestConfig::default()
    })]

    #[test]
    fn inv_i2_parse_and_validate_valid_github_remotes(
        owner in "[A-Za-z0-9]([A-Za-z0-9]|-[A-Za-z0-9]){0,14}",
        repo in "[A-Za-z0-9][A-Za-z0-9_-]{0,20}",
        scheme in 0u8..3u8,
        git_ext in any::<bool>(),
        slash in any::<bool>(),
    ) {
        let ext = if git_ext { ".git" } else { "" };
        let tr = if slash && !git_ext { "/" } else { "" };
        let url = match scheme {
            0 => format!("git@github.com:{owner}/{repo}{ext}{tr}"),
            1 => format!("https://github.com/{owner}/{repo}{ext}{tr}"),
            _ => format!("ssh://git@github.com/{owner}/{repo}{ext}{tr}"),
        };
        let parsed = parse_github_remote_url(&url);
        prop_assert_eq!(parsed.clone(), Some((owner.clone(), repo.clone())));
        prop_assert_eq!(parse_github_remote_url(&url), parsed);
        prop_assert!(validate_github_binding(&mk_gh(&owner, &repo, Some("main"))).is_ok());
    }

    #[test]
    fn inv_i2_rejects_non_github_and_invalid_bindings(
        host in prop_oneof![Just("gitlab.com"), Just("bitbucket.org"), Just("github.com.evil.test")],
        owner in "[A-Za-z0-9]{2,10}",
        repo in "[A-Za-z0-9]{2,10}",
        bad in prop_oneof![Just(String::new()), Just("  ".to_owned()), "[a-z]{1,4}\\.\\.[a-z]{1,4}"],
    ) {
        prop_assert_eq!(parse_github_remote_url(&format!("https://{host}/{owner}/{repo}.git")), None);
        prop_assert_eq!(parse_github_remote_url(&format!("git@{host}:{owner}/{repo}.git")), None);
        prop_assert!(validate_github_binding(&mk_gh(&bad, &repo, None)).is_err());
        let bad_team = if bad.contains("..") { " \t " } else { bad.as_str() };
        prop_assert!(validate_linear_binding(&mk_lin(bad_team, "ENG", "Eng")).is_err());
    }

    #[test]
    fn inv_i2_format_issue_brief_prompt_deterministic_and_complete(
        is_lin in any::<bool>(),
        key in "[A-Z]{2,5}-[0-9]{1,5}",
        title in "[A-Za-z0-9 ]{4,30}",
        body in "[A-Za-z0-9 .,_-]{4,40}",
        slug in "[a-z0-9-]{4,14}",
        labels in prop::collection::vec("[a-z]{3,10}", 1..=3),
    ) {
        let prov = if is_lin { IntegrationProvider::Linear } else { IntegrationProvider::GitHub };
        let url = format!("https://tracker.example/{slug}/{key}");
        let p1 = format_issue_brief_prompt(prov, &key, &title, &body, &url, &labels);
        prop_assert_eq!(&p1, &format_issue_brief_prompt(prov, &key, &title, &body, &url, &labels));
        let pname = if is_lin { "linear" } else { "github" };
        prop_assert!(p1.to_ascii_lowercase().contains(pname));
        prop_assert!(p1.contains(key.trim()) && p1.contains(title.trim()) && p1.contains(&url));
        prop_assert!(p1.contains(body.trim()));
        for lbl in &labels {
            prop_assert!(p1.contains(lbl));
        }
    }
}

#[tokio::test]
async fn inv_i3_resolution_origin_and_sqlite_roundtrip() {
    if !isolated::rerun("pdd_integrations_core::inv_i3_resolution_origin_and_sqlite_roundtrip") {
        return;
    }
    assert_eq!(GITHUB_API_BASE_ENV, "SWARM_GITHUB_API_BASE");
    assert_eq!(LINEAR_API_URL_ENV, "SWARM_LINEAR_API_URL");
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("hub");
    let gh_t = "ghp_VaultTokenResolution987654";
    let lin_t = "lin_api_VaultLinear123456789";
    let _ = resolve_github_token(&home).await;
    let _ = resolve_linear_token(&home);
    set_secret(&home, "GITHUB_TOKEN", gh_t).unwrap();
    set_secret(&home, "LINEAR_API_KEY", lin_t).unwrap();
    let got_gh = resolve_github_token(&home).await;
    assert_eq!(got_gh, Some((gh_t.to_owned(), TokenSource::Vault)));
    let got_lin = resolve_linear_token(&home);
    assert_eq!(got_lin, Some((lin_t.to_owned(), TokenSource::Vault)));
    let gs: IntegrationAuthSummary = github_auth_summary(&home).await;
    let ls: IntegrationAuthSummary = linear_auth_summary(&home);
    assert!(gs.configured && gs.source == TokenSource::Vault && gs.masked_hint.is_some());
    assert!(ls.configured && ls.source == TokenSource::Vault && ls.masked_hint.is_some());
    assert!(!json!(gs).to_string().contains(gh_t) && !json!(ls).to_string().contains(lin_t));

    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, Some("git@github.com:acme/rocket-app.git"));
    let orig = detect_github_origin(&repo_dir);
    assert_eq!(orig, Some(("acme".to_owned(), "rocket-app".to_owned())));

    let store = AdvisorStore::open(&repo_dir).unwrap();
    let empty = store.get_repo_integrations().unwrap();
    assert_eq!(empty, RepoIntegrationsConfig::default());
    let mut cfg = RepoIntegrationsConfig {
        github: Some(mk_gh("acme", "rocket-app", Some("main"))),
        linear: Some(mk_lin("tm_1", "ENG", "Engineering")),
    };
    store.save_repo_integrations(&cfg).unwrap();
    assert_eq!(store.get_repo_integrations().unwrap(), cfg);
    cfg.linear = None;
    store.save_repo_integrations(&cfg).unwrap();
    let mut link = ExternalIssueLink {
        id: "lnk_1".to_owned(),
        provider: IntegrationProvider::Linear,
        external_id: "lin_uuid_42".to_owned(),
        key: "ENG-42".to_owned(),
        title: "Wire integrations".to_owned(),
        url: "https://linear.app/acme/issue/ENG-42".to_owned(),
        brief_id: Some("brief_abc".to_owned()),
        run_id: Some("run_xyz".to_owned()),
        pr_number: Some(17),
        pr_url: Some("https://github.com/acme/rocket-app/pull/17".to_owned()),
        created_at_utc: "2026-12-03T10:00:00Z".to_owned(),
        updated_at_utc: "2026-12-03T10:05:00Z".to_owned(),
    };
    store.upsert_external_issue_link(&link).unwrap();
    link.pr_number = Some(18);
    link.updated_at_utc = "2026-12-03T10:09:00Z".to_owned();
    store.upsert_external_issue_link(&link).unwrap();
    drop(store);

    let re = AdvisorStore::open(&repo_dir).unwrap();
    assert_eq!(re.get_repo_integrations().unwrap(), cfg);
    assert_eq!(re.list_external_issue_links().unwrap(), vec![link.clone()]);
    let exp = Some(link);
    assert_eq!(re.find_issue_link_by_brief("brief_abc").unwrap(), exp);
    assert_eq!(re.find_issue_link_by_run("run_xyz").unwrap(), exp);
    let by = |p| re.find_issue_link_by_external(p, "lin_uuid_42").unwrap();
    assert_eq!(by(IntegrationProvider::Linear), exp);
    assert_eq!(by(IntegrationProvider::GitHub), None);
    assert_eq!(re.find_issue_link_by_brief("missing").unwrap(), None);
}

struct MockUpstream {
    fail_echo: AtomicBool,
    gh_s: String,
    lin_s: String,
}

fn has_auth(h: &HeaderMap, tok: &str) -> bool {
    let raw = h.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok());
    raw.is_some_and(|v| v.contains(tok))
}

async fn mock_gh(State(s): State<Arc<MockUpstream>>, h: HeaderMap) -> (StatusCode, Json<Value>) {
    if s.fail_echo.load(Ordering::SeqCst) || !has_auth(&h, &s.gh_s) {
        let err = json!({"message": format!("bad {}", s.gh_s)});
        return (StatusCode::UNAUTHORIZED, Json(err));
    }
    let ok = json!({"login": "octo-dev", "name": "Octo Dev"});
    (StatusCode::OK, Json(ok))
}

async fn mock_lin(State(s): State<Arc<MockUpstream>>, h: HeaderMap) -> (StatusCode, Json<Value>) {
    if s.fail_echo.load(Ordering::SeqCst) || !has_auth(&h, &s.lin_s) {
        let err = json!({"errors":[{"message": format!("bad {}", s.lin_s)}]});
        return (StatusCode::UNAUTHORIZED, Json(err));
    }
    let ok = json!({"data":{"viewer":{"id":"u1","name":"Ada","email":"ada@acme.test"},"teams":{"nodes":[{"id":"tm_eng","key":"ENG","name":"Engineering"}]}}});
    (StatusCode::OK, Json(ok))
}

#[tokio::test]
async fn inv_i4_i5_mock_http_remote_auth_and_advisor_mcp() {
    if !isolated::rerun("pdd_integrations_core::inv_i4_i5_mock_http_remote_auth_and_advisor_mcp") {
        return;
    }
    let gh_s = "ghp_OfflineMockGitHub999111";
    let lin_s = "lin_api_OfflineMockLinear888222";
    let st = Arc::new(MockUpstream {
        fail_echo: AtomicBool::new(false),
        gh_s: gh_s.to_owned(),
        lin_s: lin_s.to_owned(),
    });
    let m_app = Router::new()
        .route("/user", get(mock_gh))
        .route("/graphql", post(mock_lin))
        .with_state(Arc::clone(&st));
    let bind_addr = SocketAddr::from(([127, 0, 0, 1], 0));
    let ln = tokio::net::TcpListener::bind(bind_addr).await.unwrap();
    let addr = ln.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(ln, m_app).await;
    });

    let tmp = TempDir::new().unwrap();
    let (home, repo_dir) = (tmp.path().join("hub"), tmp.path().join("demo-repo"));
    init_git_repo(&repo_dir, Some("https://github.com/acme/demo-repo.git"));
    set_secret(&home, "GITHUB_TOKEN", gh_s).unwrap();
    set_secret(&home, "LINEAR_API_KEY", lin_s).unwrap();
    let hub = Arc::new(SwarmHub::open(home, Arc::new(NoopExecutor)).unwrap());
    let ep = IntegrationEndpoints::new(format!("http://{addr}"), format!("http://{addr}/graphql"));
    hub.set_integration_endpoints(ep);
    let reg = hub.register_repo(&repo_dir).unwrap();
    let app = build_hub_router(Arc::clone(&hub));
    let lo = Client(&app, IpAddr::V4(Ipv4Addr::LOCALHOST), "127.0.0.1:7742");

    let (code, v, raw) = lo.json("GET", API_SET, None).await;
    assert!(code == StatusCode::OK && !raw.contains(gh_s) && !raw.contains(lin_s));
    assert!(v["github"]["configured"] == json!(true) && v["linear"]["source"] == json!("vault"));

    let (_, gv, _) = lo.json("POST", API_GH, None).await;
    assert!(gv["ok"] == json!(true) && gv["login"] == json!("octo-dev"));
    assert!(gv["name"] == json!("Octo Dev") && gv["source"] == json!("vault"));
    let (_, lv, _) = lo.json("POST", API_LIN, None).await;
    assert!(lv["ok"] == json!(true) && lv["viewer"]["name"] == json!("Ada"));
    assert!(lv["teams"][0]["key"] == json!("ENG") && lv["source"] == json!("vault"));

    st.fail_echo.store(true, Ordering::SeqCst);
    for (uri, secret) in [(API_GH, gh_s), (API_LIN, lin_s)] {
        let (_, ev, er) = lo.json("POST", uri, None).await;
        assert!(!er.contains(secret) && ev["ok"] == json!(false));
        assert!(ev["error"].as_str().is_some_and(|s| !s.is_empty()));
    }

    let r_uri = format!("/api/repos/{}/integrations", reg.id);
    let (_, av, _) = lo.json("GET", &r_uri, None).await;
    assert!(av["github"]["owner"] == json!("acme") && av["github"]["repo"] == json!("demo-repo"));
    assert_eq!(av["github"]["auto_detected"], json!(true));

    let bad = json!({"github": mk_gh("../bad", "x", None)});
    let bad_sc = lo.json("PUT", &r_uri, Some(bad)).await.0;
    assert_eq!(bad_sc, StatusCode::BAD_REQUEST);
    let save = json!({"github": mk_gh("acme", "demo-repo", Some("main")), "linear": mk_lin("tm_eng", "ENG", "Engineering")});
    assert_eq!(lo.json("PUT", &r_uri, Some(save)).await.0, StatusCode::OK);
    let (_, rel, _) = lo.json("GET", &r_uri, None).await;
    assert_eq!(rel["github"]["pr_per_swarm"], json!(true));
    assert_eq!(rel["linear"]["team_key"], json!("ENG"));

    let defs = advisor_tool_definitions();
    let arr = defs.as_array().unwrap();
    let ok_acp = is_read_only_acp_tool_allowed(Some("other"), Some("integrations_status"));
    assert!(ok_acp && arr.iter().any(|t| t["name"] == "integrations_status"));
    let tok = hub.advisor_token(&reg.id).unwrap();
    let rpc = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"integrations_status","arguments":{}}});
    let mu = format!("/advisor-mcp/{}", reg.id);
    let (mc, mr) = lo.req("POST", &mu, Some(&tok), Some(rpc)).await;
    assert!(mc == StatusCode::OK && !mr.contains(gh_s) && !mr.contains(lin_s));
    let mv: Value = serde_json::from_str(&mr).unwrap();
    let txt = mv["result"]["content"][0]["text"].as_str().unwrap();
    let mp: Value = serde_json::from_str(txt).unwrap();
    assert!(mv["result"]["isError"] == json!(false) && mp["github"]["configured"] == json!(true));
    assert_eq!(mp["repo_bindings"]["github"]["owner"], json!("acme"));
    let r_ok = hub.update_remote_settings(Some(true), Some("0.0.0.0"), false, None);
    assert!(r_ok.is_ok());
    let rip = IpAddr::V4(Ipv4Addr::new(100, 64, 0, 9));
    let rem = Client(&app, rip, "hub.tailnet.local:7742");
    for (m, u) in [("GET", API_SET), ("POST", API_GH), ("POST", API_LIN)] {
        assert_eq!(rem.req(m, u, None, None).await.0, StatusCode::UNAUTHORIZED);
    }
    for m in ["GET", "PUT"] {
        let sc = rem.req(m, &r_uri, None, None).await.0;
        assert_eq!(sc, StatusCode::UNAUTHORIZED);
    }
    srv.abort();
}
