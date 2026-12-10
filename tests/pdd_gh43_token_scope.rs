//! Full-Scope PDD proof suite for T1 (`campaign-t1-gh-43-github-token-scope-prob`, Tier: Stateful).
//!
//! Encodes GH #43 (plus merged #30 token-scope requirements):
//! - INV-GH43-1: Pure core `src/core/github_scope.rs` (zero I/O) deterministic permission/scope
//!   parsing, per-project vault key derivation, non-misleading 404/403 scope error formatting,
//!   and `evaluate_github_repo_probe` oracle (verified with seeded `proptest`).
//! - INV-GH43-2: `GitHubClient` distinguishes inaccessible private repos (404) from genuine
//!   missing items, names `<owner>/<repo>` and token source/hint, names missing permissions
//!   (including `Pull requests: write` on `POST /pulls` 403), and scrubs raw secrets.
//! - INV-GH43-3: `GitHubClient::probe_repo_permissions` and `probe_github_repo_permissions`
//!   accurately detect read-repo, read-issues, write-issues, push (`Contents: write`), and
//!   open-PR (`Pull requests: write`) across fine-grained PATs, classic PATs, and inaccessible
//!   private repos without mutating remote state or leaking secrets.
//! - INV-GH43-4: Per-project token resolution (`resolve_github_token_for_repo`) prioritizes
//!   the repo's vault key (`repo_github_token_secret_key`) over Hub-wide `GITHUB_TOKEN`.
//! - INV-GH43-5: Hub HTTP routes (`POST /api/repos/{repo_id}/integrations/github/probe`,
//!   `POST /api/settings/integrations/github/test` with optional `repo_id`, `/github/issues`,
//!   `POST /github/pulls`) enforce remote auth, surface scope-aware diagnostics, and never leak
//!   raw tokens.
//! - INV-GH43-6: Advisor MCP GitHub tools (`github_list_issues`, `github_get_issue`) surface
//!   private-repo token-scope 404 diagnostics (naming `<owner>/<repo>`, token origin, fix action,
//!   and per-project secret key) and succeed once a per-project token grants access.
//! - INV-GH43-7: Settings Integrations UI (`ui/hub/js/14_settings_integrations.js`) passes
//!   `repo_id` (or probes `/integrations/github/probe`) and renders `missing_permission_labels`
//!   when permissions are missing.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::similar_names,
    reason = "PDD proof suite uses unwrap/expect for clear assertion counterexamples"
)]

use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::body::{Body, to_bytes};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any as axum_any;
use axum::{Json, Router};
use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::github::{GitHubClient, GitHubError};
use swarm_runner::adapters::hub::SwarmHub;
use swarm_runner::adapters::hub_web::{PeerIpOverride, build_hub_router};
use swarm_runner::adapters::integrations::{
    IntegrationEndpoints, probe_github_repo_permissions, resolve_github_token_for_repo,
};
use swarm_runner::adapters::secrets::set_secret;
use swarm_runner::core::github::{CreateIssueInput, CreatePrInput};
use swarm_runner::core::github_scope::{
    CapabilityStatus, GitHubPermission, GitHubRepoProbeResult, GitHubTokenOrigin, RepoProbeSignals,
    evaluate_github_repo_probe, format_forbidden_scope_error, format_repo_not_found_scope_error,
    parse_accepted_github_permissions, parse_oauth_scopes_header, repo_github_token_secret_key,
    required_permission_for_endpoint,
};
use swarm_runner::core::integrations::TokenSource;
use swarm_runner::core::secrets::{mask_secret_value, validate_secret_key};

const TOK_OTHER_REPO: &str = "github_pat_OtherRepoOnlySecret111222333";
const TOK_FG_READ_ONLY: &str = "github_pat_FineGrainedReadOnlySecret444555";
const TOK_FG_PUSH_NO_PR: &str = "github_pat_FineGrainedPushNoPrSecret666777";
const TOK_FG_FULL: &str = "github_pat_FineGrainedFullAccessSecret888999";
const TOK_CLASSIC_READ: &str = "ghp_ClassicReadUserOnlySecret123456789";
const TOK_CLASSIC_FULL: &str = "ghp_ClassicFullRepoScopeSecret987654321";

#[derive(Debug, Default)]
struct NoopExec;

impl TurnExecutor for NoopExec {
    fn execute_turn(&self, _req: TurnRequest) -> BoxTurnFuture<'_> {
        Box::pin(async move {
            Ok(TurnOutcome {
                session_id: None,
                final_text: "ok".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

fn init_git_repo_with_origin(dir: &Path, origin_url: &str) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("README.md"), "# gh43\n").unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.email", "gh43@test.local"][..],
        &["config", "user.name", "GH43"][..],
        &["add", "."][..],
        &["commit", "-q", "-m", "init"][..],
        &["remote", "add", "origin", origin_url][..],
    ] {
        let st = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?} failed");
    }
}

struct HubCli<'a>(&'a Router, IpAddr, &'a str);

impl HubCli<'_> {
    async fn req(
        &self,
        method: &str,
        uri: &str,
        bearer: Option<&str>,
        body: &str,
    ) -> (StatusCode, Value, String) {
        let mut rb = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, self.2)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(tok) = bearer {
            rb = rb.header(header::AUTHORIZATION, format!("Bearer {tok}"));
        }
        let payload = if body.is_empty() {
            Body::empty()
        } else {
            Body::from(body.to_owned())
        };
        let mut req = rb.body(payload).unwrap();
        req.extensions_mut().insert(PeerIpOverride(self.1));
        let resp = self.0.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), 1 << 22).await.unwrap();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let parsed = serde_json::from_str(&text).unwrap_or(Value::Null);
        (status, parsed, text)
    }
}

#[derive(Default)]
struct MockGitHubScopeState {
    prs_created: AtomicUsize,
    issues_created: AtomicUsize,
}

fn json_resp(status: StatusCode, body: Value, extra_headers: &[(&str, &str)]) -> Response {
    let mut resp = (status, Json(body)).into_response();
    for &(k, v) in extra_headers {
        let name = axum::http::header::HeaderName::from_bytes(k.as_bytes()).unwrap();
        resp.headers_mut()
            .insert(name, HeaderValue::from_str(v).unwrap());
    }
    resp
}

