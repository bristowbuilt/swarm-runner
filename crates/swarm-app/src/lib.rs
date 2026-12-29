//! Application layer of swarm-runner v2: the [`AppService`] facade over the engine and GitHub
//! services, the loopback HTTP/WebSocket Hub ([`build_router`]), its typed client
//! ([`HubHttpClient`]), the `hub-mcp` stdio server, the macOS `launchd` service and pure
//! desktop-shell helpers.
#![forbid(unsafe_code)]

mod auth;
mod client;
pub mod desktop_support;
mod doctor_ops;
mod dto;
mod error;
mod execution;
mod http;
mod http_guards;
mod hub_mcp;
mod hub_mcp_compact;
mod hub_mcp_schema;
mod hub_target;
pub mod launchd;
mod project_policy;
mod service_controls;
mod service_facade;
mod service_ops;
mod ui_assets;

pub use auth::{hub_token_path, read_hub_token};
pub use client::{HubHttpClient, PROBE_TIMEOUT, hub_serves_home, same_hub_home};
pub use dto::*;
pub use error::AppError;
pub use http::{bind_loopback, build_router, serve_loopback};
pub use hub_mcp::{
    MCP_PROTOCOL_VERSION, handle_hub_mcp_message, run_hub_mcp_stdio, serve_hub_mcp,
    serve_hub_session, tool_list,
};
pub use hub_target::HubMcpTarget;
pub use service_facade::{AppService, warm_unsandboxed_sccache_daemon};
