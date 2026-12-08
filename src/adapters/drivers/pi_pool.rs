use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Instant;

use serde_json::json;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::Mutex;

use crate::adapters::drivers::acp::{effective_max_warm_workers, effective_warm_idle_ttl};
use crate::adapters::drivers::pi_rpc::{
    active_resume_session_id, build_pi_rpc_args, compose_pi_prompt, consume_pi_stream,
    finish_pi_turn, maybe_query_pi_session_id, probe_pi_session_id, resolve_pi_binary,
    send_pi_command, write_pi_mcp_extension,
};
use crate::adapters::drivers::{TurnOutcome, TurnRequest};
use crate::adapters::platform::background_tokio_command;
use crate::adapters::provider::ProviderError;
use crate::adapters::secrets::apply_vault_env_tokio;
use crate::adapters::worktree_cache;
use crate::core::reasoning::ReasoningEffort;
use crate::core::types::MemberName;

const MAX_STDERR_LINES: usize = 200;

type PoolKey = (PathBuf, MemberName);

pub(super) struct WarmPiWorker {
    child: tokio::process::Child,
    stdin: Option<tokio::process::ChildStdin>,
    lines: tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    stderr_lines: Arc<StdMutex<VecDeque<String>>>,
    stderr_task: Option<tokio::task::JoinHandle<()>>,
    session_id: Option<String>,
    next_prompt_id: u64,
    model: String,
    reasoning_effort: Option<ReasoningEffort>,
    acp_command: Vec<String>,
    cwd: PathBuf,
    mcp_url: String,
    read_only: bool,
    last_used: Instant,
}

impl WarmPiWorker {
    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn matches_request(&self, req: &TurnRequest) -> bool {
        if req.fork_session {
            return false;
        }
        self.model == req.model
            && self.reasoning_effort == req.reasoning_effort
            && self.acp_command == req.acp_command
            && self.cwd == req.cwd
            && self.mcp_url == req.mcp_url
            && self.read_only == req.read_only
    }

    fn stderr_snapshot(&self) -> String {
        let Ok(buf) = self.stderr_lines.lock() else {
            return String::new();
        };
        buf.iter().cloned().collect::<Vec<_>>().join("\n")
    }

    async fn teardown(mut self, completed: bool) -> (bool, String) {
        self.stdin.take();
        let process_failed =
            match tokio::time::timeout(std::time::Duration::from_millis(250), self.child.wait())
                .await
            {
                Ok(Ok(status)) => !status.success(),
                Ok(Err(_)) => true,
                Err(_) => {
                    let _ = self.child.kill().await;
                    let _ = self.child.wait().await;
                    !completed
                }
            };
        if let Some(handle) = self.stderr_task.take() {
            let _ = tokio::time::timeout(std::time::Duration::from_millis(150), handle).await;
        }
        (process_failed, self.stderr_snapshot())
    }
}

impl Drop for WarmPiWorker {
    fn drop(&mut self) {
        if let Some(handle) = self.stderr_task.take() {
            handle.abort();
        }
    }
}

#[derive(Default)]
pub(super) struct PiWorkerPool {
    workers: Mutex<HashMap<PoolKey, WarmPiWorker>>,
}

impl fmt::Debug for PiWorkerPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PiWorkerPool").finish_non_exhaustive()
    }
}

