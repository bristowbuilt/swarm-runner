//! `AppService`: the one facade the HTTP Hub, the CLI and `hub-mcp` drive. It owns the engine,
//! PR landing and the PR babysitter, lands completed runs of GitHub-enabled repos as PRs, steps
//! watching PR babysitters every 45s, and owns the Hub token (`<hub_home>/hub.token`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use swarm_checks::{ProjectCheckRegistry, load_global_config_layer};
use swarm_core::config::{ConfigLayer, EffectiveConfig, RoleModelOverride, merge_config_layers};
use swarm_core::controls::Actor;
use swarm_core::ids::RunId;
use swarm_core::ports::{AppCommand, AppQuery, DomainEvent, DriverKind};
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
use crate::dto::{
    AppCommandResult, AppQueryResult, GcRequest, LaunchRunRequest, ReassignModelRequest,
    RegisterRepoRequest, ResolveDecisionRequest, SteerRequest,
};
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
            events,
            shutdown_rx.clone(),
        ));
        let ticker = tokio::spawn(tick_babysitters(hub, babysitter.clone(), shutdown_rx));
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

    /// Runs one write command.
    #[expect(
        clippy::too_many_lines,
        reason = "flat dispatch over AppCommand variants"
    )]
    pub async fn execute(&self, cmd: AppCommand) -> Result<AppCommandResult, AppError> {
        Ok(match cmd {
            AppCommand::RegisterRepo { path, name } => AppCommandResult::RepoRegistered(
                self.register_repo(RegisterRepoRequest { path, name }, Actor::Owner)
                    .await?,
            ),
            AppCommand::LaunchRun {
                repo_id,
                title,
                goal,
                rigour,
                max_cost_usd,
            } => {
                let req = LaunchRunRequest {
                    repo_id,
                    title,
                    goal,
                    rigour,
                    max_cost_usd,
                    opt_in_flags: BTreeSet::new(),
                };
                AppCommandResult::RunLaunched(self.launch_run(req, Actor::Owner).await?)
            }
            AppCommand::PauseRun { run_id } => {
                AppCommandResult::Ok(self.pause_run(&run_id, Actor::Owner).await?)
            }
            AppCommand::ResumeRun { run_id } => {
                AppCommandResult::Ok(self.resume_run(&run_id, Actor::Owner).await?)
            }
            AppCommand::CancelRun { run_id } => {
                AppCommandResult::Ok(self.cancel_run(&run_id, Actor::Owner).await?)
            }
            AppCommand::SteerTarget {
                run_id,
                channel,
                message,
            } => {
                let req = SteerRequest { channel, message };
                AppCommandResult::Ok(self.steer_run(&run_id, req, Actor::Owner).await?)
            }
            AppCommand::RetryTicket { run_id, ticket_id } => {
                AppCommandResult::Ok(self.retry_ticket(&run_id, &ticket_id, Actor::Owner).await?)
            }
            AppCommand::CancelTicket { run_id, ticket_id } => AppCommandResult::Ok(
                self.cancel_ticket(&run_id, &ticket_id, Actor::Owner)
                    .await?,
            ),
            AppCommand::ResolveDecision {
                run_id,
                card_id,
                approved,
                choice,
                note,
                new_max_cost_usd,
                new_max_turns_per_worker,
                reassign,
                drop_judge,
            } => {
                let req = ResolveDecisionRequest {
                    approved,
                    choice,
                    note,
                    new_max_cost_usd,
                    new_max_turns_per_worker,
                    reassign,
                    drop_judge,
                };
                AppCommandResult::Ok(
                    self.resolve_decision(&run_id, &card_id, req, Actor::Owner)
                        .await?,
                )
            }
            AppCommand::RerunStep { run_id, step_id } => {
                AppCommandResult::Ok(self.rerun_step(&run_id, &step_id, Actor::Owner).await?)
            }
            AppCommand::ReassignModel {
                run_id,
                target,
                driver,
                provider,
                model,
                override_family_rule,
                reason,
            } => {
                let req = ReassignModelRequest {
                    target,
                    driver,
                    provider,
                    model,
                    override_family_rule,
                    reason,
                    actor: None,
                };
                AppCommandResult::ModelReassigned(
                    self.reassign_model(&run_id, req, Actor::Owner).await?,
                )
            }
            AppCommand::ApplyRun { run_id } => {
                AppCommandResult::Applied(self.apply_run(&run_id, Actor::Owner).await?)
            }
            AppCommand::PruneWorkspaces {
                repo_id,
                older_than_days,
                dry_run,
            } => {
                let req = GcRequest {
                    repo_id,
                    older_than_days,
                    dry_run,
                };
                AppCommandResult::Pruned(self.gc(req, Actor::Owner).await?)
            }
        })
    }

    /// Runs one read query.
    pub async fn query(&self, query: AppQuery) -> Result<AppQueryResult, AppError> {
        Ok(match query {
            AppQuery::ListRepos => AppQueryResult::Repos(self.list_repos().await?),
            AppQuery::ListRuns { repo_id } => {
                AppQueryResult::Runs(self.list_runs(repo_id.as_ref()).await?)
            }
            AppQuery::RunSnapshot { run_id } => {
                AppQueryResult::RunSnapshot(Box::new(self.run_snapshot(&run_id).await?))
            }
            AppQuery::ListDecisions { run_id } => {
                AppQueryResult::Decisions(self.list_decisions(run_id.as_ref()).await?)
            }
            AppQuery::Doctor { repo_id, baseline } => {
                AppQueryResult::Doctor(self.doctor(repo_id.as_ref(), baseline).await?)
            }
            AppQuery::InspectSteps { run_id, step_id } => {
                AppQueryResult::Steps(self.inspect_steps(&run_id, step_id.as_deref()).await?)
            }
        })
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
    let tickets = snap.tickets.len();
    let rounds = engine.list_council_rounds(run_id).await?;
    let last = rounds.last();
    let degraded = last.is_some_and(|round| round.degraded_single_family);
    let mut summary = RunPrSummary::from_run(&run, tickets, degraded).with_council_round(last);
    for rec in &snap.reduced_councils {
        summary.council_notes.push(format!(
            "Reduced council ({}): ran with {} of {} configured judges ({} dropped by owner decision)",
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

/// Lands every `RunCompleted` run whose repo has GitHub enabled; failures only log.
async fn land_completed_runs(
    engine: Arc<EngineManager>,
    landing: PrLandingService,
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
        let DomainEvent::RunCompleted { run_id, .. } = &event else {
            continue;
        };
        let landed = match pr_summary(&engine, run_id).await {
            Ok(summary) => landing
                .handle_domain_event(&event, &summary, false)
                .await
                .map_err(AppError::from),
            Err(err) => Err(err),
        };
        match landed {
            Ok(Some(pr)) => tracing::info!(run = %run_id, url = %pr.url, "run landed as PR"),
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
    let driver = [DriverKind::ClaudeCli, DriverKind::CodexCli, DriverKind::Acp]
        .into_iter()
        .find(|d| available.contains(d))
        .unwrap_or(DriverKind::ClaudeCli);
    let (provider, model) = match driver {
        DriverKind::CodexCli => ("openai", "gpt-5-codex"),
        DriverKind::Acp => ("antigravity", "gemini-3-pro"),
        DriverKind::ClaudeCli | DriverKind::PiRpc => ("anthropic", "sonnet"),
    };
    RoleModelOverride {
        driver,
        provider: provider.to_owned(),
        model: model.to_owned(),
        command: None,
    }
}
