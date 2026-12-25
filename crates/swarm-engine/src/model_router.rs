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

    pub(crate) fn same_model(&self, other: &Self) -> bool {
        self.driver == other.driver && self.provider == other.provider && self.model == other.model
    }
}

/// What a turn needs from the router.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RouteRequest<'a> {
    pub role: RoleId,
    pub lens: Option<VerifierLens>,
    /// Family of the other author or the member whose work is being reviewed.
    pub avoid_family: Option<&'a ModelFamily>,
    /// Additional families to avoid on a best-effort basis (e.g. `TraceAudit` avoiding
    /// both builder and finding-judge families when a third healthy family exists).
    pub extra_avoid_families: &'a [ModelFamily],
    /// Exact family required (a blind judge bound to its council slot).
    pub want_family: Option<&'a ModelFamily>,
    /// Models already failed over from in this turn.
    pub exclude: &'a [ModelChoice],
    /// Active runtime reassignment for this member or role, if any.
    pub override_choice: Option<&'a ModelChoice>,
    /// True when the owner explicitly overrode cross-family rules for `override_choice`.
    pub override_family_rule: bool,
}

impl<'a> RouteRequest<'a> {
    pub(crate) fn author(role: RoleId, pin: Option<&'a ModelChoice>) -> Self {
        Self {
            role,
            lens: None,
            avoid_family: None,
            extra_avoid_families: &[],
            want_family: None,
            exclude: &[],
            override_choice: pin,
            override_family_rule: false,
        }
    }

    /// Borrow only the explicit planning model. Coordinator pins still take precedence.
    pub(crate) fn route_kickoff(
        &self,
        config: &EffectiveConfig,
        available: &[DriverKind],
        snap: &swarm_core::scheduler::RunSnapshot,
    ) -> Result<ModelChoice, EngineError> {
        self.kickoff_with_planner(config, available, snap, None)
    }

    pub(crate) fn kickoff_with_planner(
        &self,
        config: &EffectiveConfig,
        available: &[DriverKind],
        snap: &swarm_core::scheduler::RunSnapshot,
        proposed: Option<ModelChoice>,
    ) -> Result<ModelChoice, EngineError> {
        let builder = snap
            .active_role_reassignment(RoleId::Builder)
            .map(|r| r.family.clone())
            .or_else(|| {
                config
                    .role_models
                    .get(&RoleId::Builder)
                    .filter(|o| available.contains(&o.driver))
                    .map(|o| classify_model_family(&o.provider, &o.model))
            });
        let planner = proposed
            .or_else(|| {
                snap.active_role_reassignment(RoleId::SpecAuthor)
                    .map(|r| choice_for_reassignment(config, available, r))
            })
            .or_else(|| {
                config
                    .role_models
                    .get(&RoleId::SpecAuthor)
                    .map(ModelChoice::from_override)
            });
        route_preferred(
            config,
            available,
            &RouteRequest {
                avoid_family: builder.as_ref().or(self.avoid_family),
                ..*self
            },
            planner,
        )
    }
}

