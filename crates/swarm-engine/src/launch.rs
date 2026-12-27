//! Launch preflights and per-run context assembly (shared by a fresh launch and a restart).

mod discard;
use crate::execution::{Admission, AdmissionPermit};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use swarm_checks::{
    CheckContextSpec, CheckSandboxSpec, JigRegistry, build_check_context, build_check_sandbox,
    load_effective_config_at_base, load_rules_at_base,
};
use swarm_core::config::{ResolvedRunModels, RunModelsConfig, validate_cost_cap};
use swarm_core::controls::Actor;
use swarm_core::ids::{CommitSha, RepoId, RunId, TicketId};
use swarm_core::paths::protected_check_paths;
use swarm_core::ports::DriverKind;
use swarm_core::scheduler::{RunSnapshot, RunState, SchedulerEvent};
use swarm_core::ticket::Ticket;
use swarm_core::types::{Rigour, SandboxMode};
use swarm_git::RunWorkspaces;
use swarm_git::tree::{compute_code_tree_oid, list_files_at_commit};
use swarm_store::{HubRepoEntry, HubRunEntry, RunStore};

use crate::approved_design;
use crate::context::{Msg, Prepared, RunIdentity, RunParts, Shared, start_run};
use crate::error::EngineError;
use crate::gitx;
use crate::launch_models::{RunModelsInput, resolve_and_apply, validate_launch_models};
use crate::model_router::{configured_models, healthy_families};
use crate::options::default_test_command;
use crate::prompts::PlanTicket;
use crate::rigour_floor::{self, OrdinaryFloorRequest};
use crate::runtime::RunRuntime;
use crate::time::{now_utc, short_uuid};
use swarm_core::rigour_contract::BoundRigourMetadata;

/// What the owner asks for in one launch.
#[derive(Debug, Clone)]
pub struct LaunchSpec {
    pub repo_id: RepoId,
    pub title: String,
    pub goal: String,
    pub rigour: Rigour,
    /// Overrides the configured cost cap for this run.
    pub max_cost_usd: Option<f64>,
    /// Opt-in project check flags (`benchmark`, `verify`, ...).
    pub opt_in_flags: BTreeSet<String>,
    /// Optional per-run model overrides (`default`, `roles`, `lenses`).
    pub models: Option<RunModelsConfig>,
}

#[derive(Debug, Clone)]
pub(crate) struct Replacement {
    pub repair_attempts: Vec<swarm_core::council::RepairAttempt>,
    pub completed_council_fix_rounds: u32,
    pub unresolved_defects: Vec<swarm_core::council::UnresolvedDefectRef>,
    pub prev_council_head: Option<CommitSha>,
}

impl Replacement {
    fn seed(self, snapshot: &mut RunSnapshot) {
        snapshot.completed_council_fix_rounds = self.completed_council_fix_rounds;
        snapshot.repair_attempts = self.repair_attempts;
        snapshot.unresolved_defects = self.unresolved_defects;
        snapshot.prev_council_head = self.prev_council_head;
    }
}

/// One launch: the owner's or agent's spec on a registered repo.
#[derive(Debug, Clone)]
pub(crate) struct LaunchRequest {
    pub replacement: Option<Replacement>,
    pub repo: HubRepoEntry,
    pub spec: LaunchSpec,
    /// The audited local-CLI waiver for owner-decision-only gates.
    pub cli_override_reason: Option<String>,
    /// Caller authority (`Owner` or `Agent`).
    pub actor: Actor,
}

/// Tweak is one builder on the whole tree: its single pre-split ticket.
pub(crate) fn tweak_tickets(goal: &str) -> Result<Vec<Ticket>, EngineError> {
    let ticket = PlanTicket {
        id: TicketId::parse("tweak")?,
        title: "Tweak".to_owned(),
        goal: goal.to_owned(),
        owned_paths: vec!["**".to_owned()],
        depends_on: Vec::new(),
        acceptance_scenarios: Vec::new(),
        covers_requirements: Vec::new(),
        must_haves: Vec::new(),
        reference_files: Vec::new(),
        wiring: Vec::new(),
        handoff_summary: None,
    };
    Ok(vec![ticket.into_ticket()])
}

