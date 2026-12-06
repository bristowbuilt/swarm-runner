//! Full-Scope PDD proof suite for T2 (`campaign-t2-integrations-2-3-full-in-app`, Stateful).
//! INV-G1/G2: `src/core/github.rs` types, validators, seeded `proptest`.
//! INV-G3/G4/G5: Mock GitHub v3, `/github/*` routes, PR-per-swarm hook, Advisor MCP.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::wildcard_imports,
    clippy::similar_names,
    clippy::many_single_char_names,
    reason = "PDD proof suite"
)]

use crate::isolated;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::{fmt::Debug, fs, net::*, path::*, process::Command, sync::*};

use axum::{Json, Router, body::*, extract::State, http::*, routing::any};
use proptest::{prelude::*, test_runner::RngSeed};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

use swarm_runner::adapters::{
    advisor_mcp::advisor_tool_definitions,
    drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest},
    github::GitHubClient,
    hub::{AdvisorStore, SwarmHub, lifecycle::github_pr::*},
    hub_web::{PeerIpOverride, build_hub_router},
    integrations::{IntegrationEndpoints, resolve_github_token},
    secrets::set_secret,
};
use swarm_runner::core::{
    advisor::{BriefStatus, is_read_only_acp_tool_allowed},
    error::CoreError,
    github::*,
    integrations::{
        ExternalIssueLink, GitHubRepoBinding, IntegrationProvider, RepoIntegrationsConfig,
    },
};

#[derive(Debug, Default)]
struct NoopExec;
impl TurnExecutor for NoopExec {
    fn execute_turn(&self, _: TurnRequest) -> BoxTurnFuture<'_> {
        let o = TurnOutcome {
            session_id: None,
            final_text: "ok".into(),
            quota_exhausted: false,
        };
        Box::pin(async move { Ok(o) })
    }
}

fn git(dir: &Path, cmd: &str) {
    let mut c = Command::new("git");
    let st = c.args(cmd.split(' ')).current_dir(dir).status().unwrap();
    assert!(st.success(), "git {cmd}");
}

fn init_repo(dir: &Path, bare: Option<&Path>) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("README.md"), "# t2\n").unwrap();
    let seq = "init -q -b main|config user.email t@t|config user.name T|add .|commit -q -m init";
    for c in seq.split('|') {
        git(dir, c);
    }
    if let Some(b) = bare {
        fs::create_dir_all(b).unwrap();
        git(b, "init --bare -q");
        git(dir, &format!("remote add origin {}", b.display()));
        git(dir, "push -q -u origin main");
    }
}

fn j(s: &str) -> Value {
    serde_json::from_str(s).unwrap()
}

fn rt<T: Serialize + DeserializeOwned + PartialEq + Debug>(s: &str) -> T {
    let v: T = serde_json::from_str(s).unwrap();
    let re: T = serde_json::from_value(serde_json::to_value(&v).unwrap()).unwrap();
    assert_eq!(re, v);
    v
}

fn chk<T: Serialize + DeserializeOwned + PartialEq + Debug>(
    cases: &str,
    f: fn(&T) -> std::result::Result<(), CoreError>,
) {
    let mut it = cases.split('|');
    assert!(f(&rt(it.next().unwrap())).is_ok());
    for b in it {
        assert!(f(&rt(b)).is_err(), "reject {b}");
    }
}

type Resp = (StatusCode, Value, String);
struct Cli<'a>(&'a Router, IpAddr, &'a str);
impl Cli<'_> {
    async fn req(&self, m: &str, u: &str, t: Option<&str>, b: &str) -> Resp {
        let mut rb = Request::builder().method(m).uri(u);
        rb = rb.header(header::HOST, self.2);
        rb = rb.header(header::CONTENT_TYPE, "application/json");
        if let Some(tok) = t {
            rb = rb.header(header::AUTHORIZATION, format!("Bearer {tok}"));
        }
        let body = if b.is_empty() {
            Body::empty()
        } else {
            Body::from(b.to_owned())
        };
        let mut req = rb.body(body).unwrap();
        req.extensions_mut().insert(PeerIpOverride(self.1));
        let resp = self.0.clone().oneshot(req).await.unwrap();
        let sc = resp.status();
        let bytes = to_bytes(resp.into_body(), 1 << 22).await.unwrap();
        let txt = String::from_utf8_lossy(&bytes).into_owned();
        (sc, serde_json::from_str(&txt).unwrap_or(Value::Null), txt)
    }
}

