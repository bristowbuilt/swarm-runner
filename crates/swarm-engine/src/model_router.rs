//! Per-role model routing with cross-family review separation.
//!
//! Families come only from configured `(provider, model)` pairs via
//! [`classify_model_family`]; a pair is healthy when its driver binary was discovered.

use std::collections::BTreeSet;

use swarm_core::config::{EffectiveConfig, RoleModelOverride};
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
}

/// The model a zero-config Hub uses for an installed agent CLI.
fn default_model_for(driver: DriverKind) -> RoleModelOverride {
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

/// Every configured model: the default first, then per-role overrides, de-duplicated. With no
/// `[models]` config at all, one default model per available agent CLI (Claude, Codex,
/// Antigravity, Pi) instead; any explicit config is authoritative.
pub(crate) fn configured_models(
    config: &EffectiveConfig,
    available: &[DriverKind],
) -> Vec<ModelChoice> {
    let explicit: Vec<RoleModelOverride> = config
        .default_model
        .iter()
        .chain(config.role_models.values())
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
    let preferred = config
        .role_models
        .get(&req.role)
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
                (DriverKind::Acp, "gemini-3-pro")
            ]
        );
        let req = RouteRequest {
            role: RoleId::Builder,
            lens: None,
            blinded: false,
            avoid_family: None,
            want_family: None,
            exclude: &[],
        };
        let picked = route(&config, &[DriverKind::CodexCli], &req)?;
        assert_eq!(picked.model, "gpt-5-codex");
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
}