fn preflight(msg: impl Into<String>) -> EngineError {
    EngineError::Preflight(msg.into())
}

/// Drivers with a working binary (`EngineOptions::available_drivers`, else a host probe).
pub(crate) async fn available_drivers(
    shared: &Shared,
    env_cfg: &swarm_core::config::EnvConfig,
) -> Result<Vec<DriverKind>, EngineError> {
    if let Some(list) = &shared.opts.available_drivers {
        return Ok(list.clone());
    }
    let env_cfg = env_cfg.clone();
    let probed = tokio::task::spawn_blocking(move || {
        swarm_drivers::providers::discover_providers_with_env(&env_cfg)
    })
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
    verify_override: Option<SandboxMode>,
    models_input: RunModelsInput<'_>,
) -> Result<(Prepared, Option<ResolvedRunModels>), EngineError> {
    // Always this Hub home's file (missing is fine): never `~/.swarm-runner/config.toml`
    // behind the back of a `--hub-home` Hub.
    let global = shared
        .opts
        .global_config_path
        .clone()
        .unwrap_or_else(|| shared.opts.hub_home.join("config.toml"));
    let mut config = load_effective_config_at_base(Some(&global), repo, base_sha).await?;
    if let Some(verify_mode) = verify_override {
        config.verify_sandbox_mode = verify_mode;
    }
    let base_files = list_files_at_commit(repo, base_sha.as_str(), "").await?;
    let protected_check_paths = protected_check_paths(&config.checks, &base_files);
    let rules = load_rules_at_base(repo, base_sha).await?;
    let jigs = JigRegistry::load_at_base(repo, base_sha, &config.jigs).await?;
    if jigs.jigs().is_empty() && config.checks.fast.is_empty() && config.checks.full.is_empty() {
        return Err(preflight(
            "no jig applies to this repository; add [project] jigs or [checks] to .swarm.toml",
        ));
    }
    let jig_hints = jigs
        .jigs()
        .iter()
        .filter_map(|j| {
            j.prompt_hints
                .as_ref()
                .map(|body| crate::prompt_slicing::JigPromptHint {
                    source: j.source,
                    body: body.clone(),
                })
        })
        .collect();
    let jig_ids: Vec<String> = jigs.jigs().iter().map(|j| j.id.clone()).collect();
    let test_command = shared
        .opts
        .spec_test_command
        .clone()
        .or_else(|| default_test_command(&jig_ids, repo));
    if rigour.requires_spec()
        && test_command
            .as_ref()
            .and_then(|cmd| cmd.first())
            .is_none_or(|prog| prog.trim().is_empty())
    {
        return Err(preflight(format!(
            "rigour '{}' needs a spec test command and none is known for jigs {jig_ids:?}",
            rigour.as_str()
        )));
    }
    let available = available_drivers(shared, &config.env).await?;
    let resolved_models = resolve_and_apply(&mut config, &available, models_input)?;
    if !configured_models(&config, &available)
        .iter()
        .any(|m| available.contains(&m.driver))
    {
        return Err(preflight("no configured model has an available driver"));
    }
    Ok((
        Prepared {
            config,
            rules,
            jigs,
            jig_hints,
            protected_check_paths,
            test_command,
            available,
        },
        resolved_models,
    ))
}

/// Project checks triggered on the base commit (formal for `Formal`, configured plugins).
async fn required_checks(
    shared: &Shared,
    req: &LaunchRequest,
    prepared: &Prepared,
    workspaces: &RunWorkspaces,
    base_sha: &CommitSha,
) -> Result<Vec<String>, EngineError> {
    let run_root = workspaces.run_root_path();
    let sandbox = build_check_sandbox(&CheckSandboxSpec {
        worktree_path: run_root,
        mode: SandboxMode::Off,
        extra_writable_caches: &[],
        hub_home: Some(&shared.opts.hub_home),
        workspaces_root: Some(shared.opts.workspace_root.path()),
        keep_workspace_paths: &[run_root],
    });
    let check = build_check_context(CheckContextSpec {
        repo_path: PathBuf::from(&req.repo.path),
        worktree_path: run_root.to_path_buf(),
        base_sha: base_sha.clone(),
        head_sha: base_sha.clone(),
        rigour: req.spec.rigour,
        effective_config: prepared.config.clone(),
        opt_in_flags: req.spec.opt_in_flags.clone(),
        sandbox,
        timeout: shared.opts.check_timeout,
    })
    .await?;
    Ok(shared.project_checks.triggered_checks(&check).await?)
}

