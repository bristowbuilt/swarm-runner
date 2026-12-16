//! Launch preflights and per-run context assembly (shared by a fresh launch and a restart).

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use swarm_checks::{
    CheckContext, CheckRunner, JigRegistry, ProjectCheckRegistry, load_effective_config_at_base,
    load_repo_config_at_base, load_rules_at_base,
};
use swarm_core::config::{EffectiveConfig, validate_cost_cap};
use swarm_core::ids::{CommitSha, RepoId, RunId, TicketId, TreeOid};
use swarm_core::ports::DriverKind;
use swarm_core::scheduler::{RunSnapshot, SchedulerEvent};
use swarm_core::types::{Rigour, SandboxPolicy};
use swarm_git::RunWorkspaces;
use swarm_git::tree::compute_code_tree_oid;
use swarm_store::{HubRepoEntry, HubRunEntry, RunStore};
use tokio::sync::{mpsc, watch};

use crate::context::{Msg, RunCtx, Shared};
use crate::error::EngineError;
use crate::gitx;
use crate::mcp_server::AgentMcpServer;
use crate::model_router::{configured_models, healthy_families};
use crate::options::default_test_command;
use crate::prompts::PlanTicket;
use crate::runtime::RunRuntime;
use crate::time::{now_utc, short_uuid};

/// What a run reads once from its base commit and the host.
pub(crate) struct Prepared {
    pub config: EffectiveConfig,
    pub rules: Vec<(String, String)>,
    pub jigs: JigRegistry,
    pub jig_hints: Vec<String>,
    pub test_command: Option<Vec<String>>,
    pub available: Vec<DriverKind>,
}

/// Owner input for one launch.
#[derive(Debug, Clone)]
pub(crate) struct LaunchRequest {
    pub repo: HubRepoEntry,
    pub title: String,
    pub goal: String,
    pub rigour: Rigour,
    pub max_cost_usd: Option<f64>,
    pub cli_override_reason: Option<String>,
}

fn preflight(msg: impl Into<String>) -> EngineError {
    EngineError::Preflight(msg.into())
}

/// Drivers with a working binary (`EngineOptions::available_drivers`, else a host probe).
pub(crate) async fn available_drivers(shared: &Shared) -> Result<Vec<DriverKind>, EngineError> {
    if let Some(list) = &shared.opts.available_drivers {
        return Ok(list.clone());
    }
    let probed = tokio::task::spawn_blocking(swarm_drivers::providers::discover_providers)
        .await
        .map_err(|e| preflight(format!("provider probe failed: {e}")))?;
    Ok(probed
        .into_iter()
        .filter(|p| p.available)
        .map(|p| p.driver)
        .collect())
}

/// Config, rules, jigs and drivers for a run on `base_sha` (all read at the base commit).
pub(crate) async fn prepare(
    shared: &Shared,
    repo: &Path,
    base_sha: &CommitSha,
    rigour: Rigour,
) -> Result<Prepared, EngineError> {
    let global = shared.opts.global_config_path.clone().or_else(|| {
        let path = shared.opts.hub_home.join("config.toml");
        path.exists().then_some(path)
    });
    let config = load_effective_config_at_base(global.as_deref(), repo, base_sha).await?;
    let rules = load_rules_at_base(repo, base_sha).await?;
    let jigs = JigRegistry::load_at_base(repo, base_sha, &config.jigs).await?;
    if jigs.jigs().is_empty() {
        return Err(preflight(
            "no jig applies to this repository; add [project] jigs to .swarm.toml",
        ));
    }
    let jig_hints = jigs
        .jigs()
        .iter()
        .filter_map(|j| j.prompt_hints.clone())
        .collect();
    let jig_ids: Vec<String> = jigs.jigs().iter().map(|j| j.id.clone()).collect();
    let test_command = shared
        .opts
        .spec_test_command
        .clone()
        .or_else(|| default_test_command(&jig_ids));
    if rigour.requires_spec() && test_command.is_none() {
        return Err(preflight(format!(
            "rigour '{}' needs a spec test command and none is known for jigs {jig_ids:?}",
            rigour.as_str()
        )));
    }
    let available = available_drivers(shared).await?;
    if !configured_models(&config)
        .iter()
        .any(|m| available.contains(&m.driver))
    {
        return Err(preflight("no configured model has an available driver"));
    }
    Ok(Prepared {
        config,
        rules,
        jigs,
        jig_hints,
        test_command,
        available,
    })
}

