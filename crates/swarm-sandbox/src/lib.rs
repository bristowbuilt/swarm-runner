//! OS filesystem sandboxing (macOS Seatbelt, Linux Bubblewrap) and cross-platform process
//! management for `swarm-runner` v2 workers, checks and blind judges.
//!
//! `SandboxMode::Enforced` never silently downgrades: without a native backend,
//! [`build_sandboxed_command`] fails with [`SandboxError::SandboxUnavailable`].

#![forbid(unsafe_code)]

pub mod bwrap;
pub mod env;
pub mod error;
pub mod platform;
mod policy;
pub mod sccache;
pub mod seatbelt;
pub mod win;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use swarm_core::config::EnvConfig;
use swarm_core::types::{SandboxMode, SandboxPolicy};

pub use env::{ChildEnvKind, declared_env, declared_path, env_var_names};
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
    /// Sorted variable names (never values) placed in the child's declared environment.
    pub env_keys: Vec<String>,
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

/// Builds a command running `program args...` in `cwd` with a declared agent environment
/// (`env_clear` + OS/toolchain/agent allowlist + `extra_env`) under `policy`.
///
/// `program` is resolved against the child's declared `PATH` (a relative path containing a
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
    let resolved_env = env::declared_env(ChildEnvKind::Agent, &EnvConfig::default(), extra_env);
    build_sandboxed_command_with_env(policy, program, args, cwd, &resolved_env)
}

/// Like [`build_sandboxed_command`], using `declared_env` verbatim as the child's entire
/// environment (`env_clear` + `envs(declared_env)`). Used by `swarm-checks` so checks receive
/// the exact declared check environment (and never agent provider API keys or launcher leaks).
pub fn build_sandboxed_command_with_env(
    policy: &SandboxPolicy,
    program: &str,
    args: &[String],
    cwd: &Path,
    declared_env: &BTreeMap<String, String>,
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
    let search_path = declared_env
        .get("PATH")
        .cloned()
        .unwrap_or_else(platform::login_shell_path);
    let resolved = platform::resolve_executable_in_path(&lookup, &search_path)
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
            let (cmd, guard) = wrap_enforced(policy, &exe, &resolved, args, &cwd, &search_path)?;
            (cmd, backend, guard)
        }
    };
    let mut final_env = declared_env.clone();
    final_env
        .entry("PATH".to_owned())
        .or_insert_with(platform::login_shell_path);
    if sccache::sanitize_sandboxed_sccache_env(&mut final_env, policy.mode) {
        tracing::debug!(
            program,
            "stripped sccache RUSTC_WRAPPER under enforced sandbox: no unsandboxed sccache daemon reachable"
        );
    }
    let env_keys = env::env_var_names(&final_env);
    std_cmd.env_clear().current_dir(&cwd).envs(&final_env);
    Ok(PreparedCommand {
        command: tokio::process::Command::from(std_cmd),
        backend,
        profile_guard,
        env_keys,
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
    search_path: &str,
) -> Result<Wrapped, SandboxError> {
    let caches = platform::default_toolchain_cache_dirs();
    let profile = seatbelt::render_seatbelt_profile_with_path(policy, &caches, search_path)?;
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
    search_path: &str,
) -> Result<Wrapped, SandboxError> {
    let caches = platform::default_toolchain_cache_dirs();
    let program = resolved.to_str().ok_or_else(|| {
        SandboxError::InvalidPolicy(format!("non-UTF-8 program path: {}", resolved.display()))
    })?;
    let bwrap_args =
        bwrap::render_bwrap_args_with_path(policy, &caches, search_path, program, args, cwd)?;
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
    _search_path: &str,
) -> Result<Wrapped, SandboxError> {
    Err(SandboxError::SandboxUnavailable(
        "no native sandbox backend on this OS".to_owned(),
    ))
}
