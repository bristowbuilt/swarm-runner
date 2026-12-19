//! Contracts for per-run model overrides, `ModelTarget::Lens`, `RunControlsView.lens_models`,
//! `RunSnapshot.models_override`, `Member > Lens > Role` pin precedence, and council judge
//! conflict rules for lens targets.

use std::collections::BTreeMap;

use swarm_core::config::{
    EffectiveConfig, ResolvedRunModels, RoleModelOverride, RunModelSpec, RunModelsConfig,
};
use swarm_core::controls::Actor::{Agent, Owner};
use swarm_core::controls::{ModelReassignment, ModelTarget, RunControlsView};
use swarm_core::council::CouncilPlan;
use swarm_core::error::CoreError;
use swarm_core::ports::DriverKind;
use swarm_core::scheduler::{
    RunSnapshot, SchedulerAction, SchedulerEvent, WorkflowScheduler, council_judge_family_conflict,
};
use swarm_core::types::{ModelFamily, Rigour, RoleId, VerifierLens};

use crate::support::{
    R, adv, finish_ticket, launch, member, pass_final_checks, sha, snapshot, ticket, tree,
    two_families,
};

fn spec(provider: &str, model: &str, command: Option<Vec<&str>>) -> RunModelSpec {
    RunModelSpec {
        driver: None,
        provider: provider.to_owned(),
        model: model.to_owned(),
        command: command.map(|v| v.into_iter().map(str::to_owned).collect()),
    }
}

fn mo(driver: DriverKind, provider: &str, model: &str) -> RoleModelOverride {
    RoleModelOverride {
        driver,
        provider: provider.to_owned(),
        model: model.to_owned(),
        command: None,
    }
}

fn pin(
    target: ModelTarget,
    family: ModelFamily,
    model: &str,
    override_rule: Option<&str>,
) -> ModelReassignment {
    ModelReassignment {
        target,
        driver: DriverKind::PiRpc,
        provider: "p".to_owned(),
        model: model.to_owned(),
        family,
        family_rule_override: override_rule.map(str::to_owned),
        actor: Owner,
        reason: None,
        created_at_utc: "2026-12-19T00:00:00Z".to_owned(),
    }
}

fn rev(reassignment: ModelReassignment, inflight: Vec<SchedulerAction>) -> SchedulerEvent {
    SchedulerEvent::ModelReassigned {
        reassignment,
        inflight,
    }
}

