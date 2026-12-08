//! Windows `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` process-group guard, Hub PID file lifecycle,
//! platform shutdown signal handling, and pure cross-OS graceful stop helpers.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Canonical filename for the Hub PID file inside `<hub_home>`.
pub const HUB_PID_FILENAME: &str = "hub.pid";

/// Maximum valid process ID accepted across Unix (`pid_t = i32`) and Windows.
pub const MAX_VALID_PID: u32 = i32::MAX as u32;

/// Errors returned by Windows Job Object setup, process assignment, and PID file operations.
#[derive(Debug, thiserror::Error)]
pub enum WinJobError {
    #[error("failed to create or configure Windows Job Object: {0}")]
    JobSetup(String),
    #[error("failed to assign process to Windows Job Object: {0}")]
    AssignProcess(String),
    #[error("invalid PID file content: {0}")]
    InvalidPidFile(String),
    #[error("PID file I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Activation state of a [`HubProcessGroup`] guard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessGroupStatus {
    /// Active Windows Job Object enforcing `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` without breakaway.
    Active,
    /// Non-Windows platform where Windows Job Objects do not apply (zero-cost no-op guard).
    NotApplicable,
    /// Windows Job Object installation failed open (e.g. restricted parent job) rather than
    /// crashing Hub startup.
    FailedOpen(String),
}

#[cfg(windows)]
fn format_job_error(err: win32job::JobError) -> String {
    let label = err.to_string();
    let io_err = std::io::Error::from(err);
    format!("{label}: {io_err}")
}

#[cfg(windows)]
fn process_lifetime_job() -> &'static Result<win32job::Job, String> {
    static PROCESS_JOB: std::sync::OnceLock<Result<win32job::Job, String>> =
        std::sync::OnceLock::new();
    PROCESS_JOB.get_or_init(|| {
        let mut info = win32job::ExtendedLimitInfo::new();
        info.limit_kill_on_job_close();
        let job = win32job::Job::create_with_limit_info(&info).map_err(|err| {
            let msg = format!(
                "create kill-on-close Job Object ({})",
                format_job_error(err)
            );
            tracing::warn!(%msg, "Windows Job Object setup failed open");
            msg
        })?;
        job.assign_current_process().map_err(|err| {
            let msg = format!(
                "assign current process to Job Object ({})",
                format_job_error(err)
            );
            tracing::warn!(
                %msg,
                "Windows Job Object assignment failed open; continuing without nested job"
            );
            msg
        })?;
        tracing::info!("installed Windows kill-on-close Job Object for Hub process group");
        Ok(job)
    })
}

/// RAII guard for the Hub's Windows `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` process group.
///
/// - [`HubProcessGroup::install_kill_on_close`] attaches the current Hub process to a
///   process-lifetime kill-on-close Job Object (idempotent, fail-open if parent job forbids
///   nesting; zero-cost no-op on non-Windows).
/// - [`HubProcessGroup::create_detached_kill_on_close`] creates an owned kill-on-close Job Object
///   without attaching the current process, for assigning child processes via
///   [`HubProcessGroup::assign_child`] so dropping the guard immediately terminates them.
#[derive(Debug)]
pub struct HubProcessGroup {
    status: ProcessGroupStatus,
    #[cfg(windows)]
    detached_job: Option<win32job::Job>,
}

impl HubProcessGroup {
    /// Installs a process-lifetime `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` Job Object (without
    /// `JOB_OBJECT_LIMIT_BREAKAWAY_OK`) on the current process on Windows; zero-cost no-op on
    /// non-Windows.
    ///
    /// Idempotent across repeated calls in the same process. Dropping the returned guard must NOT
    /// prematurely terminate the calling process; the OS closes the process-lifetime handle on
    /// process exit (including `taskkill /F`), terminating all descendant agent/MCP processes.
    pub fn install_kill_on_close() -> Self {
        #[cfg(windows)]
        {
            match process_lifetime_job() {
                Ok(_) => Self {
                    status: ProcessGroupStatus::Active,
                    detached_job: None,
                },
                Err(reason) => Self {
                    status: ProcessGroupStatus::FailedOpen(reason.clone()),
                    detached_job: None,
                },
            }
        }
        #[cfg(not(windows))]
        {
            Self {
                status: ProcessGroupStatus::NotApplicable,
            }
        }
    }

