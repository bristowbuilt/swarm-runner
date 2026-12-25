//! Hierarchical configuration layers (`~/.swarm-runner/config.toml` and `<repo>/.swarm.toml`)
//! and their trust-aware merge into an `EffectiveConfig`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::config_validate::{
    reject_repo_loosening, reject_untrusted_repo_settings, validate_layer,
};
use crate::error::CoreError;
use crate::ports::DriverKind;
use crate::types::{
    BudgetConfig, MAX_COUNCIL_FIX_ROUNDS_LIMIT, Rigour, RoleId, SandboxMode, VerifierLens,
};

pub use crate::config_env::{EnvConfig, EnvConfigLayer};
pub use crate::config_run_models::{ResolvedRunModels, RunModelSpec, RunModelsConfig};
pub use crate::config_validate::validate_cost_cap;

/// Per-role or default model selection override.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoleModelOverride {
    pub driver: DriverKind,
    pub provider: String,
    pub model: String,
    pub command: Option<Vec<String>>,
}

/// `[project]` table of a config layer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectConfigLayer {
    pub name: Option<String>,
    pub rigour: Option<Rigour>,
    pub jigs: Option<Vec<String>>,
}

/// `[sandbox]` table of a config layer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SandboxConfigLayer {
    pub mode: Option<SandboxMode>,
    pub verify: Option<SandboxMode>,
    pub extra_writable_caches: Option<Vec<String>>,
}

/// `[budget]` table of a config layer.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BudgetConfigLayer {
    pub max_cost_usd: Option<f64>,
    pub max_turns_per_worker: Option<u32>,
    pub max_concurrent_agent_turns: Option<usize>,
    pub max_concurrent_build_jobs: Option<usize>,
    pub max_council_fix_rounds: Option<u32>,
    pub turn_timeout_minutes: Option<u32>,
    pub judge_turn_timeout_minutes: Option<u32>,
    pub turn_inactivity_minutes: Option<u32>,
}

/// `[ratchet]` table of a config layer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RatchetConfigLayer {
    pub exclude_dirs: Option<Vec<String>>,
    pub max_file_lines: Option<usize>,
}

/// `[planning]` table (config layer and resolved planning guidance).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlanningConfig {
    pub integration_paths: Vec<String>,
    pub frozen_paths: Vec<String>,
    pub notes: Option<String>,
}

pub type PlanningConfigLayer = PlanningConfig;

/// `[checks]` table (config layer and resolved repo-native verification commands).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ChecksConfig {
    pub fast: Vec<Vec<String>>,
    pub full: Vec<Vec<String>>,
}

pub type ChecksConfigLayer = ChecksConfig;

/// `[review]` table: extra glob patterns for generated/vendored files.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReviewConfig {
    pub generated_patterns: Vec<String>,
}

pub type ReviewConfigLayer = ReviewConfig;

/// `[models]` table of a config layer: a default plus per-role and per-lens overrides.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelsConfigLayer {
    pub default: Option<RoleModelOverride>,
    pub roles: BTreeMap<RoleId, RoleModelOverride>,
    pub lenses: BTreeMap<VerifierLens, RoleModelOverride>,
    /// Owner config only: let a member move to another configured model on its own when
    /// its model fails (quota, agent cannot start). Off: the run pauses and asks.
    pub auto_failover: Option<bool>,
}

/// Sparse hierarchical config layer (global or per-repo `.swarm.toml`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ConfigLayer {
    pub project: ProjectConfigLayer,
    pub sandbox: SandboxConfigLayer,
    pub budget: BudgetConfigLayer,
    pub ratchet: RatchetConfigLayer,
    pub planning: PlanningConfigLayer,
    pub checks: ChecksConfigLayer,
    pub env: EnvConfigLayer,
    pub review: ReviewConfigLayer,
    pub models: ModelsConfigLayer,
}

