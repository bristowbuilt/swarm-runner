//! Pure caching and fail-fast short-circuit policy for `run_check` jigs and `run_spec_tests`.
//!
//! Zero I/O: key derivation, base compatibility, script-content digesting, and cache eligibility
//! rules live here so adapters (`broker_checks`, `jigs`, `broker_gates`) share one deterministic,
//! property-tested source of truth.

use std::fmt::Write as _;

use crate::core::check_mode::{CheckMode, JigSpec};
use crate::core::remote_auth::sha256;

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

/// Computes a deterministic lowercase hex SHA-256 content digest for a resolved jig script's raw
/// bytes.
pub fn content_digest(bytes: &[u8]) -> String {
    let digest = sha256(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn push_len_prefixed(buf: &mut Vec<u8>, s: &str) {
    buf.extend_from_slice(s.len().to_string().as_bytes());
    buf.push(b':');
    buf.extend_from_slice(s.as_bytes());
    buf.push(b';');
}

fn push_opt_len_prefixed(buf: &mut Vec<u8>, opt: Option<&str>) {
    match opt {
        None => buf.extend_from_slice(b"N;"),
        Some(s) => {
            buf.push(b'S');
            push_len_prefixed(buf, s);
        }
    }
}

/// Computes a canonical, collision-free signature for the resolved selected jigs (covering each
/// jig's `kind`, `dir`, and resolved script content digest) and configured `oracle.extra_checks`.
pub fn selected_jigs_signature(
    selected_jigs: &[ResolvedJigIdentity],
    extra_checks: &[String],
) -> String {
    let mut encoded = Vec::new();
    encoded.extend_from_slice(b"jigs:");
    encoded.extend_from_slice(selected_jigs.len().to_string().as_bytes());
    encoded.push(b';');
    for entry in selected_jigs {
        push_len_prefixed(&mut encoded, &entry.spec.kind);
        push_opt_len_prefixed(&mut encoded, entry.spec.dir.as_deref());
        push_opt_len_prefixed(&mut encoded, entry.script_digest.as_deref());
    }
    encoded.extend_from_slice(b"extra:");
    encoded.extend_from_slice(extra_checks.len().to_string().as_bytes());
    encoded.push(b';');
    for cmd in extra_checks {
        push_len_prefixed(&mut encoded, cmd);
    }
    content_digest(&encoded)
}

/// Derives the jig-execution cache key solely from `(tree_sha, mode, selected_jigs_sig)`.
///
/// Intentionally excludes `owned_paths`, `fence_base`, `locked_specs`, and commit SHA so identical
/// git trees reuse passing jig executions across `swarm.own` and fast-forward merges while native
/// static checks, ownership fences, and locked-spec verification always run live.
pub fn jig_cache_key(tree_sha: &str, mode: CheckMode, selected_jigs_sig: &str) -> String {
    let mut encoded = Vec::new();
    push_len_prefixed(&mut encoded, tree_sha);
    push_len_prefixed(&mut encoded, mode.as_str());
    push_len_prefixed(&mut encoded, selected_jigs_sig);
    format!("jig_cache_v1:{}", content_digest(&encoded))
}

/// Returns `true` iff a cached jig execution produced with `produced_base` (`--base <sha>`) may
/// satisfy a request with `requested_base`.
///
/// Jigs receive `--base <sha>` (used by e.g. `openapi` and `sql-migrations` diff checks), so a
/// base-less (`None`) cached run must never satisfy a base-scoped (`Some(sha)`) request, nor may
/// a different base SHA satisfy it. A base-less request (`None`, such as a post-FF-merge root
/// check) may reuse a pass produced on the same tree with or without a base.
pub fn cached_jig_base_compatible(
    produced_base: Option<&str>,
    requested_base: Option<&str>,
) -> bool {
    requested_base.is_none() || requested_base == produced_base
}

/// Returns `true` iff a check invocation may read a previously cached passing jig execution.
///
/// Only full-credited (`mode == Full && run_jigs == true`), clean-tree, non-forced runs may read
/// the jig cache.
pub fn can_read_jig_cache(credited: CheckMode, clean_tree: bool, force: bool) -> bool {
    credited.is_full() && clean_tree && !force
}

/// Returns `true` iff a passing jig execution may be written into the jig cache.
///
/// Prevents non-full (`!credited.is_full()`, including `mode == Full && run_jigs == false`),
/// dirty-tree, or failing executions from polluting the jig cache.
pub fn can_write_jig_cache(credited: CheckMode, clean_tree: bool, jigs_passed: bool) -> bool {
    credited.is_full() && clean_tree && jigs_passed
}

/// Returns `true` iff jig execution should be short-circuited because fast native static checks
/// or locked-spec verification already failed (unless explicitly overridden for diagnostics).
pub fn should_short_circuit_jigs(
    static_findings_count: usize,
    locked_spec_violations_count: usize,
    allow_jigs_on_static_failure: bool,
) -> bool {
    !allow_jigs_on_static_failure && (static_findings_count > 0 || locked_spec_violations_count > 0)
}

/// Computes a canonical, collision-free signature for a PDD spec's `build_command` and
/// `test_command`.
pub fn spec_test_command_signature(
    build_command: Option<&str>,
    test_command: Option<&str>,
) -> String {
    let mut encoded = Vec::new();
    push_opt_len_prefixed(&mut encoded, build_command);
    push_opt_len_prefixed(&mut encoded, test_command);
    content_digest(&encoded)
}

/// Derives the `run_spec_tests` cache key from `(spec_id, commit_sha, test_cmd_sig)`.
pub fn spec_tests_cache_key(spec_id: &str, commit_sha: &str, test_cmd_sig: &str) -> String {
    let mut encoded = Vec::new();
    push_len_prefixed(&mut encoded, spec_id);
    push_len_prefixed(&mut encoded, commit_sha);
    push_len_prefixed(&mut encoded, test_cmd_sig);
    format!("spec_tests_cache_v1:{}", content_digest(&encoded))
}

/// Returns `true` iff `run_spec_tests` may reuse a cached passing result for a clean commit.
pub fn can_read_spec_tests_cache(clean_commit: bool, force: bool) -> bool {
    clean_commit && !force
}

/// Returns `true` iff `run_spec_tests` may persist a passing result into the cache.
pub fn can_write_spec_tests_cache(clean_commit: bool, passed: bool) -> bool {
    clean_commit && passed
}