async fn mock_github_scope_server(
    State(state): State<Arc<MockGitHubScopeState>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    raw_body: String,
) -> Response {
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");

    let path = uri.path();

    // `GET /user` succeeds for every valid mock token (simulating a valid PAT that just lacks repo scope).
    if method == Method::GET && path == "/user" {
        let classic_hdr: &[(&str, &str)] = match auth {
            TOK_CLASSIC_READ => &[("x-oauth-scopes", "read:user")],
            TOK_CLASSIC_FULL => &[("x-oauth-scopes", "repo, read:org")],
            _ => &[],
        };
        if matches!(
            auth,
            TOK_OTHER_REPO
                | TOK_FG_READ_ONLY
                | TOK_FG_PUSH_NO_PR
                | TOK_FG_FULL
                | TOK_CLASSIC_READ
                | TOK_CLASSIC_FULL
        ) {
            return json_resp(
                StatusCode::OK,
                json!({ "login": "octo-owner", "name": "Octo Owner" }),
                classic_hdr,
            );
        }
        return json_resp(
            StatusCode::UNAUTHORIZED,
            json!({ "message": format!("Bad credentials for {auth}") }),
            &[],
        );
    }

    let Some(suffix) = path.strip_prefix("/repos/acme/private-app") else {
        return json_resp(
            StatusCode::NOT_FOUND,
            json!({ "message": "Not Found" }),
            &[],
        );
    };

    // Token scoped only to a different repo: GitHub returns 404 on every endpoint for the private repo.
    if auth == TOK_OTHER_REPO {
        return json_resp(
            StatusCode::NOT_FOUND,
            json!({ "message": format!("Not Found (token={auth})") }),
            &[],
        );
    }

    // Classic PATs expose X-OAuth-Scopes header.
    let classic_hdr: &[(&str, &str)] = match auth {
        TOK_CLASSIC_READ => &[("x-oauth-scopes", "read:user")],
        TOK_CLASSIC_FULL => &[("x-oauth-scopes", "repo")],
        _ => &[],
    };

    // Repository metadata endpoint.
    if method == Method::GET && suffix.is_empty() {
        let can_push = matches!(auth, TOK_FG_PUSH_NO_PR | TOK_FG_FULL | TOK_CLASSIC_FULL);
        return json_resp(
            StatusCode::OK,
            json!({
                "full_name": "acme/private-app",
                "private": true,
                "default_branch": "main",
                "permissions": {
                    "admin": false,
                    "maintain": false,
                    "push": can_push,
                    "triage": can_push,
                    "pull": true
                }
            }),
            classic_hdr,
        );
    }

    // Read issues collection.
    if method == Method::GET && suffix == "/issues" {
        if auth == TOK_CLASSIC_READ {
            return json_resp(
                StatusCode::FORBIDDEN,
                json!({ "message": "Resource not accessible by integration" }),
                classic_hdr,
            );
        }
        return json_resp(
            StatusCode::OK,
            json!([{
                "number": 1,
                "title": "QA issue #1",
                "body": "Real issue body from GitHub",
                "state": "open",
                "html_url": "https://github.com/acme/private-app/issues/1",
                "user": { "login": "octo-owner" },
                "labels": [{ "name": "bug" }],
                "comments": 0,
                "created_at": "2026-12-09T00:00:00Z",
                "updated_at": "2026-12-09T00:00:00Z"
            }]),
            classic_hdr,
        );
    }

    // Read specific issue: #1 exists, #999 genuinely does not exist.
    if method == Method::GET && suffix == "/issues/1" {
        return json_resp(
            StatusCode::OK,
            json!({
                "number": 1,
                "title": "QA issue #1",
                "body": "Real issue body from GitHub",
                "state": "open",
                "html_url": "https://github.com/acme/private-app/issues/1",
                "user": { "login": "octo-owner" },
                "labels": [{ "name": "bug" }],
                "comments": 0,
                "created_at": "2026-12-09T00:00:00Z",
                "updated_at": "2026-12-09T00:00:00Z"
            }),
            classic_hdr,
        );
    }
    if method == Method::GET && suffix == "/issues/1/comments" {
        return json_resp(StatusCode::OK, json!([]), classic_hdr);
    }
    if method == Method::GET && suffix == "/issues/999" {
        return json_resp(
            StatusCode::NOT_FOUND,
            json!({ "message": "Not Found" }),
            classic_hdr,
        );
    }

    // Write issues (`POST /issues`).
    if method == Method::POST && suffix == "/issues" {
        if matches!(auth, TOK_FG_READ_ONLY | TOK_CLASSIC_READ) {
            return json_resp(
                StatusCode::FORBIDDEN,
                json!({ "message": format!("Resource not accessible by personal access token ({auth})") }),
                &[("x-accepted-github-permissions", "issues=write")],
            );
        }
        let body: Value = serde_json::from_str(&raw_body).unwrap_or(Value::Null);
        if body
            .get("title")
            .and_then(Value::as_str)
            .is_none_or(|t| t.trim().is_empty())
        {
            return json_resp(
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({ "message": "Invalid request. \"title\" wasn't supplied." }),
                classic_hdr,
            );
        }
        state.issues_created.fetch_add(1, Ordering::SeqCst);
        return json_resp(
            StatusCode::CREATED,
            json!({
                "number": 2,
                "title": body["title"],
                "body": body["body"],
                "state": "open",
                "html_url": "https://github.com/acme/private-app/issues/2",
                "user": { "login": "octo-owner" },
                "labels": [],
                "comments": 0,
                "created_at": "2026-12-09T00:00:00Z",
                "updated_at": "2026-12-09T00:00:00Z"
            }),
            classic_hdr,
        );
    }

    // Read pulls (`GET /pulls`).
    if method == Method::GET && suffix == "/pulls" {
        if auth == TOK_CLASSIC_READ {
            return json_resp(
                StatusCode::FORBIDDEN,
                json!({ "message": "Resource not accessible by integration" }),
                classic_hdr,
            );
        }
        return json_resp(StatusCode::OK, json!([]), classic_hdr);
    }

    // Write pulls (`POST /pulls`).
    if method == Method::POST && suffix == "/pulls" {
        if matches!(
            auth,
            TOK_FG_READ_ONLY | TOK_FG_PUSH_NO_PR | TOK_CLASSIC_READ
        ) {
            return json_resp(
                StatusCode::FORBIDDEN,
                json!({ "message": format!("Resource not accessible by personal access token ({auth})") }),
                &[("x-accepted-github-permissions", "pull_requests=write")],
            );
        }
        let body: Value = serde_json::from_str(&raw_body).unwrap_or(Value::Null);
        let has_required = body
            .get("title")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
            && body
                .get("head")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
            && body
                .get("base")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
        if !has_required {
            return json_resp(
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({ "message": "Invalid request. \"head\" wasn't supplied." }),
                classic_hdr,
            );
        }
        state.prs_created.fetch_add(1, Ordering::SeqCst);
        return json_resp(
            StatusCode::CREATED,
            json!({
                "number": 12,
                "title": body["title"],
                "body": body["body"],
                "state": "open",
                "draft": body["draft"].as_bool().unwrap_or(true),
                "merged": false,
                "mergeable_state": "clean",
                "head": { "ref": body["head"], "sha": "abc1234" },
                "base": { "ref": body["base"] },
                "html_url": "https://github.com/acme/private-app/pull/12",
                "user": { "login": "octo-owner" },
                "additions": 3,
                "deletions": 1,
                "changed_files": 1,
                "created_at": "2026-12-09T00:00:00Z",
                "updated_at": "2026-12-09T00:00:00Z"
            }),
            classic_hdr,
        );
    }

    json_resp(
        StatusCode::NOT_FOUND,
        json!({ "message": format!("unmocked {method} {suffix}") }),
        classic_hdr,
    )
}

