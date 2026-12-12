use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use uuid::Uuid;

use crate::adapters::config::{CacheConfig, ProjectConfig, load_or_detect_project_config};
use crate::core::check_mode::{
    CacheWritabilityProbe, LaunchPreflightInput, LaunchPreflightIssue, LaunchPreflightIssueKind,
    evaluate_launch_preflight,
};

/// Directories pre-warmed from the root repo into new git worktrees when git-ignored.
pub const WARM_CACHE_PATHS: &[&str] = &[
    "target",
    "node_modules",
    ".next/cache",
    ".turbo",
    ".venv",
    ".build",
    "ios/.build",
];

/// Mutable compiled-artifact directories subject to `max_target_bytes` warm-size capping.
const SIZE_CAPPED_BUILD_PATHS: &[&str] = &["target", ".build", "ios/.build"];

/// Default maximum size (10 GiB) for cloning a root repo's compiled build caches (`target/`,
/// `.build/`, `ios/.build/`) into a new worktree.
/// Skipping oversized build trees prevents stale artifact bloat from multiplying across worktrees.
pub const DEFAULT_MAX_WARM_TARGET_BYTES: u64 = 10 * 1024 * 1024 * 1024;

const NODE_LOCKFILES: &[&str] = &[
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
    "package.json",
];

const PYTHON_LOCKFILES: &[&str] = &[
    "uv.lock",
    "poetry.lock",
    "Pipfile.lock",
    "requirements.txt",
    "pyproject.toml",
];

