//! Windows `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` process-group guard, platform shutdown signal
//! handling, `doctor` check helper, and pure cross-OS graceful stop URL helpers.

use crate::adapters::jigs::ToolCheck;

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

/// Process-lifetime guard for the Hub's Windows `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` Job Object.
///
/// [`HubProcessGroup::install_kill_on_close`] attaches the current process to a process-lifetime
/// kill-on-close Job Object (idempotent, fail-open if a parent job forbids nesting; zero-cost
/// no-op on non-Windows).
#[derive(Debug)]
pub struct HubProcessGroup {
    status: ProcessGroupStatus,
}

impl HubProcessGroup {
    /// Installs a process-lifetime `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` Job Object (without
    /// `JOB_OBJECT_LIMIT_BREAKAWAY_OK`) on the current process on Windows; zero-cost no-op on
    /// non-Windows.
    ///
    /// Idempotent across repeated calls in the same process. Dropping the returned handle does NOT
    /// close the process-lifetime Job Object; the OS closes it when the process exits (including
    /// `TerminateProcess` / `taskkill /F`), terminating all descendant agent/MCP processes.
    pub fn install_kill_on_close() -> Self {
        #[cfg(windows)]
        {
            match process_lifetime_job() {
                Ok(_) => Self {
                    status: ProcessGroupStatus::Active,
                },
                Err(reason) => Self {
                    status: ProcessGroupStatus::FailedOpen(reason.clone()),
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

    /// Returns the activation status of this process group guard.
    pub fn status(&self) -> &ProcessGroupStatus {
        &self.status
    }

    /// Returns `true` when an active OS kill-on-close Job Object is enforcing child termination.
    pub fn is_active(&self) -> bool {
        matches!(self.status, ProcessGroupStatus::Active)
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

/// Builds an optional `swarm-runner doctor` check row from a [`ProcessGroupStatus`].
///
/// - [`ProcessGroupStatus::NotApplicable`]: returns `None` (no non-Windows noise in `doctor`).
/// - [`ProcessGroupStatus::Active`]: returns `Some(ToolCheck)` with `available: true`.
/// - [`ProcessGroupStatus::FailedOpen`]: returns `Some(ToolCheck)` with `available: false` and
///   the failure reason included in both `detail` (`doctor --json`) and `required_for` (human
///   `doctor` output).
pub fn job_object_doctor_check(status: &ProcessGroupStatus) -> Option<ToolCheck> {
    match status {
        ProcessGroupStatus::NotApplicable => None,
        ProcessGroupStatus::Active => Some(ToolCheck {
            tool: "win-job-object".to_owned(),
            available: true,
            required_for: "Windows kill-on-close Job Object for Hub child cleanup".to_owned(),
            detail: Some("active (JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)".to_owned()),
        }),
        ProcessGroupStatus::FailedOpen(reason) => Some(ToolCheck {
            tool: "win-job-object".to_owned(),
            available: false,
            required_for: format!(
                "Windows kill-on-close Job Object for Hub child cleanup — failed open: {reason}"
            ),
            detail: Some(format!("failed open: {reason}")),
        }),
    }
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
    fn job_object_doctor_check_maps_all_variants() {
        assert!(job_object_doctor_check(&ProcessGroupStatus::NotApplicable).is_none());

        let active = job_object_doctor_check(&ProcessGroupStatus::Active);
        assert!(active.as_ref().is_some_and(|c| c.available));

        let reason = "restricted parent job";
        let failed = job_object_doctor_check(&ProcessGroupStatus::FailedOpen(reason.to_owned()));
        let Some(failed) = failed else {
            unreachable!("FailedOpen must emit a ToolCheck");
        };
        assert!(!failed.available);
        assert!(failed.required_for.contains(reason));
        assert!(failed.detail.as_deref().is_some_and(|d| d.contains(reason)));
    }
}
