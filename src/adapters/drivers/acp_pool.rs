use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use serde_json::json;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::Mutex;

use crate::adapters::drivers::acp::{
    ReadOpts, apply_acp_model_with_id, attach_stderr_tail, build_acp_prompt_blocks,
    finish_acp_turn, initialize_acp_session, read_until_id, send_rpc, spawn_acp_child,
};
use crate::adapters::drivers::{TurnOutcome, TurnRequest};
use crate::adapters::provider::ProviderError;
use crate::adapters::secrets::redact_with_vault_secrets;
use crate::core::reasoning::ReasoningEffort;
use crate::core::types::MemberName;

const MAX_STDERR_LINES: usize = 200;
const DEFAULT_MAX_WARM_WORKERS: usize = 4;
const DEFAULT_WARM_IDLE_TTL_SECS: u64 = 3600;

type PoolKey = (PathBuf, MemberName);

/// Injectable monotonic clock used by [`AcpPoolConfig`] for deterministic TTL/eviction tests.
pub type PoolClock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// Optional configuration overrides for [`crate::adapters::drivers::acp::AcpDriver`]'s warm pool.
#[derive(Clone, Default)]
pub struct AcpPoolConfig {
    pub max_workers: Option<usize>,
    pub idle_ttl: Option<Duration>,
    pub clock: Option<PoolClock>,
}

impl fmt::Debug for AcpPoolConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AcpPoolConfig")
            .field("max_workers", &self.max_workers)
            .field("idle_ttl", &self.idle_ttl)
            .field("has_custom_clock", &self.clock.is_some())
            .finish()
    }
}

impl AcpPoolConfig {
    fn now(&self) -> Instant {
        self.clock.as_ref().map_or_else(Instant::now, |clk| clk())
    }

    fn effective_max_workers(&self) -> usize {
        self.max_workers.unwrap_or_else(effective_max_warm_workers)
    }

    fn effective_idle_ttl(&self) -> Duration {
        self.idle_ttl.unwrap_or_else(effective_warm_idle_ttl)
    }
}

/// Snapshot metadata for a parked warm ACP worker evaluated by [`select_warm_pool_evictions`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WarmPoolEntry {
    pub run_dir: PathBuf,
    pub member: MemberName,
    pub last_used: Instant,
}

/// Selects warm pool keys to evict before parking `incoming` at timestamp `now` under the
/// given `(max_workers, idle_ttl)` policy.
pub fn select_warm_pool_evictions(
    entries: &[WarmPoolEntry],
    incoming: &(PathBuf, MemberName),
    now: Instant,
    max_workers: usize,
    idle_ttl: Duration,
) -> Vec<(PathBuf, MemberName)> {
    let mut remaining: Vec<&WarmPoolEntry> = entries
        .iter()
        .filter(|e| (&e.run_dir, &e.member) != (&incoming.0, &incoming.1))
        .collect();
    let mut evict = Vec::new();
    if !idle_ttl.is_zero() {
        remaining.retain(|e| {
            // Keep an active run's coordinator warm while sibling workers in the same run are
            // parking; `shutdown_run` terminates it cleanly when the run finishes.
            let active_run_coordinator = e.member.is_coordinator() && e.run_dir == incoming.0;
            if !active_run_coordinator && now.saturating_duration_since(e.last_used) > idle_ttl {
                evict.push((e.run_dir.clone(), e.member.clone()));
                false
            } else {
                true
            }
        });
    }
    while remaining.len() >= max_workers {
        // Prefer evicting non-coordinator workers before evicting a warm coordinator.
        let Some((idx, _)) = remaining
            .iter()
            .enumerate()
            .min_by_key(|(_, e)| (e.member.is_coordinator(), e.last_used))
        else {
            break;
        };
        let oldest = remaining.remove(idx);
        evict.push((oldest.run_dir.clone(), oldest.member.clone()));
    }
    evict
}

/// Default warm ACP worker idle TTL (ignoring environment overrides).
pub const fn default_warm_idle_ttl() -> Duration {
    Duration::from_secs(DEFAULT_WARM_IDLE_TTL_SECS)
}

pub fn effective_max_warm_workers() -> usize {
    if let Ok(raw) = std::env::var("SWARM_MAX_WARM_WORKERS")
        && let Ok(n) = raw.trim().parse::<usize>()
    {
        return n;
    }
    DEFAULT_MAX_WARM_WORKERS
}