impl PiWorkerPool {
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
                    let _ = w.teardown(true).await;
                    (spawn_pi_worker(&req, hub_home)?, false)
                }
            }
            None => (spawn_pi_worker(&req, hub_home)?, false),
        };

        // A fresh process started with `--session <id>` only counts as resumed when pi reports
        // that same session; otherwise it is a new session that has never seen the role prompt.
        // Keep the id pi actually opened (unknown if it did not answer in time; the stream or the
        // `get_state` after the turn fills it in) so the supervisor never gets the stale one back.
        let is_resume = reused
            || match (active_resume_session_id(&req), worker.stdin.as_mut()) {
                (Some(requested), Some(stdin)) => {
                    let opened = probe_pi_session_id(stdin, &mut worker.lines, &req.member).await;
                    let same = opened.as_deref() == Some(requested);
                    worker.session_id = opened;
                    same
                }
                _ => false,
            };
        let prompt = compose_pi_prompt(
            &req.system_prompt,
            &req.user_message,
            &req.attachments,
            is_resume,
        );
        let prompt_id = format!("prompt-{}", worker.next_prompt_id);
        worker.next_prompt_id = worker.next_prompt_id.saturating_add(1);

        let prompt_cmd = json!({
            "id": prompt_id,
            "type": "prompt",
            "message": prompt,
        });

        let Some(stdin) = worker.stdin.as_mut() else {
            let _ = worker.teardown(false).await;
            return Err(ProviderError::Transport {
                member: req.member.to_string(),
                reason: "pi stdin pipe closed".to_owned(),
            });
        };

        if let Err(err) = send_pi_command(stdin, &prompt_cmd, &req.member).await {
            let _ = worker.teardown(false).await;
            return Err(err);
        }

        let mut stream = consume_pi_stream(
            &mut worker.lines,
            &prompt_id,
            worker.session_id.clone(),
            req.activity_tx.as_ref(),
        )
        .await;

        if let Some(stdin) = worker.stdin.as_mut() {
            maybe_query_pi_session_id(stdin, &mut worker.lines, &req.member, &mut stream).await;
        }

        if stream.session_id.is_some() {
            worker.session_id.clone_from(&stream.session_id);
        }

        let can_park = req.keep_warm
            && stream.completed
            && stream.error_message.is_none()
            && !stream.quota_exhausted
            && worker.is_alive();

        if can_park {
            let stderr_text = worker.stderr_snapshot();
            let outcome = finish_pi_turn(
                stream,
                false,
                &req.member,
                req.model,
                &stderr_text,
                hub_home,
            );
            match outcome {
                Ok(ok) => {
                    worker.last_used = Instant::now();
                    self.park_with_eviction(key, worker).await;
                    Ok(ok)
                }
                Err(err) => {
                    let _ = worker.teardown(false).await;
                    Err(err)
                }
            }
        } else {
            let (process_failed, stderr_text) = worker.teardown(stream.completed).await;
            finish_pi_turn(
                stream,
                process_failed,
                &req.member,
                req.model,
                &stderr_text,
                hub_home,
            )
        }
    }

    async fn park_with_eviction(&self, key: PoolKey, worker: WarmPiWorker) {
        let max_workers = effective_max_warm_workers();
        if max_workers == 0 {
            let _ = worker.teardown(true).await;
            return;
        }
        let ttl = effective_warm_idle_ttl();
        let now = Instant::now();
        let evicted: Vec<WarmPiWorker> = {
            let mut guard = self.workers.lock().await;
            let mut to_remove = Vec::new();
            let expired_keys: Vec<PoolKey> = guard
                .iter()
                .filter(|(_, w)| !ttl.is_zero() && now.saturating_duration_since(w.last_used) > ttl)
                .map(|(k, _)| k.clone())
                .collect();
            for k in expired_keys {
                if let Some(w) = guard.remove(&k) {
                    to_remove.push(w);
                }
            }
            while guard.len() >= max_workers {
                let Some(oldest_key) = guard
                    .iter()
                    .min_by_key(|(_, w)| w.last_used)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                if let Some(w) = guard.remove(&oldest_key) {
                    to_remove.push(w);
                }
            }
            if let Some(prev) = guard.insert(key, worker) {
                to_remove.push(prev);
            }
            to_remove
        };
        for w in evicted {
            let _ = w.teardown(true).await;
        }
    }

    pub(super) async fn release_worker(&self, run_dir: &Path, member: &MemberName) {
        let key = (run_dir.to_path_buf(), member.clone());
        let removed = self.workers.lock().await.remove(&key);
        if let Some(worker) = removed {
            let _ = worker.teardown(true).await;
        }
    }

    pub(super) async fn shutdown_run(&self, run_dir: &Path) {
        let to_kill: Vec<WarmPiWorker> = {
            let mut guard = self.workers.lock().await;
            let keys: Vec<PoolKey> = guard
                .keys()
                .filter(|(dir, _)| dir == run_dir)
                .cloned()
                .collect();
            keys.into_iter().filter_map(|k| guard.remove(&k)).collect()
        };
        for worker in to_kill {
            let _ = worker.teardown(true).await;
        }
    }
}

fn spawn_pi_worker(req: &TurnRequest, hub_home: &Path) -> Result<WarmPiWorker, ProviderError> {
    let ext_path = if req.mcp_url.trim().is_empty() {
        None
    } else {
        let path = write_pi_mcp_extension(&req.run_dir, &req.member, &req.mcp_url, &req.mcp_token)
            .map_err(|err| ProviderError::SpawnFailed {
                member: req.member.to_string(),
                reason: format!("failed to write Pi MCP board extension: {err}"),
            })?;
        Some(path)
    };

    let (program, prefix_args) = resolve_pi_binary(&req.acp_command);
    let rpc_args = build_pi_rpc_args(req, ext_path.as_deref());

    let mut cmd = background_tokio_command(&program);
    cmd.args(prefix_args)
        .args(rpc_args)
        .current_dir(&req.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    apply_vault_env_tokio(&mut cmd, hub_home);
    worktree_cache::apply_build_cache_env_tokio(&mut cmd, None, &req.cwd);

    let mut child = cmd.spawn().map_err(|err| ProviderError::SpawnFailed {
        member: req.member.to_string(),
        reason: format!("failed to spawn `{program}`: {err}"),
    })?;

    let stdin = child.stdin.take().ok_or_else(|| ProviderError::Transport {
        member: req.member.to_string(),
        reason: "pi stdin pipe unavailable".to_owned(),
    })?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| ProviderError::Transport {
            member: req.member.to_string(),
            reason: "pi stdout pipe unavailable".to_owned(),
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

    Ok(WarmPiWorker {
        child,
        stdin: Some(stdin),
        lines: BufReader::new(stdout).lines(),
        stderr_lines,
        stderr_task,
        session_id: active_resume_session_id(req).map(ToOwned::to_owned),
        next_prompt_id: 1,
        model: req.model.clone(),
        reasoning_effort: req.reasoning_effort,
        acp_command: req.acp_command.clone(),
        cwd: req.cwd.clone(),
        mcp_url: req.mcp_url.clone(),
        read_only: req.read_only,
        last_used: Instant::now(),
    })
}
