//! swarm-runner v2 run runtime.
//!
//! One `EngineManager` per Hub home. Each run is a single-writer event loop over the pure
//! `swarm_core::scheduler::WorkflowScheduler`; agent turns, checks, the merge train and the
//! blind council run as tasks whose results come back as scheduler events. `run.db` is the
//! source of truth; `hub.db` mirrors it and is reconciled on restart.
#![forbid(unsafe_code)]

mod actions;
mod approved_design;
mod approved_result;
mod check_ctx;
mod context;
mod controls;
mod coordinator;
#[cfg(test)]
mod coordinator_tests;
mod council;
mod council_audit_brief;
mod council_brief;
mod council_fix;
mod council_repairs;
mod env_driver;
mod error;
pub mod execution;
mod final_checks;
mod flow_build;
mod flow_spec;
mod gitx;
mod hub_lock;
mod launch;
mod launch_models;
mod manager;
mod manager_read;
mod mcp_export_search;
#[cfg(test)]
mod mcp_export_search_tests;
mod mcp_http;
mod mcp_schema;
mod mcp_server;
#[cfg(test)]
mod mcp_tests;
mod mcp_tools;
mod member_activity;
mod merge;
mod model_controls;
mod model_router;
mod options;
mod plan_gate;
mod prompt_slicing;
mod prompts;
mod recover;
mod review_batches;
mod review_contract;
mod review_generated;
mod review_input;
pub mod rigour_floor;
mod runtime;
#[cfg(test)]
mod runtime_tests;
mod scenario_check;
mod spec_grounding;
mod spec_locks;
mod supervisor;
mod sync;
mod time;
mod turn_attempt;
mod verdict_salvage;
mod wiring_check;

pub use controls::ReassignModelSpec;
pub use error::EngineError;
pub use launch::LaunchSpec;
pub use manager::{DecisionResolution, EngineManager};
pub use manager_read::DoctorReport;
pub use mcp_http::run_stdio_bridge_from_env;
pub use model_router::default_model_for;
pub use options::EngineOptions;
