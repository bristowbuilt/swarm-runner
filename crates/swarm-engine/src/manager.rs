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
use swarm_core::scheduler::{RunSnapshot, RunState, SchedulerEvent};
use swarm_core::types::Rigour;
use swarm_drivers::DriverExecutor;
use swarm_drivers::providers::ProviderHealth;
use swarm_git::{ApplyOutcome, GcReport, apply_run_branch, prune_workspaces, repo_id_from_path};
use swarm_store::{HubDecisionEntry, HubRepoEntry, HubRunEntry, HubStore, RunStore};
use tokio::sync::{Mutex, broadcast};

use crate::context::{Msg, RunCtx, Shared};
use crate::error::EngineError;
use crate::gitx;
use crate::launch::{self, LaunchRequest};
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

/// Owns every live run of one Hub home.
pub struct EngineManager {
    shared: Arc<Shared>,
    runs: Mutex<HashMap<RunId, RunRuntime>>,
}

impl fmt::Debug for EngineManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EngineManager")
            .field("hub_home", &self.shared.opts.hub_home)
            .finish_non_exhaustive()
    }
}

impl EngineManager {
    /// Opens `<hub_home>/hub.db`, reconciles every unfinished run from its `run.db`, and
    /// resumes the ones still live.
    pub async fn open(
        opts: EngineOptions,
        driver: Arc<dyn DriverExecutor>,
        project_checks: ProjectCheckRegistry,
    ) -> Result<Self, EngineError> {
        tokio::fs::create_dir_all(&opts.hub_home).await?;
        let hub = HubStore::open(opts.hub_home.join("hub.db")).await?;
        let shared = Arc::new(Shared {
            hub,
            opts,
            driver,
            project_checks: Arc::new(project_checks),
            build_jobs: BuildJobLimiter::new(default_max_build_jobs())?,
            check_cache: Arc::new(CheckCache::new()),
            events: broadcast::channel(EVENT_CAPACITY).0,
        });
        let mut runs = HashMap::new();
        for entry in shared.hub.list_runs(None).await? {
            if entry.state.is_terminal() {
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
        })
    }

