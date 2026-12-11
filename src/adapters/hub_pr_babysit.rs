//! Dedicated Axum sub-router for PR babysitting status & manual controls (GH #58):
//! - `GET  /api/repos/{repo_id}/github/babysit`
//! - `GET  /api/repos/{repo_id}/github/pulls/{number}/babysit`
//! - `POST /api/repos/{repo_id}/github/pulls/{number}/babysit/stop`
//! - `POST /api/repos/{repo_id}/github/pulls/{number}/babysit/resume`
//! - `POST /api/repos/{repo_id}/github/pulls/{number}/babysit/merge`

use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::{get, post};

use crate::adapters::drivers::TurnExecutor;
use crate::adapters::hub::SwarmHub;

/// Builds the PR babysit HTTP sub-router, merged BEFORE `remote_auth_and_host_guard`.
pub fn build_pr_babysit_router<E: TurnExecutor + 'static>(hub: Arc<SwarmHub<E>>) -> Router {
    let base = |s: &str| format!("/api/repos/{{repo_id}}/github{s}");
    Router::new()
        .route(&base("/babysit"), get(list_babysit_states::<E>))
        .route(
            &base("/pulls/{number}/babysit"),
            get(get_babysit_status::<E>),
        )
        .route(
            &base("/pulls/{number}/babysit/stop"),
            post(post_stop_babysit::<E>),
        )
        .route(
            &base("/pulls/{number}/babysit/resume"),
            post(post_resume_babysit::<E>),
        )
        .route(
            &base("/pulls/{number}/babysit/merge"),
            post(post_merge_babysit_now::<E>),
        )
        .with_state(hub)
}

#[allow(
    clippy::todo,
    reason = "PDD spec outline awaiting builder-t1 implementation"
)]
async fn list_babysit_states<E: TurnExecutor + 'static>(
    State(_hub): State<Arc<SwarmHub<E>>>,
    Path(_repo_id): Path<String>,
) -> Response {
    todo!("GH #58: HTTP GET /api/repos/{{repo_id}}/github/babysit")
}

#[allow(
    clippy::todo,
    reason = "PDD spec outline awaiting builder-t1 implementation"
)]
async fn get_babysit_status<E: TurnExecutor + 'static>(
    State(_hub): State<Arc<SwarmHub<E>>>,
    Path((_repo_id, _number)): Path<(String, u64)>,
) -> Response {
    todo!("GH #58: HTTP GET /api/repos/{{repo_id}}/github/pulls/{{number}}/babysit")
}

#[allow(
    clippy::todo,
    reason = "PDD spec outline awaiting builder-t1 implementation"
)]
async fn post_stop_babysit<E: TurnExecutor + 'static>(
    State(_hub): State<Arc<SwarmHub<E>>>,
    Path((_repo_id, _number)): Path<(String, u64)>,
) -> Response {
    todo!("GH #58: HTTP POST /api/repos/{{repo_id}}/github/pulls/{{number}}/babysit/stop")
}

#[allow(
    clippy::todo,
    reason = "PDD spec outline awaiting builder-t1 implementation"
)]
async fn post_resume_babysit<E: TurnExecutor + 'static>(
    State(_hub): State<Arc<SwarmHub<E>>>,
    Path((_repo_id, _number)): Path<(String, u64)>,
) -> Response {
    todo!("GH #58: HTTP POST /api/repos/{{repo_id}}/github/pulls/{{number}}/babysit/resume")
}

#[allow(
    clippy::todo,
    reason = "PDD spec outline awaiting builder-t1 implementation"
)]
async fn post_merge_babysit_now<E: TurnExecutor + 'static>(
    State(_hub): State<Arc<SwarmHub<E>>>,
    Path((_repo_id, _number)): Path<(String, u64)>,
) -> Response {
    todo!("GH #58: HTTP POST /api/repos/{{repo_id}}/github/pulls/{{number}}/babysit/merge")
}