async fn spawn_mock_github() -> (
    SocketAddr,
    Arc<MockGitHubScopeState>,
    tokio::task::JoinHandle<()>,
) {
    let state = Arc::new(MockGitHubScopeState::default());
    let app = Router::new()
        .fallback(axum_any(mock_github_scope_server))
        .with_state(Arc::clone(&state));
    let ln = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let addr = ln.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(ln, app).await;
    });
    (addr, state, handle)
}

fn assert_explains_private_repo_404(
    msg: &str,
    owner_repo: &str,
    expected_source_word: &str,
    expected_project_key: Option<&str>,
) {
    let lower = msg.to_ascii_lowercase();
    assert!(
        msg.contains(owner_repo),
        "404 error must name repository '{owner_repo}', got: {msg}"
    );
    assert!(
        lower.contains("404")
            && (lower.contains("private")
                || lower.contains("can't see")
                || lower.contains("cannot see")
                || lower.contains("no access")),
        "404 error must explain private-repo token visibility instead of plain 'not found', got: {msg}"
    );
    assert!(
        lower.contains(&expected_source_word.to_ascii_lowercase()),
        "404 error must surface token source '{expected_source_word}', got: {msg}"
    );
    let has_grant_fix =
        lower.contains("add access") || lower.contains("grant access") || lower.contains("grant");
    let has_project_token_fix = lower.contains("set a token")
        || lower.contains("project token")
        || lower.contains("token for this project")
        || (lower.contains("set") && lower.contains("token"));
    assert!(
        has_grant_fix && has_project_token_fix,
        "404 error must tell the user how to fix it (add/grant access or set a project token), got: {msg}"
    );
    if let Some(key) = expected_project_key {
        assert!(
            msg.contains(key),
            "404 error must name per-project vault secret key '{key}' so the user knows what to set, got: {msg}"
        );
    }
}

#[test]
fn inv_gh43_1_core_endpoint_mapping_and_permission_parsing() {
    assert_eq!(
        required_permission_for_endpoint("POST", "/pulls"),
        Some(GitHubPermission::PullRequestsWrite)
    );
    assert_eq!(
        required_permission_for_endpoint("PATCH", "/pulls/7"),
        Some(GitHubPermission::PullRequestsWrite)
    );
    assert_eq!(
        required_permission_for_endpoint("PUT", "/pulls/7/merge"),
        Some(GitHubPermission::PullRequestsWrite)
    );
    assert_eq!(
        required_permission_for_endpoint("POST", "/pulls/7/reviews"),
        Some(GitHubPermission::PullRequestsWrite)
    );
    assert_eq!(
        required_permission_for_endpoint("GET", "/pulls?state=open"),
        Some(GitHubPermission::PullRequestsRead)
    );
    assert_eq!(
        required_permission_for_endpoint("POST", "/issues"),
        Some(GitHubPermission::IssuesWrite)
    );
    assert_eq!(
        required_permission_for_endpoint("POST", "/issues/5/comments"),
        Some(GitHubPermission::IssuesWrite)
    );
    assert_eq!(
        required_permission_for_endpoint("GET", "/issues?state=open"),
        Some(GitHubPermission::IssuesRead)
    );

    assert_eq!(
        parse_oauth_scopes_header(" repo, read:org , REPO ,  "),
        vec!["repo".to_owned(), "read:org".to_owned()]
    );
    assert_eq!(
        parse_accepted_github_permissions("pull_requests=write, contents=write; issues=read"),
        vec![
            GitHubPermission::ContentsWrite,
            GitHubPermission::IssuesRead,
            GitHubPermission::PullRequestsWrite,
        ]
    );
    assert_eq!(
        GitHubPermission::ContentsWrite.display_name(),
        "Contents: write"
    );
    assert_eq!(
        GitHubPermission::PullRequestsWrite.display_name(),
        "Pull requests: write"
    );
    assert_eq!(
        GitHubPermission::IssuesWrite.display_name(),
        "Issues: write"
    );
}

fn arb_source() -> impl Strategy<Value = TokenSource> {
    prop_oneof![
        Just(TokenSource::Vault),
        Just(TokenSource::Env),
        Just(TokenSource::GhCli),
    ]
}