#[test]
fn inv_g1_core_types_pure_isolation_and_validators() {
    use GitHubMergeMethod as M;
    use GitHubReviewEvent as R;
    let mj = json!([M::Merge, M::Squash, M::Rebase]);
    let rj = json!([R::Approve, R::Comment, R::RequestChanges]);
    assert_eq!(mj, j(r#"["merge","squash","rebase"]"#));
    assert_eq!(rj, j(r#"["approve","comment","request_changes"]"#));
    assert_eq!(json!(CiRollupState::Failing), json!("failing"));
    let empty_ci = summarize_ci_checks(&[]);
    assert_eq!((empty_ci.state, empty_ci.total), (CiRollupState::None, 0));
    let raw_fix = "{\"number\":1,\"title\":\"B\",\"body\":\"d\",\"state\":\"open\",\"html_url\":\"https://github.com/a/b/issues/1\",\"author\":\"o\",\"labels\":[\"bug\"],\"comments_count\":1,\"created_at\":\"2026-12-04T00:00:00Z\",\"updated_at\":\"2026-12-04T00:00:00Z\"}\n{\"id\":2,\"author\":\"o\",\"body\":\"hi\",\"html_url\":null,\"created_at\":\"2026-12-04T00:00:00Z\"}\n{\"number\":7,\"title\":\"P\",\"body\":null,\"state\":\"open\",\"draft\":true,\"merged\":false,\"mergeable_state\":\"clean\",\"head_ref\":\"swarm/a\",\"head_sha\":\"abc1234\",\"base_ref\":\"main\",\"html_url\":\"https://github.com/a/b/pull/7\",\"author\":\"o\",\"additions\":5,\"deletions\":1,\"changed_files\":1,\"created_at\":\"2026-12-04T00:00:00Z\",\"updated_at\":\"2026-12-04T00:00:00Z\"}\n{\"filename\":\"a.rs\",\"status\":\"modified\",\"additions\":1,\"deletions\":0,\"patch\":\"+x\"}\n{\"id\":3,\"author\":\"r\",\"state\":\"APPROVED\",\"body\":\"ok\",\"submitted_at\":\"2026-12-04T00:00:00Z\"}\n{\"id\":9,\"name\":\"CI\",\"status\":\"completed\",\"conclusion\":\"success\",\"head_branch\":\"main\",\"html_url\":\"https://github.com/a/b/actions/runs/9\",\"created_at\":\"2026-12-04T00:00:00Z\"}";
    let f: Vec<&str> = raw_fix.lines().collect();
    let (iss, com, pr): (GitHubIssue, GitHubComment, GitHubPullRequest) =
        (rt(f[0]), rt(f[1]), rt(f[2]));
    let (pf, rev, wf): (GitHubPrFile, GitHubPrReview, GitHubWorkflowRun) =
        (rt(f[3]), rt(f[4]), rt(f[5]));
    let ids = (iss.number, com.id, pr.number, pf.additions, rev.id, wf.id);
    assert_eq!(ids, (1, 2, 7, 1, 3, 9));
    let v1 = r#"{"title":"Fix","body":"d","labels":[]}|{"title":" ","body":null,"labels":[]}|{"title":"Ok","body":" ","labels":[]}"#;
    let v2 = r#"{"number":4,"title":"N","body":null,"state":"closed","labels":null}|{"number":0,"title":"N","body":null,"state":null,"labels":null}|{"number":4,"title":" ","body":null,"state":null,"labels":null}|{"number":4,"title":null,"body":" ","state":null,"labels":null}|{"number":4,"title":null,"body":null,"state":"bad","labels":null}"#;
    let v3 = r#"{"title":"Ship","body":null,"head":"swarm/a","base":"main","draft":true}|{"title":" ","body":null,"head":"swarm/a","base":"main","draft":false}|{"title":"S","body":null,"head":" ","base":"main","draft":false}|{"title":"S","body":null,"head":"swarm/a","base":"","draft":false}|{"title":"S","body":null,"head":"main","base":"main","draft":false}"#;
    let v4 = r#"{"number":7,"event":"approve","body":null}|{"number":0,"event":"approve","body":null}|{"number":7,"event":"comment","body":" "}|{"number":7,"event":"request_changes","body":null}"#;
    let v5 = r#"{"number":7,"method":"squash","commit_title":null,"commit_message":null}|{"number":0,"method":"squash","commit_title":null,"commit_message":null}|{"number":7,"method":"merge","commit_title":" ","commit_message":null}"#;
    chk::<CreateIssueInput>(v1, validate_create_issue);
    chk::<UpdateIssueInput>(v2, validate_update_issue);
    chk::<CreatePrInput>(v3, validate_create_pr);
    chk::<SubmitReviewInput>(v4, validate_submit_review);
    chk::<MergePrInput>(v5, validate_merge_pr);
    assert!(GitHubClient::new(IntegrationEndpoints::default(), "   ").is_err());
}

fn arb_check() -> impl Strategy<Value = GitHubCheckRun> {
    (1u64..9999, "[a-z0-9_-]{3,8}", 0usize..3, 0usize..7).prop_map(|(id, name, si, ci)| {
        let st = ["queued", "in_progress", "completed"][si];
        let cs = r#"null|"success"|"failure"|"timed_out"|"cancelled"|"action_required"|"neutral""#;
        let co = cs.split('|').nth(ci).unwrap();
        let s = format!(
            r#"{{"id":{id},"name":"{name}","status":"{st}","conclusion":{co},"html_url":null}}"#
        );
        rt(&s)
    })
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 128, failure_persistence: None, rng_seed: RngSeed::Fixed(0x5EED_6170_0002), ..ProptestConfig::default() })]

    #[test]
    fn inv_g2_ci_rollup_matches_oracle(checks in prop::collection::vec(arb_check(), 0..16)) {
        let got = summarize_ci_checks(&checks);
        let (mut p, mut f, mut q) = (0usize, 0usize, 0usize);
        for c in &checks {
            match (c.status.as_str(), c.conclusion.as_deref()) {
                ("queued" | "in_progress", _) => q += 1,
                (_, Some("failure" | "timed_out" | "cancelled" | "action_required")) => f += 1,
                (_, Some("success" | "neutral" | "skipped")) => p += 1,
                _ => q += 1,
            }
        }
        let st = if f > 0 { CiRollupState::Failing } else if q > 0 { CiRollupState::Pending } else if p > 0 { CiRollupState::Passing } else { CiRollupState::None };
        let exp = CiRollupSummary { state: st, total: checks.len(), passed: p, failed: f, pending: q };
        prop_assert_eq!(got.clone(), exp);
        prop_assert_eq!(got.passed + got.failed + got.pending, got.total);
    }

    #[test]
    fn inv_g2_swarm_pr_branch_safe_bounded_and_distinct(
        r1 in "run-[a-z0-9]{4,10}", r2 in "run-[a-z0-9]{4,10}",
        title in "[a-zA-Z0-9 .:/_~^?*\\[\\]\\\\@{}-]{1,60}",
    ) {
        let br = build_swarm_pr_branch(&r1, &title);
        prop_assert_eq!(&br, &build_swarm_pr_branch(&r1, &title));
        prop_assert!(br.starts_with("swarm/") && br.len() > 6 && br.len() <= 100);
        let ok = br.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'/' | b'-' | b'_'));
        let lock_ext = br.rsplit_once('.').is_some_and(|(_, e)| e.eq_ignore_ascii_case("lock"));
        let bad = lock_ext || br.contains("..") || br.contains("//") || br.contains("@{") || br.ends_with('/') || br.ends_with('.');
        prop_assert!(ok && !bad);
        if r1 != r2 {
            prop_assert_ne!(br, build_swarm_pr_branch(&r2, &title));
        }
    }

    #[test]
    fn inv_g2_swarm_pr_body_deterministic_with_closes(
        title in "[A-Za-z0-9 _-]{4,30}", run_id in "run-[a-z0-9-]{4,14}",
        summary in "[A-Za-z0-9 .,_-]{4,40}", issues in prop::collection::vec(1u64..9999, 0..5),
    ) {
        let b1 = build_swarm_pr_body(&title, &run_id, &summary, &issues);
        prop_assert_eq!(&b1, &build_swarm_pr_body(&title, &run_id, &summary, &issues));
        let has = b1.contains(title.trim()) && b1.contains(run_id.trim()) && b1.contains(summary.trim());
        prop_assert!(has);
        for n in &issues {
            let m = format!("Closes #{n}");
            prop_assert!(b1.contains(&m));
        }
    }
}

