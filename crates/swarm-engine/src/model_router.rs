//! Per-role model routing with cross-family review separation.
//!
//! Families come only from configured `(provider, model)` pairs via
//! [`classify_model_family`]; a pair is healthy when its driver binary was discovered.

use std::collections::BTreeSet;

use swarm_core::config::{EffectiveConfig, RoleModelOverride};
use swarm_core::controls::ModelReassignment;
use swarm_core::ports::DriverKind;
use swarm_core::types::{ModelFamily, RoleId, VerifierLens, classify_model_family};

use crate::error::EngineError;

/// One resolved model for a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelChoice {
    pub driver: DriverKind,
    pub provider: String,
    pub model: String,
    pub command: Option<Vec<String>>,
    pub family: ModelFamily,
}

impl ModelChoice {
    fn from_override(o: &RoleModelOverride) -> Self {
        Self {
            driver: o.driver,
            provider: o.provider.clone(),
            model: o.model.clone(),
            command: o.command.clone(),
            family: classify_model_family(&o.provider, &o.model),
        }
    }

    fn same_model(&self, other: &Self) -> bool {
        self.driver == other.driver && self.provider == other.provider && self.model == other.model
    }
}

/// What a turn needs from the router.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RouteRequest<'a> {
    pub role: RoleId,
    pub lens: Option<VerifierLens>,
    pub blinded: bool,
    /// Family of the author/builder whose work a verifier reviews.
    pub avoid_family: Option<&'a ModelFamily>,
    /// Exact family required (a blind judge bound to its council slot).
    pub want_family: Option<&'a ModelFamily>,
    /// Models already failed over from in this turn.
    pub exclude: &'a [ModelChoice],
    /// Active runtime reassignment for this member or role, if any.
    pub override_choice: Option<&'a ModelChoice>,
    /// True when the owner explicitly overrode cross-family rules for `override_choice`.
    pub override_family_rule: bool,
}

/// The model a zero-config Hub uses for an installed agent CLI.
pub fn default_model_for(driver: DriverKind) -> RoleModelOverride {
    let (provider, model) = match driver {
        DriverKind::CodexCli => ("openai", "gpt-5.4"),
        DriverKind::Acp => ("antigravity", "gemini-4-neon-medium"),
        DriverKind::ClaudeCli | DriverKind::PiRpc => ("anthropic", "sonnet"),
    };
    RoleModelOverride {
        driver,
        provider: provider.to_owned(),
        model: model.to_owned(),
        command: None,
    }
}

/// Every configured model: the default first, then per-role and per-lens overrides,
/// de-duplicated. With no `[models]` config at all, one default model per available agent CLI
/// (Claude, Codex, Antigravity, Pi) instead; any explicit config is authoritative.
pub(crate) fn configured_models(
    config: &EffectiveConfig,
    available: &[DriverKind],
) -> Vec<ModelChoice> {
    let explicit: Vec<RoleModelOverride> = config
        .default_model
        .iter()
        .chain(config.role_models.values())
        .chain(config.lens_models.values())
        .cloned()
        .collect();
    let overrides = if explicit.is_empty() {
        [
            DriverKind::ClaudeCli,
            DriverKind::CodexCli,
            DriverKind::Acp,
            DriverKind::PiRpc,
        ]
        .into_iter()
        .filter(|d| available.contains(d))
        .map(default_model_for)
        .collect()
    } else {
        explicit
    };
    let mut out: Vec<ModelChoice> = Vec::new();
    for o in &overrides {
        let choice = ModelChoice::from_override(o);
        if !out.iter().any(|c| c.same_model(&choice)) {
            out.push(choice);
        }
    }
    out
}

/// Families of configured models whose driver is available on this host.
pub(crate) fn healthy_families(
    config: &EffectiveConfig,
    available_drivers: &[DriverKind],
) -> BTreeSet<ModelFamily> {
    configured_models(config, available_drivers)
        .into_iter()
        .filter(|c| available_drivers.contains(&c.driver))
        .filter(|c| driver_allowed(c.driver, true))
        .map(|c| c.family)
        .collect()
}

/// Codex has no shell-free tool mode, so it never serves blind turns.
fn driver_allowed(driver: DriverKind, blinded: bool) -> bool {
    !(driver == DriverKind::CodexCli && blinded)
}

