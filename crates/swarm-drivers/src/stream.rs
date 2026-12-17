//! Shared turn plumbing: the outcome accumulator every wire parser feeds, sandboxed spawning,
//! stderr capture, and the one-shot CLI turn loop with timeout and cancellation.

use std::collections::VecDeque;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use swarm_core::ports::{DriverKind, TurnOutcome, TurnRequest, TurnStatus};
use swarm_core::types::{SandboxMode, SandboxPolicy, UsageMetrics};
use swarm_sandbox::platform::user_home_dir;
use swarm_sandbox::{ManagedChild, TempProfileGuard, build_sandboxed_command};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::error::DriverError;
use crate::recovery::{looks_like_quota_error, looks_like_quota_reply};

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
    /// A terminal error event (or a crash) ended the turn: it fails the turn even after text.
    pub failed: bool,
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

    /// Records the error that ended the turn (a protocol's terminal error event, or the worker
    /// breaking). Unlike a recovered mid-turn error it decides the status even after text; the
    /// text seen before it is kept for the step record.
    pub fn record_failure(&mut self, message: &str) {
        self.record_error(message);
        self.failed = true;
    }

    /// Final classification, the one place every driver's turn status is decided. A turn fails
    /// when its process failed or a terminal error ended it ([`Self::record_failure`]); a
    /// recovered error (reconnects) fails it only when it left no text. A reply that is nothing
    /// but a provider's quota notice is quota exhaustion however the process ended. A quota turn
    /// without text keeps the provider's message as its text (the evidence).
    pub fn finish(mut self, exit_ok: bool, stderr: &str) -> TurnOutcome {
        let failed = !exit_ok || self.failed;
        let failed_or_empty = failed || self.text.trim().is_empty();
        let detail = self
            .error
            .clone()
            .filter(|e| !e.trim().is_empty())
            .unwrap_or_else(|| stderr.trim().to_owned());
        // The text is the quota evidence only when no error says what went wrong: kept text
        // before a terminal error is work, even when it mentions quotas.
        let quota = failed_or_empty
            && (self.quota
                || looks_like_quota_error(&detail)
                || (self.error.is_none() && looks_like_quota_error(&self.text)));
        let status = if quota || looks_like_quota_reply(&self.text) {
            if self.text.trim().is_empty() {
                self.text.clone_from(&detail);
            }
            TurnStatus::QuotaExhausted
        } else if failed || (failed_or_empty && self.error.is_some()) {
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
    /// Touched by every line the agent writes (stderr here, stdout by its reader).
    pub(crate) activity: Activity,
}

/// When an agent last wrote a line, on stdout or stderr: the one inactivity watchdog every
/// driver (one-shot CLI and warm pool) runs its turns under.
#[derive(Debug, Clone)]
pub(crate) struct Activity(Arc<Mutex<Instant>>);

impl Activity {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Instant::now())))
    }

    pub(crate) fn touch(&self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
    }

    /// Resolves once nothing was written for `limit`; never without a limit.
    pub(crate) async fn silent_for(&self, limit: Option<Duration>) {
        let Some(limit) = limit else {
            return std::future::pending().await;
        };
        loop {
            let due = *self.0.lock().unwrap_or_else(PoisonError::into_inner) + limit;
            if Instant::now() >= due {
                return;
            }
            tokio::time::sleep_until(due).await;
        }
    }
}

/// Every agent's transcript store under the home dir; a blind turn may read none of them.
const TRANSCRIPT_STORES: [&str; 15] = [
    ".claude/projects",
    ".codex/sessions",
    ".pi/agent/sessions",
    ".gemini/antigravity-cli/conversations",
    ".gemini/antigravity-cli/brain",
    ".gemini/antigravity-cli/annotations",
    ".gemini/antigravity-cli/implicit",
    ".gemini/antigravity-cli/log",
    ".gemini/antigravity-cli/cli.log",
    ".gemini/antigravity-cli/conversation_summaries.db",
    ".gemini/antigravity-cli/conversation_summaries.db-wal",
    ".gemini/antigravity-cli/conversation_summaries.db-shm",
    ".gemini/antigravity-cli/jetbox_summaries_proto.pb",
    ".gemini/antigravity-cli/cache/conversation_metadata.json",
    ".gemini/antigravity-cli/cache/last_conversations.json",
];

