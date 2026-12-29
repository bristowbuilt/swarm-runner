//! `AppService`: the one facade the HTTP Hub, the CLI and `hub-mcp` drive. It owns the engine,
//! PR landing and the PR babysitter, lands completed runs of GitHub-enabled repos as PRs, steps
//! watching PR babysitters every 45s, and owns the Hub token (`<hub_home>/hub.token`).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use swarm_checks::{ProjectCheckRegistry, load_global_config_layer};
use swarm_core::config::{ConfigLayer, EffectiveConfig, RoleModelOverride, merge_config_layers};
use swarm_core::ids::RunId;
use swarm_core::ports::{DomainEvent, DriverKind};
use swarm_core::types::RoleId;
use swarm_drivers::{DriverExecutor, LiveDriverExecutor};
use swarm_engine::{EngineManager, EngineOptions};
use swarm_github::{
    GhCliClient, GithubClient, PrBabysitterService, PrLandingService, RemediationAgent,
    RunPrSummary,
};
use swarm_store::{HubStore, PrBabysitterState};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;

use crate::auth::{generate_token, remove_hub_token, write_hub_token};
use crate::dto::DEFAULT_AUTO_BABYSIT_FIX_ROUNDS;
use crate::error::AppError;

/// The application service of one Hub home.
#[derive(Debug)]
pub struct AppService {
    pub(crate) engine: Arc<EngineManager>,
    pub(crate) landing: PrLandingService,
    pub(crate) babysitter: PrBabysitterService,
    shutdown: watch::Sender<bool>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    pub(crate) ui_dist_dir: Option<PathBuf>,
    token: String,
}

/// How often watching PR babysitters are polled.
const BABYSIT_TICK: Duration = Duration::from_secs(45);
/// How long shutdown waits for the background tasks before aborting them.
const TASK_JOIN_LIMIT: Duration = Duration::from_secs(5);

impl AppService {
    /// Opens the engine of `opts.hub_home` (taking `hub.lock`) with injectable collaborators.
    pub async fn open(
        opts: EngineOptions,
        driver: Arc<dyn DriverExecutor>,
        project_checks: ProjectCheckRegistry,
        github: Arc<dyn GithubClient>,
    ) -> Result<Self, AppError> {
        let (shutdown, shutdown_rx) = watch::channel(false);
        let agent = remediation_agent(&opts, shutdown_rx.clone()).await?;
        let workspaces = opts.workspace_root.clone();
        let engine =
            Arc::new(EngineManager::open(opts, Arc::clone(&driver), project_checks).await?);
        let events = engine.subscribe_events();
        let hub = engine.hub().clone();
        let landing = PrLandingService::new(hub.clone(), Arc::clone(&github));
        let babysitter = PrBabysitterService::new(hub.clone(), github, driver, workspaces, agent);
        // Written only now that `hub.lock` is ours, so a refused open never clobbers the
        // running Hub's token.
        let token = generate_token()?;
        if let Err(err) = write_hub_token(&engine.options().hub_home, &token) {
            engine.shutdown().await;
            return Err(err);
        }
        let lander = tokio::spawn(land_completed_runs(
            Arc::clone(&engine),
            landing.clone(),
            babysitter.clone(),
            events,
            shutdown_rx.clone(),
        ));
        let ticker = tokio::spawn(tick_babysitters(
            hub,
            engine.options().hub_home.clone(),
            babysitter.clone(),
            shutdown_rx,
        ));
        Ok(Self {
            engine,
            landing,
            babysitter,
            shutdown,
            tasks: Mutex::new(vec![lander, ticker]),
            ui_dist_dir: None,
            token,
        })
    }

    /// The bearer token `/api/*` and `/ws` require (also in `<hub_home>/hub.token`).
    pub fn hub_token(&self) -> &str {
        &self.token
    }

    /// Opens with the real agent CLIs, built-in project checks and the signed-in `gh` CLI.
    pub async fn open_live(opts: EngineOptions) -> Result<Self, AppError> {
        Self::open(
            opts,
            Arc::new(LiveDriverExecutor::default()),
            ProjectCheckRegistry::with_builtins(),
            Arc::new(GhCliClient::default()),
        )
        .await
    }

    /// Serves the web UI from `dir` (an `index.html` SPA build) instead of the status page.
    #[must_use]
    pub fn with_ui_dist_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.ui_dist_dir = dir;
        self
    }

    pub fn engine(&self) -> &Arc<EngineManager> {
        &self.engine
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<DomainEvent> {
        self.engine.subscribe_events()
    }

    /// Stops PR landing and the babysitter ticker (aborted after 5s, so a wedged `gh` call
    /// cannot hold up exit), cancels running repair turns, stops every run loop (runs stay
    /// resumable), removes `hub.token` and releases `hub.lock`. Safe to call twice.
    pub async fn shutdown(&self) {
        self.shutdown.send_replace(true);
        let tasks = std::mem::take(&mut *self.tasks.lock().unwrap_or_else(PoisonError::into_inner));
        for mut task in tasks {
            match tokio::time::timeout(TASK_JOIN_LIMIT, &mut task).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => tracing::warn!(%err, "hub background task ended abnormally"),
                Err(_) => {
                    tracing::warn!("hub background task did not stop in time; aborting it");
                    task.abort();
                }
            }
        }
        remove_hub_token(&self.engine.options().hub_home, &self.token);
        self.engine.shutdown().await;
    }
}

