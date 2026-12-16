//! OS filesystem sandboxing (macOS Seatbelt, Linux Bubblewrap) and cross-platform process
//! management for `swarm-runner` v2 workers, checks and blind judges.
//!
//! `SandboxMode::Enforced` never silently downgrades: without a native backend,
//! [`build_sandboxed_command`] fails with [`SandboxError::SandboxUnavailable`].

#![forbid(unsafe_code)]

pub mod bwrap;
pub mod error;
pub mod platform;
mod policy;
pub mod seatbelt;
pub mod win;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use swarm_core::types::{SandboxMode, SandboxPolicy};

pub use error::SandboxError;
pub use platform::{ManagedChild, kill_process_tree};
pub use policy::{default_denied_read_paths, sibling_workspace_dirs};
pub use seatbelt::TempProfileGuard;

/// The sandbox backend a command actually runs under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResolvedSandboxBackend {
    /// macOS `sandbox-exec` with a rendered SBPL profile.
    MacOsSeatbelt,
    /// Linux `bwrap` mount namespace.
    LinuxBubblewrap,
    /// No OS sandbox.
    Off,
}

/// A ready-to-spawn command plus whatever must outlive its launch.
///
/// Keep `profile_guard` alive until the child has started (dropping it deletes the profile).
#[derive(Debug)]
pub struct PreparedCommand {
    pub command: tokio::process::Command,
    pub backend: ResolvedSandboxBackend,
    pub profile_guard: Option<TempProfileGuard>,
}

/// The native backend binary: `/usr/bin/sandbox-exec` (else `PATH`) on macOS, `bwrap` on Linux.
fn backend_binary() -> Option<(ResolvedSandboxBackend, PathBuf)> {
    #[cfg(target_os = "macos")]
    let found = ["/usr/bin/sandbox-exec", "sandbox-exec"]
        .into_iter()
        .find_map(platform::resolve_executable)
        .map(|p| (ResolvedSandboxBackend::MacOsSeatbelt, p));
    #[cfg(target_os = "linux")]
    let found = ["/usr/bin/bwrap", "bwrap"]
        .into_iter()
        .find_map(platform::resolve_executable)
        .map(|p| (ResolvedSandboxBackend::LinuxBubblewrap, p));
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let found = None;
    found
}

/// The backend `Enforced` would use on this host, or `Off` when none is installed.
pub fn detect_backend() -> ResolvedSandboxBackend {
    backend_binary().map_or(ResolvedSandboxBackend::Off, |(backend, _)| backend)
}

/// Builds a command running `program args...` in `cwd` with `extra_env` under `policy`.
///
/// `program` is resolved with [`platform::resolve_executable`] (a relative path containing a
/// separator is taken relative to `cwd`). `Off` runs it directly; `Enforced` wraps it in
/// `sandbox-exec -f <profile>` (macOS) or `bwrap <args>` (Linux) using
/// [`platform::default_toolchain_cache_dirs`] as writable caches.
pub fn build_sandboxed_command(
    policy: &SandboxPolicy,
    program: &str,
    args: &[String],
    cwd: &Path,
    extra_env: &BTreeMap<String, String>,
) -> Result<PreparedCommand, SandboxError> {
    if program.trim().is_empty() || program.contains('\0') {
        return Err(SandboxError::InvalidPolicy(format!(
            "invalid program name: {program:?}"
        )));
    }
    if !cwd.is_dir() {
        return Err(SandboxError::InvalidPolicy(format!(
            "cwd is not an existing directory: {}",
            cwd.display()
        )));
    }
    let cwd = win::canonicalize(cwd)?;
    let explicit = program.contains('/') || program.contains('\\');
    let lookup = if explicit && Path::new(program).is_relative() {
        cwd.join(program).to_string_lossy().into_owned()
    } else {
        program.to_owned()
    };
    let resolved = platform::resolve_executable(&lookup)
        .ok_or_else(|| SandboxError::ExecutableNotFound(program.to_owned()))?;

    let (mut std_cmd, backend, profile_guard) = match policy.mode {
        SandboxMode::Off => {
            let mut cmd = platform::std_command_for(&resolved);
            cmd.args(args);
            (cmd, ResolvedSandboxBackend::Off, None)
        }
        SandboxMode::Enforced => {
            let Some((backend, exe)) = backend_binary() else {
                return Err(SandboxError::SandboxUnavailable(
                    "Enforced sandbox requested but no native backend (sandbox-exec on macOS, \
                     bwrap on Linux) is available on this host"
                        .to_owned(),
                ));
            };
            let (cmd, guard) = wrap_enforced(policy, &exe, &resolved, args, &cwd)?;
            (cmd, backend, guard)
        }
    };
    std_cmd.current_dir(&cwd).envs(extra_env);
    Ok(PreparedCommand {
        command: tokio::process::Command::from(std_cmd),
        backend,
        profile_guard,
    })
}

type Wrapped = (std::process::Command, Option<TempProfileGuard>);

#[cfg(target_os = "macos")]
fn wrap_enforced(
    policy: &SandboxPolicy,
    sandbox_exec: &Path,
    resolved: &Path,
    args: &[String],
    _cwd: &Path,
) -> Result<Wrapped, SandboxError> {
    let caches = platform::default_toolchain_cache_dirs();
    let profile = seatbelt::render_seatbelt_profile(policy, &caches)?;
    let guard = TempProfileGuard::write(&profile)?;
    let mut cmd = platform::std_command_for(sandbox_exec);
    cmd.arg("-f").arg(guard.path()).arg(resolved).args(args);
    Ok((cmd, Some(guard)))
}

#[cfg(target_os = "linux")]
fn wrap_enforced(
    policy: &SandboxPolicy,
    bwrap_exe: &Path,
    resolved: &Path,
    args: &[String],
    cwd: &Path,
) -> Result<Wrapped, SandboxError> {
    let caches = platform::default_toolchain_cache_dirs();
    let program = resolved.to_str().ok_or_else(|| {
        SandboxError::InvalidPolicy(format!("non-UTF-8 program path: {}", resolved.display()))
    })?;
    let bwrap_args = bwrap::render_bwrap_args(policy, &caches, program, args, cwd)?;
    let mut cmd = platform::std_command_for(bwrap_exe);
    cmd.args(bwrap_args);
    Ok((cmd, None))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn wrap_enforced(
    _policy: &SandboxPolicy,
    _backend: &Path,
    _resolved: &Path,
    _args: &[String],
    _cwd: &Path,
) -> Result<Wrapped, SandboxError> {
    Err(SandboxError::SandboxUnavailable(
        "no native sandbox backend on this OS".to_owned(),
    ))
}