/// Resolved file-size ratchet settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RatchetConfig {
    pub exclude_dirs: Vec<String>,
    pub max_file_lines: usize,
}

impl Default for RatchetConfig {
    fn default() -> Self {
        Self {
            exclude_dirs: Vec::new(),
            max_file_lines: 500,
        }
    }
}

const fn default_verify_sandbox_mode() -> SandboxMode {
    SandboxMode::Off
}

/// Fully resolved configuration after deep-merging defaults -> global -> repo.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EffectiveConfig {
    pub rigour: Rigour,
    pub jigs: Vec<String>,
    pub sandbox_mode: SandboxMode,
    #[serde(default = "default_verify_sandbox_mode")]
    pub verify_sandbox_mode: SandboxMode,
    pub budget: BudgetConfig,
    pub ratchet: RatchetConfig,
    #[serde(default)]
    pub planning: PlanningConfig,
    #[serde(default)]
    pub checks: ChecksConfig,
    #[serde(default)]
    pub env: EnvConfig,
    #[serde(default)]
    pub review: ReviewConfig,
    pub extra_writable_caches: Vec<String>,
    pub default_model: Option<RoleModelOverride>,
    pub role_models: BTreeMap<RoleId, RoleModelOverride>,
    #[serde(default)]
    pub lens_models: BTreeMap<VerifierLens, RoleModelOverride>,
    /// `[models].auto_failover` (default `false`: pause and ask).
    #[serde(default)]
    pub auto_failover: bool,
}

impl Default for EffectiveConfig {
    fn default() -> Self {
        Self {
            rigour: Rigour::default(),
            jigs: Vec::new(),
            sandbox_mode: SandboxMode::Enforced,
            verify_sandbox_mode: SandboxMode::Off,
            budget: BudgetConfig::default(),
            ratchet: RatchetConfig::default(),
            planning: PlanningConfig::default(),
            checks: ChecksConfig::default(),
            env: EnvConfig::default(),
            review: ReviewConfig::default(),
            extra_writable_caches: Vec::new(),
            default_model: None,
            role_models: BTreeMap::new(),
            lens_models: BTreeMap::new(),
            auto_failover: false,
        }
    }
}

/// Deep-merges built-in defaults, `~/.swarm-runner/config.toml`, and `<repo>/.swarm.toml`,
/// then validates the resolved budget and ratchet limits.
///
/// The repo layer is untrusted (it ships with the code under review), so it may not
/// disable the sandbox, widen writable caches, set driver `command` argv, lower rigour, or
/// loosen any budget/ratchet cap set by defaults + the owner's global layer. It may only
/// tighten them (or add jigs, models without `command`, and extra `exclude_dirs`).
pub fn merge_config_layers(
    base: &EffectiveConfig,
    global: &ConfigLayer,
    repo: &ConfigLayer,
) -> Result<EffectiveConfig, CoreError> {
    validate_layer(global)?;
    validate_layer(repo)?;
    reject_untrusted_repo_settings(repo)?;
    let mut resolved = base.clone();
    apply_layer(&mut resolved, global);
    reject_repo_loosening(&resolved, repo)?;
    apply_layer(&mut resolved, repo);
    validate_cost_cap(resolved.budget.max_cost_usd)?;
    let budget = &resolved.budget;
    if budget.max_turns_per_worker == 0
        || budget.turn_timeout_minutes == Some(0)
        || budget.judge_turn_timeout_minutes == Some(0)
        || budget.max_concurrent_agent_turns == 0
        || budget.max_concurrent_build_jobs == 0
        || resolved.ratchet.max_file_lines == 0
    {
        return Err(CoreError::InvalidConfig(
            "max_turns_per_worker, turn_timeout_minutes, judge_turn_timeout_minutes, max_concurrent_agent_turns, max_concurrent_build_jobs, and max_file_lines must be > 0"
                .to_owned(),
        ));
    }
    Ok(resolved)
}

