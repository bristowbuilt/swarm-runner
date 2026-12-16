//! Shared turn plumbing: the outcome accumulator every wire parser feeds, sandboxed spawning,
//! stderr capture, and the one-shot CLI turn loop with timeout and cancellation.

use std::collections::VecDeque;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use swarm_core::ports::{TurnOutcome, TurnRequest, TurnStatus};
use swarm_core::types::UsageMetrics;
use swarm_sandbox::{ManagedChild, TempProfileGuard, build_sandboxed_command};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::error::DriverError;
use crate::recovery::looks_like_quota_error;

const STDERR_TAIL_LINES: usize = 200;

/// Everything a wire parser learns about one turn.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TurnAccumulator {
    pub session_id: Option<String>,
    /// Final assistant text (replaced by complete messages, appended to by deltas).
    pub text: String,
    pub usage: UsageMetrics,
    /// Provider-reported error for this turn.
    pub error: Option<String>,
    /// The provider flagged quota or usage-limit exhaustion explicitly.
    pub quota: bool,
    /// The protocol signalled the end of the turn.
    pub done: bool,
}

impl TurnAccumulator {
    /// A fresh accumulator that keeps `session_id` unless the agent reports another one.
    pub fn resuming(session_id: Option<&str>) -> Self {
        Self {
            session_id: session_id.map(str::to_owned),
            ..Self::default()
        }
    }

    /// Records a provider error, noting quota exhaustion from its text.
    pub fn record_error(&mut self, message: &str) {
        let message = message.trim();
        if message.is_empty() {
            return;
        }
        self.quota |= looks_like_quota_error(message);
        self.error = Some(message.to_owned());
    }

    /// Final classification. An error only fails the turn when the process failed or produced
    /// no text, since CLIs report recovered errors (reconnects) mid-turn.
    pub fn finish(self, exit_ok: bool, stderr: &str) -> TurnOutcome {
        let failed_or_empty = !exit_ok || self.text.trim().is_empty();
        let detail = self
            .error
            .clone()
            .filter(|e| !e.trim().is_empty())
            .unwrap_or_else(|| stderr.trim().to_owned());
        let status = if failed_or_empty
            && (self.quota || looks_like_quota_error(&detail) || looks_like_quota_error(&self.text))
        {
            TurnStatus::QuotaExhausted
        } else if failed_or_empty && (self.error.is_some() || !exit_ok) {
            let reason = if detail.is_empty() {
                "agent exited with a failure status".to_owned()
            } else {
                detail
            };
            TurnStatus::Failed(reason)
        } else {
            TurnStatus::Completed
        };
        self.into_outcome(status)
    }

    /// An outcome with an explicit status (timeout, cancellation, refusal).
    pub fn into_outcome(self, status: TurnStatus) -> TurnOutcome {
        TurnOutcome {
            session_id: self.session_id,
            final_text: self.text.trim().to_owned(),
            status,
            usage: self.usage,
        }
    }
}

/// `request.command` when set (program + prefix args), else `default_program default_args`.
pub(crate) fn split_command(
    req: &TurnRequest,
    default_program: &str,
    default_args: &[&str],
) -> Result<(String, Vec<String>), DriverError> {
    match req.command.as_deref() {
        Some([program, rest @ ..]) if !program.trim().is_empty() => {
            Ok((program.trim().to_owned(), rest.to_vec()))
        }
        Some(_) => Err(DriverError::SpawnFailed(
            "empty command override".to_owned(),
        )),
        None => Ok((
            default_program.to_owned(),
            default_args.iter().map(|a| (*a).to_owned()).collect(),
        )),
    }
}

/// A spawned sandboxed agent; the profile guard lives as long as the child.
#[derive(Debug)]
pub(crate) struct Spawned {
    pub(crate) child: ManagedChild,
    pub(crate) _profile: Option<TempProfileGuard>,
    pub(crate) stderr: StderrTail,
}

