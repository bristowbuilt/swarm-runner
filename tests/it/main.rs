// Uses Unix-only APIs (std::os::unix), so this target is empty on Windows.
#![cfg(unix)]
//! All integration tests, compiled as one test binary (one link step instead of one per file).
//!
//! Add a test file here as `tests/it/<name>.rs` and declare it below; a file that is not declared
//! is not compiled. A file directly under `tests/` becomes its own binary. Two are kept that way:
//! - `tests/pdd_universal_harnesses.rs`: its `inv_u5` compares two live local CLI probes with a
//!   3 s timeout, and they disagree under this binary's load.
//! - `tests/integration_supervisor.rs`: `SwarmSupervisor::run` installs a process-wide Ctrl-C
//!   handler, which would stop Ctrl-C from interrupting the rest of this binary.

mod audit_t10_advisor;
mod audit_t11a_tickets;
mod audit_t11b_merge_queue;
mod audit_t11c_owned_paths;
mod audit_t12_run_view;
mod audit_t14_batch_order;
mod audit_t1_stuck_workers;
mod audit_t4_cleanup;
mod audit_t5_ui_from_disk;
mod audit_t6_modes;
mod audit_t7_scouts;
mod audit_t8_pdd_rules;
mod audit_t9_design_loop;
mod install_app_plist;
mod integration_board_mcp;
mod integration_impact_cli_advisor;
mod integration_launchd_service;
mod integration_owned_paths_mcp;
mod integration_release_update;
mod integration_remote_auth;
mod integration_secrets_auth;
mod integration_visual_qa_jigs;
mod isolated;
mod pdd_advisor_chat_markdown;
mod pdd_advisor_hub;
mod pdd_audit_bugs;
mod pdd_blast_radius;
mod pdd_campaigns;
mod pdd_command_center;
mod pdd_completion_qa;
mod pdd_desktop;
mod pdd_escalation_hierarchy;
mod pdd_formal_ergonomics;
mod pdd_github_integration;
mod pdd_hub_check_jobs;
mod pdd_integrations_core;
mod pdd_invariants;
mod pdd_launchd_service;
mod pdd_linear_integration;
mod pdd_m3_m4_bench_advisor_perf;
mod pdd_mechanic_ux;
mod pdd_pstack_verification;
mod pdd_release_update;
mod pdd_remote_auth;
mod pdd_role_discipline;
mod pdd_secrets_auth;
mod pdd_standalone_desktop;
mod pdd_t1_blueprints;
mod pdd_t1_card_lifecycle;
mod pdd_t2_blueprints;
mod pdd_t2_board_drawer;
mod pdd_t2_self_update;
mod pdd_t3_blueprints_ui;
mod pdd_t3_blueprints_ui_actions;
mod pdd_t3_brief_revision;
mod pdd_t3_modularize;
mod pdd_t4_pdd_banner;
mod pdd_verification_v2;
mod pdd_visual_qa_jigs;
mod pdd_web_board;
mod speed_r1_worktree_cache;
mod speed_r2_watchdog_mentions;
mod speed_r3_check_mode_jigs;
mod speed_r4_r5_warm_debounce_roles;
mod speed_r6_reasoning_effort;
mod speed_runtime_fixes;
mod unit_integrations_boundaries;

/// Saves the built-in model setting in `hub_home` and returns it, so a hub opened on it does not
/// probe the agent tools installed on this machine to choose models.
#[allow(
    clippy::expect_used,
    reason = "test set-up fails loudly with the reason"
)]
pub(crate) fn with_saved_models(hub_home: std::path::PathBuf) -> std::path::PathBuf {
    swarm_runner::adapters::config::save_global_models_config(
        &hub_home,
        &swarm_runner::adapters::config::ModelsConfig::default(),
    )
    .expect("save model setting");
    hub_home
}