/// The session and log dirs (under the home dir) each driver's agent must be able to write.
fn session_stores(driver: DriverKind) -> &'static [&'static str] {
    match driver {
        DriverKind::ClaudeCli => &[".claude/projects", ".claude/debug", ".claude/todos"],
        DriverKind::CodexCli => &[".codex/sessions", ".codex/log"],
        DriverKind::PiRpc => &[".pi/agent/sessions"],
        // Never `bin/` or `settings.json`: the agent must not rewrite its own binary or config.
        DriverKind::Acp => &[
            ".gemini/antigravity-cli/conversations",
            ".gemini/antigravity-cli/brain",
            ".gemini/antigravity-cli/log",
            ".gemini/antigravity-cli/annotations",
            ".gemini/antigravity-cli/crashes",
            ".gemini/antigravity-cli/cache",
        ],
    }
}

/// Lock dirs pi (>= 1.8, `proper-lockfile`) `mkdir`s beside its config files even to read them,
/// checked against pi 1.8.0's `dist/core`: `auth.json` for credentials, `trust.json` at startup,
/// `settings.json` on every settings load whenever that file exists (`FileSettingsStorage.
/// withLock`), and `models-store.json` whenever a provider catalog is read (`FileModelsStore`
/// locks every read). Without them a pi turn dies with EPERM. Never created up front, since an
/// existing lock dir reads as held.
// ponytail: bwrap binds only existing dirs, so Linux pi turns still lack these; bind ~/.pi/agent
// read-write minus auth.json if that bites.
const PI_LOCK_DIRS: [&str; 4] = [
    ".pi/agent/auth.json.lock",
    ".pi/agent/trust.json.lock",
    ".pi/agent/settings.json.lock",
    ".pi/agent/models-store.json.lock",
];

/// The request's sandbox policy plus agent session stores: a blind turn is denied every agent's
/// transcripts; any other turn may write its own driver's session and log dirs, even when
/// read-only (created up front under `Enforced`, since bwrap binds only existing dirs). Pi turns,
/// blind or not, may also write pi's config lock dirs.
pub fn turn_policy(req: &TurnRequest) -> SandboxPolicy {
    let mut policy = req.sandbox.clone();
    let Some(home) = user_home_dir() else {
        return policy;
    };
    let path = |rel: &str| home.join(rel).to_str().map(str::to_owned);
    if req.driver == DriverKind::PiRpc {
        policy
            .writable_session_dirs
            .extend(PI_LOCK_DIRS.iter().filter_map(|rel| path(rel)));
    }
    if req.blinded {
        let denied = TRANSCRIPT_STORES.iter().filter_map(|rel| path(rel));
        policy.denied_read_paths.extend(denied);
        return policy;
    }
    for rel in session_stores(req.driver) {
        if policy.mode == SandboxMode::Enforced
            && let Err(err) = std::fs::create_dir_all(home.join(rel))
        {
            tracing::debug!(%err, rel, "cannot create agent session dir");
        }
        policy.writable_session_dirs.extend(path(rel));
    }
    policy
}

/// Spawns `program args` in the request's workspace under [`turn_policy`], with stdin, stdout
/// and stderr piped.
pub(crate) fn spawn_agent(
    req: &TurnRequest,
    program: &str,
    args: &[String],
) -> Result<Spawned, DriverError> {
    let mut prepared = build_sandboxed_command(
        &turn_policy(req),
        program,
        args,
        Path::new(&req.workspace_path),
        &req.env,
    )?;
    prepared
        .command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = ManagedChild::spawn(&mut prepared.command)?;
    let activity = Activity::new();
    let stderr = StderrTail::capture(child.child_mut().stderr.take(), activity.clone());
    Ok(Spawned {
        child,
        _profile: prepared.profile_guard,
        stderr,
        activity,
    })
}

/// Longest line an agent may send; the excess is dropped (so the line no longer parses).
pub const MAX_LINE_BYTES: usize = 1024 * 1024;

/// Cancel-safe line reader that keeps at most [`MAX_LINE_BYTES`] of any one line.
#[derive(Debug)]
pub struct LineReader<R> {
    inner: BufReader<R>,
    buf: Vec<u8>,
}

impl<R: AsyncRead + Unpin> LineReader<R> {
    pub fn new(pipe: R) -> Self {
        Self {
            inner: BufReader::new(pipe),
            buf: Vec::new(),
        }
    }

    /// The next line without its newline (lossy UTF-8), or `None` at EOF.
    pub async fn next_line(&mut self) -> std::io::Result<Option<String>> {
        loop {
            let chunk = self.inner.fill_buf().await?;
            if chunk.is_empty() {
                if self.buf.is_empty() {
                    return Ok(None);
                }
                break;
            }
            let newline = chunk.iter().position(|b| *b == b'\n');
            let part = chunk.get(..newline.unwrap_or(chunk.len())).unwrap_or(chunk);
            let room = MAX_LINE_BYTES.saturating_sub(self.buf.len());
            self.buf
                .extend_from_slice(part.get(..room.min(part.len())).unwrap_or(part));
            let used = part.len() + usize::from(newline.is_some());
            self.inner.consume(used);
            if newline.is_some() {
                break;
            }
        }
        let line = String::from_utf8_lossy(&self.buf)
            .trim_end_matches('\r')
            .to_owned();
        self.buf.clear();
        Ok(Some(line))
    }
}