    /// Creates a detached owned kill-on-close Job Object without assigning the current process.
    ///
    /// Dropping the returned guard closes the Job Object handle immediately on Windows, causing
    /// the OS to terminate all processes assigned via [`Self::assign_child`]. On non-Windows,
    /// returns an inactive no-op guard.
    pub fn create_detached_kill_on_close() -> Result<Self, WinJobError> {
        #[cfg(windows)]
        {
            let mut info = win32job::ExtendedLimitInfo::new();
            info.limit_kill_on_job_close();
            let job = win32job::Job::create_with_limit_info(&info)
                .map_err(|err| WinJobError::JobSetup(format_job_error(err)))?;
            Ok(Self {
                status: ProcessGroupStatus::Active,
                detached_job: Some(job),
            })
        }
        #[cfg(not(windows))]
        {
            Ok(Self {
                status: ProcessGroupStatus::NotApplicable,
            })
        }
    }

    /// Assigns a spawned child process to this Job Object (no-op returning `Ok(())` on non-Windows).
    pub fn assign_child(&self, child: &std::process::Child) -> Result<(), WinJobError> {
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;

            let job = if let Some(ref job) = self.detached_job {
                job
            } else if matches!(self.status, ProcessGroupStatus::Active) {
                process_lifetime_job()
                    .as_ref()
                    .map_err(|err| WinJobError::AssignProcess(err.clone()))?
            } else {
                return Err(WinJobError::AssignProcess(
                    "process group has no active Windows Job Object".to_owned(),
                ));
            };
            let handle = child.as_raw_handle() as isize;
            job.assign_process(handle)
                .map_err(|err| WinJobError::AssignProcess(format_job_error(err)))
        }
        #[cfg(not(windows))]
        {
            let _ = child;
            Ok(())
        }
    }

    /// Returns the activation status of this process group guard.
    pub fn status(&self) -> &ProcessGroupStatus {
        &self.status
    }

    /// Returns `true` when an active OS kill-on-close Job Object is enforcing child termination.
    pub fn is_active(&self) -> bool {
        matches!(self.status, ProcessGroupStatus::Active)
    }
}

impl Drop for HubProcessGroup {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            // Dropping a detached Job closes its handle immediately so the OS terminates
            // assigned children. Process-lifetime guards stay alive in `PROCESS_JOB` until exit.
            drop(self.detached_job.take());
        }
    }
}

/// Outcome of inspecting `<hub_home>/hub.pid` for staleness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StalePidDisposition {
    /// No `hub.pid` file existed.
    Absent,
    /// A live process owns the recorded PID; the PID file was preserved.
    Alive(u32),
    /// The recorded PID was no longer alive and the stale `hub.pid` file was removed.
    RemovedStale(u32),
    /// The `hub.pid` file contained malformed content and was removed.
    RemovedMalformed(String),
}

/// RAII guard that writes `<hub_home>/hub.pid` for the given PID and removes it on drop
/// only if `<hub_home>/hub.pid` still records that same PID.
#[derive(Debug)]
pub struct HubPidGuard {
    hub_home: PathBuf,
    pid_path: PathBuf,
    pid: u32,
}

impl HubPidGuard {
    /// Writes `pid` to `<hub_home>/hub.pid` and returns a guard that removes it on drop.
    pub fn create(hub_home: &Path, pid: u32) -> Result<Self, WinJobError> {
        let pid_path = write_hub_pid(hub_home, pid)?;
        Ok(Self {
            hub_home: hub_home.to_path_buf(),
            pid_path,
            pid,
        })
    }

    /// Returns the path of the managed `hub.pid` file.
    pub fn path(&self) -> &Path {
        &self.pid_path
    }

