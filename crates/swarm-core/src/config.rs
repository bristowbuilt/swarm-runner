//! Hierarchical configuration layers (`~/.swarm-runner/config.toml` and `<repo>/.swarm.toml`)
//! and their trust-aware merge into an `EffectiveConfig`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::ports::DriverKind;
use crate::types::{BudgetConfig, MAX_COUNCIL_FIX_ROUNDS_LIMIT, Rigour, RoleId, SandboxMode};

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

/// `[planning]` table of a config layer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlanningConfigLayer {
    pub integration_paths: Vec<String>,
    pub notes: Option<String>,
}

/// `[checks]` table of a config layer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ChecksConfigLayer {
    pub fast: Vec<Vec<String>>,
    pub full: Vec<Vec<String>>,
}

/// `[review]` table of a config layer: extra glob patterns for generated/vendored files.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReviewConfigLayer {
    pub generated_patterns: Vec<String>,
}

/// `[models]` table of a config layer: a default plus per-role overrides.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelsConfigLayer {
    pub default: Option<RoleModelOverride>,
    pub roles: BTreeMap<RoleId, RoleModelOverride>,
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

/// Resolved planning guidance injected into `@coordinator` kickoff and plan review.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanningConfig {
    pub integration_paths: Vec<String>,
    pub notes: Option<String>,
}

/// Resolved repo-native verification commands executed after auto-detected language jigs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChecksConfig {
    pub fast: Vec<Vec<String>>,
    pub full: Vec<Vec<String>>,
}

/// Resolved review input settings (`[review]`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewConfig {
    pub generated_patterns: Vec<String>,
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
    pub review: ReviewConfig,
    pub extra_writable_caches: Vec<String>,
    pub default_model: Option<RoleModelOverride>,
    pub role_models: BTreeMap<RoleId, RoleModelOverride>,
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
            review: ReviewConfig::default(),
            extra_writable_caches: Vec::new(),
            default_model: None,
            role_models: BTreeMap::new(),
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

fn validate_layer(layer: &ConfigLayer) -> Result<(), CoreError> {
    if layer
        .planning
        .integration_paths
        .iter()
        .any(|p| p.trim().is_empty())
    {
        return Err(CoreError::InvalidConfig(
            "planning.integration_paths entries must not be blank".to_owned(),
        ));
    }
    for (field, cmds) in [
        ("checks.fast", &layer.checks.fast),
        ("checks.full", &layer.checks.full),
    ] {
        if cmds
            .iter()
            .any(|argv| argv.first().is_none_or(|prog| prog.trim().is_empty()))
        {
            return Err(CoreError::InvalidConfig(format!(
                "{field} entries must be non-empty argv arrays with non-blank argv[0]"
            )));
        }
    }
    if layer
        .review
        .generated_patterns
        .iter()
        .any(|p| p.trim().is_empty())
    {
        return Err(CoreError::InvalidConfig(
            "review.generated_patterns entries must not be blank".to_owned(),
        ));
    }
    if layer
        .budget
        .max_council_fix_rounds
        .is_some_and(|rounds| rounds > MAX_COUNCIL_FIX_ROUNDS_LIMIT)
    {
        return Err(CoreError::InvalidConfig(format!(
            "budget.max_council_fix_rounds must be <= {MAX_COUNCIL_FIX_ROUNDS_LIMIT}"
        )));
    }
    Ok(())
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
    if repo.budget.max_council_fix_rounds.is_some() {
        return reject("budget.max_council_fix_rounds");
    }
    if repo.budget.turn_timeout_minutes.is_some() {
        return reject("budget.turn_timeout_minutes");
    }
    if repo.budget.judge_turn_timeout_minutes.is_some() {
        return reject("budget.judge_turn_timeout_minutes");
    }
    if repo.budget.turn_inactivity_minutes.is_some() {
        return reject("budget.turn_inactivity_minutes");
    }
    if repo.models.auto_failover.is_some() {
        return reject("models.auto_failover");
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
    if target.verify_sandbox_mode == SandboxMode::Enforced
        && repo.sandbox.verify == Some(SandboxMode::Off)
    {
        return reject("sandbox.verify");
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

fn union_argv_into(target: &mut Vec<Vec<String>>, extra: &[Vec<String>]) {
    for cmd in extra {
        if !target.contains(cmd) {
            target.push(cmd.clone());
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
    if let Some(verify) = layer.sandbox.verify {
        target.verify_sandbox_mode = verify;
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
    if let Some(fix_rounds) = budget.max_council_fix_rounds {
        target.budget.max_council_fix_rounds = Some(fix_rounds);
    }
    for (from, to) in [
        (
            budget.turn_timeout_minutes,
            &mut target.budget.turn_timeout_minutes,
        ),
        (
            budget.judge_turn_timeout_minutes,
            &mut target.budget.judge_turn_timeout_minutes,
        ),
        (
            budget.turn_inactivity_minutes,
            &mut target.budget.turn_inactivity_minutes,
        ),
    ] {
        if from.is_some() {
            *to = from;
        }
    }
    union_into(
        &mut target.ratchet.exclude_dirs,
        layer.ratchet.exclude_dirs.as_ref(),
    );
    if let Some(max_file_lines) = layer.ratchet.max_file_lines {
        target.ratchet.max_file_lines = max_file_lines;
    }
    for raw in &layer.planning.integration_paths {
        let trimmed = raw.trim().to_owned();
        if !trimmed.is_empty() && !target.planning.integration_paths.contains(&trimmed) {
            target.planning.integration_paths.push(trimmed);
        }
    }
    if let Some(raw) = &layer.planning.notes {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            match &mut target.planning.notes {
                None => target.planning.notes = Some(trimmed.to_owned()),
                Some(existing) if existing != trimmed => {
                    existing.push('\n');
                    existing.push_str(trimmed);
                }
                Some(_) => {}
            }
        }
    }
    union_argv_into(&mut target.checks.fast, &layer.checks.fast);
    union_argv_into(&mut target.checks.full, &layer.checks.full);
    union_into(
        &mut target.review.generated_patterns,
        Some(&layer.review.generated_patterns),
    );
    if let Some(default_model) = &layer.models.default {
        target.default_model = Some(default_model.clone());
    }
    for (role, model) in &layer.models.roles {
        target.role_models.insert(*role, model.clone());
    }
    if let Some(on) = layer.models.auto_failover {
        target.auto_failover = on;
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