/// The `hub.db` row of a new run.
async fn record_run(
    shared: &Shared,
    req: &LaunchRequest,
    workspaces: &RunWorkspaces,
    snapshot: &RunSnapshot,
    reserved: Option<(&AdmissionPermit, &dyn Admission)>,
) -> Result<(), EngineError> {
    let now = now_utc();
    let base_branch = gitx::current_branch(Path::new(&req.repo.path))
        .await?
        .unwrap_or_else(|| req.repo.default_base_branch.clone());
    let entry = HubRunEntry {
        id: snapshot.run_id.clone(),
        repo_id: req.repo.id.clone(),
        title: req.spec.title.clone(),
        goal: req.spec.goal.clone(),
        rigour: req.spec.rigour,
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
        unreported_cost_turns: snapshot.unreported_cost_turns,
        created_at_utc: now.clone(),
        updated_at_utc: now,
        finished_at_utc: None,
        applied_at_utc: None,
    };
    if let Some((permit, guard)) = reserved {
        guard.revalidate(permit).await?;
        if *workspaces.base_sha() != permit.context.base_sha
            || swarm_git::tree::rev_parse_head(Path::new(&req.repo.path)).await?
                != permit.context.base_sha
        {
            return Err(EngineError::Conflict("approved base changed".into()));
        }
    }
    Ok(shared.hub.create_run(&entry).await?)
}

async fn trusted_floor(
    shared: &Shared,
    repo: &HubRepoEntry,
    base_sha: &CommitSha,
    requested: Rigour,
    binding: Option<&swarm_store::execution::Binding>,
    allow_missing_inventory: bool,
) -> Result<BoundRigourMetadata, EngineError> {
    let home = &shared.opts.hub_home;
    let path = Path::new(&repo.path);
    if let Some(binding) = binding {
        let c = crate::actions::resources::context(binding)?;
        let policy = serde_json::from_value(
            binding
                .policy
                .get("policy")
                .unwrap_or(&binding.policy)
                .clone(),
        )?;
        let bound = if allow_missing_inventory && !home.join("resources.json").try_exists()? {
            rigour_floor::revalidate_parked(home, path, binding, &c, &policy).await?
        } else {
            let bound =
                rigour_floor::revalidate_binding(home, path, binding, &c, &policy, None).await?;
            let designs = rigour_floor::resources(home)?.approved_designs;
            approved_design::revalidate(designs.as_ref(), binding)?;
            bound
        };
        if c.repo_id != repo.id || &c.base_sha != base_sha || bound.actual_rigour != requested {
            return Err(EngineError::Conflict("scoped launch mismatch".into()));
        }
        return Ok(bound);
    }
    rigour_floor::resolve_ordinary_floor(OrdinaryFloorRequest {
        hub_home: home,
        repo_path: path,
        repo_id: &repo.id,
        base_sha,
        requested,
    })
    .await
}