fn arb_http_status_opt() -> impl Strategy<Value = Option<u16>> {
    prop_oneof![
        Just(None),
        Just(Some(200)),
        Just(Some(403)),
        Just(Some(404)),
        Just(Some(422)),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_0043_0001),
        ..ProptestConfig::default()
    })]

    #[test]
    fn inv_gh43_1_per_project_secret_key_always_valid_and_deterministic(
        repo_id in "[A-Za-z0-9._:/ -]{1,80}",
    ) {
        let k1 = repo_github_token_secret_key(&repo_id);
        let k2 = repo_github_token_secret_key(&repo_id);
        prop_assert_eq!(&k1, &k2);
        prop_assert!(k1.starts_with("GITHUB_TOKEN_"));
        prop_assert!(k1.len() <= 64);
        prop_assert!(validate_secret_key(&k1).is_ok(), "invalid vault key: {k1}");
    }

    #[test]
    fn inv_gh43_1_error_formatters_include_repo_origin_and_permissions(
        owner in "[A-Za-z0-9][A-Za-z0-9-]{1,14}",
        repo in "[A-Za-z0-9][A-Za-z0-9_-]{1,18}",
        source in arb_source(),
    ) {
        let slug = format!("{owner}/{repo}");
        let origin = GitHubTokenOrigin {
            source,
            secret_key: (source != TokenSource::GhCli).then(|| "GITHUB_TOKEN".to_owned()),
            masked_hint: Some("ghp...9999".to_owned()),
        };
        let desc = origin.describe();
        prop_assert!(!desc.trim().is_empty());
        prop_assert!(desc.contains("ghp...9999"));

        let project_key = repo_github_token_secret_key(&format!("{owner}-{repo}"));
        let e404 = format_repo_not_found_scope_error(
            &owner,
            &repo,
            &origin,
            Some(project_key.as_str()),
            "Not Found",
        );
        let e404_lower = e404.to_ascii_lowercase();
        prop_assert!(e404.contains(&slug));
        prop_assert!(e404.contains("404"));
        prop_assert!(e404.contains(&desc));
        prop_assert!(e404_lower.contains("private"));
        prop_assert!(e404.contains(&project_key));
        prop_assert!(
            e404_lower.contains("add access")
                || e404_lower.contains("grant access")
                || e404_lower.contains("grant")
        );
        prop_assert!(
            e404_lower.contains("set a token")
                || e404_lower.contains("project token")
                || e404_lower.contains("token for this project")
                || (e404_lower.contains("set") && e404_lower.contains("token"))
        );

        let e403_pr = format_forbidden_scope_error(
            "POST",
            "/pulls",
            &owner,
            &repo,
            &origin,
            Some("pull_requests=write"),
            None,
            "Resource not accessible by personal access token",
        );
        prop_assert!(e403_pr.contains(&slug));
        prop_assert!(e403_pr.contains("Pull requests: write"));
        prop_assert!(e403_pr.contains(&desc));

        let e403_iss = format_forbidden_scope_error(
            "POST",
            "/issues",
            &owner,
            &repo,
            &origin,
            None,
            None,
            "Resource not accessible by personal access token",
        );
        prop_assert!(e403_iss.contains("Issues: write"));
        prop_assert!(e403_iss.contains(&slug));
    }

    #[test]
    fn inv_gh43_1_probe_evaluator_invariants_across_classic_and_fine_grained(
        repo_status in prop_oneof![Just(200u16), Just(401u16), Just(403u16), Just(404u16)],
        repo_private in any::<bool>(),
        perm_push in prop_oneof![Just(None), Just(Some(true)), Just(Some(false))],
        is_classic in any::<bool>(),
        has_repo_scope in any::<bool>(),
        has_public_repo_scope in any::<bool>(),
        issues_read_status in arb_http_status_opt(),
        pulls_read_status in arb_http_status_opt(),
        issues_write_status in arb_http_status_opt(),
        pulls_write_status in arb_http_status_opt(),
        source in arb_source(),
    ) {
        let oauth_scopes = if is_classic {
            let mut s = Vec::new();
            if has_repo_scope {
                s.push("repo".to_owned());
            }
            if has_public_repo_scope {
                s.push("public_repo".to_owned());
            }
            Some(s)
        } else {
            None
        };
        let project_key = repo_github_token_secret_key("repo-prop");
        let signals = RepoProbeSignals {
            owner: "acme".to_owned(),
            repo: "private-app".to_owned(),
            origin: GitHubTokenOrigin {
                source,
                secret_key: (source != TokenSource::GhCli).then(|| "GITHUB_TOKEN".to_owned()),
                masked_hint: Some("ghp...1234".to_owned()),
            },
            project_token_key: Some(project_key.clone()),
            repo_status,
            repo_private: Some(repo_private),
            perm_pull: Some(repo_status == 200),
            perm_push,
            oauth_scopes,
            issues_read_status,
            pulls_read_status,
            issues_write_status,
            pulls_write_status,
            upstream_error: None,
        };
        let res = evaluate_github_repo_probe(&signals);

        // JSON round-trip must be lossless.
        let rt: GitHubRepoProbeResult =
            serde_json::from_value(serde_json::to_value(&res).unwrap()).unwrap();
        prop_assert_eq!(&rt, &res);

        // Labels must exactly match canonical display names of missing_permissions (sorted, deduped).
        let expected_labels: Vec<String> = res
            .missing_permissions
            .iter()
            .map(|p| p.display_name().to_owned())
            .collect();
        prop_assert_eq!(&res.missing_permission_labels, &expected_labels);
        let mut sorted = res.missing_permissions.clone();
        sorted.sort();
        sorted.dedup();
        prop_assert_eq!(&res.missing_permissions, &sorted);

        if repo_status == 404 {
            prop_assert!(!res.ok);
            prop_assert!(!res.repo_accessible);
            prop_assert_eq!(res.can_read_repo, CapabilityStatus::Denied);
            prop_assert_eq!(res.can_push, CapabilityStatus::Denied);
            prop_assert_eq!(res.can_open_pr, CapabilityStatus::Denied);
            prop_assert!(res.missing_permissions.contains(&GitHubPermission::ContentsRead));
            let err = res.error.as_deref().unwrap_or("");
            let err_lower = err.to_ascii_lowercase();
            prop_assert!(err.contains("acme/private-app"));
            prop_assert!(err.contains("404"));
            prop_assert!(err.contains(&project_key));
            prop_assert!(
                err_lower.contains("add access")
                    || err_lower.contains("grant access")
                    || err_lower.contains("grant")
            );
        } else if repo_status == 200 {
            prop_assert!(res.repo_accessible);
            prop_assert_eq!(res.can_read_repo, CapabilityStatus::Allowed);
            if res.can_push == CapabilityStatus::Denied {
                prop_assert!(res.missing_permissions.contains(&GitHubPermission::ContentsWrite));
            }
            if res.can_open_pr == CapabilityStatus::Denied {
                prop_assert!(res.missing_permissions.contains(&GitHubPermission::PullRequestsWrite));
            }
            if res.can_write_issues == CapabilityStatus::Denied {
                prop_assert!(res.missing_permissions.contains(&GitHubPermission::IssuesWrite));
            }
            let all_allowed = res.can_read_repo == CapabilityStatus::Allowed
                && res.can_read_issues == CapabilityStatus::Allowed
                && res.can_write_issues == CapabilityStatus::Allowed
                && res.can_push == CapabilityStatus::Allowed
                && res.can_open_pr == CapabilityStatus::Allowed;
            prop_assert_eq!(res.ok, all_allowed && res.missing_permissions.is_empty());
        } else {
            prop_assert!(!res.ok);
            prop_assert!(!res.repo_accessible);
        }
    }
}