    /// Returns the PID recorded by this guard.
    pub fn pid(&self) -> u32 {
        self.pid
    }
}

impl Drop for HubPidGuard {
    fn drop(&mut self) {
        let _ = remove_hub_pid(&self.hub_home, Some(self.pid));
    }
}

fn validate_pid(pid: u32) -> Result<u32, WinJobError> {
    if pid == 0 || pid > MAX_VALID_PID {
        return Err(WinJobError::InvalidPidFile(format!(
            "PID {pid} is out of valid range 1..={MAX_VALID_PID}"
        )));
    }
    Ok(pid)
}

/// Pure path helper returning `<hub_home>/hub.pid`.
pub fn hub_pid_path(hub_home: &Path) -> PathBuf {
    hub_home.join(HUB_PID_FILENAME)
}

/// Pure parser and validator for `hub.pid` file contents.
///
/// Accepts a trimmed base-10 integer in `1..=MAX_VALID_PID` and rejects empty, zero, negative,
/// signed (`+123`), multi-token, non-digit, or out-of-range values.
pub fn parse_pid_file_content(raw: &str) -> Result<u32, WinJobError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(WinJobError::InvalidPidFile(format!(
            "expected unsigned base-10 PID, got {raw:?}"
        )));
    }
    let pid = trimmed.parse::<u32>().map_err(|err| {
        WinJobError::InvalidPidFile(format!("failed to parse PID {trimmed:?}: {err}"))
    })?;
    validate_pid(pid)
}

/// Pure formatter producing canonical `hub.pid` file contents for a validated PID
/// (`1..=MAX_VALID_PID`).
pub fn format_pid_file_content(pid: u32) -> Result<String, WinJobError> {
    validate_pid(pid)?;
    Ok(format!("{pid}\n"))
}

/// Writes `pid` to `<hub_home>/hub.pid`, creating `<hub_home>` if needed.
/// Rejects invalid PIDs (`0` or `> MAX_VALID_PID`).
pub fn write_hub_pid(hub_home: &Path, pid: u32) -> Result<PathBuf, WinJobError> {
    let content = format_pid_file_content(pid)?;
    fs::create_dir_all(hub_home)?;
    let path = hub_pid_path(hub_home);
    fs::write(&path, content)?;
    Ok(path)
}

/// Reads and validates `<hub_home>/hub.pid`.
///
/// Returns `Ok(None)` when absent, `Ok(Some(pid))` when valid, or `Err(WinJobError::InvalidPidFile)`
/// when present with malformed content.
pub fn read_hub_pid(hub_home: &Path) -> Result<Option<u32>, WinJobError> {
    let path = hub_pid_path(hub_home);
    let raw = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(WinJobError::Io(err)),
    };
    parse_pid_file_content(&raw).map(Some)
}

/// Removes `<hub_home>/hub.pid` if present.
///
/// When `expected_pid` is `Some(pid)`, only removes the file if its parsed PID equals `pid`
/// (avoiding clobbering another Hub instance's PID file). Returns `Ok(true)` if removed,
/// `Ok(false)` if absent or owned by a different PID.
pub fn remove_hub_pid(hub_home: &Path, expected_pid: Option<u32>) -> Result<bool, WinJobError> {
    if let Some(expected) = expected_pid {
        match read_hub_pid(hub_home) {
            Ok(Some(actual)) if actual == expected => {}
            Ok(None | Some(_)) | Err(WinJobError::InvalidPidFile(_)) => return Ok(false),
            Err(err) => return Err(err),
        }
    }
    let path = hub_pid_path(hub_home);
    match fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(WinJobError::Io(err)),
    }
}

