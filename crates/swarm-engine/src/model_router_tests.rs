use swarm_core::config::{EffectiveConfig, RoleModelOverride};
use swarm_core::ports::DriverKind;
use swarm_core::types::{ModelFamily, RoleId, VerifierLens};

use super::{
    ModelChoice, RouteRequest, configured_models, default_model_for, healthy_families, route,
};

fn req<'a>(
    role: RoleId,
    lens: Option<VerifierLens>,
    avoid_family: Option<&'a ModelFamily>,
    want_family: Option<&'a ModelFamily>,
) -> RouteRequest<'a> {
    RouteRequest {
        role,
        lens,
        avoid_family,
        extra_avoid_families: &[],
        want_family,
        exclude: &[],
        override_choice: None,
        override_family_rule: false,
    }
}

fn assert_default_lineup(config: &EffectiveConfig) -> Result<(), crate::EngineError> {
    let drivers = [DriverKind::Acp, DriverKind::PiRpc, DriverKind::ClaudeCli];
    let pick = |role, lens, avoid, want| {
        route(config, &drivers, &req(role, lens, avoid, want)).map(|c| c.model)
    };
    assert_eq!(
        pick(RoleId::Coordinator, None, None, None)?,
        "gemini-4-neon-medium"
    );
    assert_eq!(
        pick(RoleId::Builder, None, None, None)?,
        "gemini-4-neon-medium"
    );
    assert_eq!(
        pick(
            RoleId::Verifier,
            Some(VerifierLens::DiffReview),
            Some(&ModelFamily::Gemini),
            None
        )?,
        "deepseek/deepseek-flash"
    );
    assert_eq!(
        pick(
            RoleId::Verifier,
            Some(VerifierLens::PlanReview),
            Some(&ModelFamily::Gemini),
            None
        )?,
        "deepseek/deepseek-flash"
    );
    assert_eq!(
        pick(
            RoleId::Verifier,
            Some(VerifierLens::BlindJudge),
            None,
            Some(&ModelFamily::Claude)
        )?,
        "opus"
    );
    assert_eq!(
        pick(
            RoleId::Verifier,
            Some(VerifierLens::BlindJudge),
            None,
            Some(&ModelFamily::Gemini)
        )?,
        "gemini-4-neon-medium"
    );
    assert_eq!(
        pick(
            RoleId::Verifier,
            Some(VerifierLens::BlindJudge),
            None,
            Some(&ModelFamily::DeepSeek)
        )?,
        "deepseek/deepseek-flash"
    );
    assert_eq!(
        pick(RoleId::Verifier, Some(VerifierLens::TraceAudit), None, None)?,
        "opus"
    );
    Ok(())
}

#[test]
fn zero_config_synthesizes_one_model_per_installed_cli() -> Result<(), crate::EngineError> {
    let config = EffectiveConfig::default();
    assert_eq!(configured_models(&config, &[]).len(), 0);
    let found = configured_models(
        &config,
        &[DriverKind::Acp, DriverKind::PiRpc, DriverKind::ClaudeCli],
    );
    let pairs: Vec<_> = found.iter().map(|c| (c.driver, c.model.as_str())).collect();
    assert_eq!(
        pairs,
        [
            (DriverKind::Acp, "gemini-4-neon-medium"),
            (DriverKind::PiRpc, "deepseek/deepseek-flash"),
            (DriverKind::ClaudeCli, "opus"),
        ]
    );
    let picked = route(
        &config,
        &[DriverKind::CodexCli],
        &req(RoleId::Builder, None, None, None),
    )?;
    assert_eq!(picked.model, "gpt-6.2-sol");
    let pi = default_model_for(DriverKind::PiRpc);
    assert_eq!(
        (pi.provider.as_str(), pi.model.as_str()),
        ("deepseek", "deepseek/deepseek-flash")
    );
    let claude = default_model_for(DriverKind::ClaudeCli);
    assert_eq!(
        (claude.provider.as_str(), claude.model.as_str()),
        ("anthropic", "opus")
    );
    Ok(())
}

#[test]
fn zero_config_routes_neon_default_flash_verifier_and_opus_neon_flash_council()
-> Result<(), crate::EngineError> {
    assert_default_lineup(&EffectiveConfig::default())
}

