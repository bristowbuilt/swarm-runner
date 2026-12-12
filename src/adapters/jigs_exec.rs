use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use crate::adapters::config::{CacheConfig, ProjectConfig};
use crate::adapters::jigs::{CheckStatus, JigStepReport};
use crate::adapters::packs_loader::PacksLoader;
use crate::adapters::platform::win_compat::strip_verbatim_disk_prefix;
use crate::adapters::worktree_cache;
use crate::core::check_cache::{ResolvedJigIdentity, content_digest, selected_jigs_signature};
use crate::core::check_mode::{
    CheckMode, JigSpec, is_host_cache_permission_error, select_jigs_for_diff_with_policy,
};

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
    let dir = strip_verbatim_disk_prefix(dir.to_path_buf());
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

fn timed_out_step(
    name: String,
    limit: Option<Duration>,
    duration_ms: Option<u64>,
) -> JigStepReport {
    JigStepReport {
        name,
        status: CheckStatus::CodeFailure,
        exit_code: CHECK_TIMED_OUT_EXIT,
        output: format!(
            "check timed out after {}s and was killed (SWARM_CHECK_TIMEOUT_SECS)",
            limit.unwrap_or_default().as_secs()
        ),
        duration_ms,
    }
}

fn classify_jig_exit(exit_code: i32) -> CheckStatus {
    match exit_code {
        0 => CheckStatus::Pass,
        2 => CheckStatus::MissingTool,
        _ => CheckStatus::CodeFailure,
    }
}

/// Classifies a completed jig/shell check from its exit code and combined stdout/stderr output.
///
/// Host filesystem/cache permission failures (`NSCocoaErrorDomain Code=513`, `Permission denied`
/// on `DerivedData`/build caches) on non-zero exits are routed as [`CheckStatus::EnvironmentFailure`]
/// (never [`CheckStatus::CodeFailure`]); exit `0` always yields [`CheckStatus::Pass`].
pub fn classify_jig_outcome(exit_code: i32, output: &str) -> CheckStatus {
    if exit_code == 0 {
        return CheckStatus::Pass;
    }
    if is_host_cache_permission_error(output) {
        return CheckStatus::EnvironmentFailure;
    }
    classify_jig_exit(exit_code)
}

impl JigStepReport {
    /// Classifies a jig spawn failure into a [`JigStepReport`], reporting harness/root-path
    /// faults loudly as [`CheckStatus::CodeFailure`] and reserving [`CheckStatus::MissingTool`]
    /// for genuinely missing shell/tool executables.
    pub fn from_jig_launch_error(
        step_name: String,
        target: &Path,
        err_kind: std::io::ErrorKind,
        err_detail: &str,
    ) -> Self {
        if err_kind == std::io::ErrorKind::NotFound {
            return Self {
                name: step_name,
                status: CheckStatus::MissingTool,
                exit_code: 2,
                output: format!("failed to launch jig shell/tool: {err_detail}"),
                duration_ms: None,
            };
        }
        Self {
            name: step_name,
            status: CheckStatus::CodeFailure,
            exit_code: 1,
            output: format!(
                "jig harness launch fault for '{}': {err_detail}",
                target.display()
            ),
            duration_ms: None,
        }
    }
}

fn code_failure_step(name: String, output: String) -> JigStepReport {
    JigStepReport {
        name,
        status: CheckStatus::CodeFailure,
        exit_code: 1,
        output,
        duration_ms: None,
    }
}

#[derive(Clone)]
enum PlannedJig {
    Error(JigStepReport),
    Run {
        step_name: String,
        script: PathBuf,
        jig_target: PathBuf,
    },
}

/// Resolved jig execution plan together with its canonical `selected_jigs_sig`, computed directly
/// from the exact script paths returned by [`PacksLoader::resolve_jig_check_script`].
#[derive(Clone)]
pub(crate) struct JigExecutionPlan {
    normalized_target: PathBuf,
    planned: Vec<PlannedJig>,
    pub(crate) selected_jigs_sig: String,
}

#[derive(Clone, Copy)]
struct JigExecCtx<'a> {
    repo_root: &'a Path,
    base_sha: Option<&'a str>,
    mode: CheckMode,
    config: &'a ProjectConfig,
    builtin_jigs_root: Option<&'a Path>,
}

