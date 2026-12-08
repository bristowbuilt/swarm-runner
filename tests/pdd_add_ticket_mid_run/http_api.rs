//! HTTP endpoint (`POST /api/repos/{repo}/runs/{run}/tickets`) and remote-auth `401` proof tests (`INV-A6`).

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use tower::ServiceExt;

use swarm_runner::adapters::broker::AddWorkerParams;
use swarm_runner::adapters::hub::{AddedBatchTicket, AdvisorStore};
use swarm_runner::adapters::hub_web::{PeerIpOverride, build_hub_router};
use swarm_runner::adapters::remote_auth::{create_pairing_token, update_remote_settings};
use swarm_runner::core::advisor::BriefStatus;
use swarm_runner::core::ticket::Ticket;
use swarm_runner::core::types::{MemberName, ProofTier, RoleId, WorkflowMode, WorkspaceMode};

use crate::assert_plain_words_refusal;
use crate::harness::{MidRunHarness, channels_map, main_post_count, read_plan};

async fn body_text(resp: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), 4 * 1024 * 1024)
        .await
        .expect("read body");
    String::from_utf8_lossy(&bytes).into_owned()
}

fn remote_post(uri: &str, peer_ip: IpAddr, cookie: Option<&str>, payload: &Value) -> Request<Body> {
    let mut builder = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::HOST, "100.64.1.10:7742")
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(c) = cookie {
        builder = builder.header(header::COOKIE, c);
    }
    let mut req = builder
        .body(Body::from(serde_json::to_vec(payload).expect("json")))
        .expect("build req");
    req.extensions_mut().insert(PeerIpOverride(peer_ip));
    req
}

