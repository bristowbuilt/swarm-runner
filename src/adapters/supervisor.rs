use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;

use crate::adapters::broker::{AddedWorker, BrokerError, BrokerEvent, SwarmBroker};
use crate::adapters::drivers::TurnExecutor;
use crate::adapters::mcp::build_mcp_router;
use crate::core::board::{BoardPost, SpawnFailureSnapshot};
use crate::core::jev::{DeterministicDiffTriggers, LaunchOverrides};
use crate::core::packs::{
    RepoContext, compose_coordinator_kickoff_with_context, compose_repo_context,
    compose_worker_first_message,
};
use crate::core::types::{MemberName, MemberState, ProofTier, RoleId, Seq};

#[path = "supervisor_actor.rs"]
mod supervisor_actor;
use supervisor_actor::{
    ActorSpawn, SpawnGuard, build_resume_coordinator_prompt, is_terminal_coordinator_done,
    run_member_loop,
};
pub use supervisor_actor::{
    build_member_system_prompt, format_wakeup_delta_for_member, is_member_read_only,
    prepend_parked_brief_if_any, resolve_member_turn_target,
};

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub target: PathBuf,
    pub run_dir: PathBuf,
    pub goal: String,
    pub port: u16,
    pub driver_override: Option<String>,
    pub model_override: Option<String>,
    pub proof_tier_override: Option<ProofTier>,
    pub watchdog_interval: Duration,
}

#[derive(Debug, Clone)]
pub struct ResumeOptions {
    pub target: PathBuf,
    pub run_dir: PathBuf,
    pub port: u16,
    pub driver_override: Option<String>,
    pub model_override: Option<String>,
    pub watchdog_interval: Duration,
}

#[derive(Debug, Clone)]
pub struct AttachedRunOptions {
    pub goal: String,
    pub mcp_url: String,
    pub board_url: String,
    pub coord_token: String,
    pub driver_override: Option<String>,
    pub model_override: Option<String>,
    pub watchdog_interval: Duration,
    pub resume: bool,
}

#[derive(Debug, Clone)]
pub struct RunSummary {
    pub completed: bool,
    pub board_url: String,
    pub final_post: Option<BoardPost>,
    pub total_posts: usize,
    /// What run-end cleanup saved, kept or could not remove, when anything needs telling.
    pub cleanup_notice: Option<String>,
    /// Populated when the run paused after consecutive process spawn failures (`>= 3`).
    pub spawn_paused: Option<SpawnFailureSnapshot>,
}

/// Live multi-agent supervisor:
/// 1. Hosts the local `axum` MCP board server + zero-token stall watchdog.
/// 2. Launches `@coordinator` with the user's goal.
/// 3. Reactively spawns a dedicated Tokio actor for every `swarm{action:"add"}` worker.
/// 4. Parks idle workers on `swarm_wait` ($0 cost) and resumes their sessions on `@mention` wakeups.
/// 5. Auto-fails-over models on quota exhaustion and exits cleanly once coordinator posts `[done]`.
pub struct SwarmSupervisor<E: TurnExecutor + 'static> {
    executor: Arc<E>,
    probe_providers_in_background: bool,
}

impl<E: TurnExecutor + 'static> std::fmt::Debug for SwarmSupervisor<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SwarmSupervisor").finish_non_exhaustive()
    }
}