/// The model a zero-config Hub uses for an installed agent CLI.
pub fn default_model_for(driver: DriverKind) -> RoleModelOverride {
    let (provider, model) = match driver {
        DriverKind::Acp => ("antigravity", "gemini-4-neon-medium"),
        DriverKind::PiRpc => ("deepseek", "deepseek/deepseek-flash"),
        DriverKind::ClaudeCli => ("anthropic", "opus"),
        DriverKind::CodexCli => ("openai", "gpt-6.2-sol"),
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
/// (Antigravity, Pi, Claude, Codex) instead; any explicit config is authoritative.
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
            DriverKind::Acp,
            DriverKind::PiRpc,
            DriverKind::ClaudeCli,
            DriverKind::CodexCli,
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
        .map(|c| c.family)
        .collect()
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
    route_preferred(config, available_drivers, req, None)
}

fn route_reassigned(
    config: &EffectiveConfig,
    available_drivers: &[DriverKind],
    req: &RouteRequest<'_>,
    reassigned: &ModelChoice,
) -> Result<ModelChoice, EngineError> {
    if !available_drivers.contains(&reassigned.driver) {
        return Err(EngineError::Preflight(format!(
            "reassigned driver {:?} for {}/{} is not available on this host",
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
            && configured_models(config, available_drivers)
                .iter()
                .any(|c| {
                    c.family != reassigned.family
                        && available_drivers.contains(&c.driver)
                        && !req.exclude.iter().any(|x| x.same_model(c))
                })
        {
            return Err(EngineError::Conflict(format!(
                "reassigned verifier model {}/{} shares family {:?} with the author it reviews without an owner family-rule override",
                reassigned.provider, reassigned.model, reassigned.family
            )));
        }
    }
    Ok(reassigned.clone())
}

fn route_preferred(
    config: &EffectiveConfig,
    available_drivers: &[DriverKind],
    req: &RouteRequest<'_>,
    planner: Option<ModelChoice>,
) -> Result<ModelChoice, EngineError> {
    if let Some(reassigned) = req.override_choice
        && !req.exclude.iter().any(|x| x.same_model(reassigned))
    {
        return route_reassigned(config, available_drivers, req, reassigned);
    }
    let preferred = req
        .lens
        .and_then(|lens| config.lens_models.get(&lens))
        .or_else(|| config.role_models.get(&req.role))
        .or(config.default_model.as_ref())
        .map(ModelChoice::from_override)
        .or_else(|| zero_config_lens_choice(config, available_drivers, req));
    let mut pool: Vec<ModelChoice> = Vec::new();
    for choice in planner
        .into_iter()
        .chain(preferred)
        .chain(configured_models(config, available_drivers))
    {
        let usable = available_drivers.contains(&choice.driver)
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
    if (matches!(
        req.role,
        RoleId::Coordinator | RoleId::Builder | RoleId::SpecAuthor
    ) || (req.role == RoleId::Verifier && cross_family_lens(req.lens)))
        && let Some(avoid) = req.avoid_family
        && let Some(idx) = pool.iter().position(|c| &c.family != avoid)
    {
        return Ok(pool.swap_remove(idx));
    }
    if req.role == RoleId::Verifier
        && req.lens == Some(VerifierLens::TraceAudit)
        && (req.avoid_family.is_some() || !req.extra_avoid_families.is_empty())
    {
        let avoids = |c: &ModelChoice| {
            req.avoid_family == Some(&c.family) || req.extra_avoid_families.contains(&c.family)
        };
        if let Some(idx) = pool.iter().position(|c| !avoids(c)) {
            return Ok(pool.swap_remove(idx));
        }
        if let Some(avoid) = req.avoid_family
            && let Some(idx) = pool.iter().position(|c| &c.family != avoid)
        {
            return Ok(pool.swap_remove(idx));
        }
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

fn zero_config_lens_choice(
    config: &EffectiveConfig,
    available: &[DriverKind],
    req: &RouteRequest<'_>,
) -> Option<ModelChoice> {
    if config.default_model.is_some()
        || !config.role_models.is_empty()
        || !config.lens_models.is_empty()
        || req.role != RoleId::Verifier
    {
        return None;
    }
    let candidate = match req.lens {
        Some(VerifierLens::BlindJudge)
            if req.want_family == Some(&ModelFamily::Gemini)
                && available.contains(&DriverKind::Acp) =>
        {
            ModelChoice::from_override(&default_model_for(DriverKind::Acp))
        }
        Some(VerifierLens::TraceAudit) if available.contains(&DriverKind::ClaudeCli) => {
            ModelChoice::from_override(&default_model_for(DriverKind::ClaudeCli))
        }
        Some(VerifierLens::PlanReview | VerifierLens::SpecReview | VerifierLens::DiffReview)
            if available.contains(&DriverKind::PiRpc) =>
        {
            ModelChoice::from_override(&default_model_for(DriverKind::PiRpc))
        }
        _ => return None,
    };
    let fits_want = req.want_family.is_none_or(|w| w == &candidate.family);
    let fits_avoid =
        !cross_family_lens(req.lens) || req.avoid_family.is_none_or(|a| a != &candidate.family);
    let not_excluded = !req.exclude.iter().any(|x| x.same_model(&candidate));
    (fits_want && fits_avoid && not_excluded).then_some(candidate)
}

#[cfg(test)]
#[path = "model_router_tests.rs"]
mod tests;
