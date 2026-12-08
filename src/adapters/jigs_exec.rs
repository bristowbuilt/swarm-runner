use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use crate::adapters::config::{CacheConfig, ProjectConfig};
use crate::adapters::jigs::{CheckStatus, JigStepReport};
use crate::adapters::packs_loader::PacksLoader;
use crate::adapters::worktree_cache;
use crate::core::check_mode::CheckMode;

/// Default time limit for one check command; a deadlocked test must not hold a worker forever.
const DEFAULT_CHECK_TIMEOUT_SECS: u64 = 30 * 60;
/// `exit_code` of a check step that was killed at its time limit (real exit codes are 0..=255).
pub(crate) const CHECK_TIMED_OUT_EXIT: i32 = -1;

/// Time limit for one check command; `SWARM_CHECK_TIMEOUT_SECS` overrides it (`0` disables).
pub(crate) fn check_timeout() -> Option<Duration> {
    let secs = std::env::var("SWARM_CHECK_TIMEOUT_SECS")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_CHECK_TIMEOUT_SECS);
    (secs > 0).then(|| Duration::from_secs(secs))
}

/// Whether a check gets its own process group, so the time limit can kill everything it started.
/// Not when a person runs it from a terminal: a process group of its own is outside the
/// terminal's foreground group, and Ctrl-C would leave the check and its `cargo` running.
fn check_gets_own_group() -> bool {
    !std::io::IsTerminal::is_terminal(&std::io::stdin())
}

/// Like [`Command::output`], but kills the command once `limit` passes and returns `Ok(None)`.
/// With `own_group` the command runs in its own process group and everything it started is
/// killed with it; without, only the command itself is.
fn output_within(
    cmd: &mut Command,
    limit: Option<Duration>,
    own_group: bool,
) -> std::io::Result<Option<Output>> {
    let Some(limit) = limit else {
        return cmd.output().map(Some);
    };
    #[cfg(unix)]
    if own_group {
        std::os::unix::process::CommandExt::process_group(cmd, 0);
    }
    #[cfg(not(unix))]
    let _ = own_group;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(Output {
                status,
                stdout: stdout.join().unwrap_or_default(),
                stderr: stderr.join().unwrap_or_default(),
            }));
        }
        if Instant::now() >= deadline {
            // Kill the whole group so a test binary started by the script dies with it. The
            // pipe readers end once it is gone.
            #[cfg(unix)]
            if own_group {
                let _ = Command::new("kill")
                    .args(["-s", "KILL", "--", &format!("-{}", child.id())])
                    .status();
            }
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Runs `command` with `sh -c` in `dir`, with the same shared build cache a check gets;
/// `Ok(None)` when it was killed at `limit`.
pub(crate) fn run_shell_within_limit(
    command: &str,
    dir: &Path,
    cache: &CacheConfig,
    limit: Option<Duration>,
) -> std::io::Result<Option<Output>> {
    let dir = JigStepReport::normalize_jig_target_root(dir);
    let mut cmd = Command::new(crate::adapters::platform::shell_program());
    cmd.arg("-c").arg(command).current_dir(&dir);
    crate::adapters::platform::apply_windows_shell_env(&mut cmd);
    crate::adapters::platform::configure_background_command(&mut cmd);
    worktree_cache::apply_build_cache_env(&mut cmd, Some(cache), &dir);
    output_within(&mut cmd, limit, check_gets_own_group())
}

pub(crate) fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    })
}

fn timed_out_step(name: String, limit: Option<Duration>) -> JigStepReport {
    JigStepReport {
        name,
        status: CheckStatus::CodeFailure,
        exit_code: CHECK_TIMED_OUT_EXIT,
        output: format!(
            "check timed out after {}s and was killed (SWARM_CHECK_TIMEOUT_SECS)",
            limit.unwrap_or_default().as_secs()
        ),
    }
}

impl JigStepReport {
    /// Normalizes a jig target root path by stripping any Windows `\\?\<drive>:\` verbatim
    /// disk prefix while preserving `\\?\UNC\...` and Unix paths intact.
    pub fn normalize_jig_target_root(target: &Path) -> PathBuf {
        let Some(raw) = target.to_str() else {
            return target.to_path_buf();
        };
        match raw.strip_prefix(r"\\?\") {
            Some(rest)
                if rest.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
                    && rest.as_bytes().get(1) == Some(&b':') =>
            {
                PathBuf::from(rest)
            }
            _ => target.to_path_buf(),
        }
    }

