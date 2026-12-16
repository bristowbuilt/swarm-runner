//! Linux Bubblewrap (`bwrap`) argument rendering.

use std::path::{Path, PathBuf};

use swarm_core::types::SandboxPolicy;

use crate::error::SandboxError;
use crate::policy::{
    cache_roots, check_path, denied_paths, protected_bin_dirs, session_dirs, worktree,
};
use crate::win::canonicalize;

/// Renders `bwrap` arguments: read-only host root, fresh `/dev`, `/proc` and `/tmp` tmpfs,
/// the worktree bound writable (read-only under `read_only`, so it stays visible even below
/// `/tmp`) with an existing `<worktree>/.git` re-bound read-only, existing cache roots bound
/// writable unless `read_only` (login-`PATH` dirs inside them re-bound read-only), existing
/// `writable_session_dirs` bound writable, then each existing `denied_read_paths` entry masked
/// (dir -> empty read-only tmpfs, file -> `/dev/null`; missing entries are skipped),
/// `--chdir <cwd>`, `--`, the program and its arguments. Masks come after binds so they win.
pub fn render_bwrap_args(
    policy: &SandboxPolicy,
    default_caches: &[PathBuf],
    program: &str,
    args: &[String],
    cwd: &Path,
) -> Result<Vec<String>, SandboxError> {
    if program.is_empty() || program.contains('\0') {
        return Err(SandboxError::InvalidPolicy(format!(
            "invalid program name: {program:?}"
        )));
    }
    if args.iter().any(|a| a.contains('\0')) {
        return Err(SandboxError::InvalidPolicy(
            "argument contains NUL".to_owned(),
        ));
    }
    let cwd = check_path("cwd", &utf8(cwd)?)?;
    let worktree = worktree(policy)?;
    let caches = cache_roots(policy, default_caches)?;
    let denied = denied_paths(policy)?;
    let sessions = session_dirs(policy)?;

    let mut out: Vec<String> = [
        "--die-with-parent",
        "--ro-bind",
        "/",
        "/",
        "--dev",
        "/dev",
        "--proc",
        "/proc",
        "--tmpfs",
        "/tmp",
    ]
    .map(str::to_owned)
    .to_vec();
    if let Some(wt) = &worktree {
        let flag = if policy.read_only {
            "--ro-bind"
        } else {
            "--bind"
        };
        bind(&mut out, flag, wt, wt)?;
        let git = wt.join(".git");
        if std::fs::symlink_metadata(&git).is_ok() {
            bind(&mut out, "--ro-bind", &git, &git)?;
        }
    }
    for cache in caches.iter().filter(|c| c.exists()) {
        bind(&mut out, "--bind", cache, cache)?;
    }
    let mut protected: Vec<PathBuf> = Vec::new();
    for dir in protected_bin_dirs(&caches) {
        if let Ok(real) = canonicalize(&dir)
            && real.is_dir()
            && !protected.contains(&real)
        {
            protected.push(real);
        }
    }
    for dir in &protected {
        bind(&mut out, "--ro-bind", dir, dir)?;
    }
    for dir in sessions.iter().filter(|d| d.is_dir()) {
        bind(&mut out, "--bind", dir, dir)?;
    }
    for path in &denied {
        let Ok(real) = canonicalize(path) else {
            continue;
        };
        if real.is_dir() {
            let real = utf8(&real)?;
            out.extend([
                "--tmpfs".to_owned(),
                real.clone(),
                "--remount-ro".to_owned(),
                real,
            ]);
        } else {
            bind(&mut out, "--ro-bind", Path::new("/dev/null"), &real)?;
        }
    }
    out.extend([
        "--chdir".to_owned(),
        utf8(&cwd)?,
        "--".to_owned(),
        program.to_owned(),
    ]);
    out.extend(args.iter().cloned());
    Ok(out)
}

fn bind(out: &mut Vec<String>, flag: &str, src: &Path, dest: &Path) -> Result<(), SandboxError> {
    out.extend([flag.to_owned(), utf8(src)?, utf8(dest)?]);
    Ok(())
}

fn utf8(path: &Path) -> Result<String, SandboxError> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| SandboxError::InvalidPolicy(format!("non-UTF-8 path: {}", path.display())))
}