/// The last lines a child wrote to stderr, collected in the background.
#[derive(Debug)]
pub(crate) struct StderrTail {
    lines: Arc<Mutex<VecDeque<String>>>,
    task: Option<JoinHandle<()>>,
}

impl StderrTail {
    fn capture<R: AsyncRead + Unpin + Send + 'static>(pipe: Option<R>, activity: Activity) -> Self {
        let lines = Arc::new(Mutex::new(VecDeque::new()));
        let sink = Arc::clone(&lines);
        let task = pipe.map(|pipe| {
            tokio::spawn(async move {
                let mut reader = LineReader::new(pipe);
                while let Ok(Some(line)) = reader.next_line().await {
                    activity.touch();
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

/// How long a CLI may linger after reporting the end of its turn before it is killed.
const DONE_GRACE: Duration = Duration::from_secs(2);

/// Runs a one-shot CLI turn: spawns it, writes the prompt to its stdin and closes it, feeds
/// every stdout line to `apply`, and kills the process tree on timeout, inactivity or
/// cancellation (returning a `TimedOut`/`Stalled`/`Cancelled` outcome that keeps whatever
/// session, text and usage were seen; a broken stdout pipe is classified by
/// [`TurnAccumulator::finish`] with them). Once `apply` marks the turn done, the CLI gets
/// [`DONE_GRACE`] to exit before it is killed and the turn counts as finished.
pub(crate) async fn run_cli_turn(
    req: &TurnRequest,
    program: &str,
    args: &[String],
    apply: fn(&mut TurnAccumulator, &str),
    timeout: Duration,
    mut cancel: watch::Receiver<bool>,
) -> Result<TurnOutcome, DriverError> {
    let mut spawned = spawn_agent(req, program, args)?;
    let pipe_err = || DriverError::Protocol(format!("{program}: stdio pipes unavailable"));
    let mut stdin = spawned
        .child
        .child_mut()
        .stdin
        .take()
        .ok_or_else(pipe_err)?;
    let stdout = spawned
        .child
        .child_mut()
        .stdout
        .take()
        .ok_or_else(pipe_err)?;
    let prompt = req.prompt.clone().into_bytes();
    // A writer task, so a prompt larger than the pipe buffer cannot stall the stdout loop;
    // dropping `stdin` at its end closes it. A CLI that exits early breaks the pipe: its exit
    // status tells the story.
    let writer = tokio::spawn(async move {
        if let Err(err) = async {
            stdin.write_all(&prompt).await?;
            stdin.flush().await
        }
        .await
        {
            tracing::debug!(%err, "agent stdin closed early");
        }
    });
    let mut lines = LineReader::new(stdout);
    let mut acc = TurnAccumulator::resuming(req.session_id.as_deref());
    let deadline = Instant::now() + timeout;
    let activity = spawned.activity.clone();
    let interrupted = loop {
        tokio::select! {
            line = lines.next_line() => match line {
                Ok(Some(line)) => {
                    activity.touch();
                    apply(&mut acc, &line);
                    if acc.done {
                        break None;
                    }
                }
                Ok(None) => break None,
                Err(err) => break Some(TurnStatus::Failed(format!("agent stdout broke: {err}"))),
            },
            () = tokio::time::sleep_until(deadline) => break Some(TurnStatus::TimedOut),
            () = activity.silent_for(req.inactivity_timeout) => break Some(TurnStatus::Stalled),
            () = cancelled(&mut cancel) => break Some(TurnStatus::Cancelled),
        }
    };
    writer.abort();
    if let Some(status) = interrupted {
        spawned.child.terminate().await?;
        let TurnStatus::Failed(reason) = status else {
            return Ok(acc.into_outcome(status));
        };
        acc.record_failure(&reason);
        let stderr = spawned.stderr.finish().await;
        return Ok(acc.finish(false, &stderr));
    }
    let exit_ok = if acc.done {
        if let Ok(exit) = tokio::time::timeout(DONE_GRACE, spawned.child.wait()).await {
            exit?.success()
        } else {
            spawned.child.terminate().await?;
            true
        }
    } else if let Ok(exit) = tokio::time::timeout_at(deadline, spawned.child.wait()).await {
        exit?.success()
    } else {
        spawned.child.terminate().await?;
        return Ok(acc.into_outcome(TurnStatus::TimedOut));
    };
    let stderr = spawned.stderr.finish().await;
    Ok(acc.finish(exit_ok, &stderr))
}
