//! `EngineManager`: the engine control surface the CLI, desktop app and Hub call.

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use swarm_checks::{BuildJobLimiter, CheckCache, ProjectCheckRegistry, default_max_build_jobs};
use swarm_core::gates::DecisionStatus;
use swarm_core::ids::{DecisionCardId, MemberName, RepoId, RunId, TicketId};
use swarm_core::ports::DomainEvent;
use swarm_core::scheduler::{RunState, SchedulerEvent, WorkflowScheduler};
use swarm_drivers::DriverExecutor;
use swarm_drivers::providers::ProviderHealth;
use swarm_git::{
    ApplyOutcome, GcReport, apply_run_branch, prune_workspaces, repo_id_from_path, scan_workspaces,
};
use swarm_store::{HubRepoEntry, HubRunEntry, HubStore, PrBabysitterState};
use tokio::sync::{Mutex, broadcast};

use crate::context::{Msg, RunCtx, Shared, lock};
use crate::error::EngineError;
use crate::gitx;
use crate::hub_lock::HubLock;
use crate::launch::{self, LaunchRequest, LaunchSpec};
use crate::options::EngineOptions;
use crate::runtime::RunRuntime;
use crate::time::now_utc;

/// Capacity of the domain event broadcast (slow subscribers see `Lagged`).
const EVENT_CAPACITY: usize = 1024;

/// The owner's answer to a decision card.
#[derive(Debug, Clone, Default)]
pub struct DecisionResolution {
    pub approved: bool,
    pub choice: Option<String>,
    pub note: Option<String>,
    /// Budget pauses only: the raised cost cap.
    pub new_max_cost_usd: Option<f64>,
    /// Budget pauses only: the raised per-member turn cap.
    pub new_max_turns_per_worker: Option<u32>,
}

/// Host health as `swarm doctor` reports it.
#[derive(Debug, Clone)]
pub struct DoctorReport {
    pub git_version: Option<String>,
    /// git >= 2.38 (needed for the speculative merge train).
    pub git_ok: bool,
    pub providers: Vec<ProviderHealth>,
    pub hub_home: PathBuf,
    pub live_runs: usize,
}

/// Owns every live run of one Hub home (exclusively: see `hub.lock`).
pub struct EngineManager {
    pub(crate) shared: Arc<Shared>,
    pub(crate) runs: Mutex<HashMap<RunId, RunRuntime>>,
    /// Released by `shutdown` (or drop), so the same home can be opened again.
    hub_lock: std::sync::Mutex<Option<HubLock>>,
}

impl fmt::Debug for EngineManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EngineManager")
            .field("hub_home", &self.shared.opts.hub_home)
            .finish_non_exhaustive()
    }
}