impl<E: TurnExecutor + 'static> SwarmSupervisor<E> {
    pub fn new(executor: Arc<E>) -> Self {
        Self {
            executor,
            probe_providers_in_background: false,
        }
    }

    /// Opts this standalone CLI supervisor run into a background provider health probe on
    /// startup so early ticket reviewers can skip unready providers without delaying startup.
    #[must_use]
    pub fn with_background_provider_probe(mut self) -> Self {
        self.probe_providers_in_background = true;
        self
    }

    pub async fn run(&self, opts: RunOptions) -> Result<RunSummary, BrokerError> {
        let overrides = LaunchOverrides {
            proof_tier: opts.proof_tier_override,
            ..LaunchOverrides::default()
        };
        self.run_with_overrides(opts, overrides).await
    }

    /// Launches a standalone swarm run with explicit [`LaunchOverrides`] (CLI flags / brief overrides)
    /// resolved against `.swarm.toml` and `t=0` Jev classification.
    pub async fn run_with_overrides(
        &self,
        opts: RunOptions,
        mut explicit_overrides: LaunchOverrides,
    ) -> Result<RunSummary, BrokerError> {
        let abs_target = crate::adapters::platform::canonicalize(&opts.target)
            .unwrap_or_else(|_| opts.target.clone());
        let project_cfg =
            crate::adapters::config::load_or_detect_project_config(&abs_target).unwrap_or_default();
        if let Err(issues) = crate::adapters::worktree_cache::run_launch_preflight(
            &abs_target,
            &project_cfg,
            false,
            &[],
        ) {
            return Err(BrokerError::Core(
                crate::core::error::CoreError::InvalidConfig(
                    crate::adapters::worktree_cache::format_launch_preflight_error(&issues),
                ),
            ));
        }
        let abs_run_dir = if opts.run_dir.is_absolute() {
            opts.run_dir.clone()
        } else {
            std::env::current_dir()
                .map_or_else(|_| opts.run_dir.clone(), |cwd| cwd.join(&opts.run_dir))
        };
        let (broker, coord_token) = SwarmBroker::open(abs_target.clone(), abs_run_dir)?;
        let _ = broker.set_goal(&opts.goal);
        explicit_overrides.proof_tier = explicit_overrides.proof_tier.or(opts.proof_tier_override);
        let hub_home = crate::adapters::config::default_hub_home();
        let _ = crate::adapters::jev::classify_and_apply_launch(
            &broker,
            &hub_home,
            &opts.goal,
            &explicit_overrides,
            &DeterministicDiffTriggers::default(),
        )
        .await?;
        let broker = Arc::new(broker);
        maybe_spawn_provider_probe(self.probe_providers_in_background, &broker);

        let app = build_mcp_router(Arc::clone(&broker));
        let addr = SocketAddr::from(([127, 0, 0, 1], opts.port));
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .map_err(|err| BrokerError::Store(crate::adapters::store::StoreError::Io(err)))?;
        let bound_addr = listener
            .local_addr()
            .map_err(|err| BrokerError::Store(crate::adapters::store::StoreError::Io(err)))?;
        let mcp_url = format!("http://{bound_addr}/mcp");
        let board_url = format!("http://{bound_addr}/board");
        eprintln!("[swarm-runner] MCP board live at {mcp_url} (snapshot: {board_url})");
        eprintln!("[swarm-runner] Web UI: http://{bound_addr}/");

        let server_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let summary = self
            .run_attached_inner(
                Arc::clone(&broker),
                AttachedRunOptions {
                    goal: opts.goal,
                    mcp_url,
                    board_url,
                    coord_token,
                    driver_override: opts.driver_override,
                    model_override: opts.model_override,
                    watchdog_interval: opts.watchdog_interval,
                    resume: false,
                },
                shutdown_rx,
                true,
            )
            .await;

        let _ = shutdown_tx.send(true);
        server_handle.abort();
        Ok(summary)
    }

    /// Resumes an interrupted standalone swarm run from its persisted `run.db` and worktrees.
    pub async fn resume(&self, opts: ResumeOptions) -> Result<RunSummary, BrokerError> {
        let abs_target = crate::adapters::platform::canonicalize(&opts.target)
            .unwrap_or_else(|_| opts.target.clone());
        let abs_run_dir = if opts.run_dir.is_absolute() {
            opts.run_dir.clone()
        } else {
            std::env::current_dir()
                .map_or_else(|_| opts.run_dir.clone(), |cwd| cwd.join(&opts.run_dir))
        };
        if !abs_run_dir.join("run.db").is_file() {
            return Err(BrokerError::Core(
                crate::core::error::CoreError::InvalidConfig(format!(
                    "no persisted run.db found in '{}'",
                    abs_run_dir.display()
                )),
            ));
        }
        let (broker, coord_token) = SwarmBroker::open(abs_target, abs_run_dir)?;
        let goal = broker
            .get_goal()?
            .unwrap_or_else(|| "Continue the interrupted swarm run from the board.".to_owned());
        let broker = Arc::new(broker);
        maybe_spawn_provider_probe(self.probe_providers_in_background, &broker);

        let app = build_mcp_router(Arc::clone(&broker));
        let addr = SocketAddr::from(([127, 0, 0, 1], opts.port));
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .map_err(|err| BrokerError::Store(crate::adapters::store::StoreError::Io(err)))?;
        let bound_addr = listener
            .local_addr()
            .map_err(|err| BrokerError::Store(crate::adapters::store::StoreError::Io(err)))?;
        let mcp_url = format!("http://{bound_addr}/mcp");
        let board_url = format!("http://{bound_addr}/board");
        eprintln!("[swarm-runner] Resuming swarm — MCP board live at {mcp_url}");
        eprintln!("[swarm-runner] Web UI: http://{bound_addr}/");

        let server_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let summary = self
            .run_attached_inner(
                Arc::clone(&broker),
                AttachedRunOptions {
                    goal,
                    mcp_url,
                    board_url,
                    coord_token,
                    driver_override: opts.driver_override,
                    model_override: opts.model_override,
                    watchdog_interval: opts.watchdog_interval,
                    resume: true,
                },
                shutdown_rx,
                true,
            )
            .await;

        let _ = shutdown_tx.send(true);
        server_handle.abort();
        Ok(summary)
    }

    /// Runs a swarm attached to an existing broker and HTTP/MCP server (used by the multi-repo Hub).
    /// Exits cleanly on coordinator `[done]` or when `shutdown_rx` becomes `true`.
    pub async fn run_attached(
        &self,
        broker: Arc<SwarmBroker>,
        opts: AttachedRunOptions,
        shutdown_rx: watch::Receiver<bool>,
    ) -> RunSummary {
        self.run_attached_inner(broker, opts, shutdown_rx, false)
            .await
    }

    async fn run_attached_inner(
        &self,
        broker: Arc<SwarmBroker>,
        opts: AttachedRunOptions,
        shutdown_rx: watch::Receiver<bool>,
        listen_ctrl_c: bool,
    ) -> RunSummary {
        let (local_shutdown_tx, local_shutdown_rx) = watch::channel(false);
        let (spawn_guard, pause_rx) = SpawnGuard::new();
        let sessions: Arc<Mutex<HashMap<MemberName, String>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let actor_handles: Arc<Mutex<HashMap<MemberName, JoinHandle<()>>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let mut events = broker.subscribe_events();
        if opts.resume {
            self.reattach_existing_workers(
                &broker,
                &opts.mcp_url,
                opts.driver_override.as_deref(),
                &sessions,
                &actor_handles,
                &local_shutdown_rx,
                &spawn_guard,
            )
            .await;
        } else {
            let _ = broker.set_goal(&opts.goal);
        }

        let coord_handle = self.spawn_coordinator_actor(
            &broker,
            &opts.goal,
            opts.driver_override.as_deref(),
            opts.model_override.as_deref(),
            &opts.mcp_url,
            opts.coord_token,
            opts.resume,
            &sessions,
            local_shutdown_rx.clone(),
            Arc::clone(&spawn_guard),
        );
        actor_handles
            .lock()
            .await
            .insert(MemberName::coordinator(), coord_handle);

        let watchdog_handle = broker.spawn_stall_watchdog(opts.watchdog_interval);

        let (final_post, spawn_paused, outcome) = self
            .drive_event_loop(
                &broker,
                &mut events,
                &actor_handles,
                &sessions,
                &opts.mcp_url,
                opts.driver_override.as_deref(),
                &local_shutdown_rx,
                shutdown_rx,
                &spawn_guard,
                pause_rx,
                listen_ctrl_c,
            )
            .await;

        let _ = local_shutdown_tx.send(true);
        let handles: Vec<_> = actor_handles.lock().await.drain().collect();
        for (_, h) in &handles {
            h.abort();
        }
        // Wait for each aborted task to be dropped, which kills its agent process, so cleanup
        // does not save or remove a worktree an agent is still writing to.
        for (_, h) in handles {
            let _ = tokio::time::timeout(Duration::from_secs(5), h).await;
        }
        watchdog_handle.abort();
        self.executor.shutdown_run(broker.run_dir()).await;

        if let Err(err) = broker.record_run_finished(outcome) {
            tracing::warn!(%err, outcome, "failed to persist terminal run telemetry outcome");
        }

        let cleanup_notice = final_post
            .as_ref()
            .and_then(|_| broker.prune_run_worktrees().notice());

        let total_posts = broker
            .read_board(&MemberName::coordinator(), Seq::ZERO, Some("*"), 500)
            .map_or(0, |posts| posts.len());

        RunSummary {
            completed: final_post.is_some(),
            board_url: opts.board_url,
            final_post,
            total_posts,
            cleanup_notice,
            spawn_paused,
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "reattaches persisted worker actors with explicit broker, session map, shutdown and spawn guard"
    )]
    async fn reattach_existing_workers(
        &self,
        broker: &Arc<SwarmBroker>,
        mcp_url: &str,
        driver_override: Option<&str>,
        sessions: &Arc<Mutex<HashMap<MemberName, String>>>,
        actor_handles: &Arc<Mutex<HashMap<MemberName, JoinHandle<()>>>>,
        shutdown_rx: &watch::Receiver<bool>,
        spawn_guard: &Arc<SpawnGuard>,
    ) {
        let Ok(members) = broker.list_members_with_tokens() else {
            return;
        };
        for (member, token) in members {
            if member.name.is_coordinator() || member.state == MemberState::Killed {
                continue;
            }
            if member.state == MemberState::Working {
                let _ = broker.set_member_state(&member.name, MemberState::Waiting, None);
            }
            let workspace_path = if PathBuf::from(&member.workspace_path).is_dir() {
                PathBuf::from(&member.workspace_path)
            } else {
                broker.repo_root().to_path_buf()
            };
            let handle = self.spawn_member_actor(
                ActorSpawn {
                    broker: Arc::clone(broker),
                    name: member.name.clone(),
                    role: member.role,
                    model: member.model,
                    driver_override: driver_override.map(ToOwned::to_owned),
                    workspace_path,
                    mcp_url: mcp_url.to_owned(),
                    mcp_token: token,
                    initial_message: None,
                    initial_cursor: member.last_read_seq,
                    fork_from: None,
                    sessions: Arc::clone(sessions),
                    shutdown_rx: shutdown_rx.clone(),
                },
                Arc::clone(spawn_guard),
            );
            actor_handles.lock().await.insert(member.name, handle);
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "spawns coordinator actor with explicit broker, goal, overrides, token, resume flag, shutdown and spawn guard"
    )]
    fn spawn_coordinator_actor(
        &self,
        broker: &Arc<SwarmBroker>,
        goal: &str,
        driver_override: Option<&str>,
        model_override: Option<&str>,
        mcp_url: &str,
        coord_token: String,
        resume: bool,
        sessions: &Arc<Mutex<HashMap<MemberName, String>>>,
        shutdown_rx: watch::Receiver<bool>,
        spawn_guard: Arc<SpawnGuard>,
    ) -> JoinHandle<()> {
        let latest = broker.latest_seq().unwrap_or(Seq::ZERO);
        let workflow_mode = broker.get_workflow_mode().unwrap_or_default();
        let initial_message = if resume {
            build_resume_coordinator_prompt(broker, goal, latest)
        } else {
            coordinator_kickoff_prompt(broker, workflow_mode, goal)
        };
        let initial_cursor = if resume { latest } else { Seq::ZERO };

        self.spawn_member_actor(
            ActorSpawn {
                broker: Arc::clone(broker),
                name: MemberName::coordinator(),
                role: RoleId::Coordinator,
                model: model_override.map_or_else(
                    || broker.models_config().resolve(RoleId::Coordinator).model,
                    ToOwned::to_owned,
                ),
                driver_override: driver_override.map(ToOwned::to_owned),
                workspace_path: broker.repo_root().to_path_buf(),
                mcp_url: mcp_url.to_owned(),
                mcp_token: coord_token,
                initial_message: Some(initial_message),
                initial_cursor,
                fork_from: None,
                sessions: Arc::clone(sessions),
                shutdown_rx,
            },
            spawn_guard,
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "event loop coordinates broker, actor registry, session table, shutdown and spawn-pause channels"
    )]
    async fn drive_event_loop(
        &self,
        broker: &Arc<SwarmBroker>,
        events: &mut tokio::sync::broadcast::Receiver<BrokerEvent>,
        actor_handles: &Arc<Mutex<HashMap<MemberName, JoinHandle<()>>>>,
        sessions: &Arc<Mutex<HashMap<MemberName, String>>>,
        mcp_url: &str,
        driver_override: Option<&str>,
        local_shutdown_rx: &watch::Receiver<bool>,
        mut external_shutdown_rx: watch::Receiver<bool>,
        spawn_guard: &Arc<SpawnGuard>,
        mut pause_rx: watch::Receiver<Option<SpawnFailureSnapshot>>,
        listen_ctrl_c: bool,
    ) -> (
        Option<BoardPost>,
        Option<SpawnFailureSnapshot>,
        &'static str,
    ) {
        loop {
            if let Some(snap) = pause_rx.borrow().clone() {
                return (None, Some(snap), "interrupted");
            }
            if *external_shutdown_rx.borrow() {
                return (None, None, "stopped");
            }
            tokio::select! {
                _ = tokio::signal::ctrl_c(), if listen_ctrl_c => {
                    eprintln!("[swarm-runner] received Ctrl-C, shutting down workers cleanly...");
                    return (None, None, "interrupted");
                }
                changed = pause_rx.changed() => {
                    if let Some(snap) = pause_rx.borrow().clone() {
                        eprintln!(
                            "[swarm-runner] paused run after {} consecutive spawn failures ({}): {}",
                            snap.failures, snap.program_path, snap.error
                        );
                        return (None, Some(snap), "interrupted");
                    }
                    if changed.is_err() {
                        return (None, None, "interrupted");
                    }
                }
                changed = external_shutdown_rx.changed() => {
                    if changed.is_err() || *external_shutdown_rx.borrow() {
                        return (None, None, "stopped");
                    }
                }
                ev = events.recv() => {
                    match ev {
                        Ok(BrokerEvent::WorkerAdded(added)) => {
                            let handle = self.spawn_added_worker(
                                broker,
                                added,
                                mcp_url,
                                driver_override.map(ToOwned::to_owned),
                                sessions,
                                local_shutdown_rx.clone(),
                                Arc::clone(spawn_guard),
                            );
                            actor_handles.lock().await.insert(handle.0, handle.1);
                        }
                        Ok(BrokerEvent::WorkerKilled { name }) => {
                            if let Some(h) = actor_handles.lock().await.remove(&name) {
                                h.abort();
                            }
                            self.executor.release_worker(broker.run_dir(), &name).await;
                        }
                        Ok(BrokerEvent::PostCreated(post)) => {
                            eprintln!(
                                "[board {} {}] @{}: {}",
                                post.seq,
                                post.channel,
                                post.sender,
                                first_line_preview(&post.text, 140)
                            );
                            if is_terminal_coordinator_done(&post) {
                                return (Some(post), None, "completed");
                            }
                        }
                        Ok(BrokerEvent::ModelSwitched { name, model }) => {
                            eprintln!("[swarm-runner] switched @{name} model -> {model}");
                        }
                        Ok(_) => {} // non-lifecycle events (activity, plan, escalation)
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            tracing::warn!(skipped = n, "supervisor event stream lagged");
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            return (None, None, "interrupted");
                        }
                    }
                }
            }
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "spawns newly added worker actor with explicit broker, metadata, session map, shutdown and spawn guard"
    )]
    fn spawn_added_worker(
        &self,
        broker: &Arc<SwarmBroker>,
        added: AddedWorker,
        mcp_url: &str,
        driver_override: Option<String>,
        sessions: &Arc<Mutex<HashMap<MemberName, String>>>,
        shutdown_rx: watch::Receiver<bool>,
        spawn_guard: Arc<SpawnGuard>,
    ) -> (MemberName, JoinHandle<()>) {
        let name = added.name.clone();
        let initial_message = (!added.start_parked).then(|| worker_first_message(broker, &added));
        let handle = self.spawn_member_actor(
            ActorSpawn {
                broker: Arc::clone(broker),
                name: added.name,
                role: added.role,
                model: added.model,
                driver_override,
                workspace_path: PathBuf::from(added.workspace_path),
                mcp_url: mcp_url.to_owned(),
                mcp_token: added.auth_token,
                initial_message,
                initial_cursor: added.brief_seq,
                fork_from: added.fork_from,
                sessions: Arc::clone(sessions),
                shutdown_rx,
            },
            spawn_guard,
        );
        (name, handle)
    }

    fn spawn_member_actor(&self, ctx: ActorSpawn, spawn_guard: Arc<SpawnGuard>) -> JoinHandle<()> {
        let executor = Arc::clone(&self.executor);
        tokio::spawn(async move {
            run_member_loop(executor, ctx, Some(spawn_guard)).await;
        })
    }
}

