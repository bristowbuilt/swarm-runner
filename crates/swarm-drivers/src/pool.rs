//! Generic warm-process pool for line-delimited JSON stdio agents (Pi RPC, ACP).
//!
//! A worker is checked out of the pool for the length of one turn, so two turns never share a
//! process. Healthy workers are parked again keyed by [`PoolKey`]; dead, failed, timed-out,
//! stalled or unrecoverably cancelled workers are evicted (process tree killed). A turn that
//! breaks mid-way still reports the text and usage it had seen.

use std::collections::HashMap;
use std::fmt;
use std::time::Duration;

use serde_json::Value;
use swarm_core::ids::{MemberName, RunId};
use swarm_core::ports::{TurnOutcome, TurnRequest, TurnStatus};
use swarm_sandbox::{ManagedChild, TempProfileGuard};
use tokio::io::AsyncWriteExt;
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::{Mutex, watch};
use tokio::time::Instant;

use crate::BoxFuture;
use crate::activity::{ActiveTurns, Activity};
use crate::error::DriverError;
use crate::recovery::{FailureClass, classify_error};
use crate::stream::{
    LineReader, Spawned, StderrTail, TurnAccumulator, cancelled, ensure_login_shell_path_warm,
    spawn_agent,
};

/// Identity of a reusable worker: a turn may reuse a process only when all of these match.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PoolKey {
    pub run_id: RunId,
    pub member: MemberName,
    pub provider: String,
    pub model: String,
    /// Command override, env, role and blindness (everything that shapes the argv/tools).
    pub command_key: String,
    /// Workspace plus sandbox policy.
    pub sandbox_key: String,
}

impl PoolKey {
    pub fn from_request(req: &TurnRequest) -> Self {
        Self {
            run_id: req.run_id.clone(),
            member: req.member.clone(),
            provider: req.provider.clone(),
            model: req.model.clone(),
            command_key: format!(
                "{:?}|{:?}|{:?}|{}",
                req.command, req.env, req.role, req.blinded
            ),
            sandbox_key: format!("{}|{:?}", req.workspace_path, req.sandbox),
        }
    }
}

/// Line-delimited JSON pipes of one worker process.
#[derive(Debug)]
pub struct WorkerIo {
    stdin: ChildStdin,
    lines: LineReader<ChildStdout>,
    stderr: StderrTail,
    activity: Activity,
}

impl WorkerIo {
    /// Writes one JSON message followed by a newline.
    pub async fn send(&mut self, message: &Value) -> Result<(), DriverError> {
        let mut line = message.to_string();
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).await?;
        self.stdin.flush().await?;
        Ok(())
    }

    /// The next JSON message, skipping blank and non-JSON lines; EOF is a protocol error that
    /// carries the worker's stderr tail (drained first, so a dying agent's last words count).
    pub async fn recv(&mut self) -> Result<Value, DriverError> {
        while let Some(line) = self.lines.next_line().await? {
            self.activity.touch();
            if let Ok(value) = serde_json::from_str::<Value>(line.trim()) {
                return Ok(value);
            }
        }
        Err(DriverError::Protocol(format!(
            "agent closed stdout: {}",
            self.stderr.finish().await
        )))
    }

    /// The last lines the worker wrote to stderr.
    pub fn stderr_tail(&self) -> String {
        self.stderr.snapshot()
    }

    /// Updates how many tool calls are currently executing on this worker.
    pub(crate) fn set_tools_in_flight(&self, count: usize) {
        self.activity.set_tools_in_flight(count);
    }
}

/// A persistent stdio agent protocol driven by [`StdioRpcPool`].
pub trait WireProtocol: Send + Sync + 'static {
    /// Per-process conversation state (session id, request ids).
    type Session: Send + 'static;

    /// Program and arguments for a new worker serving `req`.
    fn command(&self, req: &TurnRequest) -> Result<(String, Vec<String>), DriverError>;

    /// Process-level handshake right after spawn.
    fn initialize<'a>(
        &'a self,
        io: &'a mut WorkerIo,
        req: &'a TurnRequest,
    ) -> BoxFuture<'a, Result<Self::Session, DriverError>>;

    /// Runs one turn to completion on a live worker, feeding what it learns into `acc`, which
    /// the pool owns: a turn cut short by timeout or cancellation still reports its usage.
    fn run_turn<'a>(
        &'a self,
        io: &'a mut WorkerIo,
        session: &'a mut Self::Session,
        req: &'a TurnRequest,
        acc: &'a mut TurnAccumulator,
    ) -> BoxFuture<'a, Result<TurnOutcome, DriverError>>;

    /// Settles what `acc` saw of a turn cut short (timeout, stall, cancellation or a worker that
    /// broke mid-turn) before it is reported; the default keeps it as the agent reported it.
    fn interrupted(&self, _session: &mut Self::Session, _acc: &mut TurnAccumulator) {}

    /// The agent session id the worker currently holds.
    fn session_id(session: &Self::Session) -> Option<String>;

    /// Whether the worker's stdio stream is clean and safe to park after `run_turn` returned `Ok`.
    /// Protocols that finish a turn early (e.g. post-reply grace timeout without `agent_end`)
    /// return `false` so the pool closes and evicts the worker instead of reusing it.
    fn reusable(&self, _session: &Self::Session) -> bool {
        true
    }

    /// Asks the agent to stop an interrupted turn. `true` means the worker settled and can be
    /// reused; the default (`false`) has the pool kill it.
    fn cancel<'a>(
        &'a self,
        _io: &'a mut WorkerIo,
        _session: &'a mut Self::Session,
    ) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }
}

