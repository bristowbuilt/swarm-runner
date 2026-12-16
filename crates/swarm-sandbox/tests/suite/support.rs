//! Shared builders and assertions for the `swarm-sandbox` integration tests.

use swarm_core::types::{SandboxMode, SandboxPolicy};

pub(crate) type R<T = ()> = Result<T, Box<dyn std::error::Error>>;

pub(crate) fn policy(mode: SandboxMode, worktree: &str, read_only: bool) -> SandboxPolicy {
    SandboxPolicy {
        mode,
        read_only,
        writable_worktree: worktree.to_owned(),
        extra_writable_caches: Vec::new(),
        denied_read_paths: Vec::new(),
    }
}

#[cfg(unix)]
pub(crate) fn strs(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

/// True when `needle` appears as a contiguous run inside `haystack`.
#[cfg(unix)]
pub(crate) fn has_seq(haystack: &[String], needle: &[&str]) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w.iter().zip(needle).all(|(a, b)| a == b))
}

#[cfg(unix)]
pub(crate) fn path_str(path: &std::path::Path) -> R<String> {
    Ok(path.to_str().ok_or("non-UTF-8 test path")?.to_owned())
}
