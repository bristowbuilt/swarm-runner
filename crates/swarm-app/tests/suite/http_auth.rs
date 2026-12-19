//! Hub token auth: 401 without it, `/auth` cookie sign-in, sockets, frame protection, and the
//! GitHub / unapplied-run guards.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use serde_json::json;
use swarm_app::{HubHttpClient, bind_loopback, read_hub_token, serve_loopback};
use swarm_core::scheduler::RunState;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tower::ServiceExt as _;

use crate::common::{Hub, Res};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api_and_socket_need_the_hub_token_and_auth_sets_a_strict_cookie() -> Res<()> {
    let h = Hub::new().await?;
    let token = h.service.hub_token().to_owned();
    assert_eq!(read_hub_token(&h.home)?.as_deref(), Some(token.as_str()));
    let resolve = "/api/runs/r1/decisions/dc-1/resolve";
    for (method, uri) in [
        (Method::GET, "/api/decisions"),
        (Method::POST, resolve),
        (Method::GET, "/ws"),
        (Method::GET, "/api/nope"),
    ] {
        let body = (method == Method::POST).then(|| json!({ "approved": true }));
        let (status, err) = h.call_anon(method, uri, body, &[]).await?;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
        assert_eq!(
            err,
            json!({ "error": "unauthorized", "code": "unauthorized" })
        );
    }
    let wrong = [("authorization", "Bearer 00")];
    let (status, _) = h
        .call_anon(Method::GET, "/api/decisions", None, &wrong)
        .await?;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, health) = h.call_anon(Method::GET, "/health", None, &[]).await?;
    assert_eq!(
        (status, health["ok"].clone()),
        (StatusCode::OK, json!(true))
    );

    let (status, _) = h
        .call_anon(Method::GET, "/auth?token=bad", None, &[])
        .await?;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let req = Request::get(format!("/auth?token={token}")).body(Body::empty())?;
    let resp = h.router.clone().oneshot(req).await?;
    assert_eq!(resp.status(), StatusCode::FOUND);
    assert_eq!(resp.headers().get("location").ok_or("no location")?, "/");
    assert_eq!(
        resp.headers()
            .get("cache-control")
            .ok_or("no cache-control")?,
        "no-store"
    );
    let cookie = resp
        .headers()
        .get("set-cookie")
        .ok_or("no cookie")?
        .to_str()?
        .to_owned();
    assert!(
        cookie.contains("HttpOnly") && cookie.contains("SameSite=Strict"),
        "{cookie}"
    );
    let pair = cookie.split(';').next().ok_or("empty cookie")?.to_owned();
    let jar = [("cookie", pair.as_str())];
    let (status, list) = h
        .call_anon(Method::GET, "/api/decisions", None, &jar)
        .await?;
    assert_eq!(status, StatusCode::OK, "{list}");
    let (status, ok) = h
        .call_anon(Method::POST, "/auth", Some(json!({ "token": token })), &[])
        .await?;
    assert_eq!((status, ok), (StatusCode::OK, json!({ "ok": true })));
    let (status, _) = h
        .call_anon(Method::POST, "/auth", Some(json!({ "token": "nope" })), &[])
        .await?;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Real sockets: refused without the token, upgraded with the cookie.
    let listener = bind_loopback(0).await?;
    let port = listener.local_addr()?.port();
    let server = tokio::spawn(serve_loopback(std::sync::Arc::clone(&h.service), listener));
    let url = format!("ws://127.0.0.1:{port}/ws");
    assert!(
        tokio_tungstenite::connect_async(url.as_str())
            .await
            .is_err()
    );
    let mut req = url.as_str().into_client_request()?;
    req.headers_mut().insert("cookie", pair.parse()?);
    let (socket, _) = tokio_tungstenite::connect_async(req).await?;
    drop(socket);
    server.abort();
    h.shutdown().await;
    assert!(
        read_hub_token(&h.home)?.is_none(),
        "shutdown removes hub.token"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_listener_serving_another_hub_home_never_gets_the_token() -> Res<()> {
    let h = Hub::new().await?;
    assert!(read_hub_token(&h.home)?.is_some());
    let foreign = tempfile::tempdir()?;
    let health = json!({ "ok": true, "service": "swarm-runner-hub", "version": "0",
        "hub_home": foreign.path().to_string_lossy(), "active_runs": 0 })
    .to_string();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    let seen = std::sync::Arc::new(tokio::sync::Mutex::new(String::new()));
    let log = std::sync::Arc::clone(&seen);
    let server = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = vec![0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            log.lock()
                .await
                .push_str(&String::from_utf8_lossy(buf.get(..n).unwrap_or_default()));
            let reply = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                 connection: close\r\n\r\n{health}",
                health.len()
            );
            let _ = sock.write_all(reply.as_bytes()).await;
        }
    });
    let client = HubHttpClient::connect_for_home(&url, &h.home).await?;
    server.abort();
    assert!(client.is_none(), "attached to a foreign Hub home");
    let seen = seen.lock().await.to_ascii_lowercase();
    assert!(seen.contains("get /health"), "{seen}");
    assert!(!seen.contains("authorization"), "token leaked: {seen}");
    h.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ui_pages_refuse_framing() -> Res<()> {
    let h = Hub::new().await?;
    let resp = h
        .router
        .clone()
        .oneshot(Request::get("/").body(Body::empty())?)
        .await?;
    assert_eq!(
        resp.headers().get("x-frame-options").ok_or("no XFO")?,
        "DENY"
    );
    let csp = resp
        .headers()
        .get("content-security-policy")
        .ok_or("no CSP")?;
    assert_eq!(csp, "frame-ancestors 'none'");
    h.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pr_land_needs_github_and_unapplied_runs_block_repo_deletion() -> Res<()> {
    let h = Hub::new().await?;
    let repo = h.register().await?;
    let launch = json!({ "repo_id": repo, "goal": "g", "rigour": "tweak" });
    let (_, launched) = h.call(Method::POST, "/api/runs", Some(launch)).await?;
    let run = launched["run_id"].as_str().ok_or("no run_id")?.to_owned();
    h.wait_state(&run, RunState::is_terminal).await?;

    let land = format!("/api/runs/{run}/pr-land");
    let (status, err) = h.call(Method::POST, &land, None).await?;
    assert_eq!(status, StatusCode::CONFLICT, "GitHub is off: {err}");
    let text = [
        ("authorization", h.bearer()),
        ("content-type", "text/plain".to_owned()),
    ];
    let headers: Vec<(&str, &str)> = text.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let req = headers
        .iter()
        .fold(Request::post(&land), |r, (k, v)| r.header(*k, *v))
        .body(Body::from("{\"draft\":true}"))?;
    let resp = h.router.clone().oneshot(req).await?;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "non-JSON body");

    let repo_uri = format!("/api/repos/{repo}");
    let (status, err) = h.call(Method::DELETE, &repo_uri, None).await?;
    assert_eq!(status, StatusCode::CONFLICT, "unapplied run: {err}");
    let (status, applied) = h
        .call(Method::POST, &format!("/api/runs/{run}/apply"), None)
        .await?;
    assert_eq!(status, StatusCode::OK, "{applied}");
    let (status, deleted) = h.call(Method::DELETE, &repo_uri, None).await?;
    assert_eq!(
        (status, deleted),
        (StatusCode::OK, json!({ "deleted": true }))
    );
    h.shutdown().await;
    Ok(())
}