/// Lenses that must not share a family with the work they review (when another is healthy).
const fn cross_family_lens(lens: Option<VerifierLens>) -> bool {
    matches!(
        lens,
        Some(
            VerifierLens::PlanReview
                | VerifierLens::SpecReview
                | VerifierLens::DiffReview
                | VerifierLens::BlindJudge
        )
    )
}

/// Picks the model for one turn: the role's configured model (else the default), switching to
/// another healthy family for reviewing verifiers and to the exact family for bound judges.
pub(crate) fn route(
    config: &EffectiveConfig,
    available_drivers: &[DriverKind],
    req: &RouteRequest<'_>,
) -> Result<ModelChoice, EngineError> {
    if let Some(reassigned) = req.override_choice
        && !req.exclude.iter().any(|x| x.same_model(reassigned))
    {
        if !available_drivers.contains(&reassigned.driver) {
            return Err(EngineError::Preflight(format!(
                "reassigned driver {:?} for {}/{} is not available on this host",
                reassigned.driver, reassigned.provider, reassigned.model
            )));
        }
        if !driver_allowed(reassigned.driver, req.blinded) {
            return Err(EngineError::Preflight(format!(
                "reassigned driver {:?} for {}/{} has no shell-free tool mode and cannot serve \
                 blind turns",
                reassigned.driver, reassigned.provider, reassigned.model
            )));
        }
        if !req.override_family_rule {
            if let Some(want) = req.want_family
                && want != &reassigned.family
            {
                return Err(EngineError::Conflict(format!(
                    "reassigned model {}/{} (family {:?}) does not match required judge family \
                     {want:?} without an owner family-rule override",
                    reassigned.provider, reassigned.model, reassigned.family
                )));
            }
            if req.role == RoleId::Verifier
                && cross_family_lens(req.lens)
                && req.avoid_family == Some(&reassigned.family)
            {
                return Err(EngineError::Conflict(format!(
                    "reassigned verifier model {}/{} shares family {:?} with the author it \
                     reviews without an owner family-rule override",
                    reassigned.provider, reassigned.model, reassigned.family
                )));
            }
        }
        return Ok(reassigned.clone());
    }
    let preferred = req
        .lens
        .and_then(|lens| config.lens_models.get(&lens))
        .or_else(|| config.role_models.get(&req.role))
        .or(config.default_model.as_ref())
        .map(ModelChoice::from_override);
    let mut pool: Vec<ModelChoice> = Vec::new();
    for choice in preferred
        .into_iter()
        .chain(configured_models(config, available_drivers))
    {
        let usable = available_drivers.contains(&choice.driver)
            && driver_allowed(choice.driver, req.blinded)
            && !req.exclude.iter().any(|x| x.same_model(&choice))
            && !pool.iter().any(|c| c.same_model(&choice));
        if usable {
            pool.push(choice);
        }
    }
    if let Some(want) = req.want_family {
        return pool.into_iter().find(|c| &c.family == want).ok_or_else(|| {
            EngineError::Preflight(format!(
                "no healthy model of family {want:?} for {}",
                req.role
            ))
        });
    }
    if req.role == RoleId::Verifier
        && cross_family_lens(req.lens)
        && let Some(avoid) = req.avoid_family
        && let Some(idx) = pool.iter().position(|c| &c.family != avoid)
    {
        return Ok(pool.swap_remove(idx));
    }
    pool.into_iter().next().ok_or_else(|| {
        EngineError::Preflight(format!(
            "no healthy model configured for role '{}' (set [models] in ~/.swarm-runner/config.toml)",
            req.role
        ))
    })
}

/// Resolves a persisted [`ModelReassignment`] back into a runnable [`ModelChoice`],
/// inheriting any owner-configured driver `command` argv from `config`.
pub(crate) fn choice_for_reassignment(
    config: &EffectiveConfig,
    available_drivers: &[DriverKind],
    r: &ModelReassignment,
) -> ModelChoice {
    let pool = configured_models(config, available_drivers);
    let command = pool
        .iter()
        .find(|c| c.driver == r.driver && c.provider == r.provider && c.model == r.model)
        .and_then(|c| c.command.clone())
        .or_else(|| unique_driver_command(&pool, r.driver));
    ModelChoice {
        driver: r.driver,
        provider: r.provider.clone(),
        model: r.model.clone(),
        command,
        family: r.family.clone(),
    }
}