async fn formal_preflight(
    shared: &Shared,
    repo: &Path,
    base_sha: &CommitSha,
    prepared: &Prepared,
    bound: &BoundRigourMetadata,
) -> Result<(), EngineError> {
    if let Some(scope) = &bound.delivery_scope {
        if healthy_families(&prepared.config, &prepared.available).len() < 2 {
            return Err(preflight(
                "independent delivery requires two model families",
            ));
        }
        if !matches!(
            scope.verification,
            swarm_core::delivery::Verification::Coach { .. }
        ) && prepared
            .test_command
            .as_ref()
            .and_then(|cmd| cmd.first())
            .is_none_or(|c| c.trim().is_empty())
        {
            return Err(preflight(
                "independent tests require a supported test command",
            ));
        }
    }
    if bound.actual_rigour != Rigour::Formal {
        return Ok(());
    }
    if healthy_families(&prepared.config, &prepared.available).len() < 2 {
        return Err(preflight("formal requires independent model families"));
    }
    let formal = shared
        .project_checks
        .get("formal")
        .ok_or_else(|| preflight("formal check unavailable"))?;
    let sandbox = build_check_sandbox(&CheckSandboxSpec {
        worktree_path: repo,
        mode: SandboxMode::Off,
        extra_writable_caches: &[],
        hub_home: Some(&shared.opts.hub_home),
        workspaces_root: Some(shared.opts.workspace_root.path()),
        keep_workspace_paths: &[],
    });
    let ctx = build_check_context(CheckContextSpec {
        repo_path: repo.into(),
        worktree_path: repo.into(),
        base_sha: base_sha.clone(),
        head_sha: base_sha.clone(),
        rigour: bound.actual_rigour,
        effective_config: prepared.config.clone(),
        opt_in_flags: BTreeSet::new(),
        sandbox,
        timeout: shared.opts.check_timeout,
    })
    .await?
    .with_formal_proof(bound.formal_proof.clone());
    formal.preflight(&ctx).await?;
    Ok(())
}

async fn launch_floor(
    shared: &Shared,
    req: &LaunchRequest,
    base_sha: &CommitSha,
    permit: Option<&AdmissionPermit>,
) -> Result<BoundRigourMetadata, EngineError> {
    if let Some(p) = permit
        && (&p.context.base_sha != base_sha
            || crate::actions::resources::context(&p.binding)? != p.context
            || serde_json::to_value(&p.policy)?
                != *p.binding.policy.get("policy").unwrap_or(&p.binding.policy))
    {
        return Err(EngineError::Conflict(
            "approved base or permit changed".into(),
        ));
    }
    trusted_floor(
        shared,
        &req.repo,
        base_sha,
        req.spec.rigour,
        permit.map(|p| &p.binding),
        false,
    )
    .await
}

fn validate_request(req: &LaunchRequest) -> Result<Option<f64>, EngineError> {
    let max_cost_usd = validate_cost_cap(req.spec.max_cost_usd)?;
    if req.spec.goal.trim().is_empty() {
        return Err(EngineError::InvalidInput(
            "the run goal is empty".to_owned(),
        ));
    }
    if let Some(models) = req.spec.models.as_ref() {
        validate_launch_models(models, req.actor)?;
    }
    Ok(max_cost_usd)
}