const SYMLINK_FALLBACK_PATHS: &[&str] = &["node_modules", ".venv"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarmCacheStrategy {
    ApfsClone,
    SymlinkFallback,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WarmCacheOutcome {
    pub rel_path: &'static str,
    pub strategy: WarmCacheStrategy,
}

/// Best-effort cache warming for a newly created git worktree.
///
/// On macOS APFS, uses `cp -cR` (Copy-on-Write clone) for `target/`, `node_modules/`,
/// `.next/cache`, `.turbo`, `.venv`, `.build/`, and `ios/.build/` when present in `repo` and
/// git-ignored. On non-APFS filesystems (or if `cp -cR` fails), falls back to symlinking
/// `node_modules` and `.venv` only when lockfiles match identically. Never symlinks mutable
/// compiled build directories (`target/`, `.build/`, `ios/.build/`).
pub fn warm_worktree_caches(repo: &Path, worktree_dir: &Path) -> Vec<WarmCacheOutcome> {
    warm_worktree_caches_with_mode(repo, worktree_dir, cfg!(target_os = "macos"))
}

pub fn warm_worktree_caches_with_mode(
    repo: &Path,
    worktree_dir: &Path,
    allow_apfs_clone: bool,
) -> Vec<WarmCacheOutcome> {
    warm_worktree_caches_with_limits(
        repo,
        worktree_dir,
        allow_apfs_clone,
        Some(max_warm_target_bytes()),
    )
}

pub fn warm_worktree_caches_with_limits(
    repo: &Path,
    worktree_dir: &Path,
    allow_apfs_clone: bool,
    max_target_bytes: Option<u64>,
) -> Vec<WarmCacheOutcome> {
    let mut outcomes = Vec::with_capacity(WARM_CACHE_PATHS.len());
    for &rel_path in WARM_CACHE_PATHS {
        let strategy = warm_single_cache(
            repo,
            worktree_dir,
            rel_path,
            allow_apfs_clone,
            max_target_bytes,
        );
        outcomes.push(WarmCacheOutcome { rel_path, strategy });
    }
    outcomes
}

/// Returns whether worktree cache warming is enabled by environment and project config.
pub fn is_worktree_warming_enabled(config: Option<&CacheConfig>) -> bool {
    if let Ok(raw) = std::env::var("SWARM_WARM_WORKTREES") {
        let norm = raw.trim().to_ascii_lowercase();
        if matches!(norm.as_str(), "0" | "false" | "no" | "off") {
            return false;
        }
        if matches!(norm.as_str(), "1" | "true" | "yes" | "on") {
            return true;
        }
    }
    config.is_none_or(|c| c.warm_worktrees)
}

/// Unlinks any symlinked cache directories (`node_modules`, `.venv`) inside `worktree_dir`
/// before worktree removal so root repo caches are never traversed or deleted.
pub fn unlink_worktree_cache_symlinks(worktree_dir: &Path) {
    for &rel_path in SYMLINK_FALLBACK_PATHS {
        let candidate = worktree_dir.join(rel_path);
        if let Ok(meta) = fs::symlink_metadata(&candidate)
            && meta.file_type().is_symlink()
        {
            let _ = fs::remove_file(&candidate);
        }
    }
}

/// The root-level cache symlinks in `worktree_dir` that [`warm_worktree_caches`] made: an
/// untracked symlink whose target is exactly the main checkout's own cache directory, at a path
/// the main checkout ignores. Anything else, including a tracked or differently aimed symlink of
/// the same name, is the worker's and is not listed.
pub fn warmer_links(repo: &Path, worktree_dir: &Path) -> Vec<&'static str> {
    SYMLINK_FALLBACK_PATHS
        .iter()
        .copied()
        .filter(|&rel_path| {
            let Ok(target) = fs::read_link(worktree_dir.join(rel_path)) else {
                return false;
            };
            crate::adapters::platform::canonicalize(repo.join(rel_path))
                .is_ok_and(|src| src == target)
                && is_git_ignored(repo, rel_path)
                && !Command::new("git")
                    .arg("-C")
                    .arg(worktree_dir)
                    .args(["ls-files", "--error-unmatch", "--", rel_path])
                    .output()
                    .is_ok_and(|o| o.status.success())
        })
        .collect()
}

/// Computes optional `CARGO_TARGET_DIR` and `RUSTC_WRAPPER` (sccache) environment overrides
/// without overriding explicit caller environment variables.
///
/// When `config` is `None`, resolves `.swarm.toml` (or `.swarm/project.toml`) from `repo_root`
/// so `[cache]` settings — including explicit `sccache = false` opt-outs — never leak through
/// `None` callers.
pub fn build_cache_env_overrides(
    config: Option<&CacheConfig>,
    repo_root: &Path,
) -> Vec<(&'static str, String)> {
    let resolved_cfg = if config.is_none() {
        load_or_detect_project_config(repo_root)
            .ok()
            .map(|cfg| cfg.cache)
    } else {
        None
    };
    let effective_cfg = config.or(resolved_cfg.as_ref());
    build_cache_env_overrides_with_env(
        effective_cfg,
        repo_root,
        std::env::var("CARGO_TARGET_DIR").ok().as_deref(),
        std::env::var("SWARM_CARGO_TARGET_DIR").ok().as_deref(),
        std::env::var("RUSTC_WRAPPER").ok().as_deref(),
        std::env::var("SWARM_SCCACHE").ok().as_deref(),
        find_executable_on_path("sccache").as_deref(),
    )
}

pub fn build_cache_env_overrides_with_env(
    config: Option<&CacheConfig>,
    repo_root: &Path,
    existing_cargo_target_dir: Option<&str>,
    swarm_cargo_target_dir: Option<&str>,
    existing_rustc_wrapper: Option<&str>,
    swarm_sccache_env: Option<&str>,
    sccache_path: Option<&Path>,
) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();

    if existing_cargo_target_dir.is_none_or(|v| v.trim().is_empty()) {
        let configured = swarm_cargo_target_dir
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| config.and_then(|c| c.cargo_target_dir.clone()));

        if let Some(dir) = configured {
            let resolved = if dir.is_absolute() {
                dir
            } else {
                repo_root.join(dir)
            };
            out.push(("CARGO_TARGET_DIR", resolved.to_string_lossy().into_owned()));
        }
    }

    if existing_rustc_wrapper.is_none_or(|v| v.trim().is_empty()) {
        let sccache_enabled = parse_optional_bool(swarm_sccache_env)
            .or_else(|| config.and_then(|c| c.sccache))
            .unwrap_or(true);
        if sccache_enabled && let Some(bin) = sccache_path {
            out.push(("RUSTC_WRAPPER", bin.to_string_lossy().into_owned()));
        }
    }

    out
}

/// Applies optional build cache environment overrides to a `std::process::Command`.
pub fn apply_build_cache_env(cmd: &mut Command, config: Option<&CacheConfig>, repo_root: &Path) {
    for (key, value) in build_cache_env_overrides(config, repo_root) {
        cmd.env(key, value);
    }
}