#[tokio::test]
async fn inv_gh43_2_client_distinguishes_private_404_real_404_and_pr_403_scope() {
    let (addr, state, srv) = spawn_mock_github().await;
    let ep = IntegrationEndpoints::new(format!("http://{addr}"), format!("http://{addr}/graphql"));

    // 1. Token without access to private repo: 404 on collection AND item must blame token visibility.
    let other_origin = GitHubTokenOrigin {
        source: TokenSource::Vault,
        secret_key: Some("GITHUB_TOKEN".to_owned()),
        masked_hint: Some(mask_secret_value(TOK_OTHER_REPO)),
    };
    let other_cli = GitHubClient::new(ep.clone(), TOK_OTHER_REPO)
        .unwrap()
        .with_token_origin(other_origin)
        .with_project_token_key("GITHUB_TOKEN_DEMO_PROJ");

    let err_list = other_cli
        .list_issues("acme", "private-app", Some("open"))
        .await
        .unwrap_err();
    assert!(matches!(err_list, GitHubError::NotFound(_)));
    let list_msg = err_list.to_string();
    assert!(!list_msg.contains(TOK_OTHER_REPO), "raw token leaked!");
    assert_explains_private_repo_404(
        &list_msg,
        "acme/private-app",
        "vault",
        Some("GITHUB_TOKEN_DEMO_PROJ"),
    );

    let err_get = other_cli
        .get_issue("acme", "private-app", 1)
        .await
        .unwrap_err();
    assert!(matches!(err_get, GitHubError::NotFound(_)));
    let get_msg = err_get.to_string();
    assert!(!get_msg.contains(TOK_OTHER_REPO), "raw token leaked!");
    assert_explains_private_repo_404(
        &get_msg,
        "acme/private-app",
        "vault",
        Some("GITHUB_TOKEN_DEMO_PROJ"),
    );

    // 2. Token WITH repo access querying non-existent issue #999: must NOT falsely claim token can't see repo.
    let full_origin = GitHubTokenOrigin {
        source: TokenSource::Vault,
        secret_key: Some("GITHUB_TOKEN".to_owned()),
        masked_hint: Some(mask_secret_value(TOK_FG_FULL)),
    };
    let full_cli = GitHubClient::new(ep.clone(), TOK_FG_FULL)
        .unwrap()
        .with_token_origin(full_origin);
    let err_missing_item = full_cli
        .get_issue("acme", "private-app", 999)
        .await
        .unwrap_err();
    assert!(matches!(err_missing_item, GitHubError::NotFound(_)));
    let item_msg = err_missing_item.to_string().to_ascii_lowercase();
    assert!(
        !item_msg.contains("private")
            && !item_msg.contains("can't see")
            && !item_msg.contains("cannot see")
            && !item_msg.contains("no access"),
        "genuine missing issue on accessible repo must not claim token can't see repo: {item_msg}"
    );

    // 3. Fine-grained PAT that can push but lacks Pull requests: write (#30 case): POST /pulls 403 names missing scope.
    let no_pr_origin = GitHubTokenOrigin {
        source: TokenSource::Vault,
        secret_key: Some("GITHUB_TOKEN".to_owned()),
        masked_hint: Some(mask_secret_value(TOK_FG_PUSH_NO_PR)),
    };
    let no_pr_cli = GitHubClient::new(ep.clone(), TOK_FG_PUSH_NO_PR)
        .unwrap()
        .with_token_origin(no_pr_origin);
    let pr_input = CreatePrInput {
        title: "Fix GH #43".to_owned(),
        body: Some("Body".to_owned()),
        head: "swarm/fix-43".to_owned(),
        base: "main".to_owned(),
        draft: true,
    };
    let err_pr = no_pr_cli
        .create_pull("acme", "private-app", &pr_input)
        .await
        .unwrap_err();
    assert!(matches!(err_pr, GitHubError::Forbidden(_)));
    let pr_msg = err_pr.to_string();
    assert!(!pr_msg.contains(TOK_FG_PUSH_NO_PR), "raw token leaked!");
    assert!(
        pr_msg.contains("Pull requests: write") && pr_msg.contains("acme/private-app"),
        "403 PR error must name 'Pull requests: write' and repo: {pr_msg}"
    );
    assert!(
        pr_msg.to_ascii_lowercase().contains("vault"),
        "403 PR error must name token source: {pr_msg}"
    );

    // 4. Read-only fine-grained PAT on POST /issues: 403 names `Issues: write`.
    let ro_cli = GitHubClient::new(ep.clone(), TOK_FG_READ_ONLY)
        .unwrap()
        .with_token_source(TokenSource::Env);
    let err_iss = ro_cli
        .create_issue(
            "acme",
            "private-app",
            &CreateIssueInput {
                title: "New issue".to_owned(),
                body: None,
                labels: Vec::new(),
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err_iss, GitHubError::Forbidden(_)));
    let iss_msg = err_iss.to_string();
    assert!(!iss_msg.contains(TOK_FG_READ_ONLY), "raw token leaked!");
    assert!(
        iss_msg.contains("Issues: write") && iss_msg.contains("acme/private-app"),
        "403 issue error must name 'Issues: write' and repo: {iss_msg}"
    );

    // 5. Full fine-grained PAT succeeds on REST POST /pulls.
    let created = full_cli
        .create_pull("acme", "private-app", &pr_input)
        .await
        .unwrap();
    assert_eq!(created.number, 12);
    assert_eq!(state.prs_created.load(Ordering::SeqCst), 1);

    srv.abort();
}