#[derive(Default)]
struct MockGh {
    tok: String,
    fail_500: AtomicBool,
    hits: AtomicUsize,
    pr_body: Mutex<String>,
    pr_head: Mutex<String>,
    rev_ev: Mutex<String>,
}
type GhS = State<Arc<MockGh>>;
type GhR = (StatusCode, Json<Value>);

const MOCKS: &str = "GET|/issues|200|[{\"number\":42,\"title\":\"Auth bug\",\"body\":\"Fix\",\"state\":\"open\",\"html_url\":\"https://github.com/acme/demo-repo/issues/42\",\"user\":{\"login\":\"octo\"},\"labels\":[{\"name\":\"bug\"}],\"comments\":1,\"created_at\":\"2026-12-04T00:00:00Z\",\"updated_at\":\"2026-12-04T01:00:00Z\"},{\"number\":7,\"title\":\"PR\",\"body\":\"\",\"state\":\"open\",\"html_url\":\"https://github.com/acme/demo-repo/pull/7\",\"user\":{\"login\":\"octo\"},\"labels\":[],\"comments\":0,\"pull_request\":{\"url\":\"pr\"},\"created_at\":\"2026-12-04T00:00:00Z\",\"updated_at\":\"2026-12-04T01:00:00Z\"}]\nPOST|/issues|201|{\"number\":43,\"title\":\"$T\",\"body\":\"$B\",\"state\":\"open\",\"html_url\":\"https://github.com/acme/demo-repo/issues/43\",\"user\":{\"login\":\"octo\"},\"labels\":[{\"name\":\"bug\"}],\"comments\":0,\"created_at\":\"2026-12-04T00:00:00Z\",\"updated_at\":\"2026-12-04T01:00:00Z\"}\nGET|/issues/42|200|{\"number\":42,\"title\":\"Auth bug\",\"body\":\"Fix\",\"state\":\"open\",\"html_url\":\"https://github.com/acme/demo-repo/issues/42\",\"user\":{\"login\":\"octo\"},\"labels\":[{\"name\":\"bug\"}],\"comments\":1,\"created_at\":\"2026-12-04T00:00:00Z\",\"updated_at\":\"2026-12-04T01:00:00Z\"}\nPATCH|/issues/42|200|{\"number\":42,\"title\":\"$T\",\"body\":\"Fix\",\"state\":\"$S\",\"html_url\":\"https://github.com/acme/demo-repo/issues/42\",\"user\":{\"login\":\"octo\"},\"labels\":[],\"comments\":1,\"created_at\":\"2026-12-04T00:00:00Z\",\"updated_at\":\"2026-12-04T01:00:00Z\"}\nGET|/issues/42/comments|200|[{\"id\":101,\"user\":{\"login\":\"octo\"},\"body\":\"First note\",\"html_url\":\"https://github.com/acme/demo-repo/issues/42#c1\",\"created_at\":\"2026-12-04T00:00:00Z\"}]\nPOST|/issues/42/comments|201|{\"id\":102,\"user\":{\"login\":\"octo\"},\"body\":\"$B\",\"html_url\":\"https://github.com/acme/demo-repo/issues/42#c2\",\"created_at\":\"2026-12-04T00:05:00Z\"}\nGET|/pulls|200|[{\"number\":7,\"title\":\"Add GitHub tab\",\"body\":\"PR\",\"state\":\"open\",\"draft\":false,\"merged\":false,\"mergeable_state\":\"clean\",\"head\":{\"ref\":\"swarm/t2\",\"sha\":\"abc1234\"},\"base\":{\"ref\":\"main\"},\"html_url\":\"https://github.com/acme/demo-repo/pull/7\",\"user\":{\"login\":\"octo\"},\"additions\":12,\"deletions\":3,\"changed_files\":2,\"created_at\":\"2026-12-04T00:00:00Z\",\"updated_at\":\"2026-12-04T01:00:00Z\"}]\nPOST|/pulls|201|{\"number\":88,\"title\":\"$T\",\"body\":\"PR\",\"state\":\"open\",\"draft\":$D,\"merged\":false,\"mergeable_state\":\"clean\",\"head\":{\"ref\":\"$H\",\"sha\":\"abc1234\"},\"base\":{\"ref\":\"main\"},\"html_url\":\"https://github.com/acme/demo-repo/pull/88\",\"user\":{\"login\":\"octo\"},\"additions\":1,\"deletions\":0,\"changed_files\":1,\"created_at\":\"2026-12-04T00:00:00Z\",\"updated_at\":\"2026-12-04T01:00:00Z\"}\nGET|/pulls/7|200|{\"number\":7,\"title\":\"Add GitHub tab\",\"body\":\"PR\",\"state\":\"open\",\"draft\":false,\"merged\":false,\"mergeable_state\":\"clean\",\"head\":{\"ref\":\"swarm/t2\",\"sha\":\"abc1234\"},\"base\":{\"ref\":\"main\"},\"html_url\":\"https://github.com/acme/demo-repo/pull/7\",\"user\":{\"login\":\"octo\"},\"additions\":12,\"deletions\":3,\"changed_files\":2,\"created_at\":\"2026-12-04T00:00:00Z\",\"updated_at\":\"2026-12-04T01:00:00Z\"}\nPATCH|/pulls/7|200|{\"number\":7,\"title\":\"$T\",\"body\":\"PR\",\"state\":\"open\",\"draft\":false,\"merged\":false,\"mergeable_state\":\"clean\",\"head\":{\"ref\":\"swarm/t2\",\"sha\":\"abc1234\"},\"base\":{\"ref\":\"main\"},\"html_url\":\"https://github.com/acme/demo-repo/pull/7\",\"user\":{\"login\":\"octo\"},\"additions\":12,\"deletions\":3,\"changed_files\":2,\"created_at\":\"2026-12-04T00:00:00Z\",\"updated_at\":\"2026-12-04T01:00:00Z\"}\nGET|/pulls/7/files|200|[{\"filename\":\"src/lib.rs\",\"status\":\"modified\",\"additions\":10,\"deletions\":2,\"patch\":\"@@ -1 +1 @@\\n-a\\n+b\"}]\nGET|/pulls/7/reviews|200|[{\"id\":301,\"user\":{\"login\":\"rev\"},\"state\":\"COMMENTED\",\"body\":\"Nice\",\"submitted_at\":\"2026-12-04T00:00:00Z\"}]\nPOST|/pulls/7/reviews|200|{\"id\":302,\"user\":{\"login\":\"octo\"},\"state\":\"$E\",\"body\":\"$B\",\"submitted_at\":\"2026-12-04T00:10:00Z\"}\nPUT|/pulls/7/merge|200|{\"merged\":true,\"sha\":\"deadbeef01\",\"message\":\"Merged\"}\nGET|/commits/abc1234/check-runs|200|{\"total_count\":2,\"check_runs\":[{\"id\":501,\"name\":\"test\",\"status\":\"completed\",\"conclusion\":\"success\",\"html_url\":\"https://github.com/acme/demo-repo/runs/501\"},{\"id\":502,\"name\":\"clippy\",\"status\":\"completed\",\"conclusion\":\"failure\",\"html_url\":\"https://github.com/acme/demo-repo/runs/502\"}]}\nGET|/actions/runs|200|{\"total_count\":1,\"workflow_runs\":[{\"id\":9001,\"name\":\"CI\",\"status\":\"completed\",\"conclusion\":\"success\",\"head_branch\":\"main\",\"html_url\":\"https://github.com/acme/demo-repo/actions/runs/9001\",\"created_at\":\"2026-12-04T00:00:00Z\"}]}\nPOST|/actions/runs/9001/rerun|201|{}";

