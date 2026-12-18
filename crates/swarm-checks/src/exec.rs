//! Subprocess execution under a time limit (null stdin, own process tree, the context's
//! sandbox policy), plus the private `0700` scratch directories scripts are materialized into.

use std::collections::{BTreeMap, VecDeque};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use swarm_core::baseline::{CommandFailure, build_failure_signature};
use swarm_core::gates::ProofKind;
use swarm_core::ports::{CheckOutcome, CheckStatus, tail};
use swarm_core::types::SandboxPolicy;
use swarm_sandbox::platform::{create_private_dir, create_runtime_scratch_dir};
use swarm_sandbox::{
    ManagedChild, SandboxError, TempProfileGuard, build_sandboxed_command_with_env, env_var_names,
};
use tokio::io::AsyncReadExt as _;

use crate::error::CheckError;
use crate::project_check::CheckContext;

/// How long to keep draining pipes after the child exits (a leaked grandchild may hold them).
const PIPE_GRACE: Duration = Duration::from_secs(2);
/// Bytes of combined output kept in a [`CheckOutcome::output_excerpt`].
const EXCERPT_BYTES: usize = 8 * 1024;
/// Per-pipe capture cap: the first and last `CAPTURE_HALF` bytes are kept (4 MiB in all).
const CAPTURE_HALF: usize = 2 * 1024 * 1024;

/// How a subprocess ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Exit {
    Code(i32),
    Signal,
    TimedOut,
    /// The program is not installed (not on `PATH` or at the given path).
    NotFound(String),
    /// The command could not be built, sandboxed, spawned or waited on.
    Error(String),
}

/// Exit, combined stdout+stderr and wall time of one subprocess.
#[derive(Debug, Clone)]
pub(crate) struct ExecResult {
    pub(crate) exit: Exit,
    pub(crate) output: String,
    pub(crate) duration_ms: u64,
    pub(crate) truncated: bool,
}

/// Runs `program args...` in `cwd` with `env`, stdin null, killing its whole process tree at
/// `timeout`, wrapped by [`build_sandboxed_command`] under `sandbox` (`Off` runs it directly).
pub(crate) async fn run_process(
    program: &str,
    args: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    sandbox: &SandboxPolicy,
    timeout: Duration,
) -> ExecResult {
    let start = Instant::now();
    let (exit, output, truncated) = match spawn(program, args, cwd, env, sandbox) {
        Ok(child) => wait_with_output(child, timeout).await,
        Err(SandboxError::ExecutableNotFound(program)) => (
            Exit::NotFound(format!("`{program}` is not installed or not on PATH")),
            String::new(),
            false,
        ),
        Err(err) => (Exit::Error(err.to_string()), String::new(), false),
    };
    ExecResult {
        exit,
        output,
        duration_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        truncated,
    }
}

/// A running check process plus the Seatbelt profile it was launched with: `sandbox-exec`
/// reads the profile after it starts, so the profile must outlive the whole process.
struct ExecChild {
    child: ManagedChild,
    _profile: Option<TempProfileGuard>,
}

fn spawn(
    program: &str,
    args: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    sandbox: &SandboxPolicy,
) -> Result<ExecChild, SandboxError> {
    let prepared = build_sandboxed_command_with_env(sandbox, program, args, cwd, env)?;
    let mut cmd = prepared.command;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // A freshly written script can briefly be "text file busy" on Linux while another thread
    // forks; retry a few times before giving up.
    let mut attempt = 0;
    let child = loop {
        match ManagedChild::spawn(&mut cmd) {
            Err(SandboxError::SpawnFailed(msg)) if msg.contains("busy") && attempt < 5 => {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
            other => break other?,
        }
    };
    Ok(ExecChild {
        child,
        _profile: prepared.profile_guard,
    })
}

async fn wait_with_output(mut exec: ExecChild, timeout: Duration) -> (Exit, String, bool) {
    let child = &mut exec.child;
    let stdout = drain(child.child_mut().stdout.take());
    let stderr = drain(child.child_mut().stderr.take());
    let exit = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(status)) => status.code().map_or(Exit::Signal, Exit::Code),
        Ok(Err(err)) => Exit::Error(err.to_string()),
        Err(_elapsed) => match child.terminate().await {
            Ok(()) => Exit::TimedOut,
            Err(err) => Exit::Error(format!("timed out and could not be killed: {err}")),
        },
    };
    let (mut output, out_trunc) = collect(stdout).await;
    // Keep line-anchored summaries on stderr (e.g. `test result:`) on a line of their own.
    if !output.is_empty() && !output.ends_with('\n') {
        output.push('\n');
    }
    let (err_text, err_trunc) = collect(stderr).await;
    output.push_str(&err_text);
    drop(exec);
    (exit, output, out_trunc || err_trunc)
}