    /// Classifies a completed jig process `(exit_code, combined_output)` into [`CheckStatus`],
    /// reporting root-path / harness faults loudly as [`CheckStatus::CodeFailure`] rather than
    /// downgrading them to [`CheckStatus::MissingTool`].
    pub fn classify_jig_exit(exit_code: i32, combined_output: &str) -> CheckStatus {
        match exit_code {
            0 => CheckStatus::Pass,
            2 => {
                let lower = combined_output.to_ascii_lowercase();
                let is_harness_fault = lower.contains("target directory")
                    || lower.contains("does not exist")
                    || lower.contains("does not resolve")
                    || lower.contains("invalid --mode")
                    || lower.contains("usage:");
                let is_missing_tool = lower.contains("missing required")
                    || lower.contains("not installed")
                    || lower.contains("command not found");
                if is_missing_tool && !is_harness_fault {
                    CheckStatus::MissingTool
                } else {
                    CheckStatus::CodeFailure
                }
            }
            _ => CheckStatus::CodeFailure,
        }
    }

    /// Classifies a jig spawn failure into a [`JigStepReport`], reporting harness/root-path
    /// faults loudly as [`CheckStatus::CodeFailure`] and reserving [`CheckStatus::MissingTool`]
    /// for genuinely missing shell/tool executables.
    pub fn from_jig_launch_error(
        step_name: String,
        target: &Path,
        err_kind: std::io::ErrorKind,
        err_detail: &str,
    ) -> Self {
        let normalized = Self::normalize_jig_target_root(target);
        if !normalized.is_dir() {
            return Self {
                name: step_name,
                status: CheckStatus::CodeFailure,
                exit_code: 1,
                output: format!(
                    "jig harness fault: target directory '{}' does not exist or is not accessible ({err_detail})",
                    normalized.display()
                ),
            };
        }
        if err_kind == std::io::ErrorKind::NotFound {
            return Self {
                name: step_name,
                status: CheckStatus::MissingTool,
                exit_code: 2,
                output: format!("failed to launch jig shell/tool: {err_detail}"),
            };
        }
        Self {
            name: step_name,
            status: CheckStatus::CodeFailure,
            exit_code: 1,
            output: format!(
                "jig harness launch fault for '{}': {err_detail}",
                normalized.display()
            ),
        }
    }
}