pub fn effective_warm_idle_ttl() -> Duration {
    if let Ok(raw) = std::env::var("SWARM_WARM_IDLE_TTL_SECS")
        && let Ok(secs) = raw.trim().parse::<u64>()
    {
        return Duration::from_secs(secs);
    }
    default_warm_idle_ttl()
}

pub(super) struct WarmAcpWorker {
    child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
    reader: tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    stderr_lines: Arc<StdMutex<VecDeque<String>>>,
    stderr_task: Option<tokio::task::JoinHandle<()>>,
    session_id: String,
    image_capable: bool,
    next_rpc_id: u64,
    model: String,
    reasoning_effort: Option<ReasoningEffort>,
    acp_command: Vec<String>,
    cwd: PathBuf,
    mcp_url: String,
    read_only: bool,
    last_used: Instant,
}

impl WarmAcpWorker {
    fn alloc_rpc_id(&mut self, count: u64) -> u64 {
        let mut id = self.next_rpc_id;
        // Skip init-reserved IDs (40..=41) if a long-lived worker reaches them.
        if id <= 41 && id.saturating_add(count) > 40 {
            id = 42;
        }
        self.next_rpc_id = id.saturating_add(count);
        id
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn matches_request(&self, req: &TurnRequest) -> bool {
        if req.fork_session {
            return false;
        }
        if self.cwd != req.cwd
            || self.acp_command != req.acp_command
            || self.read_only != req.read_only
            || self.mcp_url != req.mcp_url
        {
            return false;
        }
        if let Some(requested_sid) = &req.resume_session_id
            && requested_sid != &self.session_id
        {
            return false;
        }
        true
    }

    fn stderr_snapshot(&self) -> String {
        let Ok(buf) = self.stderr_lines.lock() else {
            return String::new();
        };
        buf.iter().cloned().collect::<Vec<_>>().join("\n")
    }

    async fn teardown(mut self) -> String {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
        if let Some(handle) = self.stderr_task.take() {
            let _ = tokio::time::timeout(std::time::Duration::from_millis(150), handle).await;
        }
        self.stderr_snapshot()
    }
}

impl Drop for WarmAcpWorker {
    fn drop(&mut self) {
        if let Some(handle) = self.stderr_task.take() {
            handle.abort();
        }
    }
}

#[derive(Default)]
pub(super) struct AcpWorkerPool {
    workers: Mutex<HashMap<PoolKey, WarmAcpWorker>>,
    config: AcpPoolConfig,
}

impl fmt::Debug for AcpWorkerPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AcpWorkerPool")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl AcpWorkerPool {
    pub(super) fn with_config(config: AcpPoolConfig) -> Self {
        Self {
            workers: Mutex::new(HashMap::new()),
            config,
        }
    }

    pub(super) async fn has_warm_worker(&self, run_dir: &Path, member: &MemberName) -> bool {
        let key = (run_dir.to_path_buf(), member.clone());
        self.workers.lock().await.contains_key(&key)
    }

    pub(super) async fn warm_worker_count(&self) -> usize {
        self.workers.lock().await.len()
    }

    pub(super) async fn run_turn(
        &self,
        req: TurnRequest,
        hub_home: &Path,
    ) -> Result<TurnOutcome, ProviderError> {
        let key = (req.run_dir.clone(), req.member.clone());
        let existing = self.workers.lock().await.remove(&key);

        let (mut worker, reused) = match existing {
            Some(mut w) => {
                if w.is_alive() && w.matches_request(&req) {
                    (w, true)
                } else {
                    let _ = w.teardown().await;
                    (spawn_and_init(&req, hub_home).await?, false)
                }
            }
            None => (spawn_and_init(&req, hub_home).await?, false),
        };

        if reused {
            sync_warm_worker_config(&mut worker, &req).await;
        }

        let include_system = !reused
            && !req.system_prompt.trim().is_empty()
            && !resumed_requested_session(&req, &worker.session_id);
        let full_prompt = if include_system {
            format!("{}\n\n---\n\n{}", req.system_prompt, req.user_message)
        } else {
            req.user_message.clone()
        };
        let prompt_blocks =
            match build_acp_prompt_blocks(&full_prompt, &req.attachments, worker.image_capable) {
                Ok(blocks) => blocks,
                Err(err) => {
                    let _ = worker.teardown().await;
                    return Err(err);
                }
            };

        let (prompt_resp, collected_text) =
            match execute_warm_prompt(&mut worker, &req, &prompt_blocks).await {
                Ok(pair) => pair,
                Err(err) => {
                    let stderr_tail = worker.teardown().await;
                    let scrubbed = redact_with_vault_secrets(hub_home, &stderr_tail);
                    return Err(attach_stderr_tail(
                        err,
                        &req.member,
                        &req.acp_command,
                        &scrubbed,
                    ));
                }
            };

        let outcome = finish_acp_turn(
            &prompt_resp,
            &req.member,
            &req.model,
            &req.acp_command,
            worker.session_id.clone(),
            &collected_text,
            hub_home,
        );

        match outcome {
            Ok(ok) if req.keep_warm && !ok.quota_exhausted && worker.is_alive() => {
                worker.last_used = self.config.now();
                self.park_with_eviction(key, worker).await;
                Ok(ok)
            }
            Ok(ok) => {
                let _ = worker.teardown().await;
                Ok(ok)
            }
            Err(err) => {
                let _ = worker.teardown().await;
                Err(err)
            }
        }
    }