#[test]
fn run_model_spec_and_config_validate_fields_and_report_flags() -> R {
    let empty: RunModelsConfig = serde_json::from_str("{}")?;
    assert!(empty.is_empty() && !empty.has_custom_command());
    empty.validate()?;

    assert!(serde_json::from_str::<RunModelsConfig>(r#"{"unknown":true}"#).is_err());
    assert!(
        serde_json::from_str::<RunModelSpec>(
            r#"{"provider":"anthropic","model":"sonnet","extra":1}"#
        )
        .is_err()
    );

    let mut valid = RunModelsConfig {
        default: Some(spec("anthropic", "sonnet", None)),
        roles: BTreeMap::from([(RoleId::Builder, spec("openai", "gpt-5", None))]),
        lenses: BTreeMap::from([(
            VerifierLens::BlindJudge,
            spec(
                "antigravity",
                "helium-high",
                Some(vec!["/usr/local/bin/agy"]),
            ),
        )]),
    };
    assert!(!valid.is_empty() && valid.has_custom_command());
    valid.validate()?;

    valid.lenses.clear();
    assert!(!valid.has_custom_command());
    valid.roles.insert(
        RoleId::Coordinator,
        spec("google", "gemini-pro", Some(vec!["/bin/driver", "--flag"])),
    );
    assert!(valid.has_custom_command());
    valid.validate()?;

    let bad_spec = |p, m, cmd| RunModelsConfig {
        default: Some(spec(p, m, cmd)),
        ..RunModelsConfig::default()
    };
    let invalid = [
        bad_spec("   ", "sonnet", None),
        bad_spec("anthropic", "", None),
        RunModelsConfig {
            roles: BTreeMap::from([(RoleId::Builder, spec("openai", "  ", None))]),
            ..RunModelsConfig::default()
        },
        RunModelsConfig {
            lenses: BTreeMap::from([(
                VerifierLens::DiffReview,
                spec("anthropic", "sonnet", Some(vec![])),
            )]),
            ..RunModelsConfig::default()
        },
        bad_spec("anthropic", "sonnet", Some(vec!["/bin/ok", "   "])),
        bad_spec("anthropic", "sonnet", Some(vec!["/bin/bad\narg"])),
        RunModelsConfig {
            roles: BTreeMap::from([(
                RoleId::Verifier,
                spec("anthropic", "sonnet", Some(vec!["/bin/bad\0arg"])),
            )]),
            ..RunModelsConfig::default()
        },
        RunModelsConfig {
            lenses: BTreeMap::from([(
                VerifierLens::TraceAudit,
                spec("anthropic", "sonnet", Some(vec!["/bin/\targ"])),
            )]),
            ..RunModelsConfig::default()
        },
    ];
    for case in &invalid {
        assert!(
            matches!(case.validate(), Err(CoreError::InvalidConfig(_))),
            "expected InvalidConfig for {case:?}"
        );
    }
    Ok(())
}

#[test]
fn resolved_run_models_round_trips_and_overlays_without_clobbering() -> R {
    let empty = ResolvedRunModels::default();
    assert!(empty.is_empty());
    let rt_empty: ResolvedRunModels = serde_json::from_str(&serde_json::to_string(&empty)?)?;
    assert_eq!(rt_empty, empty);

    let mut cfg = EffectiveConfig {
        default_model: Some(mo(DriverKind::ClaudeCli, "anthropic", "opus")),
        role_models: BTreeMap::from([
            (RoleId::Builder, mo(DriverKind::CodexCli, "openai", "gpt-5")),
            (
                RoleId::SpecAuthor,
                mo(DriverKind::ClaudeCli, "anthropic", "sonnet"),
            ),
        ]),
        lens_models: BTreeMap::from([(
            VerifierLens::PlanReview,
            mo(DriverKind::PiRpc, "google", "gemini-pro"),
        )]),
        ..EffectiveConfig::default()
    };

    let partial = ResolvedRunModels {
        default: None,
        roles: BTreeMap::from([(
            RoleId::Builder,
            mo(DriverKind::Acp, "antigravity", "helium-medium"),
        )]),
        lenses: BTreeMap::from([(
            VerifierLens::BlindJudge,
            mo(DriverKind::Acp, "antigravity", "helium-high"),
        )]),
    };
    assert!(!partial.is_empty());
    let decoded: ResolvedRunModels = serde_json::from_str(&serde_json::to_string(&partial)?)?;
    assert_eq!(decoded, partial);

    decoded.apply_to(&mut cfg);
    assert_eq!(
        cfg.default_model.as_ref().map(|m| m.model.as_str()),
        Some("opus")
    );
    assert_eq!(
        cfg.role_models
            .get(&RoleId::Builder)
            .map(|m| m.model.as_str()),
        Some("helium-medium")
    );
    assert_eq!(
        cfg.role_models
            .get(&RoleId::SpecAuthor)
            .map(|m| m.model.as_str()),
        Some("sonnet")
    );
    assert_eq!(
        cfg.lens_models
            .get(&VerifierLens::PlanReview)
            .map(|m| m.model.as_str()),
        Some("gemini-pro")
    );
    assert_eq!(
        cfg.lens_models
            .get(&VerifierLens::BlindJudge)
            .map(|m| m.model.as_str()),
        Some("helium-high")
    );

    let with_default = ResolvedRunModels {
        default: Some(mo(DriverKind::PiRpc, "google", "gemini-flash")),
        ..ResolvedRunModels::default()
    };
    with_default.apply_to(&mut cfg);
    assert_eq!(
        cfg.default_model.as_ref().map(|m| m.model.as_str()),
        Some("gemini-flash")
    );
    assert_eq!((cfg.role_models.len(), cfg.lens_models.len()), (2, 2));
    Ok(())
}

#[test]
fn model_target_lens_and_serde_defaults_match_contract() -> R {
    for (lens, name) in [
        (VerifierLens::PlanReview, "plan_review"),
        (VerifierLens::SpecReview, "spec_review"),
        (VerifierLens::DiffReview, "diff_review"),
        (VerifierLens::BlindJudge, "blind_judge"),
        (VerifierLens::TraceAudit, "trace_audit"),
    ] {
        let target = ModelTarget::Lens(lens);
        assert_eq!(target.to_string(), format!("lens:{name}"));
        let json = serde_json::to_string(&target)?;
        assert_eq!(json, format!(r#"{{"kind":"lens","name":"{name}"}}"#));
        assert_eq!(serde_json::from_str::<ModelTarget>(&json)?, target);
    }

    let legacy_controls: RunControlsView = serde_json::from_str(
        r#"{"role_models":{},"member_models":{},"model_reassignments":[],"waived_checks":[],"reduced_councils":[]}"#,
    )?;
    assert!(legacy_controls.lens_models.is_empty());

    let mut snap = snapshot(Rigour::Standard, &two_families(), &[])?;
    let snap_json_none = serde_json::to_string(&snap)?;
    assert!(!snap_json_none.contains("models_override"));
    assert!(
        serde_json::from_str::<RunSnapshot>(&snap_json_none)?
            .models_override
            .is_none()
    );

    snap.models_override = Some(ResolvedRunModels {
        default: Some(mo(DriverKind::CodexCli, "openai", "gpt-5")),
        ..ResolvedRunModels::default()
    });
    let snap_json_some = serde_json::to_string(&snap)?;
    assert!(snap_json_some.contains("models_override"));
    assert_eq!(
        serde_json::from_str::<RunSnapshot>(&snap_json_some)?.models_override,
        snap.models_override
    );
    Ok(())
}

#[test]
fn active_model_reassignment_enforces_member_over_lens_over_role_precedence() -> R {
    let mut snap = snapshot(Rigour::Standard, &two_families(), &[])?;
    let (j1, j2) = (member("judge-1-1")?, member("judge-1-2")?);

    // Push Member first, then Lens (twice), then Role so recency would pick the wrong one.
    for p in [
        pin(
            ModelTarget::Member(j1.clone()),
            ModelFamily::OpenAi,
            "member-model",
            None,
        ),
        pin(
            ModelTarget::Lens(VerifierLens::BlindJudge),
            ModelFamily::Gemini,
            "lens-old",
            None,
        ),
        pin(
            ModelTarget::Lens(VerifierLens::BlindJudge),
            ModelFamily::DeepSeek,
            "lens-new",
            None,
        ),
        pin(
            ModelTarget::Role(RoleId::Verifier),
            ModelFamily::Claude,
            "role-model",
            None,
        ),
    ] {
        snap.model_reassignments.push(p);
    }

    assert_eq!(
        snap.active_lens_reassignment(VerifierLens::BlindJudge)
            .map(|r| r.model.as_str()),
        Some("lens-new")
    );
    assert!(
        snap.active_lens_reassignment(VerifierLens::DiffReview)
            .is_none()
    );
    let pick = |m, lens| {
        snap.active_model_reassignment(m, RoleId::Verifier, lens)
            .map(|r| r.model.as_str())
    };
    assert_eq!(
        pick(&j1, Some(VerifierLens::BlindJudge)),
        Some("member-model")
    );
    assert_eq!(pick(&j2, Some(VerifierLens::BlindJudge)), Some("lens-new"));
    assert_eq!(
        pick(&j2, Some(VerifierLens::DiffReview)),
        Some("role-model")
    );
    assert_eq!(pick(&j2, None), Some("role-model"));
    Ok(())
}

#[test]
fn lens_targets_drive_planned_and_active_council_judge_conflicts() -> R {
    let mut snap = snapshot(Rigour::Standard, &two_families(), &[])?;
    let j1 = member("judge-1-1")?;
    let j2 = member("judge-1-2")?;
    let lens_judge = ModelTarget::Lens(VerifierLens::BlindJudge);
    let role_verifier = ModelTarget::Role(RoleId::Verifier);

    assert!(
        council_judge_family_conflict(&snap, &lens_judge, "p", "m", &ModelFamily::Claude).is_some()
    );
    for other in [
        VerifierLens::PlanReview,
        VerifierLens::SpecReview,
        VerifierLens::DiffReview,
        VerifierLens::TraceAudit,
    ] {
        assert!(
            council_judge_family_conflict(
                &snap,
                &ModelTarget::Lens(other),
                "p",
                "m",
                &ModelFamily::Claude
            )
            .is_none()
        );
    }

    // Pin judge-1-1 to OpenAi; Lens(BlindJudge) now affects only judge-1-2.
    adv(
        &mut snap,
        rev(
            pin(
                ModelTarget::Member(j1.clone()),
                ModelFamily::OpenAi,
                "j1",
                None,
            ),
            Vec::new(),
        ),
    )?;
    assert!(
        council_judge_family_conflict(&snap, &lens_judge, "p", "m", &ModelFamily::Gemini).is_none()
    );
    assert!(
        council_judge_family_conflict(&snap, &lens_judge, "p", "m", &ModelFamily::OpenAi).is_some()
    );

    // Pin Lens(BlindJudge) to Gemini: Role(Verifier) now affects no blind council judges.
    adv(
        &mut snap,
        rev(
            pin(lens_judge.clone(), ModelFamily::Gemini, "lg", None),
            Vec::new(),
        ),
    )?;
    assert!(
        council_judge_family_conflict(&snap, &role_verifier, "p", "m", &ModelFamily::OpenAi)
            .is_none()
    );
    adv(
        &mut snap,
        rev(
            pin(role_verifier.clone(), ModelFamily::Claude, "rv", None),
            Vec::new(),
        ),
    )?;

    launch(&mut snap, vec![ticket("t1", &["src/*"], &[])?])?;
    finish_ticket(&mut snap, "t1", "unused", '1')?;
    pass_final_checks(&mut snap)?;
    let round = snap.council.as_ref().ok_or("no council")?;
    assert_eq!(
        round.expected_judges,
        vec![
            (j1.clone(), ModelFamily::OpenAi),
            (j2.clone(), ModelFamily::Gemini)
        ]
    );

    let rid = round.id.clone();
    let j1_fly = vec![SchedulerAction::StartBlindCouncil {
        round_id: rid.clone(),
        plan: CouncilPlan::TwoJudgeCrossFamily(ModelFamily::OpenAi, ModelFamily::Gemini),
        judges: vec![(j1, ModelFamily::OpenAi)],
        head_sha: sha('1')?,
        code_tree_oid: tree('1')?,
        followup: None,
    }];
    // judge-1-1 has a Member pin, so Lens(BlindJudge) leaves it alone even while in flight.
    adv(
        &mut snap,
        rev(
            pin(lens_judge.clone(), ModelFamily::OpenAi, "lg-ov", Some("ov")),
            j1_fly.clone(),
        ),
    )?;
    let round = snap.council.as_ref().ok_or("no council")?;
    assert!(
        round.degraded_single_family
            && round
                .expected_judges
                .iter()
                .all(|(_, f)| *f == ModelFamily::OpenAi)
    );

    // Role(Verifier) and non-judge lenses leave expected_judges untouched.
    adv(
        &mut snap,
        rev(
            pin(role_verifier, ModelFamily::DeepSeek, "rv2", None),
            j1_fly.clone(),
        ),
    )?;
    adv(
        &mut snap,
        rev(
            pin(
                ModelTarget::Lens(VerifierLens::DiffReview),
                ModelFamily::Claude,
                "dr",
                None,
            ),
            j1_fly,
        ),
    )?;
    assert!(
        snap.council
            .as_ref()
            .ok_or("c")?
            .expected_judges
            .iter()
            .all(|(_, f)| *f == ModelFamily::OpenAi)
    );

    let mut agent_pin = pin(
        lens_judge.clone(),
        ModelFamily::OpenAi,
        "lg-agent",
        Some("ov"),
    );
    agent_pin.actor = Agent;
    assert!(WorkflowScheduler::advance(&mut snap, rev(agent_pin, Vec::new())).is_err());

    let j2_fly = vec![SchedulerAction::StartBlindCouncil {
        round_id: rid,
        plan: CouncilPlan::TwoJudgeCrossFamily(ModelFamily::OpenAi, ModelFamily::OpenAi),
        judges: vec![(j2, ModelFamily::OpenAi)],
        head_sha: sha('1')?,
        code_tree_oid: tree('1')?,
        followup: None,
    }];
    assert!(
        WorkflowScheduler::advance(
            &mut snap,
            rev(
                pin(lens_judge, ModelFamily::Gemini, "lg-fly", Some("ov")),
                j2_fly
            )
        )
        .is_err_and(|e| e.to_string().contains("in flight"))
    );
    Ok(())
}