/// A `CheckRunner` over the run's jigs and the engine's project checks.
fn check_runner(shared: &Shared, jigs: JigRegistry) -> Result<CheckRunner, EngineError> {
    let mut registry = ProjectCheckRegistry::new();
    for id in shared.project_checks.ids() {
        if let Some(check) = shared.project_checks.get(id) {
            registry.register(check)?;
        }
    }
    let runner = CheckRunner::new(
        jigs,
        registry,
        shared.build_jobs.clone(),
        Arc::clone(&shared.check_cache),
    );
    Ok(if shared.opts.check_timeout.is_zero() {
        runner
    } else {
        runner.with_default_timeout(shared.opts.check_timeout)
    })
}

/// Identity of the run a context is built for.
pub(crate) struct RunIdentity {
    pub run_id: RunId,
    pub repo_id: RepoId,
    pub goal: String,
    pub base_sha: CommitSha,
}

/// Builds the run context and starts its loop with `first`.
pub(crate) async fn start_run(
    shared: &Arc<Shared>,
    id: RunIdentity,
    prepared: Prepared,
    workspaces: RunWorkspaces,
    store: RunStore,
    snapshot: RunSnapshot,
    first: Msg,
) -> Result<RunRuntime, EngineError> {
    let mcp = AgentMcpServer::start(
        id.run_id.clone(),
        store.clone(),
        &shared.opts.hub_home.join("mcp"),
        shared.opts.bridge_command()?,
    )
    .await?;
    let (tx, rx) = mpsc::unbounded_channel();
    let state = snapshot.state;
    let ctx = Arc::new(RunCtx {
        shared: Arc::clone(shared),
        run_id: id.run_id,
        repo_id: id.repo_id,
        goal: id.goal,
        base_sha: id.base_sha,
        checks: check_runner(shared, prepared.jigs)?,
        config: prepared.config,
        rules: prepared.rules,
        jig_hints: prepared.jig_hints,
        test_command: prepared.test_command,
        available: prepared.available,
        workspaces: Arc::new(workspaces),
        store,
        mcp,
        snapshot: RwLock::new(snapshot),
        tx,
        cancel: watch::channel(false).0,
        state: watch::channel(state).0,
        member_locks: Mutex::new(HashMap::new()),
        fix_heads: Mutex::new(Vec::new()),
    });
    Ok(RunRuntime::start(ctx, rx, first))
}

/// Project checks triggered on the base commit (formal for `Formal`, configured plugins).
async fn required_checks(
    shared: &Shared,
    req: &LaunchRequest,
    prepared: &Prepared,
    workspaces: &RunWorkspaces,
    base_sha: &CommitSha,
    tree: &TreeOid,
) -> Result<Vec<String>, EngineError> {
    let run_root = workspaces.run_root_path();
    let check = CheckContext {
        repo_path: PathBuf::from(&req.repo.path),
        worktree_path: run_root.to_path_buf(),
        base_sha: base_sha.clone(),
        commit_sha: base_sha.clone(),
        code_tree_oid: tree.clone(),
        rigour: req.rigour,
        effective_config: prepared.config.clone(),
        changed_files: Vec::new(),
        opt_in_flags: BTreeSet::new(),
        sandbox: SandboxPolicy::off(run_root.to_string_lossy()),
        timeout: shared.opts.check_timeout,
    };
    Ok(shared.project_checks.triggered_checks(&check).await?)
}

/// The `hub.db` row of a new run.
async fn record_run(
    shared: &Shared,
    req: &LaunchRequest,
    workspaces: &RunWorkspaces,
    snapshot: &RunSnapshot,
) -> Result<(), EngineError> {
    let now = now_utc();
    let base_branch = gitx::current_branch(Path::new(&req.repo.path))
        .await?
        .unwrap_or_else(|| req.repo.default_base_branch.clone());
    let entry = HubRunEntry {
        id: snapshot.run_id.clone(),
        repo_id: req.repo.id.clone(),
        title: req.title.clone(),
        goal: req.goal.clone(),
        rigour: req.rigour,
        state: snapshot.state,
        base_branch,
        base_sha: workspaces.base_sha().clone(),
        run_branch: workspaces.run_branch().to_owned(),
        run_root_path: workspaces.run_root_path().to_string_lossy().into_owned(),
        max_cost_usd: snapshot.budget.max_cost_usd,
        max_turns_per_worker: snapshot.budget.max_turns_per_worker,
        total_input_tokens: 0,
        total_output_tokens: 0,
        total_cost_usd: None,
        created_at_utc: now.clone(),
        updated_at_utc: now,
        finished_at_utc: None,
        applied_at_utc: None,
    };
    Ok(shared.hub.create_run(&entry).await?)
}