impl EngineManager {
    /// Takes `<hub_home>/hub.lock` (failing while another engine holds it), opens
    /// `<hub_home>/hub.db`, reconciles every unfinished run from its `run.db`, and (when
    /// `opts.resume_runs`) resumes the ones still live.
    pub async fn open(
        opts: EngineOptions,
        driver: Arc<dyn DriverExecutor>,
        project_checks: ProjectCheckRegistry,
    ) -> Result<Self, EngineError> {
        tokio::fs::create_dir_all(&opts.hub_home).await?;
        let hub_lock = HubLock::acquire(&opts.hub_home)?;
        // MCP configs of a previous engine are dead (their servers are gone).
        match tokio::fs::remove_dir_all(opts.hub_home.join("mcp")).await {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        let hub = HubStore::open(opts.hub_home.join("hub.db")).await?;
        let run_envs = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let driver: Arc<dyn DriverExecutor> = Arc::new(crate::env_driver::EnvInjectingDriver::new(
            driver,
            Arc::clone(&run_envs),
        ));
        let shared = Arc::new(Shared {
            hub,
            opts,
            driver,
            run_envs,
            project_checks: Arc::new(project_checks),
            build_jobs: BuildJobLimiter::new(default_max_build_jobs())?,
            check_cache: Arc::new(CheckCache::new()),
            events: broadcast::channel(EVENT_CAPACITY).0,
        });
        let mut runs = HashMap::new();
        let resume = shared.opts.resume_runs;
        for entry in shared.hub.list_runs(None).await? {
            if !resume || entry.state.is_terminal() {
                continue;
            }
            match launch::resume(&shared, &entry).await {
                Ok(Some(runtime)) => {
                    runs.insert(entry.id.clone(), runtime);
                }
                Ok(None) => {}
                Err(err) => tracing::warn!(run = %entry.id, %err, "cannot resume run"),
            }
        }
        Ok(Self {
            shared,
            runs: Mutex::new(runs),
            hub_lock: std::sync::Mutex::new(Some(hub_lock)),
        })
    }

    /// Registers (or returns the existing entry for) the git checkout at `path`; `name`
    /// defaults to the folder name.
    pub async fn register_repo(
        &self,
        path: &Path,
        name: Option<&str>,
    ) -> Result<HubRepoEntry, EngineError> {
        let canonical = tokio::fs::canonicalize(path).await?;
        swarm_git::tree::rev_parse_head(&canonical).await?;
        let path_str = canonical.to_string_lossy().into_owned();
        if let Some(found) = self.shared.hub.get_repo_by_path(&path_str).await? {
            return Ok(found);
        }
        let entry = HubRepoEntry {
            id: repo_id_from_path(&canonical)?,
            name: match name.map(str::trim).filter(|n| !n.is_empty()) {
                Some(name) => name.to_owned(),
                None => canonical
                    .file_name()
                    .map_or_else(|| path_str.clone(), |n| n.to_string_lossy().into_owned()),
            },
            path: path_str,
            default_base_branch: gitx::current_branch(&canonical)
                .await?
                .unwrap_or_else(|| "main".to_owned()),
            github_enabled: false,
            created_at_utc: now_utc(),
        };
        self.shared.hub.register_repo(&entry).await?;
        Ok(entry)
    }

    pub async fn list_repos(&self) -> Result<Vec<HubRepoEntry>, EngineError> {
        Ok(self.shared.hub.list_repos().await?)
    }

    /// Turns the GitHub integration (PR landing, babysitting) of a repo on or off.
    pub async fn update_repo_github(
        &self,
        repo_id: &RepoId,
        github_enabled: bool,
    ) -> Result<HubRepoEntry, EngineError> {
        let repo = self.repo(repo_id).await?;
        let hub = &self.shared.hub;
        hub.update_repo_settings(repo_id, &repo.default_base_branch, github_enabled)
            .await?;
        self.repo(repo_id).await
    }

    pub(crate) async fn repo(&self, repo_id: &RepoId) -> Result<HubRepoEntry, EngineError> {
        self.shared
            .hub
            .get_repo(repo_id)
            .await?
            .ok_or_else(|| EngineError::NotFound(format!("repo '{repo_id}'")))
    }

    /// Launches a run.
    pub async fn launch_run(&self, spec: LaunchSpec) -> Result<RunId, EngineError> {
        self.launch(spec, None).await
    }

    /// Launches a run with the audited local-CLI waiver for owner-decision-only gates. Only
    /// the local CLI may call this; remote surfaces use [`Self::launch_run`].
    pub async fn launch_run_with_cli_override(
        &self,
        spec: LaunchSpec,
        reason: String,
    ) -> Result<RunId, EngineError> {
        if reason.trim().is_empty() {
            return Err(EngineError::InvalidInput(
                "a CLI override needs a reason".to_owned(),
            ));
        }
        self.launch(spec, Some(reason)).await
    }

    async fn launch(
        &self,
        spec: LaunchSpec,
        cli_override_reason: Option<String>,
    ) -> Result<RunId, EngineError> {
        self.reap().await;
        let req = LaunchRequest {
            repo: self.repo(&spec.repo_id).await?,
            spec,
            cli_override_reason,
        };
        let runtime = launch::launch(&self.shared, req).await?;
        let run_id = runtime.ctx.run_id.clone();
        self.runs.lock().await.insert(run_id.clone(), runtime);
        Ok(run_id)
    }

    /// Forgets run loops that have ended (their state lives on in `run.db`).
    pub(crate) async fn reap(&self) {
        self.runs.lock().await.retain(|_, r| !r.task.is_finished());
    }

    /// The live context of `run_id`.
    pub(crate) async fn live(&self, run_id: &RunId) -> Result<Arc<RunCtx>, EngineError> {
        self.reap().await;
        let runs = self.runs.lock().await;
        let runtime = runs
            .get(run_id)
            .ok_or_else(|| EngineError::run_closed(run_id))?;
        Ok(Arc::clone(&runtime.ctx))
    }

    async fn submit(&self, run_id: &RunId, event: SchedulerEvent) -> Result<(), EngineError> {
        self.live(run_id).await?.submit(event).await
    }

    /// Pauses the run (directly in its stores when no loop drives it here).
    pub async fn pause_run(&self, run_id: &RunId) -> Result<(), EngineError> {
        self.advance(run_id, SchedulerEvent::OwnerPaused).await
    }

    /// Resumes an owner pause (budget and gate pauses resolve through their decision card).
    pub async fn resume_run(&self, run_id: &RunId) -> Result<(), EngineError> {
        self.submit(run_id, SchedulerEvent::OwnerResumed).await
    }

    /// Cancels the run; in-flight turns are interrupted. A stored run that is not live (say
    /// its driver is missing after a restart) is cancelled directly in `run.db` and `hub.db`.
    pub async fn cancel_run(&self, run_id: &RunId) -> Result<(), EngineError> {
        self.advance(run_id, SchedulerEvent::OwnerCancelled).await
    }

    /// `event` to the live run loop, else applied to the stored snapshot (`run.db` first).
    async fn advance(&self, run_id: &RunId, event: SchedulerEvent) -> Result<(), EngineError> {
        if let Ok(ctx) = self.live(run_id).await {
            return ctx.submit(event).await;
        }
        let store = self.run_store(run_id).await?;
        let mut snap = store
            .load_snapshot()
            .await?
            .ok_or_else(|| EngineError::NotFound(format!("snapshot of '{run_id}'")))?;
        if snap.state.is_terminal() {
            return Err(EngineError::Conflict(format!(
                "run '{run_id}' is already {}",
                snap.state.as_str()
            )));
        }
        WorkflowScheduler::advance(&mut snap, event)?;
        store.save_snapshot(&snap).await?;
        crate::sync::reconcile(&self.shared.hub, &snap).await?;
        let event = DomainEvent::RunStateChanged {
            run_id: run_id.clone(),
            state: snap.state,
        };
        store.append_event(&event, &now_utc()).await?;
        let _no_subscribers = self.shared.events.send(event);
        Ok(())
    }

    pub async fn retry_ticket(&self, run_id: &RunId, ticket: &TicketId) -> Result<(), EngineError> {
        let event = SchedulerEvent::TicketRetried {
            ticket_id: ticket.clone(),
        };
        self.submit(run_id, event).await
    }

    pub async fn cancel_ticket(
        &self,
        run_id: &RunId,
        ticket: &TicketId,
    ) -> Result<(), EngineError> {
        let event = SchedulerEvent::TicketCancelled {
            ticket_id: ticket.clone(),
        };
        self.submit(run_id, event).await
    }

    /// Posts an owner message to `channel` (`all` or a member name); members read it at their
    /// next turn. Blinded judges never see steering.
    pub async fn steer(
        &self,
        run_id: &RunId,
        channel: &str,
        message: &str,
    ) -> Result<(), EngineError> {
        if channel != "all" {
            MemberName::parse(channel)?;
        }
        if message.trim().is_empty() {
            return Err(EngineError::InvalidInput(
                "empty steering message".to_owned(),
            ));
        }
        if self.run_entry(run_id).await?.state.is_terminal() {
            return Err(EngineError::run_closed(run_id));
        }
        self.run_store(run_id)
            .await?
            .post_message(channel, "owner", message, &now_utc())
            .await?;
        Ok(())
    }

    pub async fn resolve_decision(
        &self,
        run_id: &RunId,
        card_id: &DecisionCardId,
        resolution: DecisionResolution,
    ) -> Result<(), EngineError> {
        let status = if resolution.approved {
            DecisionStatus::Approved
        } else {
            DecisionStatus::Rejected
        };
        let event = SchedulerEvent::DecisionResolved {
            card_id: card_id.clone(),
            status,
            choice: resolution.choice,
            note: resolution.note,
            new_max_cost_usd: resolution.new_max_cost_usd,
            new_max_turns_per_worker: resolution.new_max_turns_per_worker,
        };
        self.submit(run_id, event).await
    }

    /// Lands a completed run's branch on the branch it was launched from, then stamps
    /// `applied_at`.
    pub async fn apply_run(&self, run_id: &RunId) -> Result<ApplyOutcome, EngineError> {
        let entry = self.run_entry(run_id).await?;
        if entry.state != RunState::Completed {
            return Err(EngineError::Conflict(format!(
                "run '{run_id}' is {}, only a completed run can be applied",
                entry.state.as_str()
            )));
        }
        if entry.applied_at_utc.is_some() {
            return Err(EngineError::Conflict(format!(
                "run '{run_id}' is already applied"
            )));
        }
        let repo = self.repo(&entry.repo_id).await?;
        let outcome = apply_run_branch(
            Path::new(&repo.path),
            &entry.run_branch,
            Some(&entry.base_branch),
            None,
        )
        .await?;
        self.shared.hub.mark_run_applied(run_id, &now_utc()).await?;
        Ok(outcome)
    }

    /// Removes workspaces of finished runs (of `repo_id` only, when given; untouched for
    /// `older_than_days` when given). Live runs, completed-but-unapplied runs and runs with an
    /// active PR babysitter are always kept; only cancelled runs may lose their branches.
    pub async fn gc_workspaces(
        &self,
        repo_id: Option<&RepoId>,
        older_than_days: Option<u32>,
        dry_run: bool,
    ) -> Result<GcReport, EngineError> {
        self.reap().await;
        let hub = &self.shared.hub;
        let layout = &self.shared.opts.workspace_root;
        let mut protected: BTreeSet<RunId> = self.runs.lock().await.keys().cloned().collect();
        let mut cancelled = BTreeSet::new();
        for run in hub.list_runs(None).await? {
            let other_repo = repo_id.is_some_and(|r| *r != run.repo_id);
            let unapplied = run.state == RunState::Completed && run.applied_at_utc.is_none();
            if other_repo || !run.state.is_terminal() || unapplied {
                protected.insert(run.id);
            } else if run.state == RunState::Cancelled {
                cancelled.insert(run.id);
            }
        }
        for watcher in hub.list_pr_babysitters().await? {
            let active = matches!(
                watcher.state,
                PrBabysitterState::Watching | PrBabysitterState::Fixing | PrBabysitterState::Ready
            );
            if let Some(run) = watcher.run_id.filter(|_| active) {
                protected.insert(run);
            }
        }
        if let Some(repo_id) = repo_id {
            for entry in scan_workspaces(layout).await? {
                if entry.repo_id != *repo_id {
                    protected.insert(entry.run_id);
                }
            }
        }
        let repos: Vec<PathBuf> = hub
            .list_repos()
            .await?
            .into_iter()
            .filter(|r| repo_id.is_none_or(|id| *id == r.id))
            .map(|r| PathBuf::from(r.path))
            .collect();
        Ok(prune_workspaces(
            layout,
            &protected,
            &cancelled,
            &repos,
            older_than_days,
            dry_run,
        )
        .await?)
    }

    pub(crate) async fn run_entry(&self, run_id: &RunId) -> Result<HubRunEntry, EngineError> {
        self.shared
            .hub
            .get_run(run_id)
            .await?
            .ok_or_else(|| EngineError::NotFound(format!("run '{run_id}'")))
    }

    /// git and provider health.
    pub async fn doctor(&self) -> Result<DoctorReport, EngineError> {
        let git_version = gitx::git_version_line().await?;
        let git_ok = git_version
            .as_deref()
            .and_then(gitx::parse_git_version)
            .is_some_and(|v| v >= gitx::MIN_GIT);
        let providers = tokio::task::spawn_blocking(swarm_drivers::providers::discover_providers)
            .await
            .map_err(|e| EngineError::Preflight(format!("provider probe failed: {e}")))?;
        self.reap().await;
        let live_runs = self.runs.lock().await.len();
        Ok(DoctorReport {
            git_version,
            git_ok,
            providers,
            hub_home: self.shared.opts.hub_home.clone(),
            live_runs,
        })
    }

    /// Waits until the run is paused or finished and returns that state.
    pub async fn wait_for_run(
        &self,
        run_id: &RunId,
        timeout: Duration,
    ) -> Result<RunState, EngineError> {
        let mut state = match self.runs.lock().await.get(run_id) {
            Some(runtime) => runtime.ctx.state.subscribe(),
            None => return Ok(self.snapshot(run_id).await?.state),
        };
        let settled = |s: &RunState| s.is_terminal() || *s == RunState::Paused;
        let waited = tokio::time::timeout(timeout, state.wait_for(settled)).await;
        match waited {
            Ok(Ok(found)) => Ok(*found),
            Ok(Err(_closed)) => Ok(self.snapshot(run_id).await?.state),
            Err(_elapsed) => Err(EngineError::Timeout),
        }
    }

    /// Stops every run loop (runs stay resumable from `run.db`), shuts the driver pools
    /// down and releases `hub.lock`.
    pub async fn shutdown(&self) {
        let runs: Vec<RunRuntime> = self.runs.lock().await.drain().map(|(_, r)| r).collect();
        for runtime in runs {
            runtime.ctx.cancel.send_replace(true);
            drop(runtime.ctx.tx.send(Msg::Shutdown));
            if let Err(err) = runtime.task.await {
                tracing::warn!(%err, "run loop ended abnormally");
            }
        }
        self.shared.driver.shutdown().await;
        lock(&self.hub_lock).take();
    }
}