fn union_into<T: PartialEq + Clone>(target: &mut Vec<T>, extra: &[T]) {
    for item in extra {
        if !target.contains(item) {
            target.push(item.clone());
        }
    }
}

fn set_some<T>(slot: &mut T, val: Option<T>) {
    if let Some(v) = val {
        *slot = v;
    }
}

fn set_opt<T>(slot: &mut Option<T>, val: Option<T>) {
    if val.is_some() {
        *slot = val;
    }
}

fn apply_layer(target: &mut EffectiveConfig, layer: &ConfigLayer) {
    set_some(&mut target.rigour, layer.project.rigour);
    if let Some(jigs) = &layer.project.jigs {
        target.jigs.clone_from(jigs);
    }
    set_some(&mut target.sandbox_mode, layer.sandbox.mode);
    set_some(&mut target.verify_sandbox_mode, layer.sandbox.verify);
    if let Some(caches) = &layer.sandbox.extra_writable_caches {
        union_into(&mut target.extra_writable_caches, caches);
    }
    let budget = &layer.budget;
    set_opt(&mut target.budget.max_cost_usd, budget.max_cost_usd);
    set_some(
        &mut target.budget.max_turns_per_worker,
        budget.max_turns_per_worker,
    );
    set_some(
        &mut target.budget.max_concurrent_agent_turns,
        budget.max_concurrent_agent_turns,
    );
    set_some(
        &mut target.budget.max_concurrent_build_jobs,
        budget.max_concurrent_build_jobs,
    );
    set_opt(
        &mut target.budget.max_council_fix_rounds,
        // Clamped, not rejected: older owner configs may hold up to 10.
        budget
            .max_council_fix_rounds
            .map(|rounds| rounds.min(MAX_COUNCIL_FIX_ROUNDS_LIMIT)),
    );
    set_opt(
        &mut target.budget.turn_timeout_minutes,
        budget.turn_timeout_minutes,
    );
    set_opt(
        &mut target.budget.judge_turn_timeout_minutes,
        budget.judge_turn_timeout_minutes,
    );
    set_opt(
        &mut target.budget.turn_inactivity_minutes,
        budget.turn_inactivity_minutes,
    );
    if let Some(dirs) = &layer.ratchet.exclude_dirs {
        union_into(&mut target.ratchet.exclude_dirs, dirs);
    }
    set_some(
        &mut target.ratchet.max_file_lines,
        layer.ratchet.max_file_lines,
    );
    for raw in &layer.planning.integration_paths {
        let trimmed = raw.trim().to_owned();
        if !trimmed.is_empty() && !target.planning.integration_paths.contains(&trimmed) {
            target.planning.integration_paths.push(trimmed);
        }
    }
    for raw in &layer.planning.frozen_paths {
        let trimmed = raw.trim().to_owned();
        if !trimmed.is_empty() && !target.planning.frozen_paths.contains(&trimmed) {
            target.planning.frozen_paths.push(trimmed);
        }
    }
    if let Some(trimmed) = layer
        .planning
        .notes
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match &mut target.planning.notes {
            None => target.planning.notes = Some(trimmed.to_owned()),
            Some(existing) if existing != trimmed => {
                existing.push('\n');
                existing.push_str(trimmed);
            }
            Some(_) => {}
        }
    }
    union_into(&mut target.checks.fast, &layer.checks.fast);
    union_into(&mut target.checks.full, &layer.checks.full);
    union_into(&mut target.env.passthrough, &layer.env.passthrough);
    union_into(&mut target.env.path, &layer.env.path);
    union_into(
        &mut target.review.generated_patterns,
        &layer.review.generated_patterns,
    );
    set_opt(&mut target.default_model, layer.models.default.clone());
    for (role, model) in &layer.models.roles {
        target.role_models.insert(*role, model.clone());
    }
    for (lens, model) in &layer.models.lenses {
        target.lens_models.insert(*lens, model.clone());
    }
    set_some(&mut target.auto_failover, layer.models.auto_failover);
}