impl Drop for AppService {
    /// Best effort: a service dropped without `shutdown` still removes its token.
    fn drop(&mut self) {
        remove_hub_token(&self.engine.options().hub_home, &self.token);
    }
}

/// Every [`BABYSIT_TICK`], one step of each `Watching` or `Fixing` PR babysitter, until
/// shutdown (`step_once` waits out a recently updated `Fixing` one, so a repair left by a
/// crash resumes without duplicating a live one).
async fn tick_babysitters(
    hub: HubStore,
    home: PathBuf,
    babysitter: PrBabysitterService,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            _ = shutdown.wait_for(|stop| *stop) => return,
            () = tokio::time::sleep(BABYSIT_TICK) => {}
        }
        let watching = match hub.list_pr_babysitters().await {
            Ok(all) => all.into_iter().filter(|rec| {
                matches!(
                    rec.state,
                    PrBabysitterState::Watching | PrBabysitterState::Fixing
                )
            }),
            Err(err) => {
                tracing::warn!(%err, "cannot list PR babysitters");
                continue;
            }
        };
        for rec in watching {
            if *shutdown.borrow() {
                return;
            }
            if crate::project_policy::held(&home, &rec.repo_id) {
                continue;
            }
            if let Err(err) = babysitter.step_once(&rec.id).await {
                tracing::warn!(id = %rec.id, %err, "PR babysitter step failed");
            }
        }
    }
}

/// The owner's global config file (`<hub_home>/config.toml` unless overridden).
pub(crate) fn owner_config_path(opts: &EngineOptions) -> PathBuf {
    opts.global_config_path
        .clone()
        .unwrap_or_else(|| opts.hub_home.join("config.toml"))
}

/// What the PR body says about `run_id`.
pub(crate) async fn pr_summary(
    engine: &EngineManager,
    run_id: &RunId,
) -> Result<RunPrSummary, AppError> {
    let run = engine.get_run(run_id).await?;
    let snap = engine.snapshot(run_id).await?;
    engine.reviewed_result(run_id).await?;
    let tickets = snap.tickets.len();
    let rounds = engine.list_council_rounds(run_id).await?;
    let last = rounds.last();
    let degraded = last.is_some_and(|round| round.degraded_single_family);
    let mut summary = RunPrSummary::from_run(&run, tickets, degraded).with_council_round(last);
    summary.delivery_refusal = snap.delivery_refusal();
    for rec in &snap.reduced_councils {
        summary.council_notes.push(format!(
            "Reduced council ({}): ran with {} of {} configured judges ({} dropped by recorded decision)",
            rec.round_id,
            rec.active_judges,
            rec.configured_judges,
            rec.dropped_judges.len()
        ));
    }
    for r in &snap.model_reassignments {
        if let Some(rule) = &r.family_rule_override {
            summary.council_notes.push(format!(
                "Owner cross-family override on {} -> {}/{}: {rule}",
                r.target, r.provider, r.model
            ));
        }
    }
    if let Some(tree) = snap.code_tree_oid.as_ref() {
        let mut seen_kinds = Vec::new();
        for proof in snap.proofs.iter().rev() {
            if proof.code_tree_oid != *tree || seen_kinds.contains(&proof.kind) {
                continue;
            }
            seen_kinds.push(proof.kind.clone());
            if proof.inherited_from_baseline {
                summary
                    .inherited_baseline_failures
                    .push(proof.summary.trim().to_owned());
            }
        }
        summary.inherited_baseline_failures.reverse();
    }
    Ok(summary)
}