/// Every preflight, then the run root, both stores, and `RunLaunched`. A failure after the
/// run root exists removes it again (workspaces, branch and `run.db`).
pub(crate) async fn launch(
    shared: &Arc<Shared>,
    mut req: LaunchRequest,
    reserved: Option<(&AdmissionPermit, &dyn Admission)>,
) -> Result<RunRuntime, EngineError> {
    gitx::require_git().await?;
    let max_cost_usd = validate_request(&req)?;
    let replacement = req.replacement.take();
    let rigour = req.spec.rigour;
    let repo = Path::new(&req.repo.path);
    let base_sha = swarm_git::tree::rev_parse_head(repo).await?;
    let bound = launch_floor(shared, &req, &base_sha, reserved.map(|(p, _)| p)).await?;
    let approved = approved_design::for_launch(shared, &req, &bound, reserved.map(|(p, _)| p))?;
    let verify_override = shared.opts.verify_sandbox_override;
    let (prepared, resolved_models, families) =
        prepare_launch(shared, repo, &base_sha, &req.spec, verify_override).await?;
    formal_preflight(shared, repo, &base_sha, &prepared, &bound).await?;
    let run_id = if let Some((permit, guard)) = reserved {
        guard.revalidate(permit).await?;
        permit.binding.run_id.clone()
    } else {
        RunId::parse(&format!("run-{}", short_uuid(12)))?
    };
    let workspaces = RunWorkspaces::init_run_root(
        shared.opts.workspace_root.clone(),
        repo,
        &req.repo.id,
        &run_id,
        base_sha.as_str(),
    )
    .await?;
    let launched = Box::pin(async {
        let tree = compute_code_tree_oid(repo, base_sha.as_str()).await?;
        let required = required_checks(shared, &req, &prepared, &workspaces, &base_sha).await?;
        let budget = resolve_launch_budget(&prepared.config.budget, max_cost_usd, req.actor)?;
        let mut snapshot = RunSnapshot::new(
            req.repo.id.clone(),
            run_id.clone(),
            rigour,
            base_sha.clone(),
            tree,
            families,
            required,
            budget,
        )?;
        snapshot.minimum_rigour = Some(bound.minimum_rigour);
        snapshot.approval_ref = bound.approval_ref;
        snapshot.delivery_scope = bound.delivery_scope;
        snapshot.formal_proof = bound.formal_proof;
        snapshot.approved_design = approved;
        snapshot
            .cli_override_reason
            .clone_from(&req.cli_override_reason);
        if let Some(previous) = replacement {
            previous.seed(&mut snapshot);
        }
        snapshot.verify_sandbox_override = verify_override;
        snapshot.models_override = resolved_models;
        let db_dir = shared.run_db_dir(&run_id);
        tokio::fs::create_dir_all(&db_dir).await?;
        let store = RunStore::open(db_dir.join("run.db")).await?;
        store.save_snapshot(&snapshot).await?;
        let pre_split = if rigour == Rigour::Tweak {
            Some(tweak_tickets(&req.spec.goal)?)
        } else {
            None
        };
        let parts = RunParts::new(shared, &run_id, prepared, workspaces, store, snapshot).await?;
        record_run(shared, &req, &parts.workspaces, &parts.snapshot, reserved).await?;
        Ok::<_, EngineError>((parts, pre_split))
    })
    .await;
    let (parts, pre_split) = match launched {
        Ok(done) => done,
        Err(err) => {
            // An uncertain writer reply must never destroy an accepted run.
            if reserved.is_some() && shared.hub.get_run(&run_id).await?.is_some() {
                return Err(err);
            }
            discard::discard_run(shared, repo, &req.repo.id, &run_id, &base_sha).await;
            return Err(err);
        }
    };
    let id = RunIdentity {
        run_id,
        repo_id: req.repo.id.clone(),
        goal: req.spec.goal,
        base_sha,
        opt_in_flags: req.spec.opt_in_flags,
    };
    let first = Msg::Event {
        event: Box::new(SchedulerEvent::RunLaunched {
            pre_split_tickets: pre_split,
        }),
        reply: None,
    };
    Ok(start_run(shared, id, parts, first))
}

/// Prepares config, drivers, resolved per-run model overrides, and healthy blind families.
async fn prepare_launch(
    shared: &Shared,
    repo: &Path,
    base_sha: &CommitSha,
    spec: &LaunchSpec,
    verify_override: Option<SandboxMode>,
) -> Result<
    (
        Prepared,
        Option<ResolvedRunModels>,
        Vec<swarm_core::types::ModelFamily>,
    ),
    EngineError,
> {
    let models_input = spec
        .models
        .as_ref()
        .map_or(RunModelsInput::None, RunModelsInput::Requested);
    let (prepared, resolved_models) = prepare(
        shared,
        repo,
        base_sha,
        spec.rigour,
        verify_override,
        models_input,
    )
    .await?;
    let families: Vec<_> = healthy_families(&prepared.config, &prepared.available)
        .into_iter()
        .collect();
    if spec.rigour.requires_blind_council() && families.is_empty() {
        return Err(preflight(
            "this rigour needs a blind council but no model family is healthy",
        ));
    }
    Ok((prepared, resolved_models, families))
}

