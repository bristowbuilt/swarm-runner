//! Path validation and expansion shared by the Seatbelt and Bubblewrap renderers.

use std::path::{Path, PathBuf};

use swarm_core::types::SandboxPolicy;

use crate::error::SandboxError;
use crate::platform::{login_shell_path, user_home_dir};
use crate::win::canonicalize;

/// Parses a policy path: non-empty, absolute, and free of NUL/newline/control characters
/// (which could break out of an SBPL string or a bwrap argument).
pub(crate) fn check_path(label: &str, raw: &str) -> Result<PathBuf, SandboxError> {
    if raw.is_empty() {
        return Err(SandboxError::InvalidPolicy(format!("{label} is empty")));
    }
    if raw.chars().any(char::is_control) {
        return Err(SandboxError::InvalidPolicy(format!(
            "{label} contains a control character: {raw:?}"
        )));
    }
    let path = PathBuf::from(raw);
    if !path.is_absolute() {
        return Err(SandboxError::InvalidPolicy(format!(
            "{label} must be absolute: {raw:?}"
        )));
    }
    Ok(path)
}

/// `path`, plus its canonical form when it exists and differs (e.g. `/tmp` -> `/private/tmp`).
pub(crate) fn with_canonical(path: &Path) -> Vec<PathBuf> {
    let mut out = vec![path.to_path_buf()];
    if let Ok(canon) = canonicalize(path)
        && canon != path
    {
        out.push(canon);
    }
    out
}

/// The validated worktree; `None` only when it is empty under `read_only`.
pub(crate) fn worktree(policy: &SandboxPolicy) -> Result<Option<PathBuf>, SandboxError> {
    if policy.read_only && policy.writable_worktree.is_empty() {
        return Ok(None);
    }
    check_path("writable_worktree", &policy.writable_worktree).map(Some)
}

/// Writable cache roots: `default_caches` + `extra_writable_caches` (validated, de-duplicated),
/// or nothing under `read_only`.
pub(crate) fn cache_roots(
    policy: &SandboxPolicy,
    default_caches: &[PathBuf],
) -> Result<Vec<PathBuf>, SandboxError> {
    if policy.read_only {
        return Ok(Vec::new());
    }
    let mut out: Vec<PathBuf> = Vec::new();
    let defaults = default_caches
        .iter()
        .map(|p| p.to_string_lossy().into_owned());
    for raw in defaults.chain(policy.extra_writable_caches.iter().cloned()) {
        let path = check_path("writable cache", &raw)?;
        if !out.contains(&path) {
            out.push(path);
        }
    }
    Ok(out)
}

/// Validated `denied_read_paths`.
pub(crate) fn denied_paths(policy: &SandboxPolicy) -> Result<Vec<PathBuf>, SandboxError> {
    policy
        .denied_read_paths
        .iter()
        .map(|raw| check_path("denied_read_path", raw))
        .collect()
}

/// Validated `allowed_read_paths` (readable even inside a denied path).
pub(crate) fn allowed_paths(policy: &SandboxPolicy) -> Result<Vec<PathBuf>, SandboxError> {
    policy
        .allowed_read_paths
        .iter()
        .map(|raw| check_path("allowed_read_path", raw))
        .collect()
}

/// Validated `writable_session_dirs` (writable even under `read_only`).
pub(crate) fn session_dirs(policy: &SandboxPolicy) -> Result<Vec<PathBuf>, SandboxError> {
    policy
        .writable_session_dirs
        .iter()
        .map(|raw| check_path("writable_session_dir", raw))
        .collect()
}

/// Login-`PATH` directories (raw and canonical) that sit inside a writable cache root (e.g.
/// `~/.local/bin` under an extra `~/.local` cache). They stay read-only so a sandboxed child
/// cannot plant binaries that later run unsandboxed. Missing dirs are kept raw (harmless).
pub(crate) fn protected_bin_dirs(cache_roots: &[PathBuf]) -> Vec<PathBuf> {
    let roots: Vec<PathBuf> = cache_roots.iter().flat_map(|r| with_canonical(r)).collect();
    let mut out: Vec<PathBuf> = Vec::new();
    let path = login_shell_path();
    let dirs = std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute() && !dir.to_string_lossy().chars().any(char::is_control))
        .flat_map(|dir| with_canonical(&dir));
    for dir in dirs {
        if roots.iter().any(|root| dir.starts_with(root)) && !out.contains(&dir) {
            out.push(dir);
        }
    }
    out
}

/// User credential stores (under the home dir) no agent or check may read.
const USER_SECRETS: [&str; 10] = [
    ".ssh",
    ".config/gh",
    ".git-credentials",
    ".netrc",
    ".aws",
    ".npmrc",
    ".gnupg",
    ".kube",
    ".docker/config.json",
    ".pypirc",
];
/// Hub-home entries no agent or check may read: run stores, MCP configs, `hub.db` (every
/// member token), the Hub bearer token, its lock and stored secrets.
const HUB_SECRETS: [&str; 8] = [
    "runs",
    "mcp",
    "hub.db",
    "hub.db-wal",
    "hub.db-shm",
    "hub.token",
    "hub.lock",
    "secrets.json",
];

/// The canonical read-deny list for every sandboxed agent turn and check: the user's
/// credential stores plus, with `hub_home`, the Hub's secrets. Listed whether or not they
/// exist, so a policy (part of a warm worker's key) never changes between turns.
pub fn default_denied_read_paths(hub_home: Option<&Path>) -> Vec<String> {
    let user = user_home_dir()
        .into_iter()
        .flat_map(|home| USER_SECRETS.map(|p| home.join(p)));
    let hub = hub_home
        .into_iter()
        .flat_map(|home| HUB_SECRETS.map(|p| home.join(p)));
    user.chain(hub)
        .map(|p| p.to_string_lossy().into_owned())
        .collect()
}
