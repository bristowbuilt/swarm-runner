//! Trust-boundary validation for hierarchical config layers (`~/.swarm-runner/config.toml`
//! and `<repo>/.swarm.toml`).

use crate::config::{ConfigLayer, EffectiveConfig};
use crate::config_env::{reject_repo_env, validate_env_layer};
use crate::error::CoreError;
use crate::paths::normalize_repo_path;
use crate::types::{MAX_COUNCIL_FIX_ROUNDS_LIMIT, SandboxMode};

pub(crate) fn validate_layer(layer: &ConfigLayer) -> Result<(), CoreError> {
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
    if layer
        .planning
        .frozen_paths
        .iter()
        .any(|p| normalize_repo_path(p).is_none())
    {
        return Err(CoreError::InvalidConfig(
            "planning.frozen_paths entries must be non-blank repo-relative paths".to_owned(),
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
    validate_env_layer(&layer.env)?;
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

pub(crate) fn reject_untrusted_repo_settings(repo: &ConfigLayer) -> Result<(), CoreError> {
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
    reject_repo_env(&repo.env)?;
    if !repo.review.generated_patterns.is_empty() {
        return reject("review.generated_patterns");
    }
    if repo.models.auto_failover.is_some() {
        return reject("models.auto_failover");
    }
    let models = &repo.models;
    if models
        .default
        .iter()
        .chain(models.roles.values())
        .chain(models.lenses.values())
        .any(|m| m.command.is_some())
    {
        return reject("models.*.command");
    }
    Ok(())
}

pub(crate) fn reject_repo_loosening(
    target: &EffectiveConfig,
    repo: &ConfigLayer,
) -> Result<(), CoreError> {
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