    async fn park_with_eviction(&self, key: PoolKey, worker: WarmAcpWorker) {
        let max_workers = self.config.effective_max_workers();
        if max_workers == 0 {
            let _ = worker.teardown().await;
            return;
        }
        let ttl = self.config.effective_idle_ttl();
        let now = self.config.now();
        let evicted: Vec<WarmAcpWorker> = {
            let mut guard = self.workers.lock().await;
            let snapshot: Vec<WarmPoolEntry> = guard
                .iter()
                .map(|((run_dir, member), w)| WarmPoolEntry {
                    run_dir: run_dir.clone(),
                    member: member.clone(),
                    last_used: w.last_used,
                })
                .collect();
            let evict_keys = select_warm_pool_evictions(&snapshot, &key, now, max_workers, ttl);
            let mut to_remove = Vec::with_capacity(evict_keys.len());
            for k in evict_keys {
                if let Some(w) = guard.remove(&k) {
                    to_remove.push(w);
                }
            }
            if let Some(prev) = guard.insert(key, worker) {
                to_remove.push(prev);
            }
            to_remove
        };
        for w in evicted {
            let _ = w.teardown().await;
        }
    }

    pub(super) async fn release_worker(&self, run_dir: &Path, member: &MemberName) {
        let key = (run_dir.to_path_buf(), member.clone());
        let removed = self.workers.lock().await.remove(&key);
        if let Some(worker) = removed {
            let _ = worker.teardown().await;
        }
    }

    pub(super) async fn shutdown_run(&self, run_dir: &Path) {
        let to_kill: Vec<WarmAcpWorker> = {
            let mut guard = self.workers.lock().await;
            let keys: Vec<PoolKey> = guard
                .keys()
                .filter(|(dir, _)| dir == run_dir)
                .cloned()
                .collect();
            keys.into_iter().filter_map(|k| guard.remove(&k)).collect()
        };
        for worker in to_kill {
            let _ = worker.teardown().await;
        }
    }
}

async fn sync_warm_worker_config(worker: &mut WarmAcpWorker, req: &TurnRequest) {
    if !req.model.trim().is_empty() && req.model != worker.model {
        let id = worker.alloc_rpc_id(1);
        apply_acp_model_with_id(
            req,
            &worker.session_id,
            id,
            &mut worker.stdin,
            &mut worker.reader,
        )
        .await;
        worker.model.clone_from(&req.model);
    }
    if req.reasoning_effort != worker.reasoning_effort {
        if let Some(effort) = req.reasoning_effort {
            let id = worker.alloc_rpc_id(2);
            apply_acp_reasoning_effort(
                req,
                &worker.session_id,
                effort,
                id,
                &mut worker.stdin,
                &mut worker.reader,
            )
            .await;
        }
        worker.reasoning_effort = req.reasoning_effort;
    }
}