/// Resolves caller-supplied `(driver, provider, model)` into a runnable [`ModelChoice`].
pub(crate) fn resolve_model_choice(
    config: &EffectiveConfig,
    available_drivers: &[DriverKind],
    driver: Option<DriverKind>,
    provider: &str,
    model: &str,
    blinded: bool,
) -> Result<ModelChoice, EngineError> {
    let (provider, model) = (provider.trim(), model.trim());
    if provider.is_empty() || model.is_empty() {
        return Err(EngineError::InvalidInput(
            "provider and model must be non-empty".to_owned(),
        ));
    }
    let pool = configured_models(config, available_drivers);
    let exact = pool.iter().find(|c| {
        c.provider == provider && c.model == model && driver.is_none_or(|d| c.driver == d)
    });
    let choice = if let Some(found) = exact {
        found.clone()
    } else {
        let driver = match driver {
            Some(d) => d,
            None => infer_driver(provider, model, &pool, available_drivers)?,
        };
        ModelChoice {
            driver,
            provider: provider.to_owned(),
            model: model.to_owned(),
            command: unique_driver_command(&pool, driver),
            family: classify_model_family(provider, model),
        }
    };
    if !available_drivers.contains(&choice.driver) {
        return Err(EngineError::Preflight(format!(
            "driver {:?} for {}/{} is not available on this host",
            choice.driver, choice.provider, choice.model
        )));
    }
    if !driver_allowed(choice.driver, blinded) {
        return Err(EngineError::InvalidInput(format!(
            "driver {:?} has no shell-free tool mode and cannot serve blind turns",
            choice.driver
        )));
    }
    Ok(choice)
}

fn unique_driver_command(pool: &[ModelChoice], driver: DriverKind) -> Option<Vec<String>> {
    let mut cmds: Vec<&Vec<String>> = pool
        .iter()
        .filter(|c| c.driver == driver)
        .filter_map(|c| c.command.as_ref())
        .collect();
    cmds.dedup();
    (cmds.len() == 1).then(|| cmds[0].clone())
}

pub(crate) fn infer_driver(
    provider: &str,
    model: &str,
    pool: &[ModelChoice],
    available: &[DriverKind],
) -> Result<DriverKind, EngineError> {
    let mut by_provider: Vec<DriverKind> = pool
        .iter()
        .filter(|c| c.provider.eq_ignore_ascii_case(provider))
        .map(|c| c.driver)
        .collect();
    by_provider.dedup();
    if by_provider.len() == 1 {
        return Ok(by_provider[0]);
    }
    let family = classify_model_family(provider, model);
    let preferred = match family {
        ModelFamily::Claude => &[DriverKind::ClaudeCli, DriverKind::PiRpc][..],
        ModelFamily::OpenAi => &[DriverKind::CodexCli, DriverKind::PiRpc][..],
        ModelFamily::Gemini => &[DriverKind::Acp, DriverKind::PiRpc][..],
        ModelFamily::DeepSeek | ModelFamily::Other(_) => &[DriverKind::PiRpc, DriverKind::Acp][..],
    };
    if let Some(driver) = preferred.iter().copied().find(|d| available.contains(d)) {
        return Ok(driver);
    }
    if available.len() == 1 {
        return Ok(available[0]);
    }
    Err(EngineError::InvalidInput(format!(
        "cannot infer driver for '{provider}/{model}'; pass `driver` explicitly"
    )))
}

#[cfg(test)]
mod tests {
    use swarm_core::config::EffectiveConfig;
    use swarm_core::ports::DriverKind;
    use swarm_core::types::RoleId;

    use super::{RouteRequest, configured_models, default_model_for, route};

    #[test]
    fn zero_config_synthesizes_one_model_per_installed_cli() -> Result<(), crate::EngineError> {
        let config = EffectiveConfig::default();
        assert_eq!(configured_models(&config, &[]).len(), 0);
        let found = configured_models(&config, &[DriverKind::Acp, DriverKind::ClaudeCli]);
        let pairs: Vec<_> = found.iter().map(|c| (c.driver, c.model.as_str())).collect();
        assert_eq!(
            pairs,
            [
                (DriverKind::ClaudeCli, "sonnet"),
                (DriverKind::Acp, "gemini-4-neon-medium")
            ]
        );
        let req = RouteRequest {
            role: RoleId::Builder,
            lens: None,
            blinded: false,
            avoid_family: None,
            want_family: None,
            exclude: &[],
            override_choice: None,
            override_family_rule: false,
        };
        let picked = route(&config, &[DriverKind::CodexCli], &req)?;
        assert_eq!(picked.model, "gpt-5.4");
        let pi = default_model_for(DriverKind::PiRpc);
        assert_eq!(
            (pi.provider.as_str(), pi.model.as_str()),
            ("anthropic", "sonnet")
        );
        Ok(())
    }

