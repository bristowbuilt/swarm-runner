//! swarm-runner v2 run runtime.
//!
//! One `EngineManager` per Hub home. Each run is a single-writer event loop over the pure
//! `swarm_core::scheduler::WorkflowScheduler`; agent turns, checks, the merge train and the
//! blind council run as tasks whose results come back as scheduler events. `run.db` is the
//! source of truth; `hub.db` mirrors it and is reconciled on restart.
#![forbid(unsafe_code)]

mod context;
mod coordinator;
mod council;
mod error;
mod final_checks;
mod flow_build;
mod flow_spec;
mod gitx;
mod launch;
mod manager;
pub mod mcp_http;
mod mcp_server;
mod merge;
pub mod model_router;
mod options;
pub mod prompts;
mod recover;
mod runtime;
mod supervisor;
mod sync;
mod time;

pub use error::EngineError;
pub use manager::{DecisionResolution, DoctorReport, EngineManager};
pub use mcp_http::{
    MCP_TOKEN_ENV, MCP_URL_ENV, bridge_stdio, post_json, run_stdio_bridge_from_env,
};
pub use mcp_server::{AgentMcpServer, allowed_tools};
pub use options::{DEFAULT_TURN_TIMEOUT, EngineOptions};