/// Applies per-role reasoning effort via ACP `session/set_config_option`.
/// Tries `configId: "reasoning_effort"` first, then falls back to Antigravity ACP's
/// `configId: "thought_level"` on JSON-RPC error using `rpc_id + 1`.
pub(super) async fn apply_acp_reasoning_effort(
    req: &TurnRequest,
    session_id: &str,
    effort: ReasoningEffort,
    rpc_id: u64,
    stdin: &mut tokio::process::ChildStdin,
    reader: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
) {
    let _ = send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": rpc_id,
            "method": "session/set_config_option",
            "params": {
                "sessionId": session_id,
                "configId": "reasoning_effort",
                "value": effort.acp_config_value(),
            }
        }),
        &req.member,
    )
    .await;
    let first_resp = read_until_id(reader, stdin, rpc_id, ReadOpts::from_req(req)).await;
    if let Ok(val) = first_resp
        && val.get("error").is_none()
    {
        return;
    }
    let fallback_id = rpc_id.saturating_add(1);
    let _ = send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": fallback_id,
            "method": "session/set_config_option",
            "params": {
                "sessionId": session_id,
                "configId": "thought_level",
                "value": effort.acp_thought_level_value(),
            }
        }),
        &req.member,
    )
    .await;
    let _ = read_until_id(reader, stdin, fallback_id, ReadOpts::from_req(req)).await;
}

async fn execute_warm_prompt(
    worker: &mut WarmAcpWorker,
    req: &TurnRequest,
    prompt_blocks: &[serde_json::Value],
) -> Result<(serde_json::Value, String), ProviderError> {
    let prompt_id = worker.alloc_rpc_id(1);
    send_rpc(
        &mut worker.stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": prompt_id,
            "method": "session/prompt",
            "params": {
                "sessionId": worker.session_id,
                "prompt": prompt_blocks
            }
        }),
        &req.member,
    )
    .await?;

    let mut collected_text = String::new();
    let prompt_resp = read_until_id(
        &mut worker.reader,
        &mut worker.stdin,
        prompt_id,
        ReadOpts {
            collected_text: Some(&mut collected_text),
            ..ReadOpts::from_req(req)
        },
    )
    .await?;
    Ok((prompt_resp, collected_text))
}

/// Whether a freshly spawned worker's session is the one the request asked to resume. When
/// `session/resume` fails the driver falls back to `session/new`, which returns a different id;
/// that new session has never seen the role prompt.
fn resumed_requested_session(req: &TurnRequest, session_id: &str) -> bool {
    !req.fork_session && req.resume_session_id.as_deref() == Some(session_id)
}

async fn spawn_and_init(
    req: &TurnRequest,
    hub_home: &Path,
) -> Result<WarmAcpWorker, ProviderError> {
    let mut child = spawn_acp_child(req, hub_home)?;
    let mut stdin = child.stdin.take().ok_or_else(|| ProviderError::Transport {
        member: req.member.to_string(),
        reason: "ACP stdin unavailable".to_owned(),
    })?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| ProviderError::Transport {
            member: req.member.to_string(),
            reason: "ACP stdout unavailable".to_owned(),
        })?;
    let stderr_lines = Arc::new(StdMutex::new(VecDeque::with_capacity(MAX_STDERR_LINES)));
    let stderr_buf = Arc::clone(&stderr_lines);
    let stderr_task = child.stderr.take().map(|pipe| {
        tokio::spawn(async move {
            let mut r = BufReader::new(pipe).lines();
            while let Ok(Some(line)) = r.next_line().await {
                if let Ok(mut buf) = stderr_buf.lock() {
                    while buf.len() >= MAX_STDERR_LINES {
                        buf.pop_front();
                    }
                    buf.push_back(line);
                }
            }
        })
    });
    let mut reader = BufReader::new(stdout).lines();

    let (session_id, image_capable, next_rpc_id) =
        match initialize_acp_session(req, &mut stdin, &mut reader).await {
            Ok(res) => res,
            Err(err) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                if let Some(h) = stderr_task {
                    let _ = tokio::time::timeout(std::time::Duration::from_millis(150), h).await;
                }
                let stderr_tail = stderr_lines
                    .lock()
                    .map(|b| b.iter().cloned().collect::<Vec<_>>().join("\n"))
                    .unwrap_or_default();
                let scrubbed = redact_with_vault_secrets(hub_home, &stderr_tail);
                return Err(attach_stderr_tail(
                    err,
                    &req.member,
                    &req.acp_command,
                    &scrubbed,
                ));
            }
        };

    Ok(WarmAcpWorker {
        child,
        stdin,
        reader,
        stderr_lines,
        stderr_task,
        session_id,
        image_capable,
        next_rpc_id,
        model: req.model.clone(),
        reasoning_effort: req.reasoning_effort,
        acp_command: req.acp_command.clone(),
        cwd: req.cwd.clone(),
        mcp_url: req.mcp_url.clone(),
        read_only: req.read_only,
        last_used: Instant::now(),
    })
}
