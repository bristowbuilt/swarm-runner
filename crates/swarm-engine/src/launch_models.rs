//! Per-run launch model override validation, resolution, and application.

use std::collections::BTreeSet;

use swarm_core::config::{
    EffectiveConfig, ResolvedRunModels, RoleModelOverride, RunModelSpec, RunModelsConfig,
};
use swarm_core::controls::Actor;
use swarm_core::ports::DriverKind;
use swarm_core::types::VerifierLens;

use crate::error::EngineError;
use crate::model_router::{ModelChoice, configured_models, infer_driver};

/// Source of per-run model overrides passed into [`crate::launch::prepare`].
#[derive(Clone, Copy)]
pub(crate) enum RunModelsInput<'a> {
    None,
    Requested(&'a RunModelsConfig),
    Resolved(&'a ResolvedRunModels),
}

/// Validates caller authority and field constraints on launch-time model overrides.
pub(crate) fn validate_launch_models(
    models: &RunModelsConfig,
    actor: Actor,
) -> Result<(), EngineError> {
    if !actor.is_owner() && models.has_custom_command() {
        return Err(EngineError::Conflict(
            "only the owner may supply custom driver commands on launch".to_owned(),
        ));
    }
    models
        .validate()
        .map_err(|err| EngineError::InvalidInput(err.to_string()))
}

/// Resolves `input` (if requested) against base `config` and `available` drivers, applies the
/// resulting overrides onto `config`, and returns the resolved override to persist.
pub(crate) fn resolve_and_apply(
    config: &mut EffectiveConfig,
    available: &[DriverKind],
    input: RunModelsInput<'_>,
) -> Result<Option<ResolvedRunModels>, EngineError> {
    match input {
        RunModelsInput::None => Ok(None),
        RunModelsInput::Requested(models) => {
            let resolved = resolve_launch_models(config, available, models)?;
            if let Some(ref overrides) = resolved {
                overrides.apply_to(config);
            }
            Ok(resolved)
        }
        RunModelsInput::Resolved(overrides) => {
            overrides.apply_to(config);
            Ok(Some(overrides.clone()))
        }
    }
}

/// Resolves every entry in `default`, `roles`, and `lenses` into concrete
/// [`RoleModelOverride`] values, returning `None` when `models` is empty.
pub(crate) fn resolve_launch_models(
    config: &EffectiveConfig,
    available: &[DriverKind],
    models: &RunModelsConfig,
) -> Result<Option<ResolvedRunModels>, EngineError> {
    if models.is_empty() {
        return Ok(None);
    }
    let pool = configured_models(config, available);
    let default = models
        .default
        .as_ref()
        .map(|spec| resolve_one(spec, "models.default", false, &pool, available))
        .transpose()?;
    let mut roles = std::collections::BTreeMap::new();
    for (role, spec) in &models.roles {
        let label = format!("models.roles.{role}");
        roles.insert(*role, resolve_one(spec, &label, false, &pool, available)?);
    }
    let mut lenses = std::collections::BTreeMap::new();
    for (lens, spec) in &models.lenses {
        let label = format!("models.lenses.{lens}");
        let blinded = *lens == VerifierLens::BlindJudge;
        lenses.insert(*lens, resolve_one(spec, &label, blinded, &pool, available)?);
    }
    Ok(Some(ResolvedRunModels {
        default,
        roles,
        lenses,
    }))
}

fn resolve_one(
    spec: &RunModelSpec,
    label: &str,
    blinded: bool,
    pool: &[ModelChoice],
    available: &[DriverKind],
) -> Result<RoleModelOverride, EngineError> {
    let provider = spec.provider.trim();
    let model = spec.model.trim();
    let driver = match spec.driver {
        Some(driver) => driver,
        None => infer_driver(provider, model, pool, available)?,
    };
    if !available.contains(&driver) {
        return Err(EngineError::Preflight(format!(
            "{label}: driver {driver:?} for {provider}/{model} is not available on this host"
        )));
    }
    if driver == DriverKind::CodexCli && blinded {
        return Err(EngineError::InvalidInput(format!(
            "{label}: driver {driver:?} has no shell-free tool mode and cannot serve blind turns"
        )));
    }
    let command = match &spec.command {
        Some(cmd) => Some(cmd.clone()),
        None => unique_driver_command(pool, driver),
    };
    Ok(RoleModelOverride {
        driver,
        provider: provider.to_owned(),
        model: model.to_owned(),
        command,
    })
}

fn unique_driver_command(pool: &[ModelChoice], driver: DriverKind) -> Option<Vec<String>> {
    let cmds: BTreeSet<&[String]> = pool
        .iter()
        .filter(|c| c.driver == driver)
        .filter_map(|c| c.command.as_deref())
        .collect();
    if cmds.len() == 1 {
        cmds.into_iter().next().map(<[String]>::to_vec)
    } else {
        None
    }
}
