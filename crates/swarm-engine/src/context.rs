//! Shared engine services and the per-run context every action task works against.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use swarm_checks::{BuildJobLimiter, CheckCache, CheckContext, CheckRunner, ProjectCheckRegistry};
use swarm_core::config::EffectiveConfig;
use swarm_core::ids::{CommitSha, MemberName, RepoId, RunId};
use swarm_core::ports::{DomainEvent, DriverKind};
use swarm_core::scheduler::{RunSnapshot, RunState, SchedulerEvent};
use swarm_core::types::{SandboxMode, SandboxPolicy, UsageMetrics};
use swarm_drivers::DriverExecutor;
use swarm_git::RunWorkspaces;
use swarm_git::tree::{changed_files_between, compute_code_tree_oid};
use swarm_store::{HubStore, RunStore};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use crate::error::EngineError;
use crate::mcp_server::AgentMcpServer;
use crate::options::{EngineOptions, spec_test_commands_for_paths};
use crate::time::now_utc;

/// Services shared by every run of one engine.
pub(crate) struct Shared {
    pub hub: HubStore,
    pub opts: EngineOptions,
    pub driver: Arc<dyn DriverExecutor>,
    pub project_checks: Arc<ProjectCheckRegistry>,
    pub build_jobs: BuildJobLimiter,
    pub check_cache: Arc<CheckCache>,
    pub events: broadcast::Sender<DomainEvent>,
}

impl Shared {
    /// `<hub_home>/runs/<run-id>`: the run's `run.db` folder.
    pub(crate) fn run_db_dir(&self, run_id: &RunId) -> PathBuf {
        self.opts.hub_home.join("runs").join(run_id.as_str())
    }
}

/// Messages into a run's event loop (the only writer of its snapshot).
#[derive(Debug)]
pub(crate) enum Msg {
    /// A scheduler event; `reply` reports whether the scheduler accepted it.
    Event {
        event: SchedulerEvent,
        reply: Option<oneshot::Sender<Result<(), EngineError>>>,
    },
    /// A finished turn's spend; the reply says whether its output may be acted on.
    TurnDone {
        member: MemberName,
        usage: UsageMetrics,
        turns: u32,
        reply: oneshot::Sender<bool>,
    },
    /// A task finished (its events were sent before this).
    Done {
        key: String,
    },
    /// A task failed; surfaced as `DomainEvent::RunError`.
    Failed {
        message: String,
    },
    /// Re-dispatch whatever the snapshot shows as pending.
    Recover,
    Shutdown,
}