/// Resolves the active jigs for `changed_files`, computes each resolved script's content digest
/// from `PacksLoader::resolve_jig_check_script`'s returned path, and builds the executable plan.
pub(crate) fn prepare_jig_execution_plan(
    target: &Path,
    config: &ProjectConfig,
    packs: &PacksLoader,
    changed_files: Option<&[String]>,
    force: bool,
) -> JigExecutionPlan {
    let normalized_target = strip_verbatim_disk_prefix(target.to_path_buf());
    let target = normalized_target.as_path();
    let selected_jigs =
        select_jigs_for_diff_with_policy(&config.project.jigs, changed_files, force);
    let mut planned = Vec::with_capacity(selected_jigs.len());
    let mut identities = Vec::with_capacity(selected_jigs.len());

    for jig in &selected_jigs {
        let step_name = jig.step_name();
        let resolved_script =
            packs.resolve_jig_check_script(target, &config.oracle.extra_jig_dirs, &jig.kind);
        let script_digest = resolved_script
            .as_deref()
            .and_then(|script_path| std::fs::read(script_path).ok())
            .map(|bytes| content_digest(&bytes));
        identities.push(ResolvedJigIdentity {
            spec: jig.clone(),
            script_digest,
        });

        if let Err(err) = jig.validate() {
            planned.push(PlannedJig::Error(code_failure_step(
                step_name,
                format!("invalid jig configuration: {err}"),
            )));
            continue;
        }
        let jig_target = match &jig.dir {
            Some(dir) => dir
                .split('/')
                .fold(target.to_path_buf(), |path, seg| path.join(seg)),
            None => target.to_path_buf(),
        };
        if let Some(dir) = &jig.dir
            && !jig_target.is_dir()
        {
            planned.push(PlannedJig::Error(code_failure_step(
                step_name,
                format!(
                    "sub-package jig directory '{dir}' ('{}') does not exist",
                    jig_target.display()
                ),
            )));
            continue;
        }
        if let Some(script) = resolved_script {
            planned.push(PlannedJig::Run {
                step_name,
                script,
                jig_target,
            });
        }
    }

    let selected_jigs_sig = selected_jigs_signature(&identities, &config.oracle.extra_checks);
    JigExecutionPlan {
        normalized_target,
        planned,
        selected_jigs_sig,
    }
}

/// Executes a previously prepared [`JigExecutionPlan`] (in parallel when multiple jigs are active)
/// plus configured `oracle.extra_checks`.
pub(crate) fn run_planned_jigs(
    config: &ProjectConfig,
    packs: &PacksLoader,
    base_sha: Option<&str>,
    mode: CheckMode,
    plan: &JigExecutionPlan,
) -> Vec<JigStepReport> {
    let target = plan.normalized_target.as_path();
    if !target.is_dir()
        && (!config.project.jigs.is_empty() || !config.oracle.extra_checks.is_empty())
    {
        let name = config
            .project
            .jigs
            .first()
            .map_or_else(|| "oracle".to_owned(), JigSpec::step_name);
        return vec![code_failure_step(
            name,
            format!(
                "jig harness fault: target directory '{}' does not exist",
                target.display()
            ),
        )];
    }

    let planned = plan.planned.clone();

    let runnable_count = planned
        .iter()
        .filter(|p| matches!(p, PlannedJig::Run { .. }))
        .count();
    let builtin_jigs_root = if runnable_count > 0 || !config.oracle.extra_checks.is_empty() {
        packs.builtin_jigs_root()
    } else {
        None
    };
    let ctx = JigExecCtx {
        repo_root: target,
        base_sha,
        mode,
        config,
        builtin_jigs_root: builtin_jigs_root.as_deref(),
    };

    let mut steps: Vec<JigStepReport> = if runnable_count > 1 {
        std::thread::scope(|scope| {
            let handles: Vec<_> = planned
                .into_iter()
                .map(|item| match item {
                    PlannedJig::Error(report) => Err(report),
                    PlannedJig::Run {
                        step_name,
                        script,
                        jig_target,
                    } => Ok(scope
                        .spawn(move || execute_jig_script(step_name, &script, &jig_target, ctx))),
                })
                .collect();
            handles
                .into_iter()
                .map(|item| match item {
                    Err(report) => report,
                    Ok(h) => h.join().unwrap_or_else(|_| {
                        code_failure_step(
                            "jig:panic".to_owned(),
                            "jig worker thread panicked".to_owned(),
                        )
                    }),
                })
                .collect()
        })
    } else {
        planned
            .into_iter()
            .map(|item| match item {
                PlannedJig::Error(report) => report,
                PlannedJig::Run {
                    step_name,
                    script,
                    jig_target,
                } => execute_jig_script(step_name, &script, &jig_target, ctx),
            })
            .collect()
    };

    for cmd_str in &config.oracle.extra_checks {
        steps.push(execute_shell_check(
            "oracle",
            cmd_str,
            target,
            mode,
            config,
            ctx.builtin_jigs_root,
        ));
    }

    steps
}