/// Applies optional build cache environment overrides to a `tokio::process::Command`.
pub fn apply_build_cache_env_tokio(
    cmd: &mut tokio::process::Command,
    config: Option<&CacheConfig>,
    repo_root: &Path,
) {
    for (key, value) in build_cache_env_overrides(config, repo_root) {
        cmd.env(key, value);
    }
}

/// Runs fast (`< 2s`) launch-time preflight checks on `repo_root`:
/// 1. When `isolated_run_root == false` and `repo_root` is a git repo, checks for uncommitted
///    tracked/staged/untracked changes outside `.swarm/`.
/// 2. Regardless of `isolated_run_root`, probes configured build-cache/`DerivedData` directories
///    (`config.cache.cargo_target_dir`, `SWARM_CARGO_TARGET_DIR`, `CARGO_TARGET_DIR`,
///    `SWARM_DERIVED_DATA_DIR`, `DERIVED_DATA_DIR`, and `extra_cache_dirs`) for real filesystem
///    writability without leaving any probe file behind.
pub fn run_launch_preflight(
    repo_root: &Path,
    config: &ProjectConfig,
    isolated_run_root: bool,
    extra_cache_dirs: &[PathBuf],
) -> Result<(), Vec<LaunchPreflightIssue>> {
    let dirty_paths = if isolated_run_root {
        Vec::new()
    } else {
        probe_git_dirty_paths(repo_root)
    };

    let candidate_dirs = collect_preflight_cache_dirs(repo_root, config, extra_cache_dirs);
    let cache_probes: Vec<CacheWritabilityProbe> = candidate_dirs
        .iter()
        .map(|dir| probe_cache_dir_writable(dir))
        .collect();

    let issues = evaluate_launch_preflight(&LaunchPreflightInput {
        isolated_run_root,
        dirty_paths,
        cache_probes,
    });
    if issues.is_empty() {
        Ok(())
    } else {
        Err(issues)
    }
}

/// Formats launch preflight issues into a concise, actionable error message for launch callers.
pub fn format_launch_preflight_error(issues: &[LaunchPreflightIssue]) -> String {
    if issues.is_empty() {
        return String::new();
    }
    let mut lines = Vec::with_capacity(issues.len() + 1);
    lines.push("Launch preflight failed:".to_owned());
    for issue in issues {
        let label = match issue.kind {
            LaunchPreflightIssueKind::DirtyRoot => "dirty root checkout",
            LaunchPreflightIssueKind::UnwritableBuildCache => "unwritable build cache",
        };
        lines.push(format!("- [{label}] {}: {}", issue.path, issue.detail));
    }
    lines.join("\n")
}

fn probe_git_dirty_paths(repo_root: &Path) -> Vec<String> {
    let Ok(out) = Command::new("git")
        .args([
            "--no-optional-locks",
            "status",
            "--porcelain=v2",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ])
        .current_dir(repo_root)
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut files = Vec::new();
    let mut tokens = stdout.split('\0');
    while let Some(record) = tokens.next() {
        if record.is_empty() || record.starts_with("# ") || record.starts_with("! ") {
            continue;
        }
        if record.starts_with("1 ") {
            if let Some(path) = record.splitn(9, ' ').nth(8)
                && !path.is_empty()
            {
                files.push(path.to_owned());
            }
        } else if record.starts_with("2 ") {
            if let Some(path) = record.splitn(10, ' ').nth(9)
                && !path.is_empty()
            {
                files.push(path.to_owned());
            }
            let _orig_path = tokens.next();
        } else if record.starts_with("u ") {
            if let Some(path) = record.splitn(11, ' ').nth(10)
                && !path.is_empty()
            {
                files.push(path.to_owned());
            }
        } else if let Some(path) = record.strip_prefix("? ")
            && !path.is_empty()
        {
            files.push(path.to_owned());
        }
    }
    files.sort();
    files.dedup();
    files
}

