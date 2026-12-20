//! Deterministic integration tests for `HubHttpClient` HTTP 401 `hub.token` auto-reload:
//! rotation + shared token update, mismatched `hub_home` refusal, unchanged/empty/persistent-401
//! single-retry bounds, redirect refusal, and no disk reload when `hub_home` is `None`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use axum::extract::State;
use axum::http::header::{AUTHORIZATION, LOCATION};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::json;
use swarm_app::{AppError, HUB_SERVICE, HubHttpClient, hub_token_path};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use crate::common::Res;

#[derive(Debug, Clone, PartialEq, Eq)]
struct RecordedRequest {
    path: String,
    authorization: Option<String>,
}

struct MockHubState {
    expected_token: String,
    reported_hub_home: PathBuf,
    redirect_health: bool,
    redirect_repos: bool,
    requests: Vec<RecordedRequest>,
}

struct MockHub {
    url: String,
    state: Arc<Mutex<MockHubState>>,
    server: JoinHandle<()>,
}

impl MockHub {
    async fn start(hub_home: &Path, initial_token: &str) -> Res<Self> {
        let state = Arc::new(Mutex::new(MockHubState {
            expected_token: initial_token.to_owned(),
            reported_hub_home: hub_home.to_path_buf(),
            redirect_health: false,
            redirect_repos: false,
            requests: Vec::new(),
        }));
        let app = Router::new()
            .route("/health", get(handle_health))
            .route("/api/repos", get(handle_repos))
            .route("/redirected", get(handle_redirected))
            .with_state(Arc::clone(&state));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok(Self {
            url: format!("http://127.0.0.1:{port}"),
            state,
            server,
        })
    }

    fn set_token(&self, token: &str) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        token.clone_into(&mut st.expected_token);
    }

    fn set_hub_home(&self, hub_home: &Path) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.reported_hub_home = hub_home.to_path_buf();
    }

    fn set_redirect_health(&self, redirect: bool) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.redirect_health = redirect;
    }

    fn set_redirect_repos(&self, redirect: bool) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.redirect_repos = redirect;
    }

    fn clear_requests(&self) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .requests
            .clear();
    }

    fn take_requests(&self) -> Vec<RecordedRequest> {
        std::mem::take(
            &mut self
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .requests,
        )
    }
}

impl Drop for MockHub {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn auth_header(headers: &HeaderMap) -> Option<String> {
    headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned)
}

async fn handle_health(
    State(state): State<Arc<Mutex<MockHubState>>>,
    headers: HeaderMap,
) -> Response {
    let (hub_home, redirect) = {
        let mut st = state.lock().unwrap_or_else(PoisonError::into_inner);
        st.requests.push(RecordedRequest {
            path: "/health".to_owned(),
            authorization: auth_header(&headers),
        });
        (
            st.reported_hub_home.to_string_lossy().into_owned(),
            st.redirect_health,
        )
    };
    if redirect {
        return (StatusCode::FOUND, [(LOCATION, "/redirected")]).into_response();
    }
    Json(json!({
        "ok": true,
        "service": HUB_SERVICE,
        "version": "0.0.0-test",
        "hub_home": hub_home,
        "active_runs": 0
    }))
    .into_response()
}

async fn handle_repos(
    State(state): State<Arc<Mutex<MockHubState>>>,
    headers: HeaderMap,
) -> Response {
    let auth = auth_header(&headers);
    let (expected, redirect) = {
        let mut st = state.lock().unwrap_or_else(PoisonError::into_inner);
        st.requests.push(RecordedRequest {
            path: "/api/repos".to_owned(),
            authorization: auth.clone(),
        });
        (st.expected_token.clone(), st.redirect_repos)
    };
    if redirect {
        return (StatusCode::FOUND, [(LOCATION, "/redirected")]).into_response();
    }
    let expected_bearer = format!("Bearer {expected}");
    if auth.as_deref() == Some(expected_bearer.as_str()) {
        Json(json!({ "repos": [] })).into_response()
    } else {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "unauthorized", "code": "unauthorized" })),
        )
            .into_response()
    }
}

async fn handle_redirected(
    State(state): State<Arc<Mutex<MockHubState>>>,
    headers: HeaderMap,
) -> Response {
    let mut st = state.lock().unwrap_or_else(PoisonError::into_inner);
    st.requests.push(RecordedRequest {
        path: "/redirected".to_owned(),
        authorization: auth_header(&headers),
    });
    Json(json!({ "repos": [] })).into_response()
}