#[tokio::test]
async fn inv_gh43_3_probe_detects_missing_scopes_without_creating_prs_or_issues() {
    let (addr, state, srv) = spawn_mock_github().await;
    let ep = IntegrationEndpoints::new(format!("http://{addr}"), format!("http://{addr}/graphql"));

    // A. Inaccessible private repo (404).
    let p_other = GitHubClient::new(ep.clone(), TOK_OTHER_REPO)
        .unwrap()
        .with_token_source(TokenSource::Vault)
        .with_project_token_key("GITHUB_TOKEN_DEMO_PROJ")
        .probe_repo_permissions("acme", "private-app")
        .await;
    assert!(!p_other.ok && !p_other.repo_accessible);
    assert_eq!(p_other.can_read_repo, CapabilityStatus::Denied);
    assert_eq!(p_other.can_push, CapabilityStatus::Denied);
    assert_eq!(p_other.can_open_pr, CapabilityStatus::Denied);
    let other_json = serde_json::to_string(&p_other).unwrap();
    assert!(!other_json.contains(TOK_OTHER_REPO));
    assert_explains_private_repo_404(
        p_other.error.as_deref().unwrap_or(""),
        "acme/private-app",
        "vault",
        Some("GITHUB_TOKEN_DEMO_PROJ"),
    );

    // B. Fine-grained read-only PAT: missing Contents: write, Issues: write, Pull requests: write.
    let p_ro = GitHubClient::new(ep.clone(), TOK_FG_READ_ONLY)
        .unwrap()
        .with_token_source(TokenSource::Vault)
        .probe_repo_permissions("acme", "private-app")
        .await;
    assert!(!p_ro.ok && p_ro.repo_accessible);
    assert_eq!(p_ro.can_read_repo, CapabilityStatus::Allowed);
    assert_eq!(p_ro.can_read_issues, CapabilityStatus::Allowed);
    assert_eq!(p_ro.can_push, CapabilityStatus::Denied);
    assert_eq!(p_ro.can_write_issues, CapabilityStatus::Denied);
    assert_eq!(p_ro.can_open_pr, CapabilityStatus::Denied);
    assert!(
        p_ro.missing_permission_labels
            .contains(&"Contents: write".to_owned())
    );
    assert!(
        p_ro.missing_permission_labels
            .contains(&"Issues: write".to_owned())
    );
    assert!(
        p_ro.missing_permission_labels
            .contains(&"Pull requests: write".to_owned())
    );
    assert!(
        !serde_json::to_string(&p_ro)
            .unwrap()
            .contains(TOK_FG_READ_ONLY)
    );

    // C. Fine-grained PAT with push + issues write but NO Pull requests: write (#30).
    let p_nopr = GitHubClient::new(ep.clone(), TOK_FG_PUSH_NO_PR)
        .unwrap()
        .with_token_source(TokenSource::Vault)
        .probe_repo_permissions("acme", "private-app")
        .await;
    assert!(!p_nopr.ok && p_nopr.repo_accessible);
    assert_eq!(p_nopr.can_push, CapabilityStatus::Allowed);
    assert_eq!(p_nopr.can_read_issues, CapabilityStatus::Allowed);
    assert_eq!(p_nopr.can_write_issues, CapabilityStatus::Allowed);
    assert_eq!(p_nopr.can_open_pr, CapabilityStatus::Denied);
    assert_eq!(
        p_nopr.missing_permissions,
        vec![GitHubPermission::PullRequestsWrite]
    );
    assert_eq!(
        p_nopr.missing_permission_labels,
        vec!["Pull requests: write".to_owned()]
    );

    // D. Full fine-grained PAT: all capabilities Allowed.
    let p_full = GitHubClient::new(ep.clone(), TOK_FG_FULL)
        .unwrap()
        .with_token_source(TokenSource::Vault)
        .probe_repo_permissions("acme", "private-app")
        .await;
    assert!(p_full.ok && p_full.repo_accessible);
    assert_eq!(p_full.can_read_repo, CapabilityStatus::Allowed);
    assert_eq!(p_full.can_read_issues, CapabilityStatus::Allowed);
    assert_eq!(p_full.can_write_issues, CapabilityStatus::Allowed);
    assert_eq!(p_full.can_push, CapabilityStatus::Allowed);
    assert_eq!(p_full.can_open_pr, CapabilityStatus::Allowed);
    assert_eq!(p_full.missing_permissions, Vec::<GitHubPermission>::new());

    // E. Classic PATs evaluated via X-OAuth-Scopes.
    let p_classic_ro = GitHubClient::new(ep.clone(), TOK_CLASSIC_READ)
        .unwrap()
        .with_token_source(TokenSource::GhCli)
        .probe_repo_permissions("acme", "private-app")
        .await;
    assert!(!p_classic_ro.ok && p_classic_ro.repo_accessible);
    assert_eq!(p_classic_ro.can_push, CapabilityStatus::Denied);
    assert_eq!(p_classic_ro.can_open_pr, CapabilityStatus::Denied);
    assert!(
        p_classic_ro
            .missing_permission_labels
            .contains(&"Contents: write".to_owned())
    );
    assert!(
        p_classic_ro
            .missing_permission_labels
            .contains(&"Pull requests: write".to_owned())
    );

    let p_classic_full = GitHubClient::new(ep.clone(), TOK_CLASSIC_FULL)
        .unwrap()
        .with_token_source(TokenSource::GhCli)
        .probe_repo_permissions("acme", "private-app")
        .await;
    assert!(p_classic_full.ok && p_classic_full.repo_accessible);
    assert_eq!(
        p_classic_full.missing_permissions,
        Vec::<GitHubPermission>::new()
    );

    // Probing MUST NEVER create any PR or issue on the upstream server.
    assert_eq!(state.prs_created.load(Ordering::SeqCst), 0);
    assert_eq!(state.issues_created.load(Ordering::SeqCst), 0);

    // Adapter helper `probe_github_repo_permissions` uses Hub vault resolution end-to-end.
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("hub");
    set_secret(&home, "GITHUB_TOKEN", TOK_FG_PUSH_NO_PR).unwrap();
    let via_adapter = probe_github_repo_permissions(&home, &ep, None, "acme", "private-app").await;
    assert!(!via_adapter.ok && via_adapter.source == TokenSource::Vault);
    assert_eq!(
        via_adapter.missing_permission_labels,
        vec!["Pull requests: write".to_owned()]
    );

    srv.abort();
}

#[tokio::test]
async fn inv_gh43_4_per_project_token_precedence_and_redacted_debug() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("hub");
    set_secret(&home, "GITHUB_TOKEN", TOK_OTHER_REPO).unwrap();

    // Without a per-project token, both repos fall back to Hub-wide GITHUB_TOKEN.
    let global_a = resolve_github_token_for_repo(&home, Some("repo-alpha"))
        .await
        .unwrap();
    assert_eq!(global_a.token, TOK_OTHER_REPO);
    assert_eq!(global_a.source, TokenSource::Vault);
    assert_eq!(global_a.secret_key.as_deref(), Some("GITHUB_TOKEN"));
    assert!(
        !format!("{global_a:?}").contains(TOK_OTHER_REPO),
        "Debug output must redact raw token"
    );

    // Save a per-project override for `repo-alpha`.
    let alpha_key = repo_github_token_secret_key("repo-alpha");
    set_secret(&home, &alpha_key, TOK_FG_FULL).unwrap();

    let resolved_alpha = resolve_github_token_for_repo(&home, Some("repo-alpha"))
        .await
        .unwrap();
    assert_eq!(resolved_alpha.token, TOK_FG_FULL);
    assert_eq!(resolved_alpha.source, TokenSource::Vault);
    assert_eq!(
        resolved_alpha.secret_key.as_deref(),
        Some(alpha_key.as_str())
    );

    // `repo-beta` still resolves Hub-wide `GITHUB_TOKEN`.
    let resolved_beta = resolve_github_token_for_repo(&home, Some("repo-beta"))
        .await
        .unwrap();
    assert_eq!(resolved_beta.token, TOK_OTHER_REPO);
    assert_eq!(resolved_beta.secret_key.as_deref(), Some("GITHUB_TOKEN"));
}