/// Spawns `program args` in the request's workspace under its sandbox policy, with stdout and
/// stderr piped and stdin piped only when `interactive`.
pub(crate) fn spawn_agent(
    req: &TurnRequest,
    program: &str,
    args: &[String],
    interactive: bool,
) -> Result<Spawned, DriverError> {
    let mut prepared = build_sandboxed_command(
        &req.sandbox,
        program,
        args,
        Path::new(&req.workspace_path),
        &req.env,
    )?;
    let stdin = if interactive {
        Stdio::piped()
    } else {
        Stdio::null()
    };
    prepared
        .command
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = ManagedChild::spawn(&mut prepared.command)?;
    let stderr = StderrTail::capture(child.child_mut().stderr.take());
    Ok(Spawned {
        child,
        _profile: prepared.profile_guard,
        stderr,
    })
}

/// The last lines a child wrote to stderr, collected in the background.
#[derive(Debug)]
pub(crate) struct StderrTail {
    lines: Arc<Mutex<VecDeque<String>>>,
    task: Option<JoinHandle<()>>,
}

impl StderrTail {
    fn capture<R: AsyncRead + Unpin + Send + 'static>(pipe: Option<R>) -> Self {
        let lines = Arc::new(Mutex::new(VecDeque::new()));
        let sink = Arc::clone(&lines);
        let task = pipe.map(|pipe| {
            tokio::spawn(async move {
                let mut reader = BufReader::new(pipe).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    let mut buf = sink.lock().unwrap_or_else(PoisonError::into_inner);
                    if buf.len() >= STDERR_TAIL_LINES {
                        buf.pop_front();
                    }
                    buf.push_back(line);
                }
            })
        });
        Self { lines, task }
    }

    /// Waits briefly for the reader to drain, then returns the tail.
    pub(crate) async fn finish(&mut self) -> String {
        if let Some(task) = self.task.take() {
            let _ = tokio::time::timeout(Duration::from_millis(500), task).await;
        }
        self.snapshot()
    }

    pub(crate) fn snapshot(&self) -> String {
        let buf = self.lines.lock().unwrap_or_else(PoisonError::into_inner);
        buf.iter().cloned().collect::<Vec<_>>().join("\n")
    }
}

impl Drop for StderrTail {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// Resolves once `cancel` reads `true`; never resolves if the sender is dropped first.
pub(crate) async fn cancelled(cancel: &mut watch::Receiver<bool>) {
    loop {
        if *cancel.borrow_and_update() {
            return;
        }
        if cancel.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Runs a one-shot CLI turn: spawns it with null stdin, feeds every stdout line to `apply`, and
/// kills the process tree on timeout or cancellation (returning a `TimedOut`/`Cancelled`
/// outcome that keeps whatever session and usage were seen).
pub(crate) async fn run_cli_turn(
    req: &TurnRequest,
    program: &str,
    args: &[String],
    apply: fn(&mut TurnAccumulator, &str),
    timeout: Duration,
    mut cancel: watch::Receiver<bool>,
) -> Result<TurnOutcome, DriverError> {
    let mut spawned = spawn_agent(req, program, args, false)?;
    let stdout = spawned
        .child
        .child_mut()
        .stdout
        .take()
        .ok_or_else(|| DriverError::Protocol(format!("{program}: stdout pipe unavailable")))?;
    let mut lines = BufReader::new(stdout).lines();
    let mut acc = TurnAccumulator::resuming(req.session_id.as_deref());
    let deadline = tokio::time::Instant::now() + timeout;
    let interrupted = loop {
        tokio::select! {
            line = lines.next_line() => match line? {
                Some(line) => apply(&mut acc, &line),
                None => break None,
            },
            () = tokio::time::sleep_until(deadline) => break Some(TurnStatus::TimedOut),
            () = cancelled(&mut cancel) => break Some(TurnStatus::Cancelled),
        }
    };
    if let Some(status) = interrupted {
        spawned.child.terminate().await?;
        return Ok(acc.into_outcome(status));
    }
    let Ok(exit) = tokio::time::timeout_at(deadline, spawned.child.wait()).await else {
        spawned.child.terminate().await?;
        return Ok(acc.into_outcome(TurnStatus::TimedOut));
    };
    let exit = exit?;
    let stderr = spawned.stderr.finish().await;
    Ok(acc.finish(exit.success(), &stderr))
}
