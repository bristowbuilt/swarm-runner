//! `AppError`: every failure of the application layer, rendered as `{ "error", "code" }` JSON
//! with a status code that says what went wrong (bad input, missing, conflicting, ...).

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use swarm_core::error::CoreError;
use swarm_engine::EngineError;
use swarm_github::GithubError;
use swarm_store::StoreError;

use crate::dto::ErrorBody;

/// Failure of an `AppService`, HTTP, client or MCP operation.
#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("preflight failed: {0}")]
    Preflight(String),
    #[error("unavailable: {0}")]
    Unavailable(String),
    /// The Hub token was missing or wrong.
    #[error("unauthorized: {0}")]
    Unauthorized(String),
    #[error(transparent)]
    Github(#[from] GithubError),
    #[error(transparent)]
    Engine(#[from] EngineError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Git(#[from] swarm_git::GitError),
    #[error(transparent)]
    Checks(#[from] swarm_checks::CheckError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// Transport failure talking to a Hub over HTTP.
    #[error("hub http: {0}")]
    Http(String),
}

impl From<reqwest::Error> for AppError {
    fn from(err: reqwest::Error) -> Self {
        Self::Http(err.to_string())
    }
}

impl From<CoreError> for AppError {
    fn from(err: CoreError) -> Self {
        Self::InvalidInput(err.to_string())
    }
}

/// The wire classification of a failure: `(status, code)`.
type Class = (StatusCode, &'static str);

const BAD: Class = (StatusCode::BAD_REQUEST, "invalid_input");
const MISSING: Class = (StatusCode::NOT_FOUND, "not_found");
const CONFLICT: Class = (StatusCode::CONFLICT, "conflict");
const PREFLIGHT: Class = (StatusCode::PRECONDITION_FAILED, "preflight");
const UNAUTHORIZED: Class = (StatusCode::UNAUTHORIZED, "unauthorized");
const UNAVAILABLE: Class = (StatusCode::SERVICE_UNAVAILABLE, "unavailable");
const INTERNAL: Class = (StatusCode::INTERNAL_SERVER_ERROR, "internal");

fn store_class(err: &StoreError) -> Class {
    match err {
        StoreError::NotFound { .. } => MISSING,
        StoreError::ConstraintViolation(_) | StoreError::ResourceBusy => CONFLICT,
        _ => INTERNAL,
    }
}

fn git_class(err: &swarm_git::GitError) -> Class {
    use swarm_git::GitError as G;
    match err {
        G::NotARepo(_) | G::InvalidRef(_) | G::InvalidPath(_) => BAD,
        G::DirtyWorktree(_) | G::Conflict(_) => CONFLICT,
        _ => INTERNAL,
    }
}

fn core_class(err: &CoreError) -> Class {
    match err {
        CoreError::InvalidTransition { .. } => CONFLICT,
        CoreError::CorruptState(_) => INTERNAL,
        _ => BAD,
    }
}

fn engine_class(err: &EngineError) -> Class {
    match err {
        EngineError::AdmissionDeferred => (StatusCode::TOO_MANY_REQUESTS, "admission_deferred"),
        EngineError::ResourceWait(_) => CONFLICT,
        EngineError::NotFound(_) => MISSING,
        EngineError::Conflict(_) => CONFLICT,
        EngineError::InvalidInput(_)
        | EngineError::Json(_)
        | EngineError::Check(swarm_checks::CheckError::InvalidInput(_)) => BAD,
        EngineError::Preflight(_) => PREFLIGHT,
        EngineError::Timeout => UNAVAILABLE,
        EngineError::Core(e) => core_class(e),
        EngineError::Store(e) => store_class(e),
        EngineError::Git(e) => git_class(e),
        _ => INTERNAL,
    }
}

fn github_class(err: &GithubError) -> Class {
    match err {
        GithubError::GhNotFound | GithubError::NotAuthenticated(_) => PREFLIGHT,
        GithubError::InvalidState(_) => CONFLICT,
        GithubError::CommandFailed { .. } => UNAVAILABLE,
        GithubError::Store(e) => store_class(e),
        GithubError::Git(e) => git_class(e),
        _ => INTERNAL,
    }
}

impl AppError {
    /// HTTP status and stable machine code of this error.
    pub fn class(&self) -> (StatusCode, &'static str) {
        match self {
            Self::InvalidInput(_) | Self::Checks(swarm_checks::CheckError::InvalidInput(_)) => BAD,
            Self::NotFound(_) => MISSING,
            Self::Conflict(_) => CONFLICT,
            Self::Preflight(_) => PREFLIGHT,
            Self::Unavailable(_) => UNAVAILABLE,
            Self::Unauthorized(_) => UNAUTHORIZED,
            Self::Github(e) => github_class(e),
            Self::Engine(e) => engine_class(e),
            Self::Store(e) => store_class(e),
            Self::Git(e) => git_class(e),
            Self::Checks(_) | Self::Io(_) => INTERNAL,
            Self::Http(_) => (StatusCode::BAD_GATEWAY, "hub_http"),
        }
    }

    /// Rebuilds an error a Hub sent as `{ error, code }` (inverse of [`Self::class`]).
    pub fn from_wire(code: &str, message: &str) -> Self {
        let bare = |prefix: &str| message.strip_prefix(prefix).unwrap_or(message).to_owned();
        match code {
            "invalid_input" => Self::InvalidInput(bare("invalid input: ")),
            "not_found" => Self::NotFound(bare("not found: ")),
            "conflict" => Self::Conflict(bare("conflict: ")),
            "preflight" => Self::Preflight(bare("preflight failed: ")),
            "unavailable" => Self::Unavailable(bare("unavailable: ")),
            "unauthorized" => Self::Unauthorized(format!(
                "{} (the Hub token in <hub_home>/hub.token was missing or wrong)",
                bare("unauthorized: ")
            )),
            _ => Self::Http(message.to_owned()),
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, code) = self.class();
        if status.is_server_error() {
            tracing::warn!(error = %self, "hub request failed");
        }
        let body = ErrorBody {
            error: self.to_string(),
            code: code.to_owned(),
        };
        (status, Json(body)).into_response()
    }
}