struct Worker<S> {
    child: ManagedChild,
    _profile: Option<TempProfileGuard>,
    io: WorkerIo,
    session: S,
    last_used: Instant,
}

impl<S> Worker<S> {
    fn alive(&mut self) -> bool {
        matches!(self.child.child_mut().try_wait(), Ok(None))
    }

    /// Closes stdin for a clean exit, then kills the tree if it lingers.
    async fn close(self) {
        let Self { mut child, io, .. } = self;
        drop(io);
        if tokio::time::timeout(Duration::from_millis(250), child.wait())
            .await
            .is_err()
            && let Err(err) = child.terminate().await
        {
            tracing::debug!(%err, "pooled worker did not terminate cleanly");
        }
    }
}

/// Warm worker pool for one [`WireProtocol`], holding at most `max_workers` idle processes.
pub struct StdioRpcPool<P: WireProtocol> {
    protocol: P,
    max_workers: usize,
    idle: Mutex<HashMap<PoolKey, Worker<P::Session>>>,
    active: ActiveTurns,
}

impl<P: WireProtocol> fmt::Debug for StdioRpcPool<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StdioRpcPool")
            .field("max_workers", &self.max_workers)
            .finish_non_exhaustive()
    }
}

impl<P: WireProtocol> StdioRpcPool<P> {
    /// A pool keeping at most `max_workers` idle workers (usually `max_concurrent_agent_turns`).
    pub fn new(protocol: P, max_workers: usize) -> Self {
        Self {
            protocol,
            max_workers: max_workers.max(1),
            idle: Mutex::new(HashMap::new()),
            active: ActiveTurns::default(),
        }
    }

    pub(crate) fn with_active_turns(mut self, active: ActiveTurns) -> Self {
        self.active = active;
        self
    }

    /// Idle (parked) workers right now.
    pub async fn warm_count(&self) -> usize {
        self.idle.lock().await.len()
    }

    /// Runs one turn on a warm or freshly spawned worker, bounded by `timeout` and `cancel`
    /// (spawn and handshake included).
    pub async fn run_turn(
        &self,
        req: &TurnRequest,
        timeout: Duration,
        mut cancel: watch::Receiver<bool>,
    ) -> Result<TurnOutcome, DriverError> {
        ensure_login_shell_path_warm().await;
        let key = PoolKey::from_request(req);
        let deadline = Instant::now() + timeout;
        let interrupted = |status: TurnStatus, session: Option<String>| {
            TurnAccumulator::resuming(session.as_deref().or(req.session_id.as_deref()))
                .into_outcome(status)
        };
        let mut worker = if let Some(w) = self.take_reusable(req, &key).await {
            w
        } else {
            // The handshake runs under the turn's deadline, cancellation and watchdog; an
            // early return drops the child, which kills its process tree.
            let (child, profile, mut io) = self.spawn(req)?;
            let activity = io.activity.clone();
            let _hs_guard =
                self.active
                    .register(req.run_id.clone(), req.member.clone(), activity.clone());
            let session = tokio::select! {
                session = self.protocol.initialize(&mut io, req) => session?,
                () = tokio::time::sleep_until(deadline) => {
                    return Ok(interrupted(TurnStatus::TimedOut, None));
                }
                () = activity.silent_for(req.inactivity_timeout) => {
                    return Ok(interrupted(TurnStatus::Stalled, None));
                }
                () = cancelled(&mut cancel) => {
                    return Ok(interrupted(TurnStatus::Cancelled, None));
                }
            };
            Worker {
                child,
                _profile: profile,
                io,
                session,
                last_used: Instant::now(),
            }
        };
        let mut acc = TurnAccumulator::resuming(req.session_id.as_deref());
        let activity = worker.io.activity.clone();
        activity.reset_turn();
        let _active_guard =
            self.active
                .register(req.run_id.clone(), req.member.clone(), activity.clone());
        let result = tokio::select! {
            out = self.protocol.run_turn(&mut worker.io, &mut worker.session, req, &mut acc) => Ok(out),
            () = tokio::time::sleep_until(deadline) => Err(TurnStatus::TimedOut),
            () = activity.silent_for(req.inactivity_timeout) => Err(TurnStatus::Stalled),
            () = cancelled(&mut cancel) => Err(TurnStatus::Cancelled),
        };
        match result {
            Ok(Ok(outcome)) => {
                if req.blinded || !self.protocol.reusable(&worker.session) {
                    worker.close().await;
                } else {
                    self.park_or_close(key, worker).await;
                }
                Ok(outcome)
            }
            // A turn that could not start (bad MCP config, sandbox) stays an error, like a failed
            // spawn; a worker that broke mid-turn is classified like any other ending.
            Ok(Err(err)) if classify_error(&err) == FailureClass::SpawnFailure => {
                worker.close().await;
                Err(err)
            }
            Ok(Err(err)) => {
                self.protocol.interrupted(&mut worker.session, &mut acc);
                if let Some(session) = P::session_id(&worker.session) {
                    acc.session_id = Some(session);
                }
                acc.record_failure(&err.to_string());
                let stderr = worker.io.stderr.finish().await;
                worker.close().await;
                Ok(acc.finish(false, &stderr))
            }
            Err(status) => {
                let settled = status == TurnStatus::Cancelled
                    && self
                        .protocol
                        .cancel(&mut worker.io, &mut worker.session)
                        .await;
                self.protocol.interrupted(&mut worker.session, &mut acc);
                if let Some(session) = P::session_id(&worker.session) {
                    acc.session_id = Some(session);
                }
                if settled && !req.blinded {
                    self.park_or_close(key, worker).await;
                } else {
                    worker.close().await;
                }
                Ok(acc.into_outcome(status))
            }
        }
    }

