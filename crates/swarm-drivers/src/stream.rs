//! Shared turn plumbing: sandboxed spawning, stderr capture, and the one-shot CLI turn loop
//! with timeout, inactivity watchdog, and cancellation.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use swarm_core::ports::{DriverKind, TurnOutcome, TurnRequest, TurnStatus};
use swarm_core::types::{SandboxMode, SandboxPolicy};
use swarm_sandbox::platform::user_home_dir;
use swarm_sandbox::{ManagedChild, TempProfileGuard, build_sandboxed_command};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;

pub use crate::accumulator::TurnAccumulator;
use crate::activity::{ActiveTurns, Activity};
use crate::error::DriverError;

const STDERR_TAIL_LINES: usize = 200;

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
    /// Touched by every line the agent writes (stderr here, stdout by its reader) and Hub MCP calls.
    pub(crate) activity: Activity,
}

/// Every agent's transcript, history, log, and user-state stores under the home dir; a blind
/// turn may read none of them (while keeping auth/binary paths such as
/// `.gemini/antigravity-cli/cache` and `cache/acp-auth-state.json` readable).
const TRANSCRIPT_STORES: &[&str] = &[
    // Claude Code
    ".claude/projects",
    ".claude/sessions",
    ".claude/debug",
    ".claude/todos",
    ".claude/history.jsonl",
    ".claude/file-history",
    ".claude/plans",
    ".claude/shell-snapshots",
    ".claude/session-env",
    ".claude/tasks",
    ".claude/paste-cache",
    ".claude/memory",
    // Codex CLI
    ".codex/sessions",
    ".codex/archived_sessions",
    ".codex/log",
    ".codex/history.jsonl",
    ".codex/shell_snapshots",
    // Pi RPC
    ".pi/agent/sessions",
    // Antigravity ACP
    ".gemini/antigravity-cli/conversations",
    ".gemini/antigravity-cli/brain",
    ".gemini/antigravity-cli/annotations",
    ".gemini/antigravity-cli/implicit",
    ".gemini/antigravity-cli/log",
    ".gemini/antigravity-cli/cli.log",
    ".gemini/antigravity-cli/crashes",
    ".gemini/antigravity-cli/conversation_summaries.db",
    ".gemini/antigravity-cli/conversation_summaries.db-wal",
    ".gemini/antigravity-cli/conversation_summaries.db-shm",
    ".gemini/antigravity-cli/jetbox_summaries_proto.pb",
    ".gemini/antigravity-cli/cache/conversation_metadata.json",
    ".gemini/antigravity-cli/cache/last_conversations.json",
    ".gemini/antigravity-cli/mcp",
    ".gemini/antigravity-cli/settings.json",
    ".gemini/antigravity-cli/daemon",
    ".gemini/antigravity-cli/presence",
];

/// The session and log dirs (under the home dir) each driver's agent must be able to write.
fn session_stores(driver: DriverKind) -> &'static [&'static str] {
    match driver {
        DriverKind::ClaudeCli => &[".claude/projects", ".claude/debug", ".claude/todos"],
        // `codex_cli` grants its throwaway home and the owner's session store itself.
        DriverKind::CodexCli => &[],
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
// ponytail: bwrap binds only existing dirs, so Linux pi turns still lack these; bind the pi agent
// dir read-write minus auth.json if that bites.
const PI_LOCK_FILES: [&str; 4] = [
    "auth.json.lock",
    "trust.json.lock",
    "settings.json.lock",
    "models-store.json.lock",
];

/// Resolves pi's config dir: `PI_CODING_AGENT_DIR` from `req.env` (when present, even if blank)
/// or the process environment, falling back to `$HOME/.pi/agent` when unset or blank.
fn pi_agent_dir(req: &TurnRequest, home: &Path) -> PathBuf {
    if let Some(val) = req.env.get("PI_CODING_AGENT_DIR") {
        let trimmed = val.trim();
        return if trimmed.is_empty() {
            home.join(".pi/agent")
        } else {
            PathBuf::from(trimmed)
        };
    }
    std::env::var("PI_CODING_AGENT_DIR")
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .map_or_else(|| home.join(".pi/agent"), PathBuf::from)
}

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
        let agent_dir = pi_agent_dir(req, &home);
        policy.writable_session_dirs.extend(
            PI_LOCK_FILES
                .iter()
                .filter_map(|name| agent_dir.join(name).to_str().map(str::to_owned)),
        );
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

/// Warms the process-wide login-shell `PATH` cache off the async runtime before any turn
/// timeout or inactivity clock begins, so a fresh process's first turn never spends its timer
/// on the blocking login-shell probe.
pub(crate) async fn ensure_login_shell_path_warm() {
    if !swarm_sandbox::env::is_login_shell_path_warm() {
        let _ = tokio::task::spawn_blocking(swarm_sandbox::platform::login_shell_path).await;
    }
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
    active: &ActiveTurns,
) -> Result<TurnOutcome, DriverError> {
    ensure_login_shell_path_warm().await;
    let mut spawned = spawn_agent(req, program, args)?;
    let _active_guard = active.register(
        req.run_id.clone(),
        req.member.clone(),
        spawned.activity.clone(),
    );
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
    let writer_activity = spawned.activity.clone();
    // A writer task, so a prompt larger than the pipe buffer cannot stall the stdout loop;
    // dropping `stdin` at its end closes it, and touching activity right after EOF starts the
    // inactivity clock only once the one-shot CLI can actually begin responding.
    let writer = tokio::spawn(async move {
        let res: std::io::Result<()> = async {
            for chunk in prompt.chunks(64 * 1024) {
                stdin.write_all(chunk).await?;
                writer_activity.touch();
            }
            stdin.flush().await
        }
        .await;
        if let Err(err) = res {
            tracing::debug!(%err, "agent stdin closed early");
        }
        drop(stdin);
        writer_activity.touch();
    });
    let mut lines = LineReader::new(stdout);
    let mut acc = TurnAccumulator::resuming(req.session_id.as_deref());
    let deadline = Instant::now() + timeout;
    let activity = spawned.activity.clone();
    let interrupted = loop {
        tokio::select! {
            line = lines.next_line() => match line {
                Ok(Some(line)) => {
                    apply(&mut acc, &line);
                    activity.set_tools_in_flight(acc.tools_in_flight());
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
