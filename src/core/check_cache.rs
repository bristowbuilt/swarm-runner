//! Pure caching and fail-fast short-circuit policy for `run_check` jigs and `run_spec_tests`.
//!
//! Zero I/O: key derivation and cache eligibility rules live here so adapters (`broker_checks`,
//! `jigs`, `broker_gates`) share one deterministic, property-tested source of truth.

use crate::core::check_mode::{CheckMode, JigSpec};

/// Computes a canonical, collision-free signature for the selected jigs and configured oracle
/// `extra_checks` that would execute for a check invocation.
#[allow(
    clippy::todo,
    reason = "PDD spec outline; builder implements canonical selected-jigs signature"
)]
pub fn selected_jigs_signature(_selected_jigs: &[JigSpec], _extra_checks: &[String]) -> String {
    todo!("Ticket 02: encode selected_jigs and extra_checks into a collision-free signature")
}

/// Derives the jig-execution cache key solely from `(tree_sha, mode, selected_jigs_sig)`.
///
/// Intentionally excludes `owned_paths`, `base_sha`, `fence_base`, `locked_specs`, and commit SHA
/// so identical git trees reuse passing jig executions across `swarm.own` and fast-forward merges
/// while native static checks, ownership fences, and locked-spec verification always run live.
#[allow(
    clippy::todo,
    reason = "PDD spec outline; builder implements tree-SHA jig cache key"
)]
pub fn jig_cache_key(_tree_sha: &str, _mode: CheckMode, _selected_jigs_sig: &str) -> String {
    todo!("Ticket 02: build collision-free jig cache key from (tree_sha, mode, selected_jigs_sig)")
}

/// Returns `true` iff a check invocation may read a previously cached passing jig execution.
///
/// Only full-credited (`mode == Full && run_jigs == true`), clean-tree, non-forced runs may read
/// the jig cache.
#[allow(
    clippy::todo,
    reason = "PDD spec outline; builder implements jig cache read gate"
)]
pub fn can_read_jig_cache(_credited: CheckMode, _clean_tree: bool, _force: bool) -> bool {
    todo!("Ticket 02: allow jig cache reads iff credited.is_full() && clean_tree && !force")
}

/// Returns `true` iff a passing jig execution may be written into the jig cache.
///
/// Prevents non-full (`!credited.is_full()`, including `mode == Full && run_jigs == false`),
/// dirty-tree, or failing executions from polluting the jig cache.
#[allow(
    clippy::todo,
    reason = "PDD spec outline; builder implements jig cache write gate"
)]
pub fn can_write_jig_cache(_credited: CheckMode, _clean_tree: bool, _jigs_passed: bool) -> bool {
    todo!("Ticket 02: allow jig cache writes iff credited.is_full() && clean_tree && jigs_passed")
}

/// Returns `true` iff jig execution should be short-circuited because fast native static checks
/// or locked-spec verification already failed (unless explicitly overridden for diagnostics).
#[allow(
    clippy::todo,
    reason = "PDD spec outline; builder implements fail-fast static/locked-spec short-circuit"
)]
pub fn should_short_circuit_jigs(
    _static_findings_count: usize,
    _locked_spec_violations_count: usize,
    _allow_jigs_on_static_failure: bool,
) -> bool {
    todo!(
        "Ticket 02: short-circuit jigs when static_findings or locked_spec_violations are non-empty unless overridden"
    )
}

/// Computes a canonical, collision-free signature for a PDD spec's `build_command` and
/// `test_command`.
#[allow(
    clippy::todo,
    reason = "PDD spec outline; builder implements spec command signature"
)]
pub fn spec_test_command_signature(
    _build_command: Option<&str>,
    _test_command: Option<&str>,
) -> String {
    todo!("Ticket 02: encode (build_command, test_command) into a collision-free signature")
}

/// Derives the `run_spec_tests` cache key from `(spec_id, commit_sha, test_cmd_sig)`.
#[allow(
    clippy::todo,
    reason = "PDD spec outline; builder implements run_spec_tests cache key"
)]
pub fn spec_tests_cache_key(_spec_id: &str, _commit_sha: &str, _test_cmd_sig: &str) -> String {
    todo!(
        "Ticket 02: build collision-free run_spec_tests cache key from (spec_id, commit_sha, test_cmd_sig)"
    )
}

/// Returns `true` iff `run_spec_tests` may reuse a cached passing result for a clean commit.
#[allow(
    clippy::todo,
    reason = "PDD spec outline; builder implements run_spec_tests cache read gate"
)]
pub fn can_read_spec_tests_cache(_clean_commit: bool, _force: bool) -> bool {
    todo!("Ticket 02: allow run_spec_tests cache reads iff clean_commit && !force")
}

/// Returns `true` iff `run_spec_tests` may persist a passing result into the cache.
#[allow(
    clippy::todo,
    reason = "PDD spec outline; builder implements run_spec_tests cache write gate"
)]
pub fn can_write_spec_tests_cache(_clean_commit: bool, _passed: bool) -> bool {
    todo!("Ticket 02: allow run_spec_tests cache writes iff clean_commit && passed")
}