#[tokio::test]
async fn inv_gh43_5_6_hub_http_probe_test_pr_errors_and_advisor_mcp() {
    let (addr, _state, srv) = spawn_mock_github().await;
    let ep = IntegrationEndpoints::new(format!("http://{addr}"), format!("http://{addr}/graphql"));

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("hub");
    let repo_dir = tmp.path().join("private-app");
    // No explicit `repo_integrations` saved in SQLite — auto-detected from git remote (exact #43 repro).
    init_git_repo_with_origin(&repo_dir, "https://github.com/acme/private-app.git");
    set_secret(&home, "GITHUB_TOKEN", TOK_OTHER_REPO).unwrap();

    let hub = Arc::new(SwarmHub::open(home.clone(), Arc::new(NoopExec)).unwrap());
    hub.set_integration_endpoints(ep);
    let reg = hub.register_repo(&repo_dir).unwrap();
    let repo_key = repo_github_token_secret_key(&reg.id);
    let app = build_hub_router(Arc::clone(&hub));
    let lo = HubCli(&app, IpAddr::V4(Ipv4Addr::LOCALHOST), "127.0.0.1:7742");

    // 1. Dedicated repo probe route reports inaccessible private repo (404) with token source and fix key.
    let probe_url = format!("/api/repos/{}/integrations/github/probe", reg.id);
    let (sc, pv, raw) = lo.req("POST", &probe_url, None, "").await;
    assert_eq!(sc, StatusCode::OK, "probe route failed: {raw}");
    assert!(!raw.contains(TOK_OTHER_REPO));
    assert_eq!(pv["ok"], json!(false));
    assert_eq!(pv["repo_accessible"], json!(false));
    assert_eq!(pv["source"], json!("vault"));
    assert_explains_private_repo_404(
        pv["error"].as_str().unwrap_or(""),
        "acme/private-app",
        "vault",
        Some(repo_key.as_str()),
    );

    // 2. Settings `POST /api/settings/integrations/github/test` with `{"repo_id": ...}` attaches `repo_probe`.
    let test_body = json!({ "repo_id": reg.id }).to_string();
    let (sc, tv, raw) = lo
        .req(
            "POST",
            "/api/settings/integrations/github/test",
            None,
            &test_body,
        )
        .await;
    assert_eq!(sc, StatusCode::OK, "github test failed: {raw}");
    assert!(!raw.contains(TOK_OTHER_REPO));
    assert_eq!(tv["ok"], json!(true));
    assert_eq!(tv["repo_probe"]["ok"], json!(false));
    assert_eq!(tv["repo_probe"]["repo_accessible"], json!(false));
    assert_eq!(tv["repo_probe"]["owner"], json!("acme"));
    assert_eq!(tv["repo_probe"]["repo"], json!("private-app"));
    assert_explains_private_repo_404(
        tv["repo_probe"]["error"].as_str().unwrap_or(""),
        "acme/private-app",
        "vault",
        Some(repo_key.as_str()),
    );

    // 3. `/api/repos/{id}/github/issues` returns 404 explaining private-repo token scope and fix key.
    let issues_url = format!("/api/repos/{}/github/issues", reg.id);
    let (sc, iv, raw) = lo.req("GET", &issues_url, None, "").await;
    assert_eq!(sc, StatusCode::NOT_FOUND, "expected 404: {raw}");
    assert!(!raw.contains(TOK_OTHER_REPO));
    assert_explains_private_repo_404(
        iv["error"].as_str().unwrap_or(""),
        "acme/private-app",
        "vault",
        Some(repo_key.as_str()),
    );

    // 4. Advisor MCP `github_list_issues` and `github_get_issue` surface private-repo token-scope 404 + fix key.
    let adv_tok = hub.advisor_token(&reg.id).unwrap();
    let mcp_url = format!("/advisor-mcp/{}", reg.id);
    for (tool, args) in [
        ("github_list_issues", "{}"),
        ("github_get_issue", r#"{"number":1}"#),
    ] {
        let rpc = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"{tool}","arguments":{args}}}}}"#
        );
        let (mc, mv, mraw) = lo.req("POST", &mcp_url, Some(&adv_tok), &rpc).await;
        assert_eq!(mc, StatusCode::OK, "MCP {tool} transport failed: {mraw}");
        assert!(!mraw.contains(TOK_OTHER_REPO), "raw token leaked via MCP!");
        assert_eq!(mv["result"]["isError"], json!(true));
        let txt = mv["result"]["content"][0]["text"].as_str().unwrap_or("");
        assert_explains_private_repo_404(txt, "acme/private-app", "vault", Some(repo_key.as_str()));
    }

    // 5. Switch Hub token to `TOK_FG_PUSH_NO_PR` (#30): probe names `Pull requests: write`, `POST /pulls` returns 403 naming it.
    set_secret(&home, "GITHUB_TOKEN", TOK_FG_PUSH_NO_PR).unwrap();
    let (sc, pv2, raw2) = lo.req("POST", &probe_url, None, "").await;
    assert_eq!(sc, StatusCode::OK, "probe failed: {raw2}");
    assert_eq!(pv2["ok"], json!(false));
    assert_eq!(pv2["can_push"], json!("allowed"));
    assert_eq!(pv2["can_open_pr"], json!("denied"));
    assert_eq!(
        pv2["missing_permission_labels"],
        json!(["Pull requests: write"])
    );

    let pulls_url = format!("/api/repos/{}/github/pulls", reg.id);
    let pr_payload = json!({
        "title": "Ship fix",
        "body": "Closes #1",
        "head": "swarm/ship-fix",
        "base": "main",
        "draft": true
    })
    .to_string();
    let (sc, prv, raw_pr) = lo.req("POST", &pulls_url, None, &pr_payload).await;
    assert_eq!(sc, StatusCode::FORBIDDEN, "expected 403: {raw_pr}");
    assert!(!raw_pr.contains(TOK_FG_PUSH_NO_PR));
    let pr_err = prv["error"].as_str().unwrap_or("");
    assert!(
        pr_err.contains("Pull requests: write") && pr_err.contains("acme/private-app"),
        "POST /pulls 403 must name 'Pull requests: write' and repo: {pr_err}"
    );

    // 6. Set a per-project token override while Hub-wide token stays broken (`TOK_OTHER_REPO`).
    set_secret(&home, "GITHUB_TOKEN", TOK_OTHER_REPO).unwrap();
    set_secret(&home, &repo_key, TOK_FG_FULL).unwrap();

    let (sc, pv3, raw3) = lo.req("POST", &probe_url, None, "").await;
    assert_eq!(
        sc,
        StatusCode::OK,
        "probe with per-project token failed: {raw3}"
    );
    assert!(!raw3.contains(TOK_FG_FULL));
    assert_eq!(pv3["ok"], json!(true));
    assert_eq!(pv3["secret_key"], json!(repo_key));
    assert_eq!(pv3["can_open_pr"], json!("allowed"));
    assert_eq!(pv3["missing_permissions"], json!([]));

    let (sc, created_v, raw_ok) = lo.req("POST", &pulls_url, None, &pr_payload).await;
    assert_eq!(
        sc,
        StatusCode::CREATED,
        "POST /pulls should succeed: {raw_ok}"
    );
    assert_eq!(created_v["pull"]["number"], json!(12));

    let rpc_ok = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"github_list_issues","arguments":{}}}"#;
    let (mc, mv, mraw) = lo.req("POST", &mcp_url, Some(&adv_tok), rpc_ok).await;
    assert_eq!(mc, StatusCode::OK, "MCP ok failed: {mraw}");
    assert!(!mraw.contains(TOK_FG_FULL));
    assert_eq!(mv["result"]["isError"], json!(false));
    assert!(
        mv["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .contains("QA issue #1")
    );

    // 7. Remote auth guard protects `POST /api/repos/{id}/integrations/github/probe`.
    hub.update_remote_settings(Some(true), Some("0.0.0.0"), false, None)
        .unwrap();
    let rem = HubCli(
        &app,
        IpAddr::V4(Ipv4Addr::new(100, 64, 0, 9)),
        "hub.tailnet.local:7742",
    );
    let (sc_rem, _, _) = rem.req("POST", &probe_url, None, "").await;
    assert_eq!(sc_rem, StatusCode::UNAUTHORIZED);

    srv.abort();
}

