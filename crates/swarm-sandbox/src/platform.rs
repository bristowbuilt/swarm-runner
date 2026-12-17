//! Cross-platform `PATH` discovery, executable lookup, command construction, toolchain cache
//! locations, and process-tree termination.

use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::OnceLock;

use tokio::process::Child;

use crate::error::SandboxError;
#[cfg(windows)]
use crate::win;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The current user's home directory (`USERPROFILE`, `HOME`, then `HOMEDRIVE`+`HOMEPATH` on
/// Windows; `HOME` elsewhere). Blank values are ignored.
pub fn user_home_dir() -> Option<PathBuf> {
    let var = |k: &str| std::env::var_os(k).filter(|v| !v.to_string_lossy().trim().is_empty());
    if cfg!(windows) {
        var("USERPROFILE")
            .or_else(|| var("HOME"))
            .map(PathBuf::from)
            .or_else(|| {
                let mut joined = var("HOMEDRIVE")?;
                joined.push(var("HOMEPATH")?);
                Some(PathBuf::from(joined))
            })
    } else {
        var("HOME").map(PathBuf::from)
    }
}

/// The `PATH` children run with, computed once per process: the user's login-shell `PATH`
/// (Unix, `$SHELL -l -c`, 5 s limit), then this process's `PATH`, then standard user tool dirs
/// (`~/.bun/bin`, `~/.cargo/bin`, `~/.local/bin`, Homebrew, system; Node/Git/npm on Windows).
/// Transient entries under `/tmp`, `/var/folders` or `.t3/userdata` are dropped, because a
/// sandboxed child may write there and must never plant binaries for later commands.
pub fn login_shell_path() -> String {
    static CACHE: OnceLock<String> = OnceLock::new();
    CACHE.get_or_init(compute_path).clone()
}

#[cfg(not(windows))]
fn compute_path() -> String {
    let home_path = user_home_dir();
    let home = home_path.as_ref().map(|h| h.to_string_lossy().into_owned());
    let mut extras: Vec<String> = home
        .iter()
        .flat_map(|h| [".bun/bin", ".cargo/bin", ".local/bin"].map(|r| format!("{h}/{r}")))
        .collect();
    if let Some(home_dir) = &home_path {
        extras.extend(rustup_toolchain_bins(home_dir));
    }
    extras.extend(
        [
            "/opt/homebrew/bin",
            "/opt/homebrew/sbin",
            "/usr/local/bin",
            "/usr/bin",
            "/bin",
        ]
        .map(str::to_owned),
    );
    let current = std::env::var("PATH").unwrap_or_default();
    let login = discover_login_shell_path().unwrap_or_default();
    let mut entries: Vec<String> = Vec::new();
    let all = login
        .split(':')
        .chain(current.split(':'))
        .map(str::to_owned);
    for entry in all.chain(extras) {
        let entry = entry.trim().to_owned();
        if entry.starts_with('/') && !is_transient_unix_entry(&entry) && !entries.contains(&entry) {
            entries.push(entry);
        }
    }
    entries.join(":")
}

#[cfg(windows)]
fn compute_path() -> String {
    let var = |k: &str| std::env::var(k).ok();
    let home = user_home_dir().map(|h| h.to_string_lossy().into_owned());
    let pf = var("ProgramFiles").or_else(|| var("PROGRAMFILES"));
    win::augment_windows_path(
        &var("PATH").unwrap_or_default(),
        home.as_deref(),
        var("APPDATA").as_deref(),
        pf.as_deref(),
    )
}

#[cfg(not(windows))]
#[doc(hidden)]
pub fn rustup_toolchain_bins(home: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(home.join(".rustup").join("toolchains")) else {
        return Vec::new();
    };
    let mut bins: Vec<(bool, String, String)> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let canon = std::fs::canonicalize(e.path().join("bin")).ok()?;
            let path = canon
                .is_dir()
                .then(|| canon.to_string_lossy().into_owned())?;
            (!is_transient_unix_entry(&path)).then_some((!name.starts_with("stable"), name, path))
        })
        .collect();
    bins.sort();
    let mut out = Vec::with_capacity(bins.len());
    for (_, _, path) in bins {
        if !out.contains(&path) {
            out.push(path);
        }
    }
    out
}