/// Real-path HTTP + `hub-mcp` drill:
/// - `X-Swarm-Actor: coordinator` is rejected with 400 (`http_guards.rs`).
/// - Every outside-live-run mutating route/tool (repos, apply, pr-land, babysitters, gc) is
///   refused for agents across HTTP, local `hub-mcp`, and HTTP `hub-mcp` via one app-layer rule.
async fn assert_outside_run_http_refused(
    http: &reqwest::Client,
    url: &str,
    tok: &str,
    repo: &str,
    run: &str,
    path: &str,
) -> Res<()> {
    let outside_routes: Vec<(reqwest::Method, String, Option<serde_json::Value>)> = vec![
        (
            reqwest::Method::POST,
            format!("{url}/api/repos"),
            Some(json!({ "path": path })),
        ),
        (
            reqwest::Method::PATCH,
            format!("{url}/api/repos/{repo}"),
            Some(json!({ "github_enabled": true })),
        ),
        (
            reqwest::Method::DELETE,
            format!("{url}/api/repos/{repo}"),
            None,
        ),
        (
            reqwest::Method::POST,
            format!("{url}/api/runs/{run}/apply"),
            None,
        ),
        (
            reqwest::Method::POST,
            format!("{url}/api/runs/{run}/pr-land"),
            Some(json!({ "draft": true })),
        ),
        (
            reqwest::Method::POST,
            format!("{url}/api/pr-babysitters"),
            Some(json!({ "repo_id": repo, "pr_number": 9 })),
        ),
        (
            reqwest::Method::POST,
            format!("{url}/api/pr-babysitters/{repo}-pr-9/step"),
            None,
        ),
        (
            reqwest::Method::POST,
            format!("{url}/api/pr-babysitters/{repo}-pr-9/stop"),
            None,
        ),
        (
            reqwest::Method::POST,
            format!("{url}/api/pr-babysitters/{repo}-pr-9/restart"),
            None,
        ),
        (
            reqwest::Method::POST,
            format!("{url}/api/gc"),
            Some(json!({ "dry_run": true })),
        ),
        (
            reqwest::Method::POST,
            format!("{url}/api/gc"),
            Some(json!({ "dry_run": false })),
        ),
    ];
    for (method, endpoint, body) in outside_routes {
        let mut req = http
            .request(method.clone(), &endpoint)
            .bearer_auth(tok)
            .header("x-swarm-actor", "AGENT");
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await?;
        let st = resp.status();
        let text = resp.text().await?;
        assert_eq!(
            st,
            reqwest::StatusCode::CONFLICT,
            "{method} {endpoint}: {text}"
        );
        assert!(text.contains("owner-only"), "{method} {endpoint}: {text}");
    }
    Ok(())
}