/// Reads `pipe` to EOF keeping at most its first and last [`CAPTURE_HALF`] bytes.
fn drain<R>(pipe: Option<R>) -> tokio::task::JoinHandle<(Vec<u8>, bool)>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let (mut head, mut tail, mut dropped) = (Vec::new(), VecDeque::<u8>::new(), 0usize);
        let Some(mut pipe) = pipe else {
            return (head, false);
        };
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            let n = match pipe.read(&mut chunk).await {
                Ok(0) => break,
                Ok(n) => n,
                Err(err) => {
                    tracing::debug!(%err, "check output pipe closed with an error");
                    break;
                }
            };
            let mut data = chunk.get(..n).unwrap_or_default();
            let room = CAPTURE_HALF.saturating_sub(head.len()).min(data.len());
            head.extend_from_slice(data.get(..room).unwrap_or_default());
            data = data.get(room..).unwrap_or_default();
            tail.extend(data);
            let excess = tail.len().saturating_sub(CAPTURE_HALF);
            tail.drain(..excess);
            dropped = dropped.saturating_add(excess);
        }
        if dropped > 0 {
            head.extend_from_slice(format!("\n[... {dropped} bytes elided ...]\n").as_bytes());
        }
        head.extend(tail);
        (head, dropped > 0)
    })
}

async fn collect(mut task: tokio::task::JoinHandle<(Vec<u8>, bool)>) -> (String, bool) {
    if let Ok(Ok((bytes, truncated))) = tokio::time::timeout(PIPE_GRACE, &mut task).await {
        (String::from_utf8_lossy(&bytes).into_owned(), truncated)
    } else {
        // `ManagedChild::wait` already killed the group, so only a process that left it
        // (setsid) can still hold the pipe; its output is dropped.
        task.abort();
        (String::new(), true)
    }
}

/// The last [`EXCERPT_BYTES`] of `output` (cut on a char boundary), `None` when blank.
pub(crate) fn excerpt(output: &str) -> Option<String> {
    let trimmed = output.trim();
    (!trimmed.is_empty()).then(|| tail(trimmed, EXCERPT_BYTES).to_owned())
}

/// The output a check keeps from its `(passed, output)` parts: the failing ones' when any
/// failed (each getting a fair share of [`EXCERPT_BYTES`] so every failure stays visible),
/// else everything.
pub(crate) fn kept_output(parts: &[(bool, String)]) -> Option<String> {
    let any_failed = parts.iter().any(|(passed, _)| !passed);
    let shown: Vec<&str> = parts
        .iter()
        .filter(|(passed, _)| !(any_failed && *passed))
        .map(|(_, text)| text.trim())
        .filter(|text| !text.is_empty())
        .collect();
    if shown.is_empty() {
        return None;
    }
    if shown.len() == 1 {
        return excerpt(shown[0]);
    }
    let total_len: usize = shown.iter().map(|s| s.len() + 1).sum();
    if total_len <= EXCERPT_BYTES {
        return excerpt(&shown.join("\n"));
    }
    let share = (EXCERPT_BYTES / shown.len()).max(256);
    let clipped: Vec<&str> = shown.into_iter().map(|s| tail(s, share)).collect();
    excerpt(&clipped.join("\n"))
}

/// Jig/script exit-code contract: `0` pass, `2` missing tool, any other code fails; the rest
/// as [`command_status`].
pub(crate) fn script_status(exit: &Exit) -> CheckStatus {
    match exit {
        Exit::Code(2) => CheckStatus::MissingTool,
        other => command_status(other),
    }
}