fn write_token_file(hub_home: &Path, contents: &str) -> Res<()> {
    std::fs::write(hub_token_path(hub_home), contents)?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rotates_token_on_401_in_one_retry_and_updates_shared_client_state() -> Res<()> {
    let home = TempDir::new()?;
    write_token_file(home.path(), "token-v1")?;
    let hub = MockHub::start(home.path(), "token-v1").await?;

    let client = HubHttpClient::connect_for_home(&hub.url, home.path())
        .await?
        .ok_or("connect_for_home failed")?;
    let sibling = client.clone();

    assert_eq!(client.list_repos().await?.repos.len(), 0);

    // Rotate both the server's active token and <hub_home>/hub.token on disk.
    hub.set_token("token-v2");
    write_token_file(home.path(), "token-v2")?;
    hub.clear_requests();

    assert_eq!(client.list_repos().await?.repos.len(), 0);
    assert_eq!(
        hub.take_requests(),
        vec![
            RecordedRequest {
                path: "/api/repos".to_owned(),
                authorization: Some("Bearer token-v1".to_owned()),
            },
            RecordedRequest {
                path: "/health".to_owned(),
                authorization: None,
            },
            RecordedRequest {
                path: "/api/repos".to_owned(),
                authorization: Some("Bearer token-v2".to_owned()),
            },
        ]
    );

    // Cloned sibling shares the Arc<RwLock<Option<String>>> and uses token-v2 immediately.
    assert_eq!(sibling.list_repos().await?.repos.len(), 0);
    assert_eq!(
        hub.take_requests(),
        vec![RecordedRequest {
            path: "/api/repos".to_owned(),
            authorization: Some("Bearer token-v2".to_owned()),
        }]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refuses_token_reload_when_health_reports_different_hub_home() -> Res<()> {
    let home = TempDir::new()?;
    let foreign_home = TempDir::new()?;
    write_token_file(home.path(), "token-v1")?;
    let hub = MockHub::start(home.path(), "token-v1").await?;

    let client = HubHttpClient::connect_for_home(&hub.url, home.path())
        .await?
        .ok_or("connect_for_home failed")?;

    // Listener now serves a different hub_home; disk has a new secret that must never be sent.
    hub.set_token("token-v2");
    hub.set_hub_home(foreign_home.path());
    write_token_file(home.path(), "token-v2-secret")?;
    hub.clear_requests();

    let err = client
        .list_repos()
        .await
        .err()
        .ok_or("expected unauthorized error")?;
    assert!(matches!(err, AppError::Unauthorized(_)), "got {err:?}");

    let requests = hub.take_requests();
    assert_eq!(
        requests,
        vec![
            RecordedRequest {
                path: "/api/repos".to_owned(),
                authorization: Some("Bearer token-v1".to_owned()),
            },
            RecordedRequest {
                path: "/health".to_owned(),
                authorization: None,
            },
        ]
    );
    assert!(
        requests.iter().all(|r| {
            r.authorization
                .as_deref()
                .is_none_or(|a| !a.contains("token-v2-secret"))
        }),
        "new token leaked to foreign hub_home: {requests:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stops_without_looping_on_unchanged_empty_or_still_401() -> Res<()> {
    let home = TempDir::new()?;
    write_token_file(home.path(), "token-v1")?;
    let hub = MockHub::start(home.path(), "token-v1").await?;

    let client = HubHttpClient::connect_for_home(&hub.url, home.path())
        .await?
        .ok_or("connect_for_home failed")?;

    // 1. Unchanged token on disk -> probe /health, no retry.
    hub.set_token("token-v2");
    hub.clear_requests();
    let err = client
        .list_repos()
        .await
        .err()
        .ok_or("expected unauthorized on unchanged token")?;
    assert!(matches!(err, AppError::Unauthorized(_)), "got {err:?}");
    assert_eq!(
        hub.take_requests(),
        vec![
            RecordedRequest {
                path: "/api/repos".to_owned(),
                authorization: Some("Bearer token-v1".to_owned()),
            },
            RecordedRequest {
                path: "/health".to_owned(),
                authorization: None,
            },
        ]
    );

    // 2. Empty / whitespace token on disk -> probe /health, no retry.
    write_token_file(home.path(), "   \n")?;
    hub.clear_requests();
    let err = client
        .list_repos()
        .await
        .err()
        .ok_or("expected unauthorized on empty token")?;
    assert!(matches!(err, AppError::Unauthorized(_)), "got {err:?}");
    assert_eq!(
        hub.take_requests(),
        vec![
            RecordedRequest {
                path: "/api/repos".to_owned(),
                authorization: Some("Bearer token-v1".to_owned()),
            },
            RecordedRequest {
                path: "/health".to_owned(),
                authorization: None,
            },
        ]
    );

    // 3. New token on disk still gets 401 -> at most one retry, never loops.
    hub.set_token("token-v3");
    write_token_file(home.path(), "token-v2")?;
    hub.clear_requests();
    let err = client
        .list_repos()
        .await
        .err()
        .ok_or("expected unauthorized when retry also 401s")?;
    assert!(matches!(err, AppError::Unauthorized(_)), "got {err:?}");
    assert_eq!(
        hub.take_requests(),
        vec![
            RecordedRequest {
                path: "/api/repos".to_owned(),
                authorization: Some("Bearer token-v1".to_owned()),
            },
            RecordedRequest {
                path: "/health".to_owned(),
                authorization: None,
            },
            RecordedRequest {
                path: "/api/repos".to_owned(),
                authorization: Some("Bearer token-v2".to_owned()),
            },
        ]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn never_follows_redirects_during_requests_or_401_recovery() -> Res<()> {
    let home = TempDir::new()?;
    write_token_file(home.path(), "token-v1")?;
    let hub = MockHub::start(home.path(), "token-v1").await?;

    let client = HubHttpClient::connect_for_home(&hub.url, home.path())
        .await?
        .ok_or("connect_for_home failed")?;

    // 1. Redirect on /health during 401 recovery is never followed and never sends new token.
    hub.set_token("token-v2");
    write_token_file(home.path(), "token-v2")?;
    hub.set_redirect_health(true);
    hub.clear_requests();
    let err = client
        .list_repos()
        .await
        .err()
        .ok_or("expected unauthorized when /health redirects")?;
    assert!(matches!(err, AppError::Unauthorized(_)), "got {err:?}");
    let requests = hub.take_requests();
    assert!(
        requests.iter().all(|r| r.path != "/redirected"),
        "followed redirect: {requests:?}"
    );
    assert_eq!(requests.len(), 2, "must not retry after /health redirect");

    // 2. Redirect on /api/repos is never followed.
    hub.set_redirect_health(false);
    hub.set_redirect_repos(true);
    hub.clear_requests();
    let err = client
        .list_repos()
        .await
        .err()
        .ok_or("expected error on 302 from /api/repos")?;
    assert!(matches!(err, AppError::Http(_)), "got {err:?}");
    assert_eq!(
        hub.take_requests(),
        vec![RecordedRequest {
            path: "/api/repos".to_owned(),
            authorization: Some("Bearer token-v1".to_owned()),
        }]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clients_without_hub_home_never_probe_or_reload_on_401() -> Res<()> {
    let home = TempDir::new()?;
    write_token_file(home.path(), "token-v1")?;
    let hub = MockHub::start(home.path(), "token-v1").await?;

    let via_connect = HubHttpClient::connect_with_token(&hub.url, Some("token-v1".to_owned()))
        .await?
        .ok_or("connect_with_token failed")?;
    let via_new = HubHttpClient::new(&hub.url)?.with_token(Some("token-v1".to_owned()));

    // Rotate server and disk token; clients with hub_home = None must not probe or reload.
    hub.set_token("token-v2");
    write_token_file(home.path(), "token-v2")?;

    for (label, client) in [("connect_with_token", via_connect), ("new", via_new)] {
        hub.clear_requests();
        let err = client
            .list_repos()
            .await
            .err()
            .ok_or("expected unauthorized")?;
        assert!(
            matches!(err, AppError::Unauthorized(_)),
            "{label}: got {err:?}"
        );
        assert_eq!(
            hub.take_requests(),
            vec![RecordedRequest {
                path: "/api/repos".to_owned(),
                authorization: Some("Bearer token-v1".to_owned()),
            }],
            "{label}: must not probe /health or retry"
        );
    }
    Ok(())
}