async fn assert_outside_run_mcp_refused(
    targets: &[(&str, swarm_app::HubMcpTarget)],
    repo: &str,
    run: &str,
    path: &str,
) -> Res<()> {
    use swarm_app::handle_hub_mcp_message;

    let mcp_outside = [
        ("register_repo", json!({ "path": path })),
        ("apply_run", json!({ "run_id": run })),
        ("land_pr", json!({ "run_id": run })),
        (
            "start_pr_babysitter",
            json!({ "repo_id": repo, "pr_number": 9 }),
        ),
        (
            "step_pr_babysitter",
            json!({ "id": format!("{repo}-pr-9") }),
        ),
        (
            "stop_pr_babysitter",
            json!({ "id": format!("{repo}-pr-9") }),
        ),
        ("gc_workspaces", json!({ "dry_run": true })),
    ];
    for (kind, target) in targets {
        for (tool, args) in &mcp_outside {
            let reply = handle_hub_mcp_message(
                target,
                &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":tool,"arguments":args}}),
            )
            .await
            .ok_or("no reply")?;
            assert_eq!(reply["result"]["isError"], true, "{kind}/{tool}: {reply}");
            let text = reply["result"]["content"][0]["text"].as_str().unwrap_or("");
            assert!(text.contains("owner-only"), "{kind}/{tool}: {text}");
        }
        for (tool, args) in [("list_repos", json!({})), ("doctor", json!({}))] {
            let reply = handle_hub_mcp_message(
                target,
                &json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":tool,"arguments":args}}),
            )
            .await
            .ok_or("no reply")?;
            assert_eq!(reply["result"]["isError"], false, "{kind}/{tool}: {reply}");
        }
    }
    Ok(())
}

async fn assert_agent_card_reject_refused(
    http: &reqwest::Client,
    url: &str,
    tok: &str,
    targets: &[(&str, swarm_app::HubMcpTarget)],
    run_id: &str,
    card_id: &str,
) -> Res<()> {
    use swarm_app::handle_hub_mcp_message;

    let rej_http = http
        .post(format!(
            "{url}/api/runs/{run_id}/decisions/{card_id}/resolve"
        ))
        .bearer_auth(tok)
        .header("x-swarm-actor", "agent")
        .json(&json!({ "approved": false }))
        .send()
        .await?;
    let st = rej_http.status();
    let body = rej_http.text().await?;
    assert_eq!(st, reqwest::StatusCode::CONFLICT, "{body}");
    assert!(body.contains("owner-only"), "{body}");
    for (kind, target) in targets {
        let reply = handle_hub_mcp_message(
            target,
            &json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"resolve_decision","arguments":{"run_id":run_id,"card_id":card_id,"approved":false}}}),
        )
        .await
        .ok_or("no reply")?;
        assert_eq!(reply["result"]["isError"], true, "{kind} reject: {reply}");
        let text = reply["result"]["content"][0]["text"].as_str().unwrap_or("");
        assert!(text.contains("owner-only"), "{kind} reject: {text}");
    }
    Ok(())
}