fn maybe_spawn_provider_probe(enabled: bool, broker: &Arc<SwarmBroker>) {
    if !enabled {
        return;
    }
    let probe_broker = Arc::clone(broker);
    tokio::task::spawn_blocking(move || {
        let _ = probe_broker.refresh_known_healthy_providers();
    });
}

/// The coordinator's first message of a new run: the mode and the owner's request, then the
/// repository context of [`repo_context`].
pub fn coordinator_kickoff_prompt(
    broker: &SwarmBroker,
    workflow_mode: crate::core::types::WorkflowMode,
    goal: &str,
) -> String {
    compose_coordinator_kickoff_with_context(workflow_mode, goal, &repo_context(broker))
}

/// The curated repository context of this run ([`compose_repo_context`]): `.swarm/advisor.md`,
/// `[boundaries]`, and the launch plan and Jev status recorded in `run.db`. It goes to the
/// coordinator's kickoff and to a spec author's first message (on both first-message paths:
/// [`worker_first_message`] and [`prepend_parked_brief_if_any`]); never to a builder, and never
/// to a blind council member.
fn repo_context(broker: &SwarmBroker) -> String {
    let notes = advisor_notes_path(broker).and_then(|p| std::fs::read_to_string(p).ok());
    let boundaries = &broker.project_config().boundaries;
    let launch_plan = broker.get_jev_launch_plan().ok().flatten();
    let jev_status = jev_status_line(broker);
    compose_repo_context(&RepoContext {
        advisor_notes: notes.as_deref(),
        boundaries: Some(boundaries),
        launch_plan: launch_plan.as_ref(),
        jev_status: jev_status.as_deref(),
    })
}

