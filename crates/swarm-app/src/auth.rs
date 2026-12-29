//! The Hub bearer token: a random 32-byte hex secret in `<hub_home>/hub.token` (`0600`) while
//! a Hub home is open. Every `/api/*` route and `/ws` require it as `Authorization: Bearer`,
//! the `swarm_hub_token` cookie, or (on `/ws` only) `?token=`; `/auth` swaps a valid token for
//! that `HttpOnly; SameSite=Strict` cookie.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Json;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, Request, State};
use axum::http::header::{AUTHORIZATION, CACHE_CONTROL, COOKIE, LOCATION, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use crate::dto::{ErrorBody, OkResponse};
use crate::error::AppError;
use crate::service_facade::AppService;

mod execution;
pub(crate) use execution::valid_token;

const TOKEN_FILE: &str = "hub.token";
/// Fixed temp name so the sandbox read-deny list (`HUB_SECRETS`) can name it.
const TOKEN_TMP_FILE: &str = "hub.token.tmp";
const COOKIE_NAME: &str = "swarm_hub_token";

/// `<hub_home>/hub.token`.
pub fn hub_token_path(hub_home: &Path) -> PathBuf {
    hub_home.join(TOKEN_FILE)
}

/// The token of the Hub that has `hub_home` open, or `None` when no token file exists.
pub fn read_hub_token(hub_home: &Path) -> Result<Option<String>, AppError> {
    match std::fs::read_to_string(hub_token_path(hub_home)) {
        Ok(text) => Ok(Some(text.trim().to_owned()).filter(|t| !t.is_empty())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// 32 bytes from the OS CSPRNG, hex encoded.
pub(crate) fn generate_token() -> Result<String, AppError> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes)
        .map_err(|e| AppError::Unavailable(format!("no OS randomness for the hub token: {e}")))?;
    Ok(bytes.iter().fold(String::with_capacity(64), |mut hex, b| {
        let _ = write!(hex, "{b:02x}");
        hex
    }))
}

/// Writes `token` atomically (temp file + rename), `0600` in a `0700` Hub home on Unix.
pub(crate) fn write_hub_token(hub_home: &Path, token: &str) -> Result<(), AppError> {
    use std::io::Write as _;
    std::fs::create_dir_all(hub_home)?;
    let tmp = hub_home.join(TOKEN_TMP_FILE);
    match std::fs::remove_file(&tmp) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err.into()),
        _ => {}
    }
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
        std::fs::set_permissions(hub_home, std::fs::Permissions::from_mode(0o700))?;
        open.mode(0o600);
    }
    let mut file = open.open(&tmp)?;
    file.write_all(token.as_bytes())?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, hub_token_path(hub_home))?;
    Ok(())
}

/// Removes `hub.token` if it still holds `token` (a newer Hub's token is left alone).
pub(crate) fn remove_hub_token(hub_home: &Path, token: &str) {
    if matches!(read_hub_token(hub_home), Ok(Some(found)) if found == token)
        && let Err(err) = std::fs::remove_file(hub_token_path(hub_home))
    {
        tracing::debug!(%err, "cannot remove hub.token");
    }
}

/// Byte equality without an early exit on the first difference.
pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(x ^ y);
    }
    diff == 0
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(str::trim)
}

fn cookie(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|pair| pair.trim().strip_prefix(COOKIE_NAME)?.strip_prefix('='))
}

fn query_token(query: Option<&str>) -> Option<&str> {
    query?
        .split('&')
        .find_map(|pair| pair.strip_prefix("token="))
}

pub(crate) fn unauthorized() -> Response {
    let body = ErrorBody {
        error: "unauthorized".to_owned(),
        code: "unauthorized".to_owned(),
    };
    (StatusCode::UNAUTHORIZED, Json(body)).into_response()
}

fn is_protected(path: &str) -> bool {
    path == "/api" || path.starts_with("/api/") || path == "/ws"
}

/// Rejects `/api/*` and `/ws` requests without the Hub token with 401.
pub(crate) async fn require_token(
    State(s): State<Arc<AppService>>,
    req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path();
    if path == "/api/execution/project" {
        return crate::hub_mcp::project::serve(s, req).await;
    }
    if let Some(tool) = path.strip_prefix("/api/execution/") {
        return execution::guard(&s, tool.to_owned(), req, next).await;
    }
    let headers = req.headers();
    if headers.get_all(AUTHORIZATION).iter().count() > 1
        || headers
            .get(AUTHORIZATION)
            .is_some_and(|_| bearer(headers).is_none())
        || headers.keys().any(|key| {
            key.as_str().starts_with("x-swarm-") && key != crate::http_guards::AGENT_ACTOR_HEADER
        })
    {
        return unauthorized();
    }
    if !is_protected(path) {
        return next.run(req).await;
    }
    let ws_query = (path == "/ws")
        .then(|| query_token(req.uri().query()))
        .flatten();
    let presented = [bearer(headers), cookie(headers), ws_query];
    let valid = presented
        .into_iter()
        .flatten()
        .any(|t| ct_eq(t.as_bytes(), s.hub_token().as_bytes()));
    if valid {
        next.run(req).await
    } else {
        unauthorized()
    }
}

fn session_cookie(token: &str) -> String {
    format!("{COOKIE_NAME}={token}; HttpOnly; SameSite=Strict; Path=/")
}

#[derive(Deserialize)]
pub(crate) struct AuthRequest {
    token: String,
}

/// Marks an `/auth` response uncacheable: it carries the session cookie.
pub(crate) fn no_store(mut resp: Response) -> Response {
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

/// `GET /auth?token=`: sets the session cookie and redirects to the UI.
pub(crate) async fn auth_get(
    State(s): State<Arc<AppService>>,
    query: Result<Query<AuthRequest>, QueryRejection>,
) -> Response {
    no_store(match query {
        Ok(Query(q)) if ct_eq(q.token.trim().as_bytes(), s.hub_token().as_bytes()) => (
            StatusCode::FOUND,
            [
                (SET_COOKIE, session_cookie(s.hub_token())),
                (LOCATION, "/".to_owned()),
            ],
        )
            .into_response(),
        _ => unauthorized(),
    })
}

/// `POST /auth` with `{ "token" }`: sets the session cookie.
pub(crate) async fn auth_post(
    State(s): State<Arc<AppService>>,
    Json(req): Json<AuthRequest>,
) -> Response {
    if !ct_eq(req.token.trim().as_bytes(), s.hub_token().as_bytes()) {
        return no_store(unauthorized());
    }
    let cookie = [(SET_COOKIE, session_cookie(s.hub_token()))];
    no_store((cookie, Json(OkResponse { ok: true })).into_response())
}

#[cfg(test)]
mod tests {
    use super::{ct_eq, generate_token, query_token};

    #[test]
    fn tokens_are_random_hex_and_compare_exactly() -> Result<(), crate::AppError> {
        let (a, b) = (generate_token()?, generate_token()?);
        assert_eq!(a.len(), 64);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
        assert!(ct_eq(a.as_bytes(), a.as_bytes()));
        assert!(!ct_eq(a.as_bytes(), b.as_bytes()));
        assert!(!ct_eq(a.as_bytes(), &a.as_bytes()[..63]));
        assert!(!ct_eq(b"", a.as_bytes()));
        assert_eq!(query_token(Some("x=1&token=abc")), Some("abc"));
        assert_eq!(query_token(None), None);
        Ok(())
    }
}
