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