/// Everything one run's tasks share.
pub(crate) struct RunCtx {
    pub shared: Arc<Shared>,
    pub run_id: RunId,
    pub repo_id: RepoId,
    pub goal: String,
    pub base_sha: CommitSha,
    /// Owner opt-in check flags of this launch (empty after a restart: the checks they
    /// triggered are already in the snapshot's required checks).
    pub opt_in_flags: BTreeSet<String>,
    pub config: EffectiveConfig,
    pub rules: Vec<(String, String)>,
    pub jig_hints: Vec<String>,
    pub test_command: Option<Vec<String>>,
    pub available: Vec<DriverKind>,
    pub workspaces: Arc<RunWorkspaces>,
    pub store: RunStore,
    pub checks: CheckRunner,
    pub mcp: AgentMcpServer,
    pub snapshot: RwLock<RunSnapshot>,
    pub tx: mpsc::UnboundedSender<Msg>,
    pub cancel: watch::Sender<bool>,
    pub state: watch::Sender<RunState>,
    pub member_locks: Mutex<HashMap<MemberName, Arc<tokio::sync::Mutex<()>>>>,
    /// Council fix heads (reviewed by the next blind council, not by a ticket sign-off).
    pub fix_heads: Mutex<Vec<CommitSha>>,
    /// Serialises `@coordinator` exception turns, so each one reads the state the previous
    /// one left (taken before, and never while holding, a member lock).
    pub exc_lock: tokio::sync::Mutex<()>,
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl RunCtx {
    /// A copy of the current snapshot.
    pub(crate) fn snap(&self) -> RunSnapshot {
        self.snapshot
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn set_snap(&self, snapshot: RunSnapshot) {
        let state = snapshot.state;
        *self
            .snapshot
            .write()
            .unwrap_or_else(PoisonError::into_inner) = snapshot;
        self.state.send_replace(state);
    }

    /// Feeds `event` to the loop (dropped silently once the loop has stopped).
    pub(crate) fn send(&self, event: SchedulerEvent) {
        if self.tx.send(Msg::Event { event, reply: None }).is_err() {
            tracing::debug!(run = %self.run_id, "event after run loop stopped");
        }
    }

    /// Persists and broadcasts a domain event.
    pub(crate) async fn emit(&self, event: DomainEvent) {
        if let Err(err) = self.store.append_event(&event, &now_utc()).await {
            tracing::warn!(run = %self.run_id, %err, "cannot persist domain event");
        }
        let _no_subscribers = self.shared.events.send(event);
    }

    pub(crate) fn repo_path(&self) -> &Path {
        self.workspaces.repo_path()
    }

    /// Serializes the turns of one member (a session is never driven twice at once).
    pub(crate) fn member_lock(&self, member: &MemberName) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(lock(&self.member_locks).entry(member.clone()).or_default())
    }

    /// The sandbox every check subprocess runs under (hub secrets and sibling workspaces are
    /// listed even when the sandbox is off, so the policy is the same either way).
    pub(crate) fn check_sandbox(&self, worktree: &Path) -> SandboxPolicy {
        let worktree = worktree.to_string_lossy().into_owned();
        let mode = self
            .shared
            .opts
            .verify_sandbox_override
            .unwrap_or(self.config.verify_sandbox_mode);
        SandboxPolicy {
            mode,
            read_only: false,
            extra_writable_caches: match mode {
                SandboxMode::Off => Vec::new(),
                SandboxMode::Enforced => self.config.extra_writable_caches.clone(),
            },
            denied_read_paths: self.check_denied_paths(),
            allowed_read_paths: Vec::new(),
            writable_session_dirs: Vec::new(),
            ..SandboxPolicy::off(worktree)
        }
    }

    /// Hub secrets plus every workspace that is not this run's (its run dir and blind
    /// export): a check never reads another run's, repo's or repair's worktree.
    fn check_denied_paths(&self) -> Vec<String> {
        let layout = &self.shared.opts.workspace_root;
        let keep = [
            layout.run_dir(&self.repo_id, &self.run_id),
            layout.blind_export_dir(&self.repo_id, &self.run_id),
        ];
        let keep: Vec<&Path> = keep.iter().map(PathBuf::as_path).collect();
        let mut denied = swarm_sandbox::sibling_workspace_dirs(layout.path(), &keep);
        denied.extend(self.hub_secret_paths());
        denied
    }

    /// Hub files and user credentials no agent or check may read: `run.db` and `hub.db` hold
    /// every member token, `mcp/` every member's MCP config, `hub.token` the Hub's. Listed whether or not they exist yet, so a member's
    /// policy (part of its warm-pool key) never changes between turns.
    pub(crate) fn hub_secret_paths(&self) -> Vec<String> {
        hub_secret_paths(&self.shared.opts.hub_home)
    }

    /// A check context for `commit` checked out at `worktree`.
    pub(crate) async fn check_ctx(
        &self,
        worktree: &Path,
        commit: &CommitSha,
    ) -> Result<CheckContext, EngineError> {
        let repo = self.repo_path();
        let code_tree_oid = compute_code_tree_oid(repo, commit.as_str()).await?;
        let changed_files =
            changed_files_between(repo, self.base_sha.as_str(), commit.as_str()).await?;
        Ok(CheckContext {
            repo_path: repo.to_path_buf(),
            worktree_path: worktree.to_path_buf(),
            base_sha: self.base_sha.clone(),
            commit_sha: commit.clone(),
            code_tree_oid,
            rigour: self.snap().rigour,
            effective_config: self.config.clone(),
            changed_files,
            opt_in_flags: self.opt_in_flags.clone(),
            sandbox: self.check_sandbox(worktree),
            timeout: self.shared.opts.check_timeout,
        })
    }

    /// The spec test command, or a clear error when the run has none.
    pub(crate) fn spec_test_command(&self) -> Result<&[String], EngineError> {
        self.test_command
            .as_deref()
            .filter(|c| !c.is_empty())
            .ok_or_else(|| EngineError::Preflight("no spec test command for this run".to_owned()))
    }

    /// The spec test commands for test files `paths` in `worktree` (one per language; the
    /// owner's explicit `spec_test_command` always wins, the run's command is the fallback).
    pub(crate) fn spec_test_commands(
        &self,
        worktree: &Path,
        paths: &[String],
    ) -> Result<Vec<Vec<String>>, EngineError> {
        spec_test_commands_for_paths(
            worktree,
            paths,
            self.shared.opts.spec_test_command.as_deref(),
            self.test_command.as_deref(),
        )
    }
}

impl RunCtx {
    /// Feeds `event` to the loop and waits for the scheduler's verdict.
    pub(crate) async fn submit(&self, event: SchedulerEvent) -> Result<(), EngineError> {
        let (reply, verdict) = oneshot::channel();
        self.tx
            .send(Msg::Event {
                event,
                reply: Some(reply),
            })
            .map_err(|e| EngineError::Conflict(format!("run '{}' stopped: {e}", self.run_id)))?;
        verdict
            .await
            .map_err(|e| EngineError::Conflict(format!("run '{}' stopped: {e}", self.run_id)))?
    }