async fn mock_gh(State(s): GhS, m: Method, uri: Uri, h: HeaderMap, raw: String) -> GhR {
    s.hits.fetch_add(1, Ordering::SeqCst);
    let hdr = |k: &str| h.get(k).and_then(|v| v.to_str().ok());
    let bearer = format!("Bearer {}", s.tok);
    let ok = hdr("authorization") == Some(bearer.as_str())
        && hdr("accept") == Some("application/vnd.github+json")
        && hdr("x-github-api-version") == Some("2022-11-28")
        && hdr("user-agent") == Some("swarm-runner");
    if !ok {
        let e = json!({"message": format!("bad {}", s.tok)});
        return (StatusCode::UNAUTHORIZED, Json(e));
    }
    if s.fail_500.load(Ordering::SeqCst) {
        let e = json!({"message": format!("boom {}", s.tok)});
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(e));
    }
    let raw_p = uri.path().strip_prefix("/repos/acme/demo-repo");
    let p = match raw_p {
        Some("/issues/7/comments") => "/issues/42/comments",
        Some(rest) => rest,
        None => "",
    };
    let b: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    let sf = |k: &str| b[k].as_str().unwrap_or("");
    for row in MOCKS.lines() {
        let c: Vec<&str> = row.split('|').collect();
        let bad_m = p == "/pulls/7/merge" && b["merge_method"].is_null();
        if c[0] != m.as_str() || c[1] != p || bad_m {
            continue;
        }
        if p == "/pulls" && m == Method::POST {
            *s.pr_body.lock().unwrap() = sf("body").into();
            *s.pr_head.lock().unwrap() = sf("head").into();
        }
        if p == "/pulls/7/reviews" && m == Method::POST {
            *s.rev_ev.lock().unwrap() = sf("event").into();
        }
        let dr = b["draft"].as_bool().unwrap_or(false).to_string();
        let mut out = c[3].replace("$D", &dr);
        for kv in "$T=title|$S=state|$B=body|$H=head|$E=event".split('|') {
            let (k, f) = kv.split_once('=').unwrap();
            out = out.replace(k, sf(f));
        }
        let sc = StatusCode::from_u16(c[2].parse().unwrap()).unwrap();
        return (sc, Json(j(&out)));
    }
    let e = json!({"message": format!("unmocked {m} {p}")});
    (StatusCode::NOT_FOUND, Json(e))
}

