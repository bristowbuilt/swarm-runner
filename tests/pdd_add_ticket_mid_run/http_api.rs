//! HTTP endpoint (`POST /api/repos/{repo}/runs/{run}/tickets`) and remote-auth `401` proof tests (`INV-A6`).

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use tower::ServiceExt;

use swarm_runner::adapters::hub::{AddedBatchTicket, AdvisorStore};
use swarm_runner::adapters::hub_web::{PeerIpOverride, build_hub_router};
use swarm_runner::adapters::remote_auth::{create_pairing_token, update_remote_settings};
use swarm_runner::core::advisor::BriefStatus;
use swarm_runner::core::types::{ProofTier, RoleId};

use crate::assert_plain_words_refusal;
use crate::batch_support::{BatchHubHarness, add_worker, read_plan};

fn remote_post(uri: &str, peer_ip: IpAddr, cookie: Option<&str>, payload: &Value) -> Request<Body> {
    let mut b = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::HOST, "100.64.1.10:7742")
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(c) = cookie {
        b = b.header(header::COOKIE, c);
    }
    let mut req = b
        .body(Body::from(serde_json::to_vec(payload).expect("json")))
        .expect("req");
    req.extensions_mut().insert(PeerIpOverride(peer_ip));
    req
}

#[tokio::test]
async fn inv_a6_http_add_ticket_status_codes_and_remote_auth_401() {
    let h = BatchHubHarness::start(false).await;
    let repo_id = h.register_path(&h.repo_dir).await;
    let store = AdvisorStore::open(&h.repo_dir).expect("store");

    let b1 = h.brief(
        &repo_id,
        "HTTP Base",
        "Implement base in `src/base.rs`.",
        ProofTier::Standard,
    );
    let run = h
        .hub
        .launch_brief(&repo_id, &b1.id, None, None, None)
        .expect("launch");
    let broker = h
        .hub
        .resolve_run_broker(&repo_id, &run.run_id)
        .expect("broker");
    add_worker(
        &broker,
        "builder-t1",
        RoleId::Builder,
        "t1-http-base",
        vec!["src/base.rs".into()],
        Some("t1"),
    );
    let rel_uri = format!("/api/repos/{repo_id}/runs/{}/tickets", run.run_id);

    // 200 OK
    let b2 = h.brief(
        &repo_id,
        "HTTP Appended",
        "Add feature in `src/http_added.rs`.",
        ProofTier::Standard,
    );
    let ok = h
        .post(
            &rel_uri,
            &json!({ "brief_id": b2.id, "depends_on": ["t1"] }),
        )
        .await;
    assert_eq!(ok.status(), 200);
    let added: AddedBatchTicket = ok.json().await.expect("AddedBatchTicket");
    assert_eq!(
        (
            added.ticket_id.as_str(),
            added.ticket_count,
            read_plan(&run.run_dir).tracks.len()
        ),
        ("t2", 2, 2)
    );

    // 404 Not Found
    for path in [
        format!("/api/repos/no-such-repo/runs/{}/tickets", run.run_id),
        format!("/api/repos/{repo_id}/runs/run-missing/tickets"),
    ] {
        assert_eq!(
            h.post(&path, &json!({ "brief_id": b2.id })).await.status(),
            404
        );
    }
    assert_eq!(
        h.post(&rel_uri, &json!({ "brief_id": "brief-missing" }))
            .await
            .status(),
        404
    );

    // 400 Bad Request & 409 Conflict
    let good = h.brief(
        &repo_id,
        "Pending Good",
        "Edit `src/good.rs`.",
        ProofTier::Standard,
    );
    let r400 = h
        .post(
            &rel_uri,
            &json!({ "brief_id": good.id, "depends_on": ["t99"] }),
        )
        .await;
    assert_eq!(r400.status(), 400);
    assert_plain_words_refusal(&r400.text().await.expect("text"), "400 bad dep");

    let ov = h.brief(
        &repo_id,
        "Overlap",
        "Touch `src/base.rs` too.",
        ProofTier::Standard,
    );
    let r409 = h.post(&rel_uri, &json!({ "brief_id": ov.id })).await;
    assert_eq!(r409.status(), 409);
    assert_plain_words_refusal(&r409.text().await.expect("text"), "409 overlap");

    // Remote-auth 401 fail-closed & paired 200 OK
    update_remote_settings(&h.hub_home, Some(true), Some("0.0.0.0")).expect("enable remote");
    let (grant, _) = create_pairing_token(&h.hub_home, 600, true).expect("pair token");
    let router = build_hub_router(Arc::clone(&h.hub));
    let phone = IpAddr::V4(Ipv4Addr::new(100, 64, 1, 25));

    let unauth = router
        .clone()
        .oneshot(remote_post(
            &rel_uri,
            phone,
            None,
            &json!({ "brief_id": good.id }),
        ))
        .await
        .expect("unauth");
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        store.get_brief_proposal(&good.id).expect("gp").status,
        BriefStatus::Pending
    );

    let pair = router
        .clone()
        .oneshot(remote_post(
            "/api/pair",
            phone,
            None,
            &json!({ "token": grant.token }),
        ))
        .await
        .expect("pair");
    let cookie = pair
        .headers()
        .get(header::SET_COOKIE)
        .expect("cookie")
        .to_str()
        .expect("str")
        .split(';')
        .next()
        .expect("kv")
        .to_owned();
    let authed = router
        .oneshot(remote_post(
            &rel_uri,
            phone,
            Some(&cookie),
            &json!({ "brief_id": good.id }),
        ))
        .await
        .expect("authed");
    assert_eq!(authed.status(), StatusCode::OK);
    assert_eq!(
        store.get_brief_proposal(&good.id).expect("launched").status,
        BriefStatus::Launched
    );
    h.stop_and_wait(&repo_id).await;
}