/// Any check command: exit `0` passes, another code fails (the code's fault); a program that
/// is not installed is a missing tool; a signal, timeout or spawn error is an environment
/// failure. Every check maps its exit here, so none can turn a fault into a plain fail.
pub(crate) fn command_status(exit: &Exit) -> CheckStatus {
    match exit {
        Exit::Code(0) => CheckStatus::Passed,
        Exit::Code(_) => CheckStatus::Failed,
        Exit::NotFound(_) => CheckStatus::MissingTool,
        Exit::Signal | Exit::TimedOut | Exit::Error(_) => CheckStatus::EnvironmentFailure,
    }
}

/// Human-readable status word plus the exit detail.
pub(crate) fn describe(status: CheckStatus, exit: &Exit) -> String {
    let word = match status {
        CheckStatus::Passed => "passed",
        CheckStatus::Failed => "failed",
        CheckStatus::MissingTool => "missing tool",
        CheckStatus::EnvironmentFailure => "environment failure",
    };
    match exit {
        Exit::Code(code) => format!("{word} (exit {code})"),
        Exit::Signal => format!("{word} (killed by signal)"),
        Exit::TimedOut => format!("{word} (timed out and killed)"),
        Exit::NotFound(msg) | Exit::Error(msg) => format!("{word} ({msg})"),
    }
}

/// Env var passed only to trusted built-in jigs naming their private per-invocation report dir.
const REPORT_DIR_ENV: &str = "SWARM_CHECK_REPORT_DIR";
/// Maximum bytes read back from a built-in jig's out-of-band report file.
const MAX_REPORT_BYTES: u64 = 256 * 1024;

/// One script to materialize and run: a display label, its bytes, and whether it is a trusted
/// built-in jig permitted to emit an authenticated out-of-band structured failure report.
pub(crate) struct Script<'a> {
    pub(crate) label: &'a str,
    pub(crate) body: &'a [u8],
    pub(crate) trusted_report: bool,
}

/// Captured failure data for one script before signature assembly.
struct RawFailure {
    label: String,
    output: String,
    truncated: bool,
    structured_report: Option<String>,
}