#[test]
fn inv_gh43_7_settings_ui_sends_repo_id_and_renders_missing_permissions() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let js_path = root.join("ui/hub/js/14_settings_integrations.js");
    assert!(js_path.is_file(), "missing {}", js_path.display());

    // 1. Valid JS syntax.
    let syntax = Command::new("node")
        .arg("--check")
        .arg(&js_path)
        .output()
        .expect("run node --check (node must be on PATH)");
    assert!(
        syntax.status.success(),
        "14_settings_integrations.js failed node --check:\n{}",
        String::from_utf8_lossy(&syntax.stderr)
    );

    // 2. Execute Settings Integrations JS behaviorally with mocked Hub API responses:
    //    - Must send `repo_id` when testing GitHub (or call `/integrations/github/probe`)
    //    - Must render `missing_permission_labels` into `#spane-integrations`.
    let harness = r#"
const fs = require('fs');
const vm = require('vm');
const jsPath = process.argv[1];
const code = fs.readFileSync(jsPath, 'utf8');

const pane = { innerHTML: '', addEventListener() {} };
const modal = { classList: { contains: () => true } };
const calls = [];
const probePayload = {
  ok: false,
  owner: 'acme',
  repo: 'private-app',
  source: 'vault',
  secret_key: 'GITHUB_TOKEN',
  masked_hint: 'ghp...1234',
  repo_accessible: true,
  can_read_repo: 'allowed',
  can_read_issues: 'allowed',
  can_write_issues: 'denied',
  can_push: 'denied',
  can_open_pr: 'denied',
  missing_permissions: ['contents_write', 'issues_write', 'pull_requests_write'],
  missing_permission_labels: ['Contents: write', 'Issues: write', 'Pull requests: write'],
  summary: 'Missing permissions for acme/private-app',
  error: 'Token lacks Contents: write, Issues: write, Pull requests: write'
};

global.repos = [{ id: 'repo-gh43', name: 'private-app' }];
global.selectedRepoId = 'repo-gh43';
global.settingsTab = 'integrations';
global.secretBusyKeys = new Set();
global.$ = (id) => (id === 'spane-integrations' ? pane : id === 'settings-modal' ? modal : null);
global.esc = (s) => String(s ?? '').replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
global.toast = () => {};
global.saveSecretKey = async () => true;
global.deleteSecretKey = async () => true;
global.apiFetch = async (url, opts = {}) => {
  calls.push({ url, method: opts.method || 'GET', body: opts.body || '' });
  if (url === '/api/settings/integrations') {
    return { ok: true, json: async () => ({ github: { configured: true, source: 'vault', masked_hint: 'ghp...1234' }, linear: { configured: false, source: 'none' }, gh_cli_available: true }) };
  }
  if (url === '/api/repos/repo-gh43/integrations') {
    return { ok: true, json: async () => ({ github: { owner: 'acme', repo: 'private-app', pr_per_swarm: true, draft_pr_default: true, base_branch: 'main', auto_detected: true }, linear: null }) };
  }
  if (url === '/api/settings/integrations/github/test') {
    return { ok: true, json: async () => ({ ok: true, login: 'octo-owner', name: 'Octo', source: 'vault', repo_probe: probePayload }) };
  }
  if (url === '/api/repos/repo-gh43/integrations/github/probe') {
    return { ok: true, json: async () => probePayload };
  }
  return { ok: false, status: 404, json: async () => ({ error: 'not mocked' }) };
};

vm.runInThisContext(code, { filename: jsPath });

(async () => {
  await loadIntegrationsSettings({ repoId: 'repo-gh43' });
  await testGitHubIntegration();
  const sentRepoId = calls.some((c) => {
    if (c.url === '/api/repos/repo-gh43/integrations/github/probe') return true;
    if (c.url === '/api/settings/integrations/github/test' && c.body) {
      try { return JSON.parse(c.body).repo_id === 'repo-gh43'; } catch (_) { return false; }
    }
    return false;
  });
  const html = pane.innerHTML || '';
  const missing = ['Contents: write', 'Issues: write', 'Pull requests: write'].filter((lbl) => !html.includes(lbl));
  if (!sentRepoId) {
    console.error('SETTINGS_UI_MISSING_REPO_ID_OR_PROBE:', JSON.stringify(calls));
    process.exit(2);
  }
  if (missing.length > 0) {
    console.error('SETTINGS_UI_MISSING_PERMISSION_LABELS:', JSON.stringify(missing));
    process.exit(3);
  }
})().catch((err) => {
  console.error(err);
  process.exit(1);
});
"#;

    let out = Command::new("node")
        .args(["-e", harness])
        .arg(&js_path)
        .output()
        .expect("execute Settings Integrations UI harness via node");
    assert!(
        out.status.success(),
        "Settings Integrations UI must send repo_id/probe and render missing_permission_labels:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}
