//! Hierarchical configuration layers (`~/.swarm-runner/config.toml` and `<repo>/.swarm.toml`)
//! and their trust-aware merge into an `EffectiveConfig`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::ports::DriverKind;
use crate::types::{BudgetConfig, Rigour, RoleId, SandboxMode};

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
}

/// `[ratchet]` table of a config layer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RatchetConfigLayer {
    pub exclude_dirs: Option<Vec<String>>,
    pub max_file_lines: Option<usize>,
}

/// `[models]` table of a config layer: a default plus per-role overrides.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelsConfigLayer {
    pub default: Option<RoleModelOverride>,
    pub roles: BTreeMap<RoleId, RoleModelOverride>,
}

/// Sparse hierarchical config layer (global or per-repo `.swarm.toml`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ConfigLayer {
    pub project: ProjectConfigLayer,
    pub sandbox: SandboxConfigLayer,
    pub budget: BudgetConfigLayer,
    pub ratchet: RatchetConfigLayer,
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

/// Fully resolved configuration after deep-merging defaults -> global -> repo.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EffectiveConfig {
    pub rigour: Rigour,
    pub jigs: Vec<String>,
    pub sandbox_mode: SandboxMode,
    pub budget: BudgetConfig,
    pub ratchet: RatchetConfig,
    pub extra_writable_caches: Vec<String>,
    pub default_model: Option<RoleModelOverride>,
    pub role_models: BTreeMap<RoleId, RoleModelOverride>,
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
    reject_untrusted_repo_settings(repo)?;
    let mut resolved = base.clone();
    apply_layer(&mut resolved, global);
    reject_repo_loosening(&resolved, repo)?;
    apply_layer(&mut resolved, repo);
    validate_cost_cap(resolved.budget.max_cost_usd)?;
    let budget = &resolved.budget;
    if budget.max_turns_per_worker == 0
        || budget.max_concurrent_agent_turns == 0
        || budget.max_concurrent_build_jobs == 0
        || resolved.ratchet.max_file_lines == 0
    {
        return Err(CoreError::InvalidConfig(
            "max_turns_per_worker, max_concurrent_agent_turns, max_concurrent_build_jobs, and max_file_lines must be > 0"
                .to_owned(),
        ));
    }
    Ok(resolved)
}

fn reject_untrusted_repo_settings(repo: &ConfigLayer) -> Result<(), CoreError> {
    let reject = |what: &str| {
        Err(CoreError::InvalidConfig(format!(
            "repo .swarm.toml cannot set {what}; configure it in ~/.swarm-runner/config.toml"
        )))
    };
    if repo.sandbox.mode == Some(SandboxMode::Off) {
        return reject("sandbox.mode = \"off\"");
    }
    if repo
        .sandbox
        .extra_writable_caches
        .as_ref()
        .is_some_and(|caches| !caches.is_empty())
    {
        return reject("sandbox.extra_writable_caches");
    }
    let models = &repo.models;
    if models
        .default
        .iter()
        .chain(models.roles.values())
        .any(|m| m.command.is_some())
    {
        return reject("models.*.command");
    }
    Ok(())
}

fn reject_repo_loosening(target: &EffectiveConfig, repo: &ConfigLayer) -> Result<(), CoreError> {
    let reject = |what: &str| {
        Err(CoreError::InvalidConfig(format!(
            "repo .swarm.toml cannot loosen {what} beyond ~/.swarm-runner/config.toml; it may only tighten it"
        )))
    };
    if repo.project.rigour.is_some_and(|r| r < target.rigour) {
        return reject("project.rigour");
    }
    let (budget, cap) = (&repo.budget, &target.budget);
    if let (Some(repo_cap), Some(global_cap)) = (budget.max_cost_usd, cap.max_cost_usd) {
        // A NaN cap is incomparable and rejected too.
        if !matches!(
            repo_cap.partial_cmp(&global_cap),
            Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal)
        ) {
            return reject("budget.max_cost_usd");
        }
    }
    if budget
        .max_turns_per_worker
        .is_some_and(|v| v > cap.max_turns_per_worker)
    {
        return reject("budget.max_turns_per_worker");
    }
    if budget
        .max_concurrent_agent_turns
        .is_some_and(|v| v > cap.max_concurrent_agent_turns)
    {
        return reject("budget.max_concurrent_agent_turns");
    }
    if budget
        .max_concurrent_build_jobs
        .is_some_and(|v| v > cap.max_concurrent_build_jobs)
    {
        return reject("budget.max_concurrent_build_jobs");
    }
    if repo
        .ratchet
        .max_file_lines
        .is_some_and(|v| v > target.ratchet.max_file_lines)
    {
        return reject("ratchet.max_file_lines");
    }
    Ok(())
}

fn union_into(target: &mut Vec<String>, extra: Option<&Vec<String>>) {
    for item in extra.into_iter().flatten() {
        if !target.contains(item) {
            target.push(item.clone());
        }
    }
}

fn apply_layer(target: &mut EffectiveConfig, layer: &ConfigLayer) {
    if let Some(rigour) = layer.project.rigour {
        target.rigour = rigour;
    }
    if let Some(jigs) = &layer.project.jigs {
        target.jigs.clone_from(jigs);
    }
    if let Some(mode) = layer.sandbox.mode {
        target.sandbox_mode = mode;
    }
    union_into(
        &mut target.extra_writable_caches,
        layer.sandbox.extra_writable_caches.as_ref(),
    );
    let budget = &layer.budget;
    if let Some(max_cost_usd) = budget.max_cost_usd {
        target.budget.max_cost_usd = Some(max_cost_usd);
    }
    if let Some(turns) = budget.max_turns_per_worker {
        target.budget.max_turns_per_worker = turns;
    }
    if let Some(concurrent_turns) = budget.max_concurrent_agent_turns {
        target.budget.max_concurrent_agent_turns = concurrent_turns;
    }
    if let Some(concurrent_builds) = budget.max_concurrent_build_jobs {
        target.budget.max_concurrent_build_jobs = concurrent_builds;
    }
    union_into(
        &mut target.ratchet.exclude_dirs,
        layer.ratchet.exclude_dirs.as_ref(),
    );
    if let Some(max_file_lines) = layer.ratchet.max_file_lines {
        target.ratchet.max_file_lines = max_file_lines;
    }
    if let Some(default_model) = &layer.models.default {
        target.default_model = Some(default_model.clone());
    }
    for (role, model) in &layer.models.roles {
        target.role_models.insert(*role, model.clone());
    }
}

/// Validates a non-empty budget cap (`> 0.0` and finite) when configured.
pub fn validate_cost_cap(cap: Option<f64>) -> Result<Option<f64>, CoreError> {
    match cap {
        None => Ok(None),
        Some(v) if v.is_finite() && v > 0.0 => Ok(Some(v)),
        Some(v) => Err(CoreError::InvalidConfig(format!(
            "max_cost_usd must be a positive finite number (got {v})"
        ))),
    }
}