#[test]
fn explicit_default_profile_matches_zero_config_routing() -> Result<(), crate::EngineError> {
    let make = |driver, provider: &str, model: &str| RoleModelOverride {
        driver,
        provider: provider.to_owned(),
        model: model.to_owned(),
        command: None,
    };
    let mut config = EffectiveConfig {
        default_model: Some(make(DriverKind::Acp, "antigravity", "gemini-4-neon-medium")),
        ..EffectiveConfig::default()
    };
    config.role_models.insert(
        RoleId::Verifier,
        make(DriverKind::PiRpc, "deepseek", "deepseek/deepseek-flash"),
    );
    config.lens_models.insert(
        VerifierLens::BlindJudge,
        make(DriverKind::Acp, "antigravity", "gemini-4-neon-medium"),
    );
    config.lens_models.insert(
        VerifierLens::TraceAudit,
        make(DriverKind::ClaudeCli, "anthropic", "opus"),
    );
    assert_default_lineup(&config)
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
    let config = EffectiveConfig::default();
    let drivers = [DriverKind::ClaudeCli, DriverKind::Acp];
    let claude = ModelChoice::from_override(&default_model_for(DriverKind::ClaudeCli));
    let mut r = req(
        RoleId::Verifier,
        Some(VerifierLens::BlindJudge),
        None,
        Some(&ModelFamily::Gemini),
    );
    r.override_choice = Some(&claude);
    assert!(route(&config, &drivers, &r).is_err());
    r.override_family_rule = true;
    assert_eq!(route(&config, &drivers, &r)?.model, claude.model);
    let mut author_collision = req(
        RoleId::Verifier,
        Some(VerifierLens::DiffReview),
        Some(&ModelFamily::Claude),
        None,
    );
    author_collision.override_choice = Some(&claude);
    assert!(route(&config, &drivers, &author_collision).is_err());
    Ok(())
}

#[test]
fn lens_models_join_pool_and_route_with_lens_then_role_then_default_precedence()
-> Result<(), crate::EngineError> {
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
    let families = healthy_families(&config, &drivers);
    assert!(families.contains(&ModelFamily::Claude));
    assert!(families.contains(&ModelFamily::Gemini));

    assert_eq!(
        route(
            &config,
            &drivers,
            &req(RoleId::Verifier, Some(VerifierLens::BlindJudge), None, None)
        )?
        .model,
        "helium-pro"
    );
    assert_eq!(
        route(
            &config,
            &drivers,
            &req(RoleId::Verifier, Some(VerifierLens::PlanReview), None, None)
        )?
        .model,
        "claude-verifier"
    );

    config.role_models.remove(&RoleId::Verifier);
    assert_eq!(
        route(
            &config,
            &drivers,
            &req(RoleId::Verifier, Some(VerifierLens::PlanReview), None, None)
        )?
        .model,
        default_o.model
    );
    Ok(())
}

#[test]
fn trace_audit_avoids_builder_and_judge_families_with_one_and_two_family_fallback()
-> Result<(), crate::EngineError> {
    let config = EffectiveConfig::default();
    let avoids = [ModelFamily::Claude, ModelFamily::Gemini];
    let mut r = req(RoleId::Verifier, Some(VerifierLens::TraceAudit), None, None);
    r.extra_avoid_families = &avoids;

    let three = [DriverKind::Acp, DriverKind::PiRpc, DriverKind::ClaudeCli];
    assert_eq!(route(&config, &three, &r)?.family, ModelFamily::DeepSeek);

    let two = [DriverKind::Acp, DriverKind::ClaudeCli];
    assert_eq!(route(&config, &two, &r)?.family, ModelFamily::Claude);

    let one = [DriverKind::ClaudeCli];
    assert_eq!(route(&config, &one, &r)?.family, ModelFamily::Claude);
    Ok(())
}

#[test]
fn authors_degrade_to_the_only_healthy_family_and_zero_config_defaults()
-> Result<(), crate::EngineError> {
    let cfg = EffectiveConfig::default();
    let one = [DriverKind::ClaudeCli];
    let both = [DriverKind::Acp, DriverKind::ClaudeCli];
    for role in [RoleId::Builder, RoleId::SpecAuthor, RoleId::Coordinator] {
        let r = req(role, None, Some(&ModelFamily::Claude), None);
        assert_eq!(route(&cfg, &one, &r)?.family, ModelFamily::Claude);
        assert_eq!(route(&cfg, &both, &r)?.family, ModelFamily::Gemini);
        assert!(route(&cfg, &[], &r).is_err());
    }
    let claude = route(&cfg, &one, &RouteRequest::author(RoleId::Builder, None))?;
    let mut review = req(
        RoleId::Verifier,
        Some(VerifierLens::PlanReview),
        Some(&claude.family),
        None,
    );
    review.override_choice = Some(&claude);
    assert_eq!(route(&cfg, &one, &review)?, claude);
    Ok(())
}
