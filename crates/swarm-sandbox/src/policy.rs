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

/// Login-`PATH` and declared `[env].path` directories (raw and canonical) that sit inside a
/// writable cache root (e.g. `~/.local/bin` under an extra `~/.local` cache, or a custom tool dir
/// inside `~/.cache`). They stay read-only so a sandboxed child cannot plant binaries that later
/// run unsandboxed. Missing dirs are kept raw (harmless).
pub(crate) fn protected_bin_dirs(cache_roots: &[PathBuf], extra_path_env: &str) -> Vec<PathBuf> {
    let roots: Vec<PathBuf> = cache_roots.iter().flat_map(|r| with_canonical(r)).collect();
    let mut out: Vec<PathBuf> = Vec::new();
    let login = login_shell_path();
    let dirs = std::env::split_paths(extra_path_env)
        .chain(std::env::split_paths(&login))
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
/// member token), the Hub bearer token (and its temp file), its lock, stored secrets,
/// `config.toml` (hub configuration and credentials), and `hub.log` (older Hubs printed the
/// token's auth URL there).
const HUB_SECRETS: [&str; 12] = [
    "runs",
    "mcp",
    "hub.db",
    "hub.db-wal",
    "hub.db-shm",
    "hub.token",
    "hub.token.tmp",
    "hub.lock",
    "hub.log",
    "secrets.json",
    "project-agents",
    "config.toml",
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

/// Every existing entry under `workspaces_root` except the chains leading to `keep_paths`:
/// other runs', repos' and repairs' worktrees stay unreadable to an agent or check. Paths are
/// compared canonically (so `/tmp` and `/private/tmp` match) but returned as listed. A missing
/// root yields nothing.
pub fn sibling_workspace_dirs(workspaces_root: &Path, keep_paths: &[&Path]) -> Vec<String> {
    let keep: Vec<PathBuf> = keep_paths.iter().map(|p| real(p)).collect();
    let mut out = Vec::new();
    collect_siblings(workspaces_root, &keep, &mut out);
    out.sort();
    out.into_iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect()
}

fn real(path: &Path) -> PathBuf {
    canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn collect_siblings(dir: &Path, keep: &[PathBuf], out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for path in entries.flatten().map(|e| e.path()) {
        let canon = real(&path);
        if keep.contains(&canon) {
            continue;
        }
        if keep.iter().any(|k| k.starts_with(&canon)) {
            collect_siblings(&path, keep, out);
        } else {
            out.push(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{default_denied_read_paths, sibling_workspace_dirs};

    #[test]
    fn default_denied_read_paths_includes_hub_config_toml() -> Result<(), std::io::Error> {
        let hub = tempfile::tempdir()?;
        let denied = default_denied_read_paths(Some(hub.path()));
        for name in [
            "runs",
            "mcp",
            "hub.db",
            "hub.token",
            "secrets.json",
            "config.toml",
        ] {
            let expected = hub.path().join(name).to_string_lossy().into_owned();
            assert!(
                denied.contains(&expected),
                "missing {expected} in {denied:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn siblings_skip_kept_chains_and_missing_roots() -> Result<(), std::io::Error> {
        let root = tempfile::tempdir()?;
        let r = root.path();
        for dir in [
            "repo/run-a/root",
            "repo/run-b",
            "other",
            "pr-babysit/x",
            "pr-babysit/y",
        ] {
            std::fs::create_dir_all(r.join(dir))?;
        }
        let keep = [r.join("repo/run-a"), r.join("pr-babysit/x")];
        let keep: Vec<&std::path::Path> = keep.iter().map(std::path::PathBuf::as_path).collect();
        let got = sibling_workspace_dirs(r, &keep);
        let want: Vec<String> = [
            r.join("other"),
            r.join("pr-babysit").join("y"),
            r.join("repo").join("run-b"),
        ]
        .into_iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
        assert_eq!(got, want);
        assert_eq!(
            sibling_workspace_dirs(&r.join("missing"), &keep),
            Vec::<String>::new()
        );
        Ok(())
    }
}