    #[test]
    fn explicit_models_stay_authoritative() {
        let config = EffectiveConfig {
            default_model: Some(default_model_for(DriverKind::CodexCli)),
            ..EffectiveConfig::default()
        };
        let found = configured_models(&config, &[DriverKind::ClaudeCli, DriverKind::CodexCli]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].driver, DriverKind::CodexCli);
    }

    #[test]
    fn route_refuses_unfitting_reassignment_instead_of_silently_ignoring_it()
    -> Result<(), crate::EngineError> {
        use swarm_core::types::{ModelFamily, VerifierLens};
        let config = EffectiveConfig::default();
        let drivers = [DriverKind::ClaudeCli, DriverKind::Acp];
        let claude = super::ModelChoice::from_override(&default_model_for(DriverKind::ClaudeCli));
        let req = RouteRequest {
            role: RoleId::Verifier,
            lens: Some(VerifierLens::BlindJudge),
            blinded: true,
            avoid_family: None,
            want_family: Some(&ModelFamily::Gemini),
            exclude: &[],
            override_choice: Some(&claude),
            override_family_rule: false,
        };
        assert!(route(&config, &drivers, &req).is_err());
        let overridden = RouteRequest {
            override_family_rule: true,
            ..req
        };
        assert_eq!(route(&config, &drivers, &overridden)?.model, claude.model);
        let author_collision = RouteRequest {
            role: RoleId::Verifier,
            lens: Some(VerifierLens::DiffReview),
            blinded: false,
            avoid_family: Some(&ModelFamily::Claude),
            want_family: None,
            exclude: &[],
            override_choice: Some(&claude),
            override_family_rule: false,
        };
        assert!(route(&config, &drivers, &author_collision).is_err());
        Ok(())
    }

    #[test]
    fn lens_models_join_pool_and_route_with_lens_then_role_then_default_precedence()
    -> Result<(), crate::EngineError> {
        use swarm_core::config::RoleModelOverride;
        use swarm_core::types::{ModelFamily, VerifierLens};

        let make = |driver, provider: &str, model: &str| RoleModelOverride {
            driver,
            provider: provider.to_owned(),
            model: model.to_owned(),
            command: None,
        };
        let default_o = make(DriverKind::ClaudeCli, "anthropic", "claude-default");
        let verifier_o = make(DriverKind::ClaudeCli, "anthropic", "claude-verifier");
        let judge_o = make(DriverKind::Acp, "antigravity", "helium-pro");

        let mut config = EffectiveConfig {
            default_model: Some(default_o.clone()),
            ..EffectiveConfig::default()
        };
        config.role_models.insert(RoleId::Verifier, verifier_o);
        config.lens_models.insert(VerifierLens::BlindJudge, judge_o);

        let drivers = [DriverKind::ClaudeCli, DriverKind::Acp];
        let pool = configured_models(&config, &drivers);
        assert!(pool.iter().any(|c| c.model == "helium-pro"));
        let families = super::healthy_families(&config, &drivers);
        assert!(families.contains(&ModelFamily::Claude));
        assert!(families.contains(&ModelFamily::Gemini));

        let req_for = |lens| RouteRequest {
            role: RoleId::Verifier,
            lens: Some(lens),
            blinded: false,
            avoid_family: None,
            want_family: None,
            exclude: &[],
            override_choice: None,
            override_family_rule: false,
        };
        assert_eq!(
            route(&config, &drivers, &req_for(VerifierLens::BlindJudge))?.model,
            "helium-pro"
        );
        assert_eq!(
            route(&config, &drivers, &req_for(VerifierLens::PlanReview))?.model,
            "claude-verifier"
        );

        config.role_models.remove(&RoleId::Verifier);
        assert_eq!(
            route(&config, &drivers, &req_for(VerifierLens::PlanReview))?.model,
            default_o.model
        );
        Ok(())
    }
}