    /// Registers (or returns the existing entry for) the git checkout at `path`.
    pub async fn register_repo(&self, path: &Path) -> Result<HubRepoEntry, EngineError> {
        let canonical = tokio::fs::canonicalize(path).await?;
        swarm_git::tree::rev_parse_head(&canonical).await?;
        let path_str = canonical.to_string_lossy().into_owned();
        if let Some(found) = self.shared.hub.get_repo_by_path(&path_str).await? {
            return Ok(found);
        }
        let entry = HubRepoEntry {
            id: repo_id_from_path(&canonical)?,
            name: canonical
                .file_name()
                .map_or_else(|| path_str.clone(), |n| n.to_string_lossy().into_owned()),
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

    /// Launches a run. `cli_override_reason` is the audited local-CLI waiver for
    /// owner-decision-only gates; remote callers must pass `None`.
    pub async fn launch_run(
        &self,
        repo_id: &RepoId,
        title: &str,
        goal: &str,
        rigour: Rigour,
        max_cost_usd: Option<f64>,
        cli_override_reason: Option<String>,
    ) -> Result<RunId, EngineError> {
        let repo = self
            .shared
            .hub
            .get_repo(repo_id)
            .await?
            .ok_or_else(|| EngineError::NotFound(format!("repo '{repo_id}'")))?;
        let req = LaunchRequest {
            repo,
            title: title.to_owned(),
            goal: goal.to_owned(),
            rigour,
            max_cost_usd,
            cli_override_reason,
        };
        let runtime = launch::launch(&self.shared, req).await?;
        let run_id = runtime.ctx.run_id.clone();
        self.runs.lock().await.insert(run_id.clone(), runtime);
        Ok(run_id)
    }

    /// The live context of `run_id`.
    async fn live(&self, run_id: &RunId) -> Result<Arc<RunCtx>, EngineError> {
        let runs = self.runs.lock().await;
        let runtime = runs
            .get(run_id)
            .ok_or_else(|| EngineError::run_closed(run_id))?;
        if runtime.task.is_finished() {
            return Err(EngineError::run_closed(run_id));
        }
        Ok(Arc::clone(&runtime.ctx))
    }

    async fn submit(&self, run_id: &RunId, event: SchedulerEvent) -> Result<(), EngineError> {
        self.live(run_id).await?.submit(event).await
    }

    pub async fn pause_run(&self, run_id: &RunId) -> Result<(), EngineError> {
        self.submit(run_id, SchedulerEvent::OwnerPaused).await
    }

    /// Resumes an owner pause (budget and gate pauses resolve through their decision card).
    pub async fn resume_run(&self, run_id: &RunId) -> Result<(), EngineError> {
        self.submit(run_id, SchedulerEvent::OwnerResumed).await
    }

    /// Cancels the run; in-flight turns are interrupted.
    pub async fn stop_run(&self, run_id: &RunId) -> Result<(), EngineError> {
        self.submit(run_id, SchedulerEvent::OwnerCancelled).await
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
        let ctx = self.live(run_id).await?;
        ctx.store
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
        let repo = self
            .shared
            .hub
            .get_repo(&entry.repo_id)
            .await?
            .ok_or_else(|| EngineError::NotFound(format!("repo '{}'", entry.repo_id)))?;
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

    /// Removes workspaces of finished runs. Live runs and completed-but-unapplied runs are
    /// always kept; only cancelled runs may lose their branches.
    pub async fn gc_workspaces(&self, dry_run: bool) -> Result<GcReport, EngineError> {
        let runs = self.shared.hub.list_runs(None).await?;
        let mut protected: BTreeSet<RunId> = self.runs.lock().await.keys().cloned().collect();
        let mut cancelled = BTreeSet::new();
        for run in runs {
            let unapplied = run.state == RunState::Completed && run.applied_at_utc.is_none();
            if !run.state.is_terminal() || unapplied {
                protected.insert(run.id);
            } else if run.state == RunState::Cancelled {
                cancelled.insert(run.id);
            }
        }
        let repos: Vec<PathBuf> = self
            .shared
            .hub
            .list_repos()
            .await?
            .into_iter()
            .map(|r| PathBuf::from(r.path))
            .collect();
        let layout = &self.shared.opts.workspace_root;
        Ok(prune_workspaces(layout, &protected, &cancelled, &repos, None, dry_run).await?)
    }

    async fn run_entry(&self, run_id: &RunId) -> Result<HubRunEntry, EngineError> {
        self.shared
            .hub
            .get_run(run_id)
            .await?
            .ok_or_else(|| EngineError::NotFound(format!("run '{run_id}'")))
    }

    /// The authoritative snapshot (live, else from `run.db`).
    pub async fn snapshot(&self, run_id: &RunId) -> Result<RunSnapshot, EngineError> {
        if let Some(runtime) = self.runs.lock().await.get(run_id) {
            return Ok(runtime.ctx.snap());
        }
        let db = self.shared.run_db_dir(run_id).join("run.db");
        if !db.exists() {
            return Err(EngineError::NotFound(format!("run '{run_id}'")));
        }
        RunStore::open(&db)
            .await?
            .load_snapshot()
            .await?
            .ok_or_else(|| EngineError::NotFound(format!("snapshot of '{run_id}'")))
    }

    pub async fn list_runs(
        &self,
        repo_id: Option<&RepoId>,
    ) -> Result<Vec<HubRunEntry>, EngineError> {
        Ok(self.shared.hub.list_runs(repo_id).await?)
    }

    pub async fn get_run(&self, run_id: &RunId) -> Result<HubRunEntry, EngineError> {
        self.run_entry(run_id).await
    }

    pub async fn list_decisions(
        &self,
        run_id: Option<&RunId>,
    ) -> Result<Vec<HubDecisionEntry>, EngineError> {
        Ok(self.shared.hub.list_decisions(run_id).await?)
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
        let mut live_runs = 0;
        for runtime in self.runs.lock().await.values() {
            if !runtime.task.is_finished() {
                live_runs += 1;
            }
        }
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

    pub fn subscribe_events(&self) -> broadcast::Receiver<DomainEvent> {
        self.shared.events.subscribe()
    }

    /// Stops every run loop (runs stay resumable from `run.db`).
    pub async fn shutdown(&self) {
        let runs: Vec<RunRuntime> = self.runs.lock().await.drain().map(|(_, r)| r).collect();
        for runtime in runs {
            runtime.ctx.cancel.send_replace(true);
            drop(runtime.ctx.tx.send(Msg::Shutdown));
            if let Err(err) = runtime.task.await {
                tracing::warn!(%err, "run loop ended abnormally");
            }
        }
    }
}
