//! HTTP request guards: loopback Host/Origin enforcement and `X-Swarm-Actor` parsing.

use axum::Json;
use axum::extract::{FromRequestParts, Request};
use axum::http::header::{HOST, ORIGIN};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use swarm_core::controls::Actor;

use crate::dto::ErrorBody;
use crate::error::AppError;

/// Header set by the local `hub-mcp` adapter (`HubHttpClient::with_actor`) to narrow an
/// authenticated Hub request down to agent authority. Never widens privilege; self-declared
/// `actor` fields in JSON bodies are ignored.
pub(crate) const AGENT_ACTOR_HEADER: &str = "x-swarm-actor";

/// Parses `X-Swarm-Actor` case-insensitively: missing means [`Actor::Owner`] (UI and CLI send
/// none); only `"owner"` and `"agent"` are accepted. Any other value (including engine-internal
/// actors such as `"coordinator"`), malformed header, or duplicate header is rejected with 400
/// (`AppError::InvalidInput`).
pub(crate) fn caller_actor(headers: &HeaderMap) -> Result<Actor, AppError> {
    let mut values = headers.get_all(AGENT_ACTOR_HEADER).iter();
    let Some(first) = values.next() else {
        return Ok(Actor::Owner);
    };
    if values.next().is_some() {
        return Err(AppError::InvalidInput(
            "multiple X-Swarm-Actor headers are not allowed".to_owned(),
        ));
    }
    let raw = first
        .to_str()
        .map_err(|err| AppError::InvalidInput(format!("invalid X-Swarm-Actor header: {err}")))?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "owner" => Ok(Actor::Owner),
        "agent" => Ok(Actor::Agent),
        _ => Err(AppError::InvalidInput(format!(
            "unknown X-Swarm-Actor value '{raw}'; expected 'owner' or 'agent'"
        ))),
    }
}

/// Extractor yielding the validated caller actor ([`Actor::Owner`] or [`Actor::Agent`]).
pub(crate) struct CallerActor(pub(crate) Actor);

impl<St: Send + Sync> FromRequestParts<St> for CallerActor {
    type Rejection = AppError;

    fn from_request_parts(
        parts: &mut Parts,
        _state: &St,
    ) -> impl std::future::Future<Output = Result<Self, Self::Rejection>> + Send {
        std::future::ready(caller_actor(&parts.headers).map(Self))
    }
}

/// Rejects any request carrying an unknown, malformed, or duplicate `X-Swarm-Actor` header
/// with 400 before it reaches any route handler.
pub(crate) async fn validate_actor_header(req: Request, next: Next) -> Response {
    if let Err(err) = caller_actor(req.headers()) {
        return err.into_response();
    }
    next.run(req).await
}

/// `127.0.0.1`, `localhost` or `[::1]`, with an optional numeric port.
pub(crate) fn is_loopback_authority(authority: &str) -> bool {
    ["127.0.0.1", "localhost", "[::1]"]
        .iter()
        .any(|host| match authority.strip_prefix(host) {
            Some("") => true,
            Some(rest) => rest.strip_prefix(':').is_some_and(|port| {
                (1..=5).contains(&port.len()) && port.bytes().all(|b| b.is_ascii_digit())
            }),
            None => false,
        })
}

/// `host:port`, lowercased, with the default port 80 when none is given.
fn normalize_authority(authority: &str) -> String {
    let lower = authority.to_ascii_lowercase();
    let has_port = lower.rsplit_once(':').is_some_and(|(host, port)| {
        !port.is_empty() && !host.ends_with('[') && !port.contains(']')
    });
    if has_port {
        lower
    } else {
        format!("{lower}:80")
    }
}

/// The `Host` must be loopback; an `Origin`, when sent, must be `http://` + that same
/// authority (so another loopback port, e.g. a dev server, cannot drive the Hub).
fn origin_allowed(headers: &HeaderMap) -> bool {
    let header = |name| {
        headers
            .get(name)
            .map(|v: &axum::http::HeaderValue| v.to_str())
    };
    let host = match header(HOST) {
        None => None,
        Some(Ok(host)) if is_loopback_authority(host) => Some(host),
        Some(_) => return false,
    };
    match header(ORIGIN) {
        None => true,
        Some(Ok(origin)) => origin
            .strip_prefix("http://")
            .zip(host)
            .is_some_and(|(o, h)| normalize_authority(o) == normalize_authority(h)),
        Some(Err(_)) => false,
    }
}

/// Rejects a request with a non-loopback `Host` or a foreign `Origin` with 403.
pub(crate) async fn loopback_guard(req: Request, next: Next) -> Response {
    if origin_allowed(req.headers()) {
        return next.run(req).await;
    }
    let body = ErrorBody {
        error: "the Hub only accepts same-origin loopback requests".to_owned(),
        code: "forbidden".to_owned(),
    };
    (StatusCode::FORBIDDEN, Json(body)).into_response()
}