/// Resolve launch budget: agents inherit the owner's configured `max_cost_usd` and may only
/// tighten it, never raise or remove it.
fn resolve_launch_budget(
    configured: &swarm_core::types::BudgetConfig,
    requested_cost: Option<f64>,
    actor: Actor,
) -> Result<swarm_core::types::BudgetConfig, EngineError> {
    let mut budget = configured.clone();
    if !actor.is_owner() {
        if let Some(requested) = requested_cost {
            if let Some(ceiling) = budget.max_cost_usd
                && requested > ceiling
            {
                return Err(EngineError::Conflict(format!(
                    "agent cannot launch with max_cost_usd (${requested:.2}) above the \
                     owner's configured ceiling (${ceiling:.2})"
                )));
            }
            budget.max_cost_usd = Some(requested);
        }
    } else if requested_cost.is_some() {
        budget.max_cost_usd = requested_cost;
    }
    Ok(budget)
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
    let mut snapshot = store
        .load_snapshot()
        .await?
        .ok_or_else(|| EngineError::NotFound(format!("snapshot of '{}'", entry.id)))?;
    if snapshot.run_id != entry.id
        || snapshot.repo_id != entry.repo_id
        || snapshot.rigour != entry.rigour
    {
        return Err(EngineError::Conflict("snapshot and Hub disagree".into()));
    }
    if snapshot.state.is_terminal() {
        crate::sync::reconcile(&shared.hub, &snapshot).await?;
        return Ok(None);
    }
    let repo = shared
        .hub
        .get_repo(&entry.repo_id)
        .await?
        .ok_or_else(|| EngineError::NotFound(format!("repo '{}'", entry.repo_id)))?;
    let id = entry.id.clone();
    let record = shared.hub.execution_read(move |r| r.by_run(&id)).await?;
    let binding = record.as_ref().map(|r| &r.binding);
    let bound = trusted_floor(
        shared,
        &repo,
        &entry.base_sha,
        entry.rigour,
        binding,
        snapshot.state == RunState::Paused,
    )
    .await?;
    let legacy = binding.is_some_and(|b| b.policy.get("rigour_binding").is_none());
    let upgrade = binding.is_none()
        && snapshot.minimum_rigour.is_none()
        && store.pending_rigour_upgrade().await?;
    if upgrade {
        // Only backfill absent pre-upgrade metadata after resolving the
        // original mode against the pinned base and today's trusted floors.
        // Never adopt new approval or delivery authority on an existing run.
        snapshot.minimum_rigour = Some(bound.minimum_rigour);
        if snapshot.rigour == Rigour::Formal && snapshot.formal_proof.is_none() {
            snapshot.formal_proof.clone_from(&bound.formal_proof);
        }
    }
    rigour_floor::check_snapshot(&snapshot, &bound, legacy)?;
    approved_design::check_snapshot(&snapshot, binding)?;
    let repo_path = Path::new(&repo.path);
    let verify_override = snapshot
        .verify_sandbox_override
        .or(shared.opts.verify_sandbox_override);
    let models_input = snapshot
        .models_override
        .as_ref()
        .map_or(RunModelsInput::None, RunModelsInput::Resolved);
    let (prepared, _) = prepare(
        shared,
        repo_path,
        &entry.base_sha,
        snapshot.rigour,
        verify_override,
        models_input,
    )
    .await?;
    formal_preflight(shared, repo_path, &entry.base_sha, &prepared, &bound).await?;
    crate::sync::reconcile(&shared.hub, &snapshot).await?;
    let workspaces = RunWorkspaces::open_existing(
        shared.opts.workspace_root.clone(),
        repo_path,
        &entry.repo_id,
        &entry.id,
        entry.base_sha.clone(),
    )
    .await?;
    if let Some(head) = &snapshot.run_root_head {
        let outside =
            approved_design::files_outside(&snapshot, repo_path, &entry.base_sha, head).await?;
        if !outside.is_empty() {
            return Err(EngineError::Conflict(outside.join("; ")));
        }
    }
    if let Err(err) = workspaces.cleanup_check_worktrees().await {
        tracing::warn!(run = %entry.id, %err, "cannot clean up stale check worktrees on resume");
    }
    let id = RunIdentity {
        run_id: entry.id.clone(),
        repo_id: entry.repo_id.clone(),
        goal: entry.goal.clone(),
        base_sha: entry.base_sha.clone(),
        opt_in_flags: BTreeSet::new(),
    };
    if upgrade {
        store.save_snapshot(&snapshot).await?;
    }
    let parts = RunParts::new(shared, &entry.id, prepared, workspaces, store, snapshot).await?;
    Ok(Some(start_run(shared, id, parts, Msg::Recover)))
}