fn collect_preflight_cache_dirs(
    repo_root: &Path,
    config: &ProjectConfig,
    extra_cache_dirs: &[PathBuf],
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut push_unique = |raw: PathBuf| {
        let resolved = if raw.is_absolute() {
            raw
        } else {
            repo_root.join(raw)
        };
        if seen.insert(resolved.clone()) {
            out.push(resolved);
        }
    };

    if let Some(dir) = &config.cache.cargo_target_dir
        && !dir.as_os_str().is_empty()
    {
        push_unique(dir.clone());
    }
    for var in [
        "SWARM_CARGO_TARGET_DIR",
        "CARGO_TARGET_DIR",
        "SWARM_DERIVED_DATA_DIR",
        "DERIVED_DATA_DIR",
    ] {
        if let Ok(val) = std::env::var(var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                push_unique(PathBuf::from(trimmed));
            }
        }
    }
    for dir in extra_cache_dirs {
        if !dir.as_os_str().is_empty() {
            push_unique(dir.clone());
        }
    }
    out
}

fn probe_cache_dir_writable(path: &Path) -> CacheWritabilityProbe {
    let display = path.display().to_string();
    let probe_dir = match fs::metadata(path) {
        Ok(meta) => {
            if meta.is_dir() {
                path.to_path_buf()
            } else {
                return CacheWritabilityProbe {
                    path: display,
                    writable: false,
                    error: Some("path exists and is not a directory".to_owned()),
                };
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let Some(existing_ancestor) = path.ancestors().skip(1).find(|anc| anc.exists()) else {
                return CacheWritabilityProbe {
                    path: display,
                    writable: false,
                    error: Some("no existing parent directory found".to_owned()),
                };
            };
            match fs::metadata(existing_ancestor) {
                Ok(meta) if meta.is_dir() => existing_ancestor.to_path_buf(),
                Ok(_) => {
                    return CacheWritabilityProbe {
                        path: display,
                        writable: false,
                        error: Some(format!(
                            "parent path '{}' exists and is not a directory",
                            existing_ancestor.display()
                        )),
                    };
                }
                Err(anc_err) => {
                    return CacheWritabilityProbe {
                        path: display,
                        writable: false,
                        error: Some(format!(
                            "cannot stat parent '{}': {anc_err}",
                            existing_ancestor.display()
                        )),
                    };
                }
            }
        }
        Err(err) => {
            return CacheWritabilityProbe {
                path: display,
                writable: false,
                error: Some(format!("cannot access build cache path: {err}")),
            };
        }
    };

    let probe_file = probe_dir.join(format!(
        ".swarm-preflight-probe-{}-{}",
        std::process::id(),
        Uuid::new_v4().simple()
    ));
    let write_res = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe_file)
        .and_then(|mut f| f.write_all(b"ok"));
    let _ = fs::remove_file(&probe_file);

    match write_res {
        Ok(()) => CacheWritabilityProbe {
            path: display,
            writable: true,
            error: None,
        },
        Err(err) => CacheWritabilityProbe {
            path: display,
            writable: false,
            error: Some(format!("build cache directory is not writable: {err}")),
        },
    }
}

fn warm_single_cache(
    repo: &Path,
    worktree_dir: &Path,
    rel_path: &'static str,
    allow_apfs_clone: bool,
    max_target_bytes: Option<u64>,
) -> WarmCacheStrategy {
    let src = repo.join(rel_path);
    if !src.is_dir() {
        return WarmCacheStrategy::Skipped;
    }
    let dst = worktree_dir.join(rel_path);
    if dst.exists() || dst.symlink_metadata().is_ok() {
        return WarmCacheStrategy::Skipped;
    }
    if !is_git_ignored(repo, rel_path) {
        return WarmCacheStrategy::Skipped;
    }

    let canonical_src = crate::adapters::platform::canonicalize(&src).unwrap_or(src);

    if SIZE_CAPPED_BUILD_PATHS.contains(&rel_path)
        && max_target_bytes.is_some_and(|limit| dir_exceeds_bytes(&canonical_src, limit))
    {
        return WarmCacheStrategy::Skipped;
    }

    if allow_apfs_clone && try_apfs_cow_clone(&canonical_src, &dst) {
        if rel_path == "target" {
            strip_cloned_target_incremental(&dst);
        }
        return WarmCacheStrategy::ApfsClone;
    }

    if SYMLINK_FALLBACK_PATHS.contains(&rel_path)
        && lockfiles_match(repo, worktree_dir, rel_path)
        && try_symlink_dir(&canonical_src, &dst)
    {
        return WarmCacheStrategy::SymlinkFallback;
    }

    WarmCacheStrategy::Skipped
}