    /// Posts hub feedback to `channel` (a member reads its own channel in its next prompt).
    pub(crate) async fn feedback(&self, channel: &str, body: &str) {
        let posted = self
            .store
            .post_message(channel, "hub", body, &now_utc())
            .await;
        if let Err(err) = posted {
            tracing::warn!(run = %self.run_id, %err, "cannot post feedback");
        }
    }

    /// The ticket `id` from the current snapshot.
    pub(crate) fn ticket(
        &self,
        id: &swarm_core::ids::TicketId,
    ) -> Result<swarm_core::ticket::Ticket, EngineError> {
        self.snap()
            .tickets
            .into_iter()
            .find(|t| &t.id == id)
            .ok_or_else(|| EngineError::NotFound(format!("ticket '{id}'")))
    }

    /// `builders/<ticket>`, created at the ticket base (else run-root head) if missing.
    pub(crate) async fn ticket_worktree(
        &self,
        ticket: &swarm_core::ids::TicketId,
        start: Option<&CommitSha>,
    ) -> Result<PathBuf, EngineError> {
        let path = self.workspaces.builders_dir().join(ticket.as_str());
        if path.exists() {
            return Ok(path);
        }
        let start = match start {
            Some(sha) => sha.clone(),
            None => self
                .snap()
                .run_root_head
                .ok_or_else(|| EngineError::Conflict("run-root has no head".to_owned()))?,
        };
        Ok(self
            .workspaces
            .create_ticket_worktree(ticket, &start, true)
            .await?)
    }

    /// Hub-commits `worktree` as `author` (agents never touch `.git`); a clean worktree
    /// yields its current `HEAD`.
    pub(crate) async fn commit_or_head(
        &self,
        worktree: &Path,
        author: &MemberName,
        message: &str,
    ) -> Result<CommitSha, EngineError> {
        if swarm_git::tree::is_clean_worktree(worktree).await? {
            return Ok(swarm_git::tree::rev_parse_head(worktree).await?);
        }
        let email = format!("{author}@swarm-runner.local");
        Ok(self
            .workspaces
            .commit_worktree(worktree, author.as_str(), &email, message)
            .await?)
    }
}

/// See [`RunCtx::hub_secret_paths`].
pub(crate) fn hub_secret_paths(home: &Path) -> Vec<String> {
    swarm_sandbox::default_denied_read_paths(Some(home))
}

/// The member name hub-run checks are recorded under.
pub(crate) fn hub_actor() -> Result<MemberName, EngineError> {
    Ok(MemberName::parse("hub")?)
}

/// `text` cut to `max` bytes on a char boundary.
pub(crate) fn clip(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n... [truncated]", &text[..end])
}