#[cfg(not(windows))]
fn is_transient_unix_entry(entry: &str) -> bool {
    let under = |root: &str| entry == root || entry.starts_with(&format!("{root}/"));
    entry.contains(".t3/userdata")
        || under("/tmp")
        || under("/private/tmp")
        || under("/var/folders")
        || under("/private/var/folders")
}

/// Runs the user's login shell once to read its `PATH`; `None` on any failure or timeout.
#[cfg(not(windows))]
fn discover_login_shell_path() -> Option<String> {
    const PATH_MARKER: &str = "__SWARM_SANDBOX_PATH__";
    const LOGIN_SHELL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
    let shell = std::env::var_os("SHELL").filter(|s| !s.is_empty())?;
    let script = format!("printf '\\n{PATH_MARKER}%s{PATH_MARKER}\\n' \"$PATH\"");
    let mut child = std::process::Command::new(shell)
        .args(["-l", "-c", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + LOGIN_SHELL_TIMEOUT;
    while child.try_wait().ok()?.is_none() {
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            tracing::warn!("login shell PATH discovery timed out; using process PATH");
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let out = child.wait_with_output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let start = text.find(PATH_MARKER)? + PATH_MARKER.len();
    let len = text.get(start..)?.find(PATH_MARKER)?;
    text.get(start..start + len).map(str::to_owned)
}

fn windows_pathext() -> Option<String> {
    cfg!(windows)
        .then(|| std::env::var("PATHEXT").ok())
        .flatten()
}

/// True when `path` is a regular file with an execute bit (Unix) or a regular file (Windows).
pub fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

fn check_explicit(cand: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    if let (Some(dir), Some(name)) = (cand.parent(), cand.file_name().and_then(|n| n.to_str()))
        && let Some(found) = win::windows_executable_candidates(name, windows_pathext().as_deref())
            .into_iter()
            .map(|c| dir.join(c))
            .find(|p| p.is_file())
    {
        return Some(found);
    }
    is_executable_file(cand).then(|| cand.to_path_buf())
}

fn find_in_dirs(name: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    if cfg!(windows) {
        let cands = crate::win::windows_executable_candidates(name, windows_pathext().as_deref());
        dirs.iter()
            .find_map(|d| cands.iter().map(|c| d.join(c)).find(|p| p.is_file()))
    } else {
        dirs.iter()
            .map(|d| d.join(name))
            .find(|p| is_executable_file(p))
    }
}

/// Resolves `program` to an executable path. Names containing a path separator are checked
/// as-is (relative to this process's cwd); bare names are searched on [`login_shell_path`]
/// (expanding `PATHEXT` and common tool dirs on Windows). Empty or NUL-containing names fail.
pub fn resolve_executable(program: &str) -> Option<PathBuf> {
    let name = program.trim();
    if name.is_empty() || name.contains('\0') {
        return None;
    }
    if name.contains('/') || name.contains('\\') {
        return check_explicit(Path::new(name));
    }
    let dirs: Vec<PathBuf> = std::env::split_paths(&login_shell_path()).collect();
    let found = find_in_dirs(name, &dirs);
    #[cfg(windows)]
    let found = found.or_else(|| {
        find_in_dirs(
            name,
            &win::windows_fallback_dirs(user_home_dir().as_deref()),
        )
    });
    found
}

/// Builds a background `std::process::Command` for an already-resolved program: unwraps
/// Windows `.cmd`/`.bat` shims, sets `PATH` to [`login_shell_path`], and on Windows sets a
/// default `PATHEXT` and `CREATE_NO_WINDOW`.
pub(crate) fn std_command_for(resolved: &Path) -> std::process::Command {
    #[cfg(windows)]
    let (exe, prefix) = win::resolve_windows_cmd_shim(resolved, || resolve_executable("node"))
        .unwrap_or_else(|| (resolved.to_path_buf(), Vec::new()));
    #[cfg(not(windows))]
    let (exe, prefix) = (resolved.to_path_buf(), Vec::<std::ffi::OsString>::new());
    let mut cmd = std::process::Command::new(exe);
    cmd.args(prefix).env("PATH", login_shell_path());
    #[cfg(windows)]
    {
        std::os::windows::process::CommandExt::creation_flags(&mut cmd, CREATE_NO_WINDOW);
        if std::env::var_os("PATHEXT").is_none_or(|v| v.is_empty()) {
            cmd.env("PATHEXT", win::DEFAULT_PATHEXT);
        }
    }
    cmd
}

/// [`std_command_for`] on [`resolve_executable`]`(program)`, falling back to `program` as given.
pub fn std_command_with_path(program: &str) -> std::process::Command {
    let resolved = resolve_executable(program).unwrap_or_else(|| PathBuf::from(program));
    std_command_for(&resolved)
}

/// Tokio flavour of [`std_command_with_path`].
pub fn command_with_path(program: &str) -> tokio::process::Command {
    tokio::process::Command::from(std_command_with_path(program))
}

/// Per-user toolchain cache directories a build needs to write: `~/.cargo/registry`,
/// `~/.cargo/git`, `~/.npm`, `~/.pnpm-store`, `~/.cache`, plus `~/Library/Caches` (covering
/// `SwiftPM`'s `~/Library/Caches/org.swift.swiftpm` package cache) on macOS and
/// `%LOCALAPPDATA%`/`%APPDATA%` on Windows. `~/.cargo` itself (`config.toml`, `bin/`),
/// `~/.rustup`, and `~/Library/org.swift.swiftpm` (`configuration/`, `security/`) are
/// deliberately excluded so a sandboxed agent cannot reconfigure or replace host toolchains,
/// mirrors, registries, or trust fingerprints. Only absolute, de-duplicated paths are returned;
/// they need not exist yet.
pub fn default_toolchain_cache_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(home) = user_home_dir() {
        let mut rels = vec![
            ".cargo/registry",
            ".cargo/git",
            ".npm",
            ".pnpm-store",
            ".cache",
        ];
        if cfg!(target_os = "macos") {
            rels.push("Library/Caches");
        }
        dirs.extend(rels.into_iter().map(|r| home.join(r)));
    }
    if cfg!(windows) {
        dirs.extend(
            ["LOCALAPPDATA", "APPDATA"]
                .into_iter()
                .filter_map(std::env::var_os)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
        );
    }
    let mut out: Vec<PathBuf> = Vec::new();
    for dir in dirs {
        if dir.is_absolute() && !out.contains(&dir) {
            out.push(dir);
        }
    }
    out
}

static RUNTIME_SCRATCH_ROOT: OnceLock<PathBuf> = OnceLock::new();

/// Roots the runtime scratch at `<hub_home>/runtime-scratch`. The first Hub home a process
/// configures wins (a process serves one Hub home), so scratch dirs and every sandbox profile
/// rendered later agree on one root.
pub fn set_runtime_scratch_hub_home(hub_home: &Path) {
    let _ = RUNTIME_SCRATCH_ROOT.set(hub_home.join("runtime-scratch"));
}

/// `<hub_home>/runtime-scratch` for the configured Hub home (else
/// `<temp>/swarm-runner-runtime-scratch`, so code run without a Hub home, such as tests, never
/// writes into the owner's): hub-owned scratch for generated scripts and temporary git index
/// files. It sits outside every writable sandbox root and every rendered profile denies writes to
/// it, so a sandboxed child can read and execute what the hub put there but never plant or
/// rewrite it.
pub fn runtime_scratch_root() -> PathBuf {
    RUNTIME_SCRATCH_ROOT
        .get()
        .cloned()
        .unwrap_or_else(|| std::env::temp_dir().join("swarm-runner-runtime-scratch"))
}

/// Creates a fresh, private (`0700` on Unix) directory `<runtime scratch>/<tag>-<unique>`.
/// Creation fails if the name already exists, so nothing can be pre-planted there.
pub fn create_runtime_scratch_dir(tag: &str) -> std::io::Result<PathBuf> {
    let root = runtime_scratch_root();
    std::fs::create_dir_all(&root)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
    }
    create_private_dir(&root, tag)
}

/// Creates a fresh, private (`0700` on Unix) directory `<parent>/<tag>-<pid>-<nanos>-<n>`. Uses
/// `create` (not `create_all`), so it fails if the name already exists: nothing can be
/// pre-planted there.
pub fn create_private_dir(parent: &Path, tag: &str) -> std::io::Result<PathBuf> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let path = parent.join(format!(
        "{tag}-{}-{nanos}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700).create(&path)?;
    #[cfg(not(unix))]
    std::fs::DirBuilder::new().create(&path)?;
    Ok(path)
}

/// Sends a kill to the whole tree rooted at `pid` without waiting: the process group
/// (`kill -KILL -- -<pid>`, effective when the child leads its own group as [`ManagedChild`]
/// arranges) on Unix, `taskkill /T /F` on Windows. Failures are ignored (already gone).
fn signal_tree(pid: u32) {
    #[cfg(unix)]
    let mut cmd = {
        let mut c = std::process::Command::new("kill");
        c.args(["-s", "KILL", "--", &format!("-{pid}")]);
        c
    };
    #[cfg(windows)]
    let mut cmd = {
        let mut c = std::process::Command::new("taskkill");
        c.args(["/T", "/F", "/PID", &pid.to_string()]);
        std::os::windows::process::CommandExt::creation_flags(&mut c, CREATE_NO_WINDOW);
        c
    };
    let status = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if let Err(err) = status {
        tracing::debug!(pid, %err, "process tree signal could not be sent");
    }
}

/// Kills `child` and every descendant it started, then reaps `child`.
pub async fn kill_process_tree(child: &mut Child) -> Result<(), SandboxError> {
    if let Some(pid) = child.id() {
        signal_tree(pid);
    }
    match child.start_kill() {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::InvalidInput => {}
        Err(err) => return Err(err.into()),
    }
    child.wait().await?;
    Ok(())
}

/// A spawned child whose whole process tree dies with it: on Unix it leads its own process
/// group, on Windows it is assigned to a `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` Job Object
/// (fail-open with a warning if the host forbids nested jobs). Dropping a still-running
/// `ManagedChild` kills the tree.
///
/// Its own process group means terminal Ctrl-C does not reach it; callers own its lifetime.
#[derive(Debug)]
pub struct ManagedChild {
    child: Child,
    #[cfg(windows)]
    _job: Option<win32job::Job>,
}

impl ManagedChild {
    /// Spawns `cmd` as a managed process tree.
    pub fn spawn(cmd: &mut tokio::process::Command) -> Result<Self, SandboxError> {
        #[cfg(unix)]
        cmd.process_group(0);
        cmd.kill_on_drop(true);
        let child = cmd.spawn().map_err(|err| {
            let program = cmd.as_std().get_program().to_string_lossy().into_owned();
            SandboxError::SpawnFailed(format!("{program}: {err}"))
        })?;
        Ok(Self {
            #[cfg(windows)]
            _job: attach_kill_on_close_job(&child),
            child,
        })
    }

    /// OS process id, `None` once reaped.
    pub fn id(&self) -> Option<u32> {
        self.child.id()
    }

    /// The underlying child, e.g. to take its stdio pipes.
    pub fn child_mut(&mut self) -> &mut Child {
        &mut self.child
    }

    /// Waits for the child to exit, then (Unix) kills any grandchildren still in its process
    /// group so a leaked daemon cannot outlive the tree or hold its pipes open.
    pub async fn wait(&mut self) -> Result<ExitStatus, SandboxError> {
        let pid = self.child.id();
        let status = self.child.wait().await?;
        #[cfg(unix)]
        if let Some(pid) = pid {
            signal_tree(pid);
        }
        #[cfg(not(unix))]
        let _ = pid;
        Ok(status)
    }

    /// Kills the whole tree and reaps the child.
    pub async fn terminate(&mut self) -> Result<(), SandboxError> {
        kill_process_tree(&mut self.child).await
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None))
            && let Some(pid) = self.child.id()
        {
            signal_tree(pid);
        }
    }
}

#[cfg(windows)]
fn attach_kill_on_close_job(child: &Child) -> Option<win32job::Job> {
    let handle = child.raw_handle()? as isize;
    let mut info = win32job::ExtendedLimitInfo::new();
    info.limit_kill_on_job_close();
    let job = win32job::Job::create_with_limit_info(&info)
        .and_then(|job| job.assign_process(handle).map(|()| job));
    match job {
        Ok(job) => Some(job),
        Err(err) => {
            tracing::warn!(%err, "kill-on-close Job Object unavailable; using taskkill only");
            None
        }
    }
}