/// Real HTTP + `hub-mcp` (both `Local` and `Http` targets) drill for authority boundaries:
/// - Spoofing engine-internal `X-Swarm-Actor: coordinator` over HTTP is rejected with 400.
/// - Every outside-live-run mutating operation is refused for agents with 409 / MCP `owner-only`.
/// - Agent rejection of a pending budget card is refused over both HTTP and `hub-mcp`; owner
///   cancelling a run supersedes all pending cards in both `run.db` and `hub.db`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn outside_live_run_mutations_and_card_reject_are_owner_only_across_http_and_mcp() -> Res<()>
{
    use std::sync::Arc;
    use swarm_app::HubMcpTarget;

    let h = Hub::new().await?;
    let listener = bind_loopback(0).await?;
    let url = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    let server = tokio::spawn(serve_loopback(Arc::clone(&h.service), listener));
    let repo = h.register().await?;
    let launch = json!({ "repo_id": repo, "goal": "done", "rigour": "tweak" });
    let (_, launched) = h.call(Method::POST, "/api/runs", Some(launch)).await?;
    let run = launched["run_id"].as_str().ok_or("no run_id")?.to_owned();
    h.wait_state(&run, RunState::is_terminal).await?;

    let http = reqwest::Client::builder().no_proxy().build()?;
    let tok = h.service.hub_token().to_owned();
    let spoof = http
        .post(format!("{url}/api/runs/{run}/tickets/t1/retry"))
        .bearer_auth(&tok)
        .header("x-swarm-actor", "coordinator")
        .send()
        .await?;
    assert_eq!(spoof.status(), reqwest::StatusCode::BAD_REQUEST);

    let path = h.repo.to_string_lossy().into_owned();
    assert_outside_run_http_refused(&http, &url, &tok, &repo, &run, &path).await?;
    let client = HubHttpClient::connect_for_home(&url, &h.home)
        .await?
        .ok_or("hub unreachable")?;
    let targets = [
        ("local", HubMcpTarget::Local(Arc::clone(&h.service))),
        ("http", HubMcpTarget::Http(client)),
    ];
    assert_outside_run_mcp_refused(&targets, &repo, &run, &path).await?;

    // Owner (no X-Swarm-Actor header) can still apply and gc.
    let (status, _) = h
        .call(Method::POST, &format!("/api/runs/{run}/apply"), None)
        .await?;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = h
        .call(Method::POST, "/api/gc", Some(json!({ "dry_run": true })))
        .await?;
    assert_eq!(status, StatusCode::OK);

    // Pending budget card: agent reject refused over HTTP & MCP; owner cancel supersedes.
    let cap_launch = json!({
        "repo_id": repo,
        "goal": "cap",
        "rigour": "fast",
        "max_cost_usd": 1.5
    });
    let (_, cap_run) = h.call(Method::POST, "/api/runs", Some(cap_launch)).await?;
    let cap_id = cap_run["run_id"].as_str().ok_or("no run_id")?.to_owned();
    h.wait_state(&cap_id, |s| s == RunState::Paused).await?;
    let (_, before) = h
        .call(
            Method::GET,
            &format!("/api/decisions?run_id={cap_id}"),
            None,
        )
        .await?;
    let card_id = before["decisions"][0]["card"]["id"]
        .as_str()
        .ok_or("no card")?
        .to_owned();
    assert_eq!(before["decisions"][0]["card"]["status"], "pending");
    assert_agent_card_reject_refused(&http, &url, &tok, &targets, &cap_id, &card_id).await?;

    let (status, _) = h
        .call(Method::POST, &format!("/api/runs/{cap_id}/cancel"), None)
        .await?;
    assert_eq!(status, StatusCode::OK);
    h.wait_state(&cap_id, RunState::is_terminal).await?;
    let (_, after) = h
        .call(
            Method::GET,
            &format!("/api/decisions?run_id={cap_id}"),
            None,
        )
        .await?;
    assert_eq!(after["decisions"][0]["card"]["status"], "rejected");
    assert_eq!(
        after["decisions"][0]["card"]["resolution_choice"],
        "superseded"
    );

    server.abort();
    h.shutdown().await;
    Ok(())
}
