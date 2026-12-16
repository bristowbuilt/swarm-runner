//! Subprocess execution under a time limit (null stdin, own process tree, optional sandbox),
//! plus the private `0700` scratch directory scripts are materialized into before they run.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use swarm_core::gates::ProofKind;
use swarm_core::ports::{CheckOutcome, CheckStatus};
use swarm_core::types::SandboxPolicy;
use swarm_sandbox::platform::{command_with_path, resolve_executable};
use swarm_sandbox::{ManagedChild, SandboxError, build_sandboxed_command};
use tokio::io::AsyncReadExt as _;

use crate::error::CheckError;
use crate::project_check::CheckContext;

/// How long to keep draining pipes after the child exits (a leaked grandchild may hold them).
const PIPE_GRACE: Duration = Duration::from_secs(2);
/// Bytes of combined output kept in a [`CheckOutcome::output_excerpt`].
const EXCERPT_BYTES: usize = 8 * 1024;

/// How a subprocess ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Exit {
    Code(i32),
    Signal,
    TimedOut,
    /// The command could not be built, sandboxed, spawned or waited on.
    Error(String),
}

/// Exit, combined stdout+stderr and wall time of one subprocess.
#[derive(Debug, Clone)]
pub(crate) struct ExecResult {
    pub(crate) exit: Exit,
    pub(crate) output: String,
    pub(crate) duration_ms: u64,
}

/// Runs `program args...` in `cwd` with `env`, stdin null, killing its whole process tree at
/// `timeout`. With `sandbox`, the command is wrapped by [`build_sandboxed_command`].
pub(crate) async fn run_process(
    program: &str,
    args: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    sandbox: Option<&SandboxPolicy>,
    timeout: Duration,
) -> ExecResult {
    let start = Instant::now();
    let (exit, output) = match spawn(program, args, cwd, env, sandbox) {
        Ok(child) => wait_with_output(child, timeout).await,
        Err(err) => (Exit::Error(err.to_string()), String::new()),
    };
    ExecResult {
        exit,
        output,
        duration_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
    }
}

fn spawn(
    program: &str,
    args: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    sandbox: Option<&SandboxPolicy>,
) -> Result<ManagedChild, SandboxError> {
    let (mut cmd, guard) = if let Some(policy) = sandbox {
        let prepared = build_sandboxed_command(policy, program, args, cwd, env)?;
        (prepared.command, prepared.profile_guard)
    } else {
        let resolved = resolve_executable(program)
            .ok_or_else(|| SandboxError::ExecutableNotFound(program.to_owned()))?;
        let mut cmd = command_with_path(&resolved.to_string_lossy());
        cmd.args(args).current_dir(cwd).envs(env);
        (cmd, None)
    };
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
            other => break other,
        }
    };
    drop(guard);
    child
}

async fn wait_with_output(mut child: ManagedChild, timeout: Duration) -> (Exit, String) {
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
    let mut output = collect(stdout).await;
    output.push_str(&collect(stderr).await);
    (exit, output)
}

fn drain<R>(pipe: Option<R>) -> tokio::task::JoinHandle<Vec<u8>>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(mut pipe) = pipe
            && let Err(err) = pipe.read_to_end(&mut buf).await
        {
            tracing::debug!(%err, "check output pipe closed with an error");
        }
        buf
    })
}

async fn collect(mut task: tokio::task::JoinHandle<Vec<u8>>) -> String {
    if let Ok(Ok(bytes)) = tokio::time::timeout(PIPE_GRACE, &mut task).await {
        String::from_utf8_lossy(&bytes).into_owned()
    } else {
        // ponytail: a daemon still holding the pipe loses its output; kill the group after
        // exit if that ever matters.
        task.abort();
        String::new()
    }
}

/// The last [`EXCERPT_BYTES`] of `output` (cut on a char boundary), `None` when blank.
pub(crate) fn excerpt(output: &str) -> Option<String> {
    let trimmed = output.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut cut = trimmed.len().saturating_sub(EXCERPT_BYTES);
    while !trimmed.is_char_boundary(cut) {
        cut += 1;
    }
    Some(trimmed.get(cut..).unwrap_or(trimmed).to_owned())
}

/// Jig/script exit-code contract: `0` pass, `2` missing tool, any other code fails; a signal,
/// timeout or spawn error is an environment failure.
pub(crate) fn script_status(exit: &Exit) -> CheckStatus {
    match exit {
        Exit::Code(0) => CheckStatus::Passed,
        Exit::Code(2) => CheckStatus::MissingTool,
        Exit::Code(_) => CheckStatus::Failed,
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
        Exit::Error(msg) => format!("{word} ({msg})"),
    }
}

/// The more severe of two statuses: `Failed` > `MissingTool` > `EnvironmentFailure` > `Passed`.
pub(crate) fn worst(a: CheckStatus, b: CheckStatus) -> CheckStatus {
    let rank = |s: CheckStatus| match s {
        CheckStatus::Passed => 0,
        CheckStatus::EnvironmentFailure => 1,
        CheckStatus::MissingTool => 2,
        CheckStatus::Failed => 3,
    };
    if rank(b) > rank(a) { b } else { a }
}

/// One script to materialize and run: a display label and its bytes.
pub(crate) struct Script<'a> {
    pub(crate) label: &'a str,
    pub(crate) body: &'a [u8],
}

/// Materializes each script into a private scratch dir and runs it in `ctx.worktree_path` with
/// `args`, stopping at the first `Failed`. Statuses aggregate with [`worst`].
pub(crate) async fn run_scripts(
    ctx: &CheckContext,
    kind: ProofKind,
    scripts: &[Script<'_>],
    args: &[String],
    env: &BTreeMap<String, String>,
) -> Result<CheckOutcome, CheckError> {
    let dir = ScratchDir::new("scripts")?;
    let mut status = CheckStatus::Passed;
    let (mut lines, mut failures, mut duration_ms) = (Vec::new(), Vec::new(), 0u64);
    for (idx, script) in scripts.iter().enumerate() {
        let path = dir.write(&format!("{idx}-script"), script.body, true)?;
        let res = run_script(&path, args, ctx, env).await;
        let one = script_status(&res.exit);
        duration_ms = duration_ms.saturating_add(res.duration_ms);
        lines.push(format!("{}: {}", script.label, describe(one, &res.exit)));
        if one != CheckStatus::Passed {
            failures.push(format!("== {} ==\n{}", script.label, res.output.trim()));
        }
        status = worst(status, one);
        if one == CheckStatus::Failed {
            break;
        }
    }
    let summary = lines.join("; ");
    Ok(ctx.outcome(
        kind,
        status,
        summary,
        excerpt(&failures.join("\n")),
        duration_ms,
    ))
}

async fn run_script(
    path: &Path,
    args: &[String],
    ctx: &CheckContext,
    env: &BTreeMap<String, String>,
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
        ctx.sandbox.as_ref(),
        ctx.timeout,
    )
    .await
}

/// A fresh, private (`0700` on Unix) temp directory removed on drop. Scripts loaded from the
/// immutable base commit are written here, never into a worktree a builder can modify.
#[derive(Debug)]
pub(crate) struct ScratchDir(PathBuf);

impl ScratchDir {
    pub(crate) fn new(tag: &str) -> std::io::Result<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let name = format!(
            "swarm-checks-{tag}-{}-{nanos}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(name);
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        // `create` (not `create_all`) fails if the path already exists, so nobody can pre-plant it.
        builder.create(&path)?;
        Ok(Self(path))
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