/// Executes configured jig scripts (in parallel when multiple jigs are active) and oracle commands
/// with `SWARM_CHECK_MODE` + `--mode` and optional shared build-cache environment variables.
pub(super) fn run_configured_jigs(
    target: &Path,
    config: &ProjectConfig,
    packs: &PacksLoader,
    base_sha: Option<&str>,
    mode: CheckMode,
) -> Vec<JigStepReport> {
    let normalized_target = JigStepReport::normalize_jig_target_root(target);
    let target = normalized_target.as_path();
    let resolved_jigs: Vec<(&str, PathBuf)> = config
        .project
        .jigs
        .iter()
        .filter_map(|name| {
            packs
                .resolve_jig_check_script(target, &config.oracle.extra_jig_dirs, name)
                .map(|script| (name.as_str(), script))
        })
        .collect();

    let mut steps = if resolved_jigs.len() > 1 {
        std::thread::scope(|scope| {
            let handles: Vec<_> = resolved_jigs
                .iter()
                .map(|(jig_name, script)| {
                    scope.spawn(move || {
                        execute_jig_script(jig_name, script, target, base_sha, mode, config)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join().unwrap_or_else(|_| JigStepReport {
                        name: "jig:panic".to_owned(),
                        status: CheckStatus::CodeFailure,
                        exit_code: 1,
                        output: "jig worker thread panicked".to_owned(),
                    })
                })
                .collect::<Vec<_>>()
        })
    } else {
        resolved_jigs
            .iter()
            .map(|(jig_name, script)| {
                execute_jig_script(jig_name, script, target, base_sha, mode, config)
            })
            .collect()
    };

    for cmd_str in &config.oracle.extra_checks {
        steps.push(execute_shell_check("oracle", cmd_str, target, mode, config));
    }

    steps
}

fn execute_jig_script(
    jig_name: &str,
    script: &Path,
    target: &Path,
    base_sha: Option<&str>,
    mode: CheckMode,
    config: &ProjectConfig,
) -> JigStepReport {
    let step_name = format!("jig:{jig_name}");
    let target = JigStepReport::normalize_jig_target_root(target);
    if !target.is_dir() {
        return JigStepReport {
            name: step_name,
            status: CheckStatus::CodeFailure,
            exit_code: 1,
            output: format!(
                "jig harness fault: target directory '{}' does not exist",
                target.display()
            ),
        };
    }

    let mut cmd = Command::new(crate::adapters::platform::shell_program());
    cmd.arg(script);
    cmd.arg("--mode").arg(mode.as_str());
    if let Some(sha) = base_sha {
        cmd.arg("--base").arg(sha);
    }
    cmd.arg(&target);
    cmd.env("SWARM_CHECK_MODE", mode.as_str());
    worktree_cache::apply_build_cache_env(&mut cmd, Some(&config.cache), &target);

    let limit = check_timeout();
    match output_within(&mut cmd, limit, check_gets_own_group()) {
        Ok(None) => timed_out_step(step_name, limit),
        Ok(Some(out)) => {
            let code = out.status.code().unwrap_or(1);
            let combined = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            JigStepReport {
                name: step_name,
                status: JigStepReport::classify_jig_exit(code, &combined),
                exit_code: code,
                output: truncate_lines(&combined, 60),
            }
        }
        Err(err) => {
            JigStepReport::from_jig_launch_error(step_name, &target, err.kind(), &err.to_string())
        }
    }
}

fn execute_shell_check(
    label: &str,
    command: &str,
    target: &Path,
    mode: CheckMode,
    config: &ProjectConfig,
) -> JigStepReport {
    let step_name = format!("{label}:{command}");
    let target = JigStepReport::normalize_jig_target_root(target);
    if !target.is_dir() {
        return JigStepReport {
            name: step_name,
            status: CheckStatus::CodeFailure,
            exit_code: 1,
            output: format!(
                "jig harness fault: target directory '{}' does not exist",
                target.display()
            ),
        };
    }

    let mut cmd = Command::new(crate::adapters::platform::shell_program());
    cmd.arg("-c")
        .arg(command)
        .current_dir(&target)
        .env("SWARM_CHECK_MODE", mode.as_str());
    worktree_cache::apply_build_cache_env(&mut cmd, Some(&config.cache), &target);

    let limit = check_timeout();
    match output_within(&mut cmd, limit, check_gets_own_group()) {
        Ok(None) => timed_out_step(step_name, limit),
        Ok(Some(out)) => {
            let code = out.status.code().unwrap_or(1);
            let combined = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            JigStepReport {
                name: step_name,
                status: JigStepReport::classify_jig_exit(code, &combined),
                exit_code: code,
                output: truncate_lines(&combined, 60),
            }
        }
        Err(err) => {
            JigStepReport::from_jig_launch_error(step_name, &target, err.kind(), &err.to_string())
        }
    }
}

fn truncate_lines(text: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= max_lines {
        return text.trim().to_owned();
    }
    format!(
        "{}\n... ({} more lines)",
        lines[..max_lines].join("\n"),
        lines.len() - max_lines
    )
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used, reason = "unit tests assert invariants directly")]
mod tests {
    use std::process::Command;
    use std::time::{Duration, Instant};

    use super::output_within;

    #[test]
    fn check_command_is_killed_at_its_time_limit() {
        let start = Instant::now();
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("child.pid");
        let mut cmd = Command::new(crate::adapters::platform::shell_program());
        // The script starts a child that also outlives the limit; both must go.
        cmd.args([
            "-c",
            "sleep 60 & echo $! > \"$PID_FILE\"; sleep 60; echo finished",
        ])
        .env("PID_FILE", &pid_file);
        let out = output_within(&mut cmd, Some(Duration::from_millis(300)), true).unwrap();
        assert!(
            out.is_none(),
            "a check past its limit is reported as timed out"
        );
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "the hung check was killed: {:?}",
            start.elapsed()
        );
        let child = std::fs::read_to_string(&pid_file).unwrap();
        let child = child.trim();
        assert!(
            child.parse::<u32>().is_ok(),
            "child pid recorded: {child:?}"
        );
        let alive = || {
            Command::new("kill")
                .args(["-0", child])
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap()
                .success()
        };
        while alive() && start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!alive(), "the script's own child was killed with it");
    }

    #[test]
    fn check_command_within_its_limit_returns_its_output() {
        let mut cmd = Command::new(crate::adapters::platform::shell_program());
        cmd.args(["-c", "echo out; echo err >&2; exit 3"]);
        let out = output_within(&mut cmd, Some(Duration::from_secs(60)), true)
            .unwrap()
            .unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "out\n");
        assert_eq!(String::from_utf8_lossy(&out.stderr), "err\n");
    }
}