#[tokio::test]
async fn inv_a6_http_add_ticket_status_codes_and_remote_auth_401() {
    let h = MidRunHarness::start().await;
    let repo_id = h.register().await;
    let store = AdvisorStore::open(&h.repo_dir).expect("store");

    let b1 = h
        .hub
        .create_brief_proposal(
            &repo_id,
            "HTTP Base Ticket",
            "Implement base in `src/base.rs`.",
            &[],
            ProofTier::Contract,
        )
        .expect("b1");
    let run = h
        .hub
        .launch_brief(&repo_id, &b1.id, None, None, None)
        .expect("launch b1");
    let broker = h
        .hub
        .resolve_run_broker(&repo_id, &run.run_id)
        .expect("broker");
    broker
        .add_worker_on_ticket(
            &MemberName::coordinator(),
            AddWorkerParams {
                name: "builder-t1".to_owned(),
                role: RoleId::Builder,
                brief: "Build base".to_owned(),
                model: None,
                workspace: WorkspaceMode::Share,
                channels: vec!["t1-http-base-ticket".to_owned()],
                fork: None,
                owned_paths: vec!["src/base.rs".to_owned()],
            },
            Some("t1"),
        )
        .expect("builder-t1");

    let endpoint = h.url(&format!("/api/repos/{repo_id}/runs/{}/tickets", run.run_id));

    // 200 OK: valid pending brief with dependency on t1.
    let b2 = h
        .hub
        .create_brief_proposal(
            &repo_id,
            "HTTP Appended Ticket",
            "Add feature in `src/http_added.rs`.",
            &["Keep responses JSON".to_owned()],
            ProofTier::Contract,
        )
        .expect("b2");
    let ok_resp = h
        .client
        .post(&endpoint)
        .json(&json!({ "brief_id": b2.id, "depends_on": ["t1"] }))
        .send()
        .await
        .expect("post 200");
    assert_eq!(ok_resp.status(), 200, "valid add must return 200 OK");
    let added: AddedBatchTicket = ok_resp.json().await.expect("parse AddedBatchTicket");
    assert_eq!(added.run_id, run.run_id);
    assert_eq!(added.ticket_id, "t2");
    assert_eq!(added.brief_id, b2.id);
    assert!(added.channel.starts_with("t2-"));
    assert_eq!(added.depends_on, vec!["t1".to_owned()]);
    assert_eq!(added.ticket_count, 2);
    assert_eq!(broker.get_tickets().expect("tk").len(), 2);
    assert_eq!(read_plan(&run.run_dir).tracks.len(), 2);
    assert_eq!(
        store.get_brief_proposal(&b2.id).expect("b2").status,
        BriefStatus::Launched
    );

    // 404 Not Found: unknown repo, unknown run, unknown brief.
    for (lbl, path, body) in [
        (
            "unknown repo",
            format!("/api/repos/no-such-repo/runs/{}/tickets", run.run_id),
            json!({ "brief_id": b2.id }),
        ),
        (
            "unknown run",
            format!("/api/repos/{repo_id}/runs/run-does-not-exist/tickets"),
            json!({ "brief_id": b2.id }),
        ),
        (
            "unknown brief",
            format!("/api/repos/{repo_id}/runs/{}/tickets", run.run_id),
            json!({ "brief_id": "brief-missing-999" }),
        ),
    ] {
        let r = h
            .client
            .post(h.url(&path))
            .json(&body)
            .send()
            .await
            .expect("404 req");
        assert_eq!(r.status(), 404, "{lbl} must return 404");
    }

    // 400 Bad Request: dismissed brief & unknown dependency.
    let dis = h
        .hub
        .create_brief_proposal(
            &repo_id,
            "Dis",
            "Edit `src/dis.rs`.",
            &[],
            ProofTier::Contract,
        )
        .expect("dis");
    h.hub.dismiss_brief(&repo_id, &dis.id).expect("dismiss");
    let good_pending = h
        .hub
        .create_brief_proposal(
            &repo_id,
            "Pending Good",
            "Edit `src/good_pending.rs`.",
            &[],
            ProofTier::Contract,
        )
        .expect("good");
    for (lbl, body) in [
        ("dismissed brief", json!({ "brief_id": dis.id })),
        (
            "unknown dep",
            json!({ "brief_id": good_pending.id, "depends_on": ["t99"] }),
        ),
    ] {
        let before_t = broker.get_tickets().expect("bt");
        let before_m = main_post_count(&broker);
        let r = h
            .client
            .post(&endpoint)
            .json(&body)
            .send()
            .await
            .expect("400 req");
        assert_eq!(r.status(), 400, "{lbl} must return 400");
        let text = r.text().await.expect("text");
        assert_plain_words_refusal(&text, lbl);
        assert_eq!(broker.get_tickets().expect("at"), before_t);
        assert_eq!(main_post_count(&broker), before_m);
    }

    // 409 Conflict: owned-path overlap, proof tier mismatch, workflow mode mismatch.
    let ov = h
        .hub
        .create_brief_proposal(
            &repo_id,
            "Overlap",
            "Touch `src/base.rs` too.",
            &[],
            ProofTier::Contract,
        )
        .expect("ov");
    let hi_tier = h
        .hub
        .create_brief_proposal(
            &repo_id,
            "Formal Tier",
            "Touch `src/formal.rs`.",
            &[],
            ProofTier::Formal,
        )
        .expect("hi_tier");
    let qf_raw = h
        .hub
        .create_brief_proposal(
            &repo_id,
            "QF Mode",
            "Touch `src/qf.rs`.",
            &[],
            ProofTier::Contract,
        )
        .expect("qf");
    let qf = h
        .hub
        .set_brief_workflow_mode(&repo_id, &qf_raw.id, WorkflowMode::QuickFix)
        .expect("set qf");
    for (lbl, bid) in [
        ("overlap 409", ov.id.as_str()),
        ("tier 409", hi_tier.id.as_str()),
        ("mode 409", qf.id.as_str()),
    ] {
        let before_ch = channels_map(&broker);
        let r = h
            .client
            .post(&endpoint)
            .json(&json!({ "brief_id": bid }))
            .send()
            .await
            .expect("409 req");
        assert_eq!(r.status(), 409, "{lbl} must return 409 Conflict");
        let text = r.text().await.expect("text");
        assert_plain_words_refusal(&text, lbl);
        assert_eq!(channels_map(&broker), before_ch);
        assert_eq!(
            store.get_brief_proposal(bid).expect("still pending").status,
            BriefStatus::Pending
        );
    }

    // Remote-auth 401 guard: unauthenticated remote POST returns 401 and mutates nothing.
    update_remote_settings(&h.hub_home, Some(true), Some("0.0.0.0")).expect("enable remote");
    let (pair_grant, _) = create_pairing_token(&h.hub_home, 600, true).expect("pair token");
    let router = build_hub_router(Arc::clone(&h.hub));
    let phone_ip = IpAddr::V4(Ipv4Addr::new(100, 64, 1, 25));
    let rel_uri = format!("/api/repos/{repo_id}/runs/{}/tickets", run.run_id);

    let unauth_resp = router
        .clone()
        .oneshot(remote_post(
            &rel_uri,
            phone_ip,
            None,
            &json!({ "brief_id": good_pending.id }),
        ))
        .await
        .expect("unauth oneshot");
    assert_eq!(
        unauth_resp.status(),
        StatusCode::UNAUTHORIZED,
        "unauthenticated remote POST /tickets must fail closed with 401"
    );
    assert_eq!(
        store
            .get_brief_proposal(&good_pending.id)
            .expect("gp")
            .status,
        BriefStatus::Pending,
        "401 must mutate nothing"
    );

    // Pair and verify authenticated remote call returns 200 OK.
    let pair_resp = router
        .clone()
        .oneshot(remote_post(
            "/api/pair",
            phone_ip,
            None,
            &json!({ "token": pair_grant.token }),
        ))
        .await
        .expect("pair");
    assert_eq!(pair_resp.status(), StatusCode::OK);
    let set_cookie = pair_resp
        .headers()
        .get(header::SET_COOKIE)
        .expect("set-cookie")
        .to_str()
        .expect("cookie str")
        .split(';')
        .next()
        .expect("cookie kv")
        .to_owned();
    let authed_resp = router
        .clone()
        .oneshot(remote_post(
            &rel_uri,
            phone_ip,
            Some(&set_cookie),
            &json!({ "brief_id": good_pending.id }),
        ))
        .await
        .expect("authed oneshot");
    let authed_status = authed_resp.status();
    let authed_body = body_text(authed_resp).await;
    assert_eq!(
        authed_status,
        StatusCode::OK,
        "authenticated remote POST /tickets must return 200: {authed_body}"
    );
    assert_eq!(
        store
            .get_brief_proposal(&good_pending.id)
            .expect("launched")
            .status,
        BriefStatus::Launched
    );

    // 409 Conflict for 16-ticket cap and stopped run via HTTP.
    let cap_brief = h
        .hub
        .create_brief_proposal(
            &repo_id,
            "Cap",
            "Edit `src/cap.rs`.",
            &[],
            ProofTier::Contract,
        )
        .expect("cap brief");
    let mut tks = broker.get_tickets().expect("tks");
    while tks.len() < 16 {
        let n = tks.len() + 1;
        tks.push(Ticket::new(
            &format!("t{n}"),
            &format!("T{n}"),
            WorkflowMode::Standard,
            Vec::new(),
        ));
    }
    broker.set_tickets(&tks).expect("seed 16");
    let cap_resp = router
        .clone()
        .oneshot(remote_post(
            &rel_uri,
            phone_ip,
            Some(&set_cookie),
            &json!({ "brief_id": cap_brief.id }),
        ))
        .await
        .expect("cap oneshot");
    assert_eq!(cap_resp.status(), StatusCode::CONFLICT);
    assert_plain_words_refusal(&body_text(cap_resp).await, "http 16 cap");

    h.stop_and_wait(&repo_id).await;
    let stopped_resp = router
        .clone()
        .oneshot(remote_post(
            &rel_uri,
            phone_ip,
            Some(&set_cookie),
            &json!({ "brief_id": cap_brief.id }),
        ))
        .await
        .expect("stopped oneshot");
    assert_eq!(stopped_resp.status(), StatusCode::CONFLICT);
    assert_plain_words_refusal(&body_text(stopped_resp).await, "http stopped run");
}