/// Lands every `RunCompleted` run whose repo enables both GitHub and `auto_land_pr`, and starts
/// a watching PR babysitter when `auto_babysit_pr` is also enabled (never auto-merging); failures
/// only log so the lander loop keeps running.
async fn land_completed_runs(
    engine: Arc<EngineManager>,
    landing: PrLandingService,
    babysitter: PrBabysitterService,
    mut events: broadcast::Receiver<DomainEvent>,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        let received = tokio::select! {
            _ = shutdown.wait_for(|stop| *stop) => return,
            received = events.recv() => received,
        };
        let event = match received {
            Ok(event @ DomainEvent::RunCompleted { .. }) => event,
            Ok(_) => continue,
            Err(RecvError::Lagged(missed)) => {
                tracing::warn!(missed, "PR landing missed domain events");
                continue;
            }
            Err(RecvError::Closed) => return,
        };
        let DomainEvent::RunCompleted {
            run_id, repo_id, ..
        } = &event
        else {
            continue;
        };
        let repo = match engine.hub().get_repo(repo_id).await {
            Ok(Some(repo)) => repo,
            Ok(None) => {
                tracing::warn!(run = %run_id, repo = %repo_id, "unknown repo for PR landing");
                continue;
            }
            Err(err) => {
                tracing::warn!(run = %run_id, repo = %repo_id, %err, "could not read repo for PR landing");
                continue;
            }
        };
        // The assigned peer chooses when to publish, even if an older repo
        // registration enabled automatic publication on completion.
        if crate::project_policy::enrolled(&engine.options().hub_home, repo_id)
            || !(repo.github_enabled && repo.auto_land_pr)
        {
            continue;
        }
        // A quality approval never grants automatic publication.
        if !matches!(engine.snapshot(run_id).await, Ok(s) if s.delivery_scope.is_none()) {
            continue;
        }
        // An unknown binding is unsafe for unattended publication.
        let id = run_id.clone();
        if !matches!(
            engine
                .hub()
                .execution_read(move |reader| reader.by_run(&id))
                .await,
            Ok(None)
        ) {
            continue;
        }
        let landed = match pr_summary(&engine, run_id).await {
            Ok(summary) => landing
                .handle_domain_event(&event, &summary, false)
                .await
                .map_err(AppError::from),
            Err(err) => Err(err),
        };
        match landed {
            Ok(Some(pr)) => {
                tracing::info!(run = %run_id, url = %pr.url, "run landed as PR");
                if repo.auto_babysit_pr {
                    match babysitter
                        .start_watching(
                            &repo.id,
                            Some(run_id),
                            pr.number,
                            DEFAULT_AUTO_BABYSIT_FIX_ROUNDS,
                        )
                        .await
                    {
                        Ok(rec) => tracing::info!(
                            run = %run_id,
                            id = %rec.id,
                            pr = pr.number,
                            "started auto PR babysitter"
                        ),
                        Err(err) => tracing::warn!(
                            run = %run_id,
                            repo = %repo.id,
                            pr = pr.number,
                            %err,
                            "could not start auto PR babysitter"
                        ),
                    }
                }
            }
            Ok(None) => {}
            Err(err) => tracing::warn!(run = %run_id, %err, "could not land run as PR"),
        }
    }
}

/// The repair agent: the owner's builder (else default) model, else the best agent CLI on
/// this host, else Claude. A missing binary only fails when a repair turn actually runs.
async fn remediation_agent(
    opts: &EngineOptions,
    shutdown: watch::Receiver<bool>,
) -> Result<RemediationAgent, AppError> {
    let global = load_global_config_layer(Some(&owner_config_path(opts)))?;
    let config = merge_config_layers(
        &EffectiveConfig::default(),
        &global,
        &ConfigLayer::default(),
    )?;
    let configured = config
        .role_models
        .get(&RoleId::Builder)
        .or(config.default_model.as_ref())
        .cloned();
    let model = match configured {
        Some(model) => model,
        None => fallback_model(opts, &config.env).await,
    };
    let env = swarm_sandbox::declared_env(
        swarm_sandbox::ChildEnvKind::Agent,
        &config.env,
        &BTreeMap::new(),
    );
    Ok(RemediationAgent {
        driver: model.driver,
        provider: model.provider,
        model: model.model,
        command: model.command,
        env,
        writable_session_dirs: Vec::new(),
        turn_timeout: opts.turn_timeout,
        inactivity_timeout: Some(opts.turn_inactivity_timeout).filter(|t| !t.is_zero()),
        sandbox_mode: config.sandbox_mode,
        hub_home: opts.hub_home.clone(),
        shutdown,
    })
}

async fn fallback_model(
    opts: &EngineOptions,
    env_cfg: &swarm_core::config::EnvConfig,
) -> RoleModelOverride {
    let available = if let Some(list) = &opts.available_drivers {
        list.clone()
    } else {
        let env_cfg = env_cfg.clone();
        tokio::task::spawn_blocking(move || {
            swarm_drivers::providers::discover_providers_with_env(&env_cfg)
        })
        .await
        .map(|found| {
            found
                .into_iter()
                .filter(|p| p.available)
                .map(|p| p.driver)
                .collect()
        })
        .unwrap_or_default()
    };
    let driver = [
        DriverKind::Acp,
        DriverKind::ClaudeCli,
        DriverKind::CodexCli,
        DriverKind::PiRpc,
    ]
    .into_iter()
    .find(|d| available.contains(d))
    .unwrap_or(DriverKind::Acp);
    swarm_engine::default_model_for(driver)
}

/// Best-effort warm-up of the unsandboxed `sccache` daemon on the login-shell `PATH`, shared
/// by the standalone CLI Hub and the desktop embedded Hub.
pub async fn warm_unsandboxed_sccache_daemon() -> bool {
    let login_path = swarm_sandbox::platform::login_shell_path();
    swarm_sandbox::sccache::ensure_unsandboxed_sccache_daemon(&login_path).await
}