/// Every preflight, then the run root, both stores, and `RunLaunched`.
pub(crate) async fn launch(
    shared: &Arc<Shared>,
    req: LaunchRequest,
) -> Result<RunRuntime, EngineError> {
    gitx::require_git().await?;
    let max_cost_usd = validate_cost_cap(req.max_cost_usd)?;
    if req.goal.trim().is_empty() {
        return Err(EngineError::InvalidInput(
            "the run goal is empty".to_owned(),
        ));
    }
    let repo = Path::new(&req.repo.path);
    let base_sha = swarm_git::tree::rev_parse_head(repo).await?;
    let floor = load_repo_config_at_base(repo, &base_sha)
        .await?
        .project
        .rigour;
    if let Some(floor) = floor.filter(|f| req.rigour < *f) {
        return Err(preflight(format!(
            "this repository requires rigour '{}' or higher (asked for '{}')",
            floor.as_str(),
            req.rigour.as_str()
        )));
    }
    let prepared = prepare(shared, repo, &base_sha, req.rigour).await?;
    let families: Vec<_> = healthy_families(&prepared.config, &prepared.available)
        .into_iter()
        .collect();
    if req.rigour.requires_blind_council() && families.is_empty() {
        return Err(preflight(
            "this rigour needs a blind council but no blind-capable model family is healthy",
        ));
    }
    let run_id = RunId::parse(&format!("run-{}", short_uuid(12)))?;
    let workspaces = RunWorkspaces::init_run_root(
        shared.opts.workspace_root.clone(),
        repo,
        &req.repo.id,
        &run_id,
        base_sha.as_str(),
    )
    .await?;
    let tree = compute_code_tree_oid(repo, base_sha.as_str()).await?;
    let required = required_checks(shared, &req, &prepared, &workspaces, &base_sha, &tree).await?;
    let mut budget = prepared.config.budget.clone();
    if max_cost_usd.is_some() {
        budget.max_cost_usd = max_cost_usd;
    }
    let mut snapshot = RunSnapshot::new(
        req.repo.id.clone(),
        run_id.clone(),
        req.rigour,
        base_sha.clone(),
        tree,
        families,
        required,
        budget,
    )?;
    snapshot
        .cli_override_reason
        .clone_from(&req.cli_override_reason);
    let db_dir = shared.run_db_dir(&run_id);
    tokio::fs::create_dir_all(&db_dir).await?;
    let store = RunStore::open(db_dir.join("run.db")).await?;
    store.save_snapshot(&snapshot).await?;
    record_run(shared, &req, &workspaces, &snapshot).await?;
    // Tweak is one builder on the whole tree: no planning turn.
    let pre_split = if req.rigour == Rigour::Tweak {
        let ticket = PlanTicket {
            id: TicketId::parse("tweak")?,
            title: "Tweak".to_owned(),
            goal: req.goal.clone(),
            owned_paths: vec!["**".to_owned()],
            depends_on: Vec::new(),
        };
        Some(vec![ticket.into_ticket()])
    } else {
        None
    };
    let id = RunIdentity {
        run_id,
        repo_id: req.repo.id.clone(),
        goal: req.goal,
        base_sha,
    };
    let first = Msg::Event {
        event: SchedulerEvent::RunLaunched {
            pre_split_tickets: pre_split,
        },
        reply: None,
    };
    start_run(shared, id, prepared, workspaces, store, snapshot, first).await
}

/// Restart path: reconcile `hub.db` from `run.db` and resume a live run (`None` if finished).
pub(crate) async fn resume(
    shared: &Arc<Shared>,
    entry: &HubRunEntry,
) -> Result<Option<RunRuntime>, EngineError> {
    let db = shared.run_db_dir(&entry.id).join("run.db");
    if !db.exists() {
        return Err(EngineError::NotFound(format!("run.db of '{}'", entry.id)));
    }
    let store = RunStore::open(&db).await?;
    let snapshot = store
        .load_snapshot()
        .await?
        .ok_or_else(|| EngineError::NotFound(format!("snapshot of '{}'", entry.id)))?;
    crate::sync::reconcile(&shared.hub, &snapshot).await?;
    if snapshot.state.is_terminal() {
        return Ok(None);
    }
    let repo = shared
        .hub
        .get_repo(&entry.repo_id)
        .await?
        .ok_or_else(|| EngineError::NotFound(format!("repo '{}'", entry.repo_id)))?;
    let repo_path = Path::new(&repo.path);
    let prepared = prepare(shared, repo_path, &entry.base_sha, snapshot.rigour).await?;
    let workspaces = RunWorkspaces::open_existing(
        shared.opts.workspace_root.clone(),
        repo_path,
        &entry.repo_id,
        &entry.id,
        entry.base_sha.clone(),
    )
    .await?;
    let id = RunIdentity {
        run_id: entry.id.clone(),
        repo_id: entry.repo_id.clone(),
        goal: entry.goal.clone(),
        base_sha: entry.base_sha.clone(),
    };
    let runtime = start_run(
        shared,
        id,
        prepared,
        workspaces,
        store,
        snapshot,
        Msg::Recover,
    );
    Ok(Some(runtime.await?))
}