    /// Checks out a living warm worker for `key` on non-blind turns, closing any dead entry.
    async fn take_reusable(&self, req: &TurnRequest, key: &PoolKey) -> Option<Worker<P::Session>> {
        if req.blinded {
            return None;
        }
        let mut worker = self.idle.lock().await.remove(key)?;
        if worker.alive() {
            Some(worker)
        } else {
            worker.close().await;
            None
        }
    }

    /// Spawns a worker process and wires its pipes; the handshake is the caller's.
    fn spawn(
        &self,
        req: &TurnRequest,
    ) -> Result<(ManagedChild, Option<TempProfileGuard>, WorkerIo), DriverError> {
        let (program, args) = self.protocol.command(req)?;
        let Spawned {
            mut child,
            _profile: profile,
            stderr,
            activity,
        } = spawn_agent(req, &program, &args)?;
        let pipe_err = || DriverError::Protocol(format!("{program}: stdio pipes unavailable"));
        let stdin = child.child_mut().stdin.take().ok_or_else(pipe_err)?;
        let stdout = child.child_mut().stdout.take().ok_or_else(pipe_err)?;
        let io = WorkerIo {
            stdin,
            lines: LineReader::new(stdout),
            stderr,
            activity,
        };
        Ok((child, profile, io))
    }

    async fn park_or_close(&self, key: PoolKey, mut worker: Worker<P::Session>) {
        if !worker.alive() {
            worker.close().await;
            return;
        }
        worker.last_used = Instant::now();
        let evicted = {
            let mut idle = self.idle.lock().await;
            let mut evicted: Vec<Worker<P::Session>> = idle.remove(&key).into_iter().collect();
            while idle.len() >= self.max_workers {
                let Some(oldest) = idle
                    .iter()
                    .min_by_key(|(_, w)| w.last_used)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                evicted.extend(idle.remove(&oldest));
            }
            idle.insert(key, worker);
            evicted
        };
        for w in evicted {
            w.close().await;
        }
    }

    async fn close_matching(&self, keep: impl Fn(&PoolKey) -> bool) {
        let closing: Vec<Worker<P::Session>> = {
            let mut idle = self.idle.lock().await;
            let keys: Vec<PoolKey> = idle.keys().filter(|k| !keep(k)).cloned().collect();
            keys.iter().filter_map(|k| idle.remove(k)).collect()
        };
        for w in closing {
            w.close().await;
        }
    }

    /// Closes the idle worker for `key`, if any.
    pub async fn release(&self, key: &PoolKey) {
        self.close_matching(|k| k != key).await;
    }

    /// Closes every idle worker of `(run_id, member)`.
    pub async fn release_member(&self, run_id: &RunId, member: &MemberName) {
        self.close_matching(|k| &k.run_id != run_id || &k.member != member)
            .await;
    }

    /// Closes every idle worker of `run_id`.
    pub async fn release_run(&self, run_id: &RunId) {
        self.close_matching(|k| &k.run_id != run_id).await;
    }

    /// Closes every idle worker.
    pub async fn shutdown(&self) {
        self.close_matching(|_| false).await;
    }
}