/// Materializes each script into a private scratch dir and runs every one in
/// `ctx.worktree_path` with `args`, reporting every failure. Statuses aggregate with
/// [`CheckStatus::worst`].
pub(crate) async fn run_scripts(
    ctx: &CheckContext,
    kind: ProofKind,
    scripts: &[Script<'_>],
    args: &[String],
    env: &BTreeMap<String, String>,
) -> Result<CheckOutcome, CheckError> {
    let dir = ScratchDir::new("scripts")?;
    let mut status = CheckStatus::Passed;
    let (mut lines, mut parts, mut duration_ms) = (Vec::new(), Vec::new(), 0u64);
    let mut raw_failures: Vec<RawFailure> = Vec::new();
    for (idx, script) in scripts.iter().enumerate() {
        let path = dir.write(&format!("{idx}-script"), script.body, true)?;
        let report_channel = if script.trusted_report {
            let rdir = ScratchDir::writable("report")?;
            let nonce = uuid::Uuid::new_v4().simple().to_string();
            rdir.write("nonce", nonce.as_bytes(), false)?;
            Some((rdir, nonce))
        } else {
            None
        };
        let (spawn_env, spawn_sandbox) = match &report_channel {
            Some((rdir, _)) => {
                let mut e = env.clone();
                e.insert(
                    REPORT_DIR_ENV.to_owned(),
                    rdir.path().to_string_lossy().into_owned(),
                );
                (Some(e), Some(rdir.grant(&ctx.sandbox)))
            }
            None => (None, None),
        };
        let res = run_script(
            &path,
            args,
            ctx,
            spawn_env.as_ref().unwrap_or(env),
            spawn_sandbox.as_ref().unwrap_or(&ctx.sandbox),
        )
        .await;
        let one = script_status(&res.exit);
        duration_ms = duration_ms.saturating_add(res.duration_ms);
        lines.push(format!("{}: {}", script.label, describe(one, &res.exit)));
        if one != CheckStatus::Passed {
            let (structured_report, tampered) = match &report_channel {
                Some((rdir, nonce)) => read_authenticated_report(rdir.path(), nonce),
                None => (None, false),
            };
            raw_failures.push(RawFailure {
                label: script.label.to_owned(),
                output: res.output.clone(),
                truncated: res.truncated || tampered,
                structured_report,
            });
        }
        let shown = format!("== {} ==\n{}", script.label, res.output.trim());
        parts.push((one == CheckStatus::Passed, shown));
        status = status.worst(one);
    }
    let summary = lines.join("; ");
    let output = kept_output(&parts);
    let failure_signature = (status == CheckStatus::Failed).then(|| {
        let refs: Vec<CommandFailure<'_>> = raw_failures
            .iter()
            .map(|f| CommandFailure {
                label: &f.label,
                output: &f.output,
                truncated: f.truncated,
                structured_report: f.structured_report.as_deref(),
            })
            .collect();
        build_failure_signature(&kind, &refs)
    });
    let mut outcome = ctx.outcome_with_env(
        kind,
        status,
        summary,
        output,
        duration_ms,
        env_var_names(env),
    );
    outcome.failure_signature = failure_signature;
    Ok(outcome)
}

/// Reads `<dir>/report` and accepts its body only when its first line matches `nonce:<expected>`.
/// Returns `(Some(body), false)` when authenticated, `(None, false)` when no report file was
/// written, or `(None, true)` when a report file exists but is oversized, unreadable, or carries
/// a missing/wrong nonce (fail closed).
fn read_authenticated_report(dir: &Path, expected_nonce: &str) -> (Option<String>, bool) {
    let report_path = dir.join("report");
    let meta = match std::fs::symlink_metadata(&report_path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return (None, false),
        Err(_) => return (None, true),
    };
    if !meta.is_file() || meta.len() > MAX_REPORT_BYTES {
        return (None, true);
    }
    let Ok(text) = std::fs::read_to_string(&report_path) else {
        return (None, true);
    };
    let expected_header = format!("nonce:{expected_nonce}");
    let Some((first, rest)) = text.split_once('\n') else {
        return (None, true);
    };
    if first.trim_end_matches('\r') != expected_header {
        return (None, true);
    }
    (Some(rest.to_owned()), false)
}

async fn run_script(
    path: &Path,
    args: &[String],
    ctx: &CheckContext,
    env: &BTreeMap<String, String>,
    sandbox: &SandboxPolicy,
) -> ExecResult {
    let script = path.to_string_lossy().into_owned();
    let (program, full_args) = if cfg!(windows) {
        let mut with_script = vec![script];
        with_script.extend_from_slice(args);
        ("sh".to_owned(), with_script)
    } else {
        (script, args.to_vec())
    };
    run_process(
        &program,
        &full_args,
        &ctx.worktree_path,
        env,
        sandbox,
        ctx.timeout,
    )
    .await
}

/// A fresh, private (`0700` on Unix) directory removed on drop.
#[derive(Debug)]
pub(crate) struct ScratchDir(PathBuf);

impl ScratchDir {
    /// Hub-owned scratch under `<hub_home>/runtime-scratch`: sandboxed checks can read and
    /// run what is written here (scripts loaded from the immutable base commit) but never
    /// modify it, unlike a worktree a builder controls or the shared temp dir.
    pub(crate) fn new(tag: &str) -> std::io::Result<Self> {
        create_runtime_scratch_dir(&format!("swarm-checks-{tag}")).map(Self)
    }

    /// A private dir in the system temp dir for a check's own output; grant it with
    /// [`Self::grant`] so a sandboxed check (and Linux `bwrap`, which hides `/tmp`) can write it.
    pub(crate) fn writable(tag: &str) -> std::io::Result<Self> {
        create_private_dir(&std::env::temp_dir(), &format!("swarm-checks-{tag}")).map(Self)
    }

    /// `policy` plus this directory as an extra writable cache.
    pub(crate) fn grant(&self, policy: &SandboxPolicy) -> SandboxPolicy {
        let mut granted = policy.clone();
        granted
            .extra_writable_caches
            .push(self.0.to_string_lossy().into_owned());
        granted
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }

    /// Writes a new file `name` (`0700` when `executable`, else `0600` on Unix).
    pub(crate) fn write(
        &self,
        name: &str,
        body: &[u8],
        executable: bool,
    ) -> std::io::Result<PathBuf> {
        let path = self.0.join(name);
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, if executable { 0o700 } else { 0o600 });
        #[cfg(not(unix))]
        let _ = executable;
        let mut file = opts.open(&path)?;
        file.write_all(body)?;
        file.sync_all()?;
        Ok(path)
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_dir_all(&self.0) {
            tracing::debug!(%err, path = %self.0.display(), "could not remove check scratch dir");
        }
    }
}