fn max_warm_target_bytes() -> u64 {
    std::env::var("SWARM_MAX_WARM_TARGET_GIB")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .and_then(|gib| gib.checked_mul(1024 * 1024 * 1024))
        .unwrap_or(DEFAULT_MAX_WARM_TARGET_BYTES)
}

fn dir_exceeds_bytes(root: &Path, limit: u64) -> bool {
    let mut total: u64 = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
            } else {
                total = total.saturating_add(meta.len());
                if total > limit {
                    return true;
                }
            }
        }
    }
    false
}

/// Removes Cargo `incremental/` session caches from a cloned worktree `target/` directory.
/// Incremental caches are keyed to the original absolute path and cannot be reused across
/// worktrees, so leaving them behind only pins gigabytes of stale APFS blocks.
fn strip_cloned_target_incremental(dst_target: &Path) {
    let Ok(level1) = fs::read_dir(dst_target) else {
        return;
    };
    for entry in level1.flatten() {
        let p1 = entry.path();
        if !p1.is_dir() {
            continue;
        }
        let inc1 = p1.join("incremental");
        if inc1.is_dir() {
            let _ = fs::remove_dir_all(&inc1);
        }
        if let Ok(level2) = fs::read_dir(&p1) {
            for sub in level2.flatten() {
                let p2 = sub.path();
                if p2.is_dir() {
                    let inc2 = p2.join("incremental");
                    if inc2.is_dir() {
                        let _ = fs::remove_dir_all(&inc2);
                    }
                }
            }
        }
    }
}

fn is_git_ignored(repo: &Path, rel_path: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["check-ignore", "-q", "--", rel_path])
        .status()
        .is_ok_and(|s| s.success())
}

fn try_apfs_cow_clone(src: &Path, dst: &Path) -> bool {
    let mut created_parent = false;
    if let Some(parent) = dst.parent()
        && !parent.exists()
    {
        if fs::create_dir_all(parent).is_err() {
            return false;
        }
        created_parent = true;
    }

    let ok = Command::new("cp")
        .args(["-cR", "--"])
        .arg(src)
        .arg(dst)
        .status()
        .is_ok_and(|s| s.success());

    if !ok {
        let _ = fs::remove_dir_all(dst);
        if created_parent && let Some(parent) = dst.parent() {
            let _ = fs::remove_dir(parent);
        }
    }
    ok
}

fn lockfiles_for_cache(rel_path: &str) -> Option<&'static [&'static str]> {
    match rel_path {
        "node_modules" => Some(NODE_LOCKFILES),
        ".venv" => Some(PYTHON_LOCKFILES),
        _ => None,
    }
}

fn lockfiles_match(repo: &Path, worktree_dir: &Path, rel_path: &str) -> bool {
    let Some(candidates) = lockfiles_for_cache(rel_path) else {
        return false;
    };
    let mut matched_any = false;
    for &name in candidates {
        let repo_file = repo.join(name);
        let wt_file = worktree_dir.join(name);
        match (repo_file.is_file(), wt_file.is_file()) {
            (true, true) => {
                let Ok(repo_bytes) = fs::read(&repo_file) else {
                    return false;
                };
                let Ok(wt_bytes) = fs::read(&wt_file) else {
                    return false;
                };
                if repo_bytes != wt_bytes {
                    return false;
                }
                matched_any = true;
            }
            (false, false) => {}
            _ => return false,
        }
    }
    matched_any
}

#[cfg(unix)]
fn try_symlink_dir(src: &Path, dst: &Path) -> bool {
    if let Some(parent) = dst.parent()
        && !parent.exists()
        && fs::create_dir_all(parent).is_err()
    {
        return false;
    }
    std::os::unix::fs::symlink(src, dst).is_ok()
}

#[cfg(not(unix))]
fn try_symlink_dir(_src: &Path, _dst: &Path) -> bool {
    false
}

fn parse_optional_bool(raw: Option<&str>) -> Option<bool> {
    let norm = raw?.trim().to_ascii_lowercase();
    match norm.as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn find_executable_on_path(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    let dirs: Vec<PathBuf> = std::env::split_paths(&path_var).collect();
    let pathext = cfg!(windows)
        .then(|| std::env::var("PATHEXT").ok())
        .flatten();
    crate::adapters::platform::find_executable_in_dirs(
        binary,
        &dirs,
        pathext.as_deref(),
        cfg!(windows),
    )
}
