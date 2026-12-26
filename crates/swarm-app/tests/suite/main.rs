//! `swarm-app` integration tests: HTTP contract, `hub-mcp`, launchd service and desktop logic.

#[cfg(unix)]
mod baseline_checks;
mod budget_authority_drills;
mod client_token_reload;
mod common;
mod controls_authority_drills;
mod env_and_landing;
mod execution;
#[cfg(unix)]
mod failure_routing;
mod http_api;
mod http_auth;
mod hub_mcp;
mod model_override_restart;
mod model_overrides;
mod pr_known_issues;
mod review_and_fault_drills;
mod rigour_floor;
mod service_desktop;
mod step_records;
