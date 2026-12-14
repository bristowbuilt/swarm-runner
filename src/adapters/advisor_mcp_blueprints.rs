//! Advisor MCP Blueprint tools (`propose_blueprint`, `update_blueprint`, `get_blueprint`,
//! `challenge_blueprint`) and dedicated fail-closed Challenger MCP endpoint
//! (`POST /challenger-mcp/{repo_id}/{blueprint_id}`).

#![allow(
    clippy::todo,
    clippy::unused_async,
    reason = "PDD outline stub awaiting T2 builder implementation"
)]

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use serde_json::Value;

use crate::adapters::drivers::TurnExecutor;
use crate::adapters::hub::{HubError, SwarmHub};
use crate::adapters::mcp::{JsonRpcRequest, JsonRpcResponse};

/// Dedicated fail-closed Challenger MCP endpoint (`POST /challenger-mcp/{repo_id}/{blueprint_id}`).
/// Requires a valid per-challenge ephemeral Bearer token (`401 Unauthorized` otherwise) and exposes
/// ONLY `impact_scan` and `submit_blueprint_challenge`.
pub async fn challenger_mcp_handler<E: TurnExecutor + 'static>(
    State(_hub): State<Arc<SwarmHub<E>>>,
    Path((_repo_id, _blueprint_id)): Path<(String, String)>,
    _headers: HeaderMap,
    Json(_req): Json<JsonRpcRequest>,
) -> Result<Json<JsonRpcResponse>, StatusCode> {
    todo!("challenger_mcp_handler")
}

/// Returns the strictly scoped 2-tool list exposed on `/challenger-mcp`:
/// `impact_scan` and `submit_blueprint_challenge`.
pub fn challenger_tool_definitions() -> Value {
    todo!("challenger_tool_definitions")
}

pub(super) fn handle_blueprint_tool<E: TurnExecutor + 'static>(
    _hub: &Arc<SwarmHub<E>>,
    _repo_id: &str,
    _name: &str,
    _args: &Value,
) -> Result<Value, HubError> {
    todo!("handle_blueprint_tool")
}

pub(super) fn append_blueprint_tool_definitions(tools: Value) -> Value {
    tools
}