/// Inspects `<hub_home>/hub.pid` using `is_pid_alive` and removes stale or malformed PID files.
pub fn cleanup_stale_pid_file<F>(
    hub_home: &Path,
    is_pid_alive: F,
) -> Result<StalePidDisposition, WinJobError>
where
    F: FnOnce(u32) -> bool,
{
    match read_hub_pid(hub_home) {
        Ok(None) => Ok(StalePidDisposition::Absent),
        Ok(Some(pid)) => {
            if is_pid_alive(pid) {
                Ok(StalePidDisposition::Alive(pid))
            } else {
                let _ = remove_hub_pid(hub_home, Some(pid))?;
                Ok(StalePidDisposition::RemovedStale(pid))
            }
        }
        Err(WinJobError::InvalidPidFile(reason)) => {
            let _ = remove_hub_pid(hub_home, None)?;
            Ok(StalePidDisposition::RemovedMalformed(reason))
        }
        Err(err) => Err(err),
    }
}

/// Pure helper formatting the local Hub health-check URL (`http://127.0.0.1:<port>/health`).
pub fn format_hub_health_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/health")
}

/// Pure helper formatting the local Hub graceful shutdown request URL
/// (`http://127.0.0.1:<port>/api/system/shutdown`).
pub fn format_graceful_stop_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/api/system/shutdown")
}

/// Pure helper formatting the platform OS stop command `(program, args)` for a validated Hub PID.
///
/// - When `is_windows == true`: `("taskkill", ["/PID", "<pid>", "/T"])` (plus `"/F"` when `force`).
///   Note: on Windows, `taskkill` without `/F` sends `WM_CLOSE`, which a windowless console Hub
///   ignores, so the loopback HTTP shutdown route (`POST /api/system/shutdown`) or `--force` is
///   the real stop path on Windows.
/// - When `is_windows == false`: `("kill", ["-TERM", "<pid>"])` (or `"-KILL"` when `force`).
/// - Rejects invalid PIDs (`0` or `> MAX_VALID_PID`).
pub fn format_pid_stop_command(
    pid: u32,
    force: bool,
    is_windows: bool,
) -> Result<(String, Vec<String>), WinJobError> {
    validate_pid(pid)?;
    let pid_str = pid.to_string();
    if is_windows {
        let mut args = vec!["/PID".to_owned(), pid_str, "/T".to_owned()];
        if force {
            args.push("/F".to_owned());
        }
        Ok(("taskkill".to_owned(), args))
    } else {
        let signal = if force { "-KILL" } else { "-TERM" };
        Ok(("kill".to_owned(), vec![signal.to_owned(), pid_str]))
    }
}

/// Pure predicate checking whether an OS process image name/path belongs to `swarm-runner`.
pub fn is_swarm_runner_image_name(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let basename = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    let lower = basename.to_ascii_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    matches!(
        stem,
        "swarm-runner" | "swarm-runner-desktop" | "swarm-runner-de"
    )
}

/// Pure parser extracting the Windows `tasklist /FO CSV /NH` image name for `pid`.
pub fn parse_windows_tasklist_csv_image(stdout: &str, pid: u32) -> Option<String> {
    let pid_str = pid.to_string();
    for line in stdout.lines() {
        let Some(rest) = line.trim().strip_prefix('"') else {
            continue;
        };
        let Some(end_img) = rest.find('"') else {
            continue;
        };
        let image = &rest[..end_img];
        let Some(after_comma) = rest.get(end_img + 1..).and_then(|s| s.strip_prefix(",\"")) else {
            continue;
        };
        let Some(end_pid) = after_comma.find('"') else {
            continue;
        };
        if after_comma[..end_pid] == pid_str {
            return Some(image.to_owned());
        }
    }
    None
}

#[cfg(windows)]
fn windows_pid_image(pid: u32) -> Option<String> {
    let output = Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_windows_tasklist_csv_image(&stdout, pid)
}

