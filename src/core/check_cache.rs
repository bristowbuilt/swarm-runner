//! Pure caching and fail-fast short-circuit policy for `run_check` jigs and `run_spec_tests`.
//!
//! Zero I/O: key derivation, base compatibility, script-content digesting, and cache eligibility
//! rules live here so adapters (`broker_checks`, `jigs`, `broker_gates`) share one deterministic,
//! property-tested source of truth.

use crate::core::check_mode::{CheckMode, JigSpec};

/// Pure identity of one resolved jig entry included in `selected_jigs_sig`:
/// its `JigSpec` (`kind` + optional `dir`) plus the content digest of the resolved executable
/// script (or `None` if no script resolved).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedJigIdentity {
    pub spec: JigSpec,
    /// Stable hex digest of the resolved jig script bytes (covers repo `.swarm/jigs` overrides and
    /// builtin pack script updates), or `None` when no script resolved.
    pub script_digest: Option<String>,
}

/// Computes a deterministic hex content digest for a resolved jig script's raw bytes.
#[allow(
    clippy::todo,
    reason = "PDD spec outline; builder implements deterministic script content digest"
)]
pub fn content_digest(_bytes: &[u8]) -> String {
    todo!("Ticket 02: compute deterministic hex content digest of script bytes")
}

/// Computes a canonical, collision-free signature for the resolved selected jigs (covering each
/// jig's `kind`, `dir`, and resolved script content digest) and configured `oracle.extra_checks`.
#[allow(
    clippy::todo,
    reason = "PDD spec outline; builder implements canonical selected-jigs signature"
)]
pub fn selected_jigs_signature(
    _selected_jigs: &[ResolvedJigIdentity],
    _extra_checks: &[String],
) -> String {
    todo!(
        "Ticket 02: encode selected_jigs (kind, dir, script_digest) and extra_checks into a collision-free signature"
    )
}

/// Derives the jig-execution cache key solely from `(tree_sha, mode, selected_jigs_sig)`.
///
/// Intentionally excludes `owned_paths`, `fence_base`, `locked_specs`, and commit SHA so identical
/// git trees reuse passing jig executions across `swarm.own` and fast-forward merges while native
/// static checks, ownership fences, and locked-spec verification always run live.
#[allow(
    clippy::todo,
    reason = "PDD spec outline; builder implements tree-SHA jig cache key"
)]
pub fn jig_cache_key(_tree_sha: &str, _mode: CheckMode, _selected_jigs_sig: &str) -> String {
    todo!("Ticket 02: build collision-free jig cache key from (tree_sha, mode, selected_jigs_sig)")
}

/// Returns `true` iff a cached jig execution produced with `produced_base` (`--base <sha>`) may
/// satisfy a request with `requested_base`.
///
/// Jigs receive `--base <sha>` (used by e.g. `openapi` and `sql-migrations` diff checks), so a
/// base-less (`None`) cached run must never satisfy a base-scoped (`Some(sha)`) request, nor may
/// a different base SHA satisfy it. A base-less request (`None`, such as a post-FF-merge root
/// check) may reuse a pass produced on the same tree with or without a base.
#[allow(
    clippy::todo,
    reason = "PDD spec outline; builder implements base compatibility gate for cached jig results"
)]
pub fn cached_jig_base_compatible(
    _produced_base: Option<&str>,
    _requested_base: Option<&str>,
) -> bool {
    todo!(
        "Ticket 02: allow cached jig reuse iff requested_base.is_none() || requested_base == produced_base"
    )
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