/// Executes configured jig scripts (in parallel when multiple jigs are active) and oracle commands
/// with `SWARM_CHECK_MODE` + `--mode` and optional shared build-cache environment variables.
pub(super) fn run_configured_jigs(
    target: &Path,
    config: &ProjectConfig,
    packs: &PacksLoader,
    base_sha: Option<&str>,
    changed_files: Option<&[String]>,
    mode: CheckMode,
    force: bool,
) -> Vec<JigStepReport> {
    let plan = prepare_jig_execution_plan(target, config, packs, changed_files, force);
    run_planned_jigs(config, packs, base_sha, mode, &plan)
}

fn execute_jig_script(
    step_name: String,
    script: &Path,
    jig_target: &Path,
    ctx: JigExecCtx<'_>,
) -> JigStepReport {
    let mut cmd = Command::new(crate::adapters::platform::shell_program());
    cmd.arg(script);
    cmd.arg("--mode").arg(ctx.mode.as_str());
    if let Some(sha) = ctx.base_sha {
        cmd.arg("--base").arg(sha);
    }
    cmd.arg(jig_target);
    cmd.env("SWARM_CHECK_MODE", ctx.mode.as_str());
    if let Some(builtin_dir) = ctx.builtin_jigs_root {
        cmd.env("SWARM_BUILTIN_JIG_DIR", builtin_dir);
    }
    crate::adapters::platform::apply_windows_shell_env(&mut cmd);
    worktree_cache::apply_build_cache_env(&mut cmd, Some(&ctx.config.cache), ctx.repo_root);

    let limit = check_timeout();
    let started = Instant::now();
    match output_within(&mut cmd, limit, check_gets_own_group()) {
        Ok(None) => {
            let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            timed_out_step(step_name, limit, Some(elapsed_ms))
        }
        Ok(Some(out)) => {
            let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let code = out.status.code().unwrap_or(1);
            let combined = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            JigStepReport {
                name: step_name,
                status: classify_jig_outcome(code, &combined),
                exit_code: code,
                output: truncate_lines(&combined, 60),
                duration_ms: Some(elapsed_ms),
            }
        }
        Err(err) => JigStepReport::from_jig_launch_error(
            step_name,
            jig_target,
            err.kind(),
            &err.to_string(),
        ),
    }
}

fn execute_shell_check(
    label: &str,
    command: &str,
    target: &Path,
    mode: CheckMode,
    config: &ProjectConfig,
    builtin_jigs_root: Option<&Path>,
) -> JigStepReport {
    let step_name = format!("{label}:{command}");

    let mut cmd = Command::new(crate::adapters::platform::shell_program());
    cmd.arg("-c")
        .arg(command)
        .current_dir(target)
        .env("SWARM_CHECK_MODE", mode.as_str());
    if let Some(builtin_dir) = builtin_jigs_root {
        cmd.env("SWARM_BUILTIN_JIG_DIR", builtin_dir);
    }
    crate::adapters::platform::apply_windows_shell_env(&mut cmd);
    worktree_cache::apply_build_cache_env(&mut cmd, Some(&config.cache), target);

    let limit = check_timeout();
    let started = Instant::now();
    match output_within(&mut cmd, limit, check_gets_own_group()) {
        Ok(None) => {
            let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            timed_out_step(step_name, limit, Some(elapsed_ms))
        }
        Ok(Some(out)) => {
            let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let code = out.status.code().unwrap_or(1);
            let combined = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            JigStepReport {
                name: step_name,
                status: classify_jig_outcome(code, &combined),
                exit_code: code,
                output: truncate_lines(&combined, 60),
                duration_ms: Some(elapsed_ms),
            }
        }
        Err(err) => {
            JigStepReport::from_jig_launch_error(step_name, target, err.kind(), &err.to_string())
        }
    }
}

fn truncate_lines(text: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= max_lines {
        return text.trim().to_owned();
    }
    let omitted = lines.len() - max_lines;
    format!(
        "... ({omitted} earlier lines omitted)\n{}",
        lines[omitted..].join("\n"),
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
