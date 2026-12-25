use super::*;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use std::sync::Arc;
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
