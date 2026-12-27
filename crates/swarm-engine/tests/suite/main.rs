//! End-to-end engine tests: real git repos, real stores, real checks, mock agents.

mod budget;
mod check_isolation;
mod check_target_isolation;
mod common;
mod controls_cards_drills;
mod controls_drills;
mod council;
mod council_convergence;
mod council_repairs;
mod empty_reply;
mod final_exceptions;
mod halts;
mod launch_models;
mod launch_models_resume;
mod layer_contract_review;
mod lens_controls;
mod locked_tests;
#[cfg(unix)]
mod mcp_activity;
mod merge_train;
mod pause_drills;
mod plan_gate;
mod quota_failover;
mod refused_tool_retry;
mod replacement_continuity;
mod respec;
mod restart_gc;
mod review_coverage;
mod review_resume;
mod rigour_restart;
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

/// Verifies monotonic scoped reservation fence rotation after live inventory revalidation.
pub(crate) fn assert_fence_rotated(prior_fence: u64, next_fence: u64) {
    assert!(
        next_fence > prior_fence,
        "expected rotated lease fence > {prior_fence}, got {next_fence}"
    );
}
