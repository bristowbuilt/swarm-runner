//! End-to-end engine tests: real git repos, real stores, real checks, mock agents.

mod budget;
mod check_isolation;
mod check_target_isolation;
mod common;
mod controls_cards_drills;
mod controls_drills;
mod council;
mod council_convergence;
mod empty_reply;
mod final_exceptions;
mod halts;
mod launch_models;
mod launch_models_resume;
mod layer_contract_review;
mod lens_controls;
#[cfg(unix)]
mod mcp_activity;
mod merge_train;
mod pause_drills;
mod plan_gate;
mod quota_failover;
mod refused_tool_retry;
mod respec;
mod restart_gc;
mod review_coverage;
mod review_resume;
mod scoped_council;
mod seam_checks_drills;
mod seam_council_drills;
mod spec_grounding;
mod support;
mod surface;
mod swarms;
mod tweak_mcp;
mod wiring_check;
mod worktree_cleanup;