/// `.swarm/advisor.md` of the run's repository. A Hub run works in a worktree under
/// `<repo>/.swarm/runs/<id>/`, where the untracked notes of the main checkout are absent, so
/// that checkout (found from the run directory) is tried next.
fn advisor_notes_path(broker: &SwarmBroker) -> Option<std::path::PathBuf> {
    let rel = std::path::Path::new(".swarm").join("advisor.md");
    let in_repo = broker.repo_root().join(&rel);
    if in_repo.is_file() {
        return Some(in_repo);
    }
    broker
        .run_dir()
        .ancestors()
        .find(|dir| dir.file_name().is_some_and(|n| n == ".swarm"))
        .and_then(std::path::Path::parent)
        .map(|main| main.join(&rel))
        .filter(|p| p.is_file())
}

/// One line on the Jev classifier as `run.db` records it, or `None` when nothing is recorded.
fn jev_status_line(broker: &SwarmBroker) -> Option<String> {
    if broker.is_jev_disabled().unwrap_or(false) {
        return Some("disabled".to_owned());
    }
    let last = broker.get_jev_receipts().ok()?.pop()?;
    Some(if last.fallback_used {
        format!(
            "fallback: {}",
            last.fallback_reason
                .as_deref()
                .unwrap_or("no reason recorded")
        )
    } else {
        format!("answered by `{}`", last.model)
    })
}