#[tokio::test]
async fn inv_g3_g4_routes_push_pr_lifecycle_mcp_and_auth() {
    if !isolated::rerun("pdd_github_integration::inv_g3_g4_routes_push_pr_lifecycle_mcp_and_auth") {
        return;
    }
    let secret = "ghp_T2MockGitHubSecret777888";
    let st = Arc::new(MockGh {
        tok: secret.into(),
        ..MockGh::default()
    });
    let bind = SocketAddr::from(([127, 0, 0, 1], 0));
    let ln = tokio::net::TcpListener::bind(bind).await.unwrap();
    let addr = ln.local_addr().unwrap();
    let m_app = Router::new().fallback(any(mock_gh));
    let m_app = m_app.with_state(Arc::clone(&st));
    let srv = tokio::spawn(async move {
        let _ = axum::serve(ln, m_app).await;
    });
    let tmp = TempDir::new().unwrap();
    let (home, repo_dir) = (tmp.path().join("hub"), tmp.path().join("demo-repo"));
    let (bare, unb_dir) = (tmp.path().join("origin.git"), tmp.path().join("unbound"));
    init_repo(&repo_dir, Some(&bare));
    init_repo(&unb_dir, None);
    fs::write(repo_dir.join("feat.txt"), "ready\n").unwrap();
    git(&repo_dir, "add .");
    git(&repo_dir, "commit -q -m feat");
    set_secret(&home, "GITHUB_TOKEN", secret).unwrap();
    let hub = Arc::new(SwarmHub::open(home, Arc::new(NoopExec)).unwrap());
    let ep = IntegrationEndpoints::new(format!("http://{addr}"), format!("http://{addr}/graphql"));
    hub.set_integration_endpoints(ep.clone());
    let reg = hub.register_repo(&repo_dir).unwrap();
    let unb = hub.register_repo(&unb_dir).unwrap();
    let store = AdvisorStore::open(&repo_dir).unwrap();
    let b_raw = r#"{"owner":"acme","repo":"demo-repo","pr_per_swarm":true,"draft_pr_default":true,"base_branch":"main","auto_detected":false}"#;
    let on: GitHubRepoBinding = rt(b_raw);
    let mut off = on.clone();
    off.pr_per_swarm = false;
    let mut cfg = RepoIntegrationsConfig {
        github: Some(on.clone()),
        linear: None,
    };
    store.save_repo_integrations(&cfg).unwrap();
    let app = build_hub_router(Arc::clone(&hub));
    let ip_lo = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let lo = Cli(&app, ip_lo, "127.0.0.1:7742");
    let b = format!("/api/repos/{}/github", reg.id);
    let table = "GET|/issues||/issues/0/number=42;/issues/1=null\nGET|/issues/42||/comments/0/body=\"First note\"\nPOST|/issues|{\"title\":\"New bug\",\"body\":\"S\",\"labels\":[\"bug\"]}|/issue/title=\"New bug\"\nPATCH|/issues/42|{\"title\":\"Fixed\",\"state\":\"closed\"}|/issue/state=\"closed\"\nPOST|/issues/42/comments|{\"body\":\"Checking\"}|/comment/body=\"Checking\"\nGET|/pulls||/pulls/0/number=7\nGET|/pulls/7||/ci_rollup/state=\"failing\";/ci_rollup/total=2;/files/0/filename=\"src/lib.rs\";/reviews/0/id=301\nPOST|/pulls|{\"title\":\"Ship\",\"head\":\"swarm/t2\",\"base\":\"main\",\"draft\":true}|/pull/draft=true\nPATCH|/pulls/7|{\"title\":\"Renamed\"}|/pull/title=\"Renamed\"\nPOST|/pulls/7/comments|{\"body\":\"Nice\"}|/comment/body=\"Nice\"\nPOST|/pulls/7/reviews|{\"event\":\"request_changes\",\"body\":\"Add test\"}|/review/body=\"Add test\"\nPOST|/pulls/7/merge|{\"method\":\"squash\",\"commit_title\":\"M #7\"}|/sha=\"deadbeef01\"\nGET|/actions/runs||/runs/0/id=9001\nPOST|/actions/runs/9001/rerun||/rerun=true\nPOST|/push-pr|{\"title\":\"Manual PR\",\"branch\":\"swarm/manual-t2\",\"draft\":true}|/branch=\"swarm/manual-t2\"";
    for line in table.lines() {
        let p: Vec<&str> = line.split('|').collect();
        let (sc, v, raw) = lo.req(p[0], &format!("{b}{}", p[1]), None, p[2]).await;
        assert!(sc.is_success(), "{} {} -> {sc}: {raw}", p[0], p[1]);
        for chk_s in p[3].split(';') {
            let (ptr, val) = chk_s.split_once('=').unwrap();
            let want = (val != "null").then(|| j(val));
            assert_eq!(v.pointer(ptr), want.as_ref(), "{} {ptr}", p[1]);
        }
    }
    assert_eq!(st.rev_ev.lock().unwrap().as_str(), "REQUEST_CHANGES");
    git(&bare, "rev-parse --verify refs/heads/swarm/manual-t2");
    let (u_is, u_cm) = (format!("{b}/issues"), format!("{b}/issues/42/comments"));
    let (sc1, _, _) = lo.req("POST", &u_is, None, r#"{"title":" "}"#).await;
    let (sc2, _, _) = lo.req("POST", &u_cm, None, r#"{"body":" "}"#).await;
    assert!(sc1 == StatusCode::BAD_REQUEST && sc2 == StatusCode::BAD_REQUEST);
    let u_db = format!("{b}/issues/42/draft-brief");
    let (sc, dv, _) = lo.req("POST", &u_db, None, "").await;
    assert!(sc.is_success() && dv["brief"]["status"] == json!("pending"));
    let bid = dv["brief"]["id"].as_str().unwrap().to_owned();
    let gp = IntegrationProvider::GitHub;
    let found = store.find_issue_link_by_external(gp, "42").unwrap();
    let mut lnk: ExternalIssueLink = found.unwrap();
    assert_eq!(lnk.brief_id.as_deref(), Some(bid.as_str()));
    let bp = store.get_brief_proposal(&bid).unwrap();
    assert_eq!(bp.status, BriefStatus::Pending);
    for (m, p) in [("GET", "issues"), ("POST", "push-pr")] {
        let u = format!("/api/repos/{}/github/{p}", unb.id);
        let (sc, _, _) = lo.req(m, &u, None, "").await;
        assert!(sc == StatusCode::BAD_REQUEST || sc == StatusCode::PRECONDITION_FAILED);
    }
    let no_tok = tmp.path().join("hub-notok");
    if resolve_github_token(&no_tok).await.is_none() {
        let h2 = Arc::new(SwarmHub::open(no_tok, Arc::new(NoopExec)).unwrap());
        h2.set_integration_endpoints(ep);
        let r2 = h2.register_repo(&repo_dir).unwrap();
        let a2 = build_hub_router(h2);
        let u2 = format!("/api/repos/{}/github/issues", r2.id);
        let c2 = Cli(&a2, ip_lo, "127.0.0.1:7742");
        let (sc, _, _) = c2.req("GET", &u2, None, "").await;
        assert!(sc == StatusCode::BAD_REQUEST || sc == StatusCode::PRECONDITION_FAILED);
    }
    st.fail_500.store(true, Ordering::SeqCst);
    let (sc500, _, raw500) = lo.req("GET", &format!("{b}/issues"), None, "").await;
    assert!(!sc500.is_success() && !raw500.contains(secret));
    st.fail_500.store(false, Ordering::SeqCst);
    assert!(st.hits.load(Ordering::SeqCst) >= 15);
    let ag = augment_goal_for_pr_per_swarm;
    assert_eq!(ag("Ship X", Some(&off), "run-1", "F"), "Ship X");
    assert_eq!(ag("Ship X", None, "run-1", "F"), "Ship X");
    let aug = ag("Ship X", Some(&on), "run-1", "F");
    let br_exp = build_swarm_pr_branch("run-1", "F");
    assert!(aug.contains("Ship X") && aug.contains(&br_exp) && aug.contains("acme/demo-repo"));
    lnk.run_id = Some("run-t2-1".into());
    store.upsert_external_issue_link(&lnk).unwrap();
    let hook = run_post_completion_pr_hook;
    cfg.github = Some(off);
    store.save_repo_integrations(&cfg).unwrap();
    let h0 = st.hits.load(Ordering::SeqCst);
    let off_h = hook(&hub, &reg.id, "run-t2-off", "Skip PR", "Done").await;
    assert!(!off_h.attempted && off_h.pr_number.is_none());
    assert_eq!(st.hits.load(Ordering::SeqCst), h0);
    cfg.github = Some(on);
    store.save_repo_integrations(&cfg).unwrap();
    let br = build_swarm_pr_branch("run-t2-1", "Ship GH");
    git(&repo_dir, &format!("branch {br}"));
    let pr88 = "https://github.com/acme/demo-repo/pull/88";
    let ok_h: PostCompletionPrOutcome = hook(&hub, &reg.id, "run-t2-1", "Ship GH", "Done").await;
    assert!(ok_h.attempted && ok_h.pr_number == Some(88) && ok_h.pr_url.as_deref() == Some(pr88));
    assert!(st.pr_body.lock().unwrap().contains("Closes #42"));
    assert_eq!(*st.pr_head.lock().unwrap(), br);
    git(&bare, &format!("rev-parse --verify refs/heads/{br}"));
    let upd = store.find_issue_link_by_run("run-t2-1").unwrap().unwrap();
    assert_eq!(upd.pr_number, Some(88));
    assert_eq!(upd.pr_url.as_deref(), Some(pr88));
    let br_e = build_swarm_pr_branch("run-t2-err", "Fail PR");
    git(&repo_dir, &format!("branch {br_e}"));
    st.fail_500.store(true, Ordering::SeqCst);
    let err_h = hook(&hub, &reg.id, "run-t2-err", "Fail PR", "Done").await;
    let note = err_h.notice.as_deref().unwrap_or("");
    let err_ok = err_h.attempted && err_h.pr_number.is_none() && !note.is_empty();
    assert!(err_ok && !note.contains(secret));
    let msgs = store.list_messages(20).unwrap();
    let ok_n = |c: &str| c.contains(note) && !c.contains(secret);
    assert!(msgs.iter().any(|m| m.role == "system" && ok_n(&m.content)));
    st.fail_500.store(false, Ordering::SeqCst);
    let defs = advisor_tool_definitions();
    let arr = defs.as_array().unwrap();
    let tok = hub.advisor_token(&reg.id).unwrap();
    let mu = format!("/advisor-mcp/{}", reg.id);
    let mcp = "github_list_issues|{}|Auth bug\ngithub_get_issue|{\"number\":42}|First note\ngithub_list_pulls|{}|Add GitHub tab\ngithub_get_pull|{\"number\":7}|failing";
    for row in mcp.lines() {
        let c: Vec<&str> = row.split('|').collect();
        assert!(is_read_only_acp_tool_allowed(Some("other"), Some(c[0])));
        assert!(arr.iter().any(|t| t["name"] == c[0]), "missing {}", c[0]);
        let (n, a) = (c[0], c[1]);
        let rpc = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"{n}","arguments":{a}}}}}"#
        );
        let (mc, mv, mr) = lo.req("POST", &mu, Some(&tok), &rpc).await;
        let txt = mv["result"]["content"][0]["text"].as_str().unwrap();
        assert!(mc == StatusCode::OK && !mr.contains(secret) && txt.contains(c[2]));
        assert_eq!(mv["result"]["isError"], json!(false));
    }
    let r_ok = hub.update_remote_settings(Some(true), Some("0.0.0.0"), false, None);
    assert!(r_ok.is_ok());
    let rip = IpAddr::V4(Ipv4Addr::new(100, 64, 0, 9));
    let rem = Cli(&app, rip, "hub.tailnet.local:7742");
    for row in "GET /issues|GET /pulls|GET /actions/runs|POST /push-pr".split('|') {
        let (m, p) = row.split_once(' ').unwrap();
        let (sc, _, _) = rem.req(m, &format!("{b}{p}"), None, "").await;
        assert_eq!(sc, StatusCode::UNAUTHORIZED);
    }
    srv.abort();
}
