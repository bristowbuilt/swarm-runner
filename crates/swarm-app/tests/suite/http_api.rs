//! The HTTP contract end to end: real engine, real git, mock agents and mock GitHub.

use std::time::Duration;

use axum::http::{Method, StatusCode};
use futures_util::StreamExt;
use serde_json::{Value, json};
use swarm_app::{bind_loopback, serve_loopback};
use swarm_core::ids::RunId;
use swarm_core::ports::DomainEvent;
use swarm_core::scheduler::RunState;
use swarm_github::{CiCheckSummary, MergeableState, PrDetails, PrState, PullRequestInfo};

use crate::common::{Hub, Res, git};

fn run_id(v: &Value) -> Res<String> {
    Ok(v["run_id"].as_str().ok_or("no run_id")?.to_owned())
}

async fn check_repo_toggles(h: &Hub, uri: &str, updated: &Value) -> Res<()> {
    let flags = |v: &Value| json!([v["github_enabled"], v["auto_land_pr"], v["auto_babysit_pr"]]);
    assert_eq!(flags(updated), json!([true, false, false]));
    let agent = [("x-swarm-actor", "agent")];
    let body = Some(json!({ "auto_land_pr": true }));
    let (status, err) = h.call_with(Method::PATCH, uri, body, &agent).await?;
    assert_eq!(
        (status, err["code"].clone()),
        (StatusCode::CONFLICT, json!("conflict"))
    );
    for (body, want) in [
        (json!({ "auto_land_pr": true }), json!([true, true, false])),
        (
            json!({ "auto_babysit_pr": true }),
            json!([true, true, true]),
        ),
        (json!({ "auto_land_pr": false }), json!([true, false, true])),
        (
            json!({ "github_enabled": false, "auto_land_pr": true, "auto_babysit_pr": true }),
            json!([false, false, false]),
        ),
        (
            json!({ "auto_land_pr": true }),
            json!([false, false, false]),
        ),
        (
            json!({ "github_enabled": true }),
            json!([true, false, false]),
        ),
    ] {
        let (_, u) = h.call(Method::PATCH, uri, Some(body)).await?;
        assert_eq!(flags(&u), want);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn repos_crud_live_run_controls_and_delete_conflict() -> Res<()> {
    let h = Hub::new().await?;
    let (status, health) = h.call(Method::GET, "/health", None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(health["service"], "swarm-runner-hub");
    assert_eq!(health["ok"], true);

    let repo = h.register().await?;
    let (_, repos) = h.call(Method::GET, "/api/repos", None).await?;
    assert_eq!(repos["repos"].as_array().map(Vec::len), Some(1));
    let patch = json!({ "github_enabled": true, "default_base_branch": "main" });
    let uri = format!("/api/repos/{repo}");
    let (status, updated) = h.call(Method::PATCH, &uri, Some(patch)).await?;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["github_enabled"], true);
    check_repo_toggles(&h, &uri, &updated).await?;
    let bad = json!({ "default_base_branch": "-delete" });
    let (status, err) = h.call(Method::PATCH, &uri, Some(bad)).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(err["code"], "invalid_input");
    let relative = json!({ "path": "repo" });
    let (status, _) = h.call(Method::POST, "/api/repos", Some(relative)).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // A held builder keeps the run live.
    h.hold.store(true, std::sync::atomic::Ordering::SeqCst);
    let launch = json!({ "repo_id": repo, "goal": "build t1", "rigour": "fast" });
    let (status, launched) = h.call(Method::POST, "/api/runs", Some(launch)).await?;
    assert_eq!(status, StatusCode::OK, "{launched}");
    let run = run_id(&launched)?;
    h.wait_state(&run, |s| s == RunState::Running).await?;
    let (status, list) = h
        .call(Method::GET, &format!("/api/runs?repo_id={repo}"), None)
        .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        list["runs"][0]["title"], "build t1",
        "title derived from the goal"
    );

    let (status, err) = h.call(Method::DELETE, &uri, None).await?;
    assert_eq!(status, StatusCode::CONFLICT, "{err}");
    assert_eq!(err["code"], "conflict");

    let steer = json!({ "message": "prefer small diffs" });
    let (status, ok) = h
        .call(Method::POST, &format!("/api/runs/{run}/steer"), Some(steer))
        .await?;
    assert_eq!((status, ok), (StatusCode::OK, json!({ "ok": true })));
    let bad = json!({ "channel": "Not A Member", "message": "x" });
    let (status, _) = h
        .call(Method::POST, &format!("/api/runs/{run}/steer"), Some(bad))
        .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (_, snap) = h
        .call(Method::GET, &format!("/api/runs/{run}/snapshot"), None)
        .await?;
    let board = snap["messages"].as_array().ok_or("no messages")?;
    assert!(board.iter().any(|m| m["body"] == "prefer small diffs"));

    let (status, _) = h
        .call(Method::POST, &format!("/api/runs/{run}/pause"), None)
        .await?;
    assert_eq!(status, StatusCode::OK);
    h.wait_state(&run, |s| s == RunState::Paused).await?;
    let (status, _) = h
        .call(Method::POST, &format!("/api/runs/{run}/resume"), None)
        .await?;
    assert_eq!(status, StatusCode::OK);
    h.wait_state(&run, |s| s != RunState::Paused).await?;
    let (status, _) = h
        .call(Method::POST, &format!("/api/runs/{run}/cancel"), None)
        .await?;
    assert_eq!(status, StatusCode::OK);
    h.wait_state(&run, |s| s == RunState::Cancelled).await?;
    h.hold.store(false, std::sync::atomic::Ordering::SeqCst);

    let (status, gone) = h.call(Method::DELETE, &uri, None).await?;
    assert_eq!((status, gone), (StatusCode::OK, json!({ "deleted": true })));
    let (_, repos) = h.call(Method::GET, "/api/repos", None).await?;
    assert_eq!(repos["repos"], json!([]));
    let (status, _) = h.call(Method::GET, "/api/runs/nope/snapshot", None).await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = h
        .call(Method::GET, "/api/runs/Bad%20Id/snapshot", None)
        .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    h.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn completed_run_snapshot_tickets_apply_gc_and_doctor() -> Res<()> {
    let h = Hub::new().await?;
    let repo = h.register().await?;
    let launch = json!({ "repo_id": repo, "title": "tweak it", "goal": "g", "rigour": "tweak" });
    let (_, launched) = h.call(Method::POST, "/api/runs", Some(launch)).await?;
    let run = run_id(&launched)?;
    h.wait_state(&run, RunState::is_terminal).await?;

    let (status, snap) = h
        .call(Method::GET, &format!("/api/runs/{run}/snapshot"), None)
        .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(snap["run"]["state"], "completed");
    assert_eq!(
        snap["snapshot"]["tickets"].as_array().map(Vec::len),
        Some(1)
    );
    assert!(snap["turn_usage"].as_array().is_some_and(|u| !u.is_empty()));
    assert!(snap["members"].as_array().is_some_and(|m| !m.is_empty()));
    let (status, steps) = h
        .call(Method::GET, &format!("/api/runs/{run}/steps"), None)
        .await?;
    assert_eq!(status, StatusCode::OK);
    let turn = steps["steps"]
        .as_array()
        .and_then(|s| s.iter().find(|s| s["kind"] == "turn"))
        .ok_or("no turn step")?;
    assert_eq!(
        turn["turn"]["final_text"], "",
        "a listing leaves the text out"
    );
    let one = format!(
        "/api/runs/{run}/steps?step_id={}",
        turn["id"].as_str().unwrap_or("")
    );
    let (status, full) = h.call(Method::GET, &one, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(
        full["steps"][0]["turn"]["final_text"]
            .as_str()
            .is_some_and(|t| !t.is_empty())
    );
    let missing = format!("/api/runs/{run}/steps?step_id=turn-999");
    let (status, _) = h.call(Method::GET, &missing, None).await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let tickets = format!("/api/runs/{run}/tickets/tweak");
    let (status, _) = h
        .call(Method::POST, &format!("{tickets}/retry"), None)
        .await?;
    assert_eq!(status, StatusCode::CONFLICT, "a finished run is not live");
    let (status, _) = h
        .call(Method::POST, &format!("{tickets}/cancel"), None)
        .await?;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = h
        .call(Method::POST, &format!("/api/runs/{run}/pause"), None)
        .await?;
    assert_eq!(status, StatusCode::CONFLICT);

    let (status, applied) = h
        .call(Method::POST, &format!("/api/runs/{run}/apply"), None)
        .await?;
    assert_eq!(status, StatusCode::OK, "{applied}");
    assert_eq!(applied["target_branch"], "main");
    assert_eq!(git(&h.repo, &["show", "main:src/tweak.txt"])?, "done-tweak");
    let (status, _) = h
        .call(Method::POST, &format!("/api/runs/{run}/apply"), None)
        .await?;
    assert_eq!(status, StatusCode::CONFLICT, "applied once only");

    let (status, report) = h
        .call(Method::POST, "/api/gc", Some(json!({ "dry_run": true })))
        .await?;
    assert_eq!(status, StatusCode::OK, "{report}");
    assert!(report["scanned_runs"].as_u64() >= Some(1));
    let (status, doctor) = h
        .call(Method::GET, &format!("/api/doctor?repo_id={repo}"), None)
        .await?;
    assert_eq!(status, StatusCode::OK, "{doctor}");
    assert_eq!(doctor["repo_jigs"], json!(["sh"]));
    assert!(doctor["providers"].is_array());
    h.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn budget_decision_lists_and_resolves() -> Res<()> {
    let h = Hub::new().await?;
    let repo = h.register().await?;
    // Every turn costs 1.0: kickoff + builder exceed the 1.5 cap.
    let launch = json!({ "repo_id": repo, "goal": "g", "rigour": "fast", "max_cost_usd": 1.5 });
    let (_, launched) = h.call(Method::POST, "/api/runs", Some(launch)).await?;
    let run = run_id(&launched)?;
    h.wait_state(&run, |s| s == RunState::Paused).await?;

    let (status, list) = h
        .call(Method::GET, &format!("/api/decisions?run_id={run}"), None)
        .await?;
    assert_eq!(status, StatusCode::OK);
    let card = &list["decisions"][0]["card"];
    assert_eq!(card["kind"], "budget_pause");
    assert_eq!(card["status"], "pending");
    let card_id = card["id"].as_str().ok_or("no card id")?;
    let uri = format!("/api/runs/{run}/decisions/{card_id}/resolve");
    let raise = json!({ "approved": true, "choice": "Raise cap", "new_max_cost_usd": 100.0 });
    let (status, ok) = h.call(Method::POST, &uri, Some(raise)).await?;
    assert_eq!(status, StatusCode::OK, "{ok}");
    assert_eq!(
        h.wait_state(&run, RunState::is_terminal).await?,
        RunState::Completed
    );
    let (_, all) = h.call(Method::GET, "/api/decisions", None).await?;
    assert_eq!(all["decisions"][0]["card"]["status"], "approved");
    let (status, _) = h
        .call(Method::POST, &uri, Some(json!({ "oops": 1 })))
        .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "missing `approved`");
    h.shutdown().await;
    Ok(())
}

fn green_pr(number: u64, head_sha: &str) -> PrDetails {
    PrDetails {
        info: PullRequestInfo {
            number,
            url: format!("https://github.com/o/r/pull/{number}"),
            title: "PR".to_owned(),
            state: PrState::Open,
            head_ref: "feature".to_owned(),
            base_ref: "main".to_owned(),
            head_sha: head_sha.to_owned(),
            mergeable: MergeableState::Mergeable,
            is_draft: false,
        },
        checks: vec![CiCheckSummary {
            name: "ci/test".to_owned(),
            status: "completed".to_owned(),
            conclusion: Some("success".to_owned()),
            details_url: None,
        }],
        review_threads: Vec::new(),
        reviews_approved_count: 1,
        reviews_changes_requested_count: 0,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pr_babysitter_start_step_stop_restart() -> Res<()> {
    let h = Hub::new().await?;
    let repo = h.register().await?;
    h.github
        .set_pr_state(green_pr(7, &git(&h.repo, &["rev-parse", "HEAD"])?));
    let start = json!({ "repo_id": repo, "pr_number": 7 });
    let (status, err) = h
        .call(Method::POST, "/api/pr-babysitters", Some(start.clone()))
        .await?;
    assert_eq!(status, StatusCode::CONFLICT, "GitHub is off: {err}");
    let on = json!({ "github_enabled": true });
    let repo_uri = format!("/api/repos/{repo}");
    h.call(Method::PATCH, &repo_uri, Some(on)).await?;
    let (status, rec) = h
        .call(Method::POST, "/api/pr-babysitters", Some(start))
        .await?;
    assert_eq!(status, StatusCode::OK, "{rec}");
    assert_eq!(rec["state"], "watching");
    assert_eq!(rec["max_fix_rounds"], 3);
    let id = rec["id"].as_str().ok_or("no id")?.to_owned();
    let (_, list) = h
        .call(
            Method::GET,
            &format!("/api/pr-babysitters?repo_id={repo}"),
            None,
        )
        .await?;
    assert_eq!(list["babysitters"].as_array().map(Vec::len), Some(1));

    let base = format!("/api/pr-babysitters/{id}");
    let (status, step) = h.call(Method::POST, &format!("{base}/step"), None).await?;
    assert_eq!(status, StatusCode::OK, "{step}");
    assert_eq!(step["action"]["action"], "ready_to_merge");
    assert_eq!(step["record"]["state"], "ready");
    let (_, stopped) = h.call(Method::POST, &format!("{base}/stop"), None).await?;
    assert_eq!(stopped["state"], "failed");
    let (_, restarted) = h
        .call(Method::POST, &format!("{base}/restart"), None)
        .await?;
    assert_eq!(restarted["state"], "watching");
    let (status, err) = h.call(Method::DELETE, &repo_uri, None).await?;
    assert_eq!(status, StatusCode::CONFLICT, "a watching babysitter: {err}");
    let (status, _) = h
        .call(Method::POST, "/api/pr-babysitters/nope/step", None)
        .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    h.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn loopback_guard_and_ui_assets() -> Res<()> {
    let dist = tempfile::tempdir()?;
    std::fs::write(dist.path().join("index.html"), "<p>INDEX</p>")?;
    std::fs::write(dist.path().join("app.js"), "console.log(1)")?;
    let h = Hub::with_ui(Some(dist.path().to_path_buf())).await?;
    let gc = || Some(json!({ "dry_run": true }));
    for (name, value) in [
        ("origin", "http://evil.example"),
        ("origin", "http://127.0.0.1.evil.example"),
        ("origin", "null"),
        ("host", "evil.example:7742"),
        ("host", "127.0.0.1:7742.evil.example"),
    ] {
        let (status, err) = h
            .call_with(Method::POST, "/api/gc", gc(), &[(name, value)])
            .await?;
        assert_eq!(status, StatusCode::FORBIDDEN, "{name}: {value}");
        assert_eq!(err["code"], "forbidden");
    }
    let (status, _) = h
        .call_with(
            Method::GET,
            "/ws",
            None,
            &[("origin", "https://evil.example")],
        )
        .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no cross-site event sockets");
    for headers in [
        [
            ("origin", "http://127.0.0.1:7742"),
            ("host", "127.0.0.1:7742"),
        ],
        [
            ("origin", "http://LOCALHOST:7742"),
            ("host", "localhost:7742"),
        ],
        [("origin", "http://[::1]:7742"), ("host", "[::1]:7742")],
    ] {
        let (status, _) = h.call_with(Method::POST, "/api/gc", gc(), &headers).await?;
        assert_eq!(status, StatusCode::OK, "{headers:?}");
    }

    // Another loopback port (a dev server, another app) and the dropped Tauri origins.
    for origin in [
        "http://localhost:5173",
        "http://127.0.0.1:5173",
        "tauri://localhost",
    ] {
        let headers = [("origin", origin), ("host", "127.0.0.1:7742")];
        let (status, _) = h.call_with(Method::POST, "/api/gc", gc(), &headers).await?;
        assert_eq!(status, StatusCode::FORBIDDEN, "{origin}");
        let (status, _) = h.call_with(Method::GET, "/ws", None, &headers).await?;
        assert_eq!(status, StatusCode::FORBIDDEN, "{origin} socket");
    }

    let (status, err) = h.call(Method::GET, "/api/nope", None).await?;
    assert_eq!(
        (status, err["code"].clone()),
        (StatusCode::NOT_FOUND, json!("not_found"))
    );
    let page = |uri: &'static str| {
        let router = h.router.clone();
        async move {
            let req = axum::http::Request::get(uri).body(axum::body::Body::empty())?;
            let resp = tower::ServiceExt::oneshot(router, req).await?;
            let kind = resp.headers().get("content-type").cloned();
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await?;
            Res::Ok((kind, String::from_utf8_lossy(&body).into_owned()))
        }
    };
    let (kind, body) = page("/app.js").await?;
    assert_eq!(body, "console.log(1)");
    assert!(kind.is_some_and(|k| k.to_str().is_ok_and(|k| k.starts_with("text/javascript"))));
    assert_eq!(page("/runs/r1").await?.1, "<p>INDEX</p>", "SPA fallback");
    assert_eq!(page("/../hub/owner-config.toml").await?.1, "<p>INDEX</p>");
    assert_eq!(
        page("/%2e%2e/hub/owner-config.toml").await?.1,
        "<p>INDEX</p>"
    );
    h.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn websocket_streams_domain_events() -> Res<()> {
    let h = Hub::new().await?;
    let repo = h.register().await?;
    let listener = bind_loopback(0).await?;
    let port = listener.local_addr()?.port();
    let server = tokio::spawn(serve_loopback(std::sync::Arc::clone(&h.service), listener));
    let token = h.service.hub_token();
    let url = format!("ws://127.0.0.1:{port}/ws?token={token}");
    let (mut socket, _) = tokio_tungstenite::connect_async(url).await?;

    let launch = json!({ "repo_id": repo, "goal": "g", "rigour": "tweak" });
    let (_, launched) = h.call(Method::POST, "/api/runs", Some(launch)).await?;
    let run = RunId::parse(&run_id(&launched)?)?;
    let seen = tokio::time::timeout(Duration::from_secs(60), async {
        while let Some(frame) = socket.next().await {
            let Ok(event) = serde_json::from_str::<DomainEvent>(frame?.to_text()?) else {
                continue;
            };
            if matches!(&event, DomainEvent::RunStateChanged { run_id, .. } if *run_id == run) {
                return Res::Ok(event);
            }
        }
        Err("socket closed".into())
    })
    .await??;
    assert!(matches!(seen, DomainEvent::RunStateChanged { .. }));
    server.abort();
    h.wait_state(run.as_str(), RunState::is_terminal).await?;
    h.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn serves_the_compiled_in_ui_without_leaving_it() -> Res<()> {
    let h = Hub::new().await?;
    let page = |uri: &'static str| {
        let router = h.router.clone();
        async move {
            let req = axum::http::Request::get(uri).body(axum::body::Body::empty())?;
            let resp = tower::ServiceExt::oneshot(router, req).await?;
            let kind = resp.headers().get("content-type").cloned();
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await?;
            Res::Ok((kind, String::from_utf8_lossy(&body).into_owned()))
        }
    };
    let (kind, root) = page("/").await?;
    assert!(kind.is_some_and(|k| k.to_str().is_ok_and(|k| k.starts_with("text/html"))));
    assert!(
        root.to_ascii_lowercase().starts_with("<!doctype html>"),
        "{root}"
    );
    let built = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ui/dist/index.html");
    match std::fs::read_to_string(built) {
        // The build is what `cargo` compiled in, so the page is exactly that file.
        Ok(index) => {
            assert_eq!(root, index);
            assert!(root.contains(r#"<div id="root">"#));
        }
        Err(_) => assert!(root.contains("Swarm Runner Hub is running"), "{root}"),
    }
    for escape in ["/../../etc/passwd", "/%2e%2e/%2e%2e/etc/passwd", "/runs/r1"] {
        let (_, body) = page(escape).await?;
        assert_eq!(body, root, "{escape} falls back to the UI's index page");
    }
    h.shutdown().await;
    Ok(())
}