/// Checks whether a validated OS process ID is currently alive without using `unsafe`.
pub fn is_pid_alive(pid: u32) -> bool {
    if validate_pid(pid).is_err() {
        return false;
    }
    #[cfg(unix)]
    {
        let Ok(output) = Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .output()
        else {
            return false;
        };
        if output.status.success() {
            return true;
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        stderr.contains("Operation not permitted")
    }
    #[cfg(windows)]
    {
        windows_pid_image(pid).is_some()
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

/// Checks whether `pid` is currently alive AND belongs to a `swarm-runner` process image.
///
/// Prevents `swarm-runner stop` from signalling an unrelated process that reused a stale PID.
pub fn is_swarm_runner_pid(pid: u32) -> bool {
    if validate_pid(pid).is_err() {
        return false;
    }
    #[cfg(unix)]
    {
        if !is_pid_alive(pid) {
            return false;
        }
        let Ok(output) = Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "comm="])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            return false;
        };
        if !output.status.success() {
            return false;
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        stdout
            .lines()
            .find(|l| !l.trim().is_empty())
            .is_some_and(is_swarm_runner_image_name)
    }
    #[cfg(windows)]
    {
        windows_pid_image(pid).is_some_and(|image| is_swarm_runner_image_name(&image))
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

/// Builds an optional `swarm-runner doctor` check row from a [`ProcessGroupStatus`].
///
/// - [`ProcessGroupStatus::NotApplicable`]: returns `None` (no non-Windows noise in `doctor`).
/// - [`ProcessGroupStatus::Active`]: returns `Some(ToolCheck)` with `available: true`.
/// - [`ProcessGroupStatus::FailedOpen`]: returns `Some(ToolCheck)` with `available: false` and
///   the failure reason included in both `detail` (`doctor --json`) and `required_for` (human
///   `doctor` output).
pub fn job_object_doctor_check(
    _status: &ProcessGroupStatus,
) -> Option<crate::adapters::jigs::ToolCheck> {
    todo!("surface Windows Job Object status in swarm-runner doctor")
}

/// Waits for a platform graceful-shutdown signal (`Ctrl-C` / `SIGTERM` on Unix; `Ctrl-C` /
/// `Ctrl-Break` on Windows).
pub async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).ok();
        let ctrl_c = tokio::signal::ctrl_c();
        if let Some(ref mut sigterm) = term {
            tokio::select! {
                _ = ctrl_c => {}
                _ = sigterm.recv() => {}
            }
        } else {
            let _ = ctrl_c.await;
        }
    }
    #[cfg(windows)]
    {
        let mut ctrl_break = tokio::signal::windows::ctrl_break().ok();
        let ctrl_c = tokio::signal::ctrl_c();
        if let Some(ref mut cb) = ctrl_break {
            tokio::select! {
                _ = ctrl_c => {}
                _ = cb.recv() => {}
            }
        } else {
            let _ = ctrl_c.await;
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swarm_runner_image_name_matches_expected_binaries_only() {
        for ok in [
            "swarm-runner",
            "/usr/local/bin/swarm-runner",
            "swarm-runner.exe",
            "C:\\Program Files\\Swarm Runner\\Swarm-Runner.EXE",
            "swarm-runner-desktop",
            "/Applications/Swarm Runner.app/Contents/MacOS/swarm-runner-desktop",
            "swarm-runner-desktop.exe",
            "swarm-runner-de",
        ] {
            assert!(is_swarm_runner_image_name(ok), "expected match for {ok:?}");
        }
        for bad in [
            "",
            "   ",
            "sleep",
            "/bin/sleep",
            "cmd.exe",
            "node.exe",
            "swarm-runner-other",
        ] {
            assert!(
                !is_swarm_runner_image_name(bad),
                "expected rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn parse_windows_tasklist_csv_image_extracts_matching_pid() {
        let csv = "\"swarm-runner.exe\",\"4242\",\"Console\",\"1\",\"12,340 K\"\r\n";
        assert_eq!(
            parse_windows_tasklist_csv_image(csv, 4242).as_deref(),
            Some("swarm-runner.exe")
        );
        assert_eq!(parse_windows_tasklist_csv_image(csv, 9999), None);
        assert_eq!(
            parse_windows_tasklist_csv_image(
                "INFO: No tasks are running which match the specified criteria.\r\n",
                4242
            ),
            None
        );
    }
}