/// A new worker's first message. A blind council member
/// ([`crate::core::council::is_blind_council_member`]) gets its assignment only: no run goal, no
/// project-notes path and no member notes.
pub fn worker_first_message(broker: &SwarmBroker, added: &AddedWorker) -> String {
    member_first_message(broker, &added.name, added.brief_seq, &added.brief)
}

/// The first message of member `name` with brief `brief`: the run goal, project notes and member
/// notes, except for a blind council member, which gets its assignment only.
fn member_first_message(
    broker: &SwarmBroker,
    name: &MemberName,
    brief_seq: Seq,
    brief: &str,
) -> String {
    if crate::core::council::is_blind_council_member(name.as_str()) {
        return compose_worker_first_message(None, None, &[], brief_seq, brief);
    }
    // ponytail: a campaign goal holds every ticket; trim it to the worker's own ticket if size hurts.
    let goal = broker.get_goal().ok().flatten();
    let project_notes = advisor_notes_path(broker);
    let first = compose_worker_first_message(
        goal.as_deref(),
        project_notes.as_deref(),
        &broker.list_notes(),
        brief_seq,
        brief,
    );
    let context = if broker.member_role(name).ok() == Some(RoleId::SpecAuthor) {
        repo_context(broker)
    } else {
        String::new()
    };
    if context.is_empty() {
        first
    } else {
        format!("{first}\n\n{context}")
    }
}

fn first_line_preview(text: &str, max_chars: usize) -> String {
    let first = text.lines().next().unwrap_or("").trim();
    if first.chars().count() <= max_chars {
        first.to_owned()
    } else {
        let prefix: String = first.chars().take(max_chars.saturating_sub(3)).collect();
        format!("{prefix}...")
    }
}
