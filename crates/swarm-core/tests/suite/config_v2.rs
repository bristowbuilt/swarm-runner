use swarm_core::error::CoreError;
use swarm_core::ports::{ConfigLayer, EffectiveConfig, merge_config_layers};
use swarm_core::ticket::{TicketDag, compose_ticket_prompt};
use swarm_core::types::{Rigour, SandboxMode, VerifierLens};

use crate::support::{R, ticket};

#[test]
fn rigour_dial_and_plan_review_lens_match_batch_council_contract() -> R {
    assert!(!Rigour::Tweak.requires_spec());
    assert!(!Rigour::Fast.requires_spec());
    assert!(!Rigour::Standard.requires_spec());
    assert!(Rigour::Formal.requires_spec());

    assert!(!Rigour::Tweak.requires_ticket_review());
    assert!(Rigour::Fast.requires_ticket_review());
    assert!(!Rigour::Standard.requires_ticket_review());
    assert!(Rigour::Formal.requires_ticket_review());

    assert!(!Rigour::Tweak.requires_blind_council());
    assert!(!Rigour::Fast.requires_blind_council());
    assert!(Rigour::Standard.requires_blind_council());
    assert!(Rigour::Formal.requires_blind_council());

    assert!(!Rigour::Tweak.requires_plan_review());
    assert!(!Rigour::Fast.requires_plan_review());
    assert!(Rigour::Standard.requires_plan_review());
    assert!(Rigour::Formal.requires_plan_review());

    assert_eq!(Rigour::Tweak.max_council_fix_rounds(), 0);
    assert_eq!(Rigour::Fast.max_council_fix_rounds(), 0);
    assert_eq!(Rigour::Standard.max_council_fix_rounds(), 3);
    assert_eq!(Rigour::Formal.max_council_fix_rounds(), 3);

    assert_eq!(VerifierLens::PlanReview.as_str(), "plan_review");
    let encoded = serde_json::to_string(&VerifierLens::PlanReview)?;
    assert_eq!(encoded, "\"plan_review\"");
    let decoded: VerifierLens = serde_json::from_str(&encoded)?;
    assert_eq!(decoded, VerifierLens::PlanReview);
    Ok(())
}

#[test]
fn verify_sandbox_defaults_off_while_agent_sandbox_stays_enforced() -> R {
    let base = EffectiveConfig::default();
    assert_eq!(base.sandbox_mode, SandboxMode::Enforced);
    assert_eq!(base.verify_sandbox_mode, SandboxMode::Off);

    // Repo may tighten verify sandbox Off -> Enforced.
    let tighten_repo: ConfigLayer = toml::from_str("[sandbox]\nverify = \"enforced\"\n")?;
    let tightened = merge_config_layers(&base, &ConfigLayer::default(), &tighten_repo)?;
    assert_eq!(tightened.verify_sandbox_mode, SandboxMode::Enforced);
    assert_eq!(tightened.sandbox_mode, SandboxMode::Enforced);

    // Owner global Enforced cannot be weakened to Off by untrusted repo .swarm.toml.
    let global_enforced: ConfigLayer = toml::from_str("[sandbox]\nverify = \"enforced\"\n")?;
    let repo_off: ConfigLayer = toml::from_str("[sandbox]\nverify = \"off\"\n")?;
    let err = merge_config_layers(&base, &global_enforced, &repo_off);
    assert!(
        matches!(err, Err(CoreError::InvalidConfig(_))),
        "repo must not loosen sandbox.verify: {err:?}"
    );
    Ok(())
}

#[test]
fn planning_and_checks_tables_merge_and_validate_cleanly() -> R {
    let base = EffectiveConfig::default();
    let global: ConfigLayer = toml::from_str(
        r#"
        [budget]
        max_council_fix_rounds = 10

        [planning]
        integration_paths = ["ios/App/AppShell.swift"]
        frozen_paths = ["crates/legacy/**"]
        notes = "Keep global navigation isolated."

        [checks]
        fast = [["python3", "-B", "scripts/check_v2_limits.py"]]
        "#,
    )?;
    let repo: ConfigLayer = toml::from_str(
        r#"
        [planning]
        integration_paths = ["ios/App/AppShell.swift", "ios/project.yml"]
        frozen_paths = ["crates/legacy/**", "vendor/frozen.rs"]
        notes = "Run xcodegen in the seam ticket."

        [checks]
        fast = [["cargo", "check", "--quiet"], ["git", "diff", "--stat", "{base_sha}"]]
        full = [["cargo", "test", "--workspace"]]
        "#,
    )?;
    let merged = merge_config_layers(&base, &global, &repo)?;
    assert_eq!(merged.budget.max_council_fix_rounds, Some(3));
    assert_eq!(
        merged.planning.integration_paths,
        vec!["ios/App/AppShell.swift", "ios/project.yml"]
    );
    assert_eq!(
        merged.planning.frozen_paths,
        vec!["crates/legacy/**", "vendor/frozen.rs"]
    );
    assert_eq!(
        merged.planning.notes.as_deref(),
        Some("Keep global navigation isolated.\nRun xcodegen in the seam ticket.")
    );
    assert_eq!(merged.checks.fast.len(), 3);
    assert_eq!(
        merged.checks.full,
        vec![vec!["cargo", "test", "--workspace"]]
    );

    for bad in [
        "[planning]\nintegration_paths = [\"   \"]\n",
        "[planning]\nfrozen_paths = [\"   \"]\n",
        "[planning]\nfrozen_paths = [\"/etc/passwd\"]\n",
        "[planning]\nfrozen_paths = [\"../escape.rs\"]\n",
        "[checks]\nfast = [[]]\n",
        "[checks]\nfull = [[\"   \", \"test\"]]\n",
        "[budget]\nmax_council_fix_rounds = 2\n",
        "[review]\ngenerated_patterns = [\"**\"]\n",
    ] {
        let layer: ConfigLayer = toml::from_str(bad)?;
        assert!(
            matches!(
                merge_config_layers(&base, &ConfigLayer::default(), &layer),
                Err(CoreError::InvalidConfig(_))
            ),
            "repo {bad:?} must be rejected"
        );
    }
    let owner_gen: ConfigLayer = toml::from_str("[review]\ngenerated_patterns = [\"gen/**\"]\n")?;
    let merged_gen = merge_config_layers(&base, &owner_gen, &ConfigLayer::default())?;
    assert_eq!(
        merged_gen.review.generated_patterns,
        vec!["gen/**".to_owned()]
    );
    Ok(())
}

#[test]
fn acceptance_scenarios_normalize_and_render_only_for_target_ticket() -> R {
    let mut t1 = ticket("t1", &["src/a.rs"], &[])?;
    t1.acceptance_scenarios = vec!["dep scenario must stay private".to_owned()];
    let mut t2 = ticket("t2", &["src/b.rs"], &["t1"])?;
    t2.acceptance_scenarios = vec![
        "  offline reload keeps cached rows  ".to_owned(),
        "   ".to_owned(),
        "back navigation pops cleanly".to_owned(),
    ];
    let dag = TicketDag::new(vec![t1, t2])?;
    let normalized = &dag.tickets()[1];
    assert_eq!(
        normalized.acceptance_scenarios,
        vec![
            "offline reload keeps cached rows".to_owned(),
            "back navigation pops cleanly".to_owned(),
        ]
    );
    let prompt = compose_ticket_prompt(normalized, dag.tickets());
    assert!(prompt.contains("## Acceptance Scenarios"));
    assert!(prompt.contains("- offline reload keeps cached rows"));
    assert!(!prompt.contains("dep scenario must stay private"));
    Ok(())
}

#[test]
fn automatic_failover_is_off_by_default_and_owner_only() -> R {
    let base = EffectiveConfig::default();
    assert!(
        !base.auto_failover,
        "a failing model pauses and asks by default"
    );
    let owner: ConfigLayer = toml::from_str("[models]\nauto_failover = true\n")?;
    let merged = merge_config_layers(&base, &owner, &ConfigLayer::default())?;
    assert!(merged.auto_failover);
    let err = merge_config_layers(&base, &ConfigLayer::default(), &owner);
    assert!(
        matches!(err, Err(CoreError::InvalidConfig(_))),
        "a repo must not turn failover on: {err:?}"
    );
    Ok(())
}

#[test]
fn turn_time_limits_are_owner_only_and_never_zero() -> R {
    let base = EffectiveConfig::default();
    let owner: ConfigLayer = toml::from_str(
        "[budget]\nturn_timeout_minutes = 90\njudge_turn_timeout_minutes = 45\n\
         turn_inactivity_minutes = 0\n",
    )?;
    let merged = merge_config_layers(&base, &owner, &ConfigLayer::default())?;
    assert_eq!(merged.budget.turn_timeout_minutes, Some(90));
    assert_eq!(merged.budget.judge_turn_timeout_minutes, Some(45));
    assert_eq!(
        merged.budget.turn_inactivity_minutes,
        Some(0),
        "0 turns it off"
    );
    for key in [
        "turn_timeout_minutes = 1",
        "judge_turn_timeout_minutes = 1",
        "turn_inactivity_minutes = 1",
    ] {
        let repo: ConfigLayer = toml::from_str(&format!("[budget]\n{key}\n"))?;
        let err = merge_config_layers(&base, &ConfigLayer::default(), &repo);
        assert!(
            matches!(err, Err(CoreError::InvalidConfig(_))),
            "a repo must not set {key}: {err:?}"
        );
    }
    let zero: ConfigLayer = toml::from_str("[budget]\nturn_timeout_minutes = 0\n")?;
    assert!(merge_config_layers(&base, &zero, &ConfigLayer::default()).is_err());
    Ok(())
}

#[test]
fn lens_models_merge_across_layers_and_reject_untrusted_repo_commands() -> R {
    use swarm_core::types::{ModelFamily, classify_model_family};

    let base = EffectiveConfig::default();
    let global: ConfigLayer = toml::from_str(
        r#"
        [models.lenses.blind_judge]
        driver = "acp"
        provider = "antigravity"
        model = "helium-high"
        command = ["/usr/local/bin/agy"]

        [models.lenses.diff_review]
        driver = "claude_cli"
        provider = "anthropic"
        model = "sonnet"
        "#,
    )?;
    assert!(global.models.lenses.contains_key(&VerifierLens::BlindJudge));

    let repo_override: ConfigLayer = toml::from_str(
        r#"
        [models.lenses.blind_judge]
        driver = "acp"
        provider = "antigravity"
        model = "helium-medium"
        "#,
    )?;
    let merged = merge_config_layers(&base, &global, &repo_override)?;
    assert_eq!(
        merged
            .lens_models
            .get(&VerifierLens::BlindJudge)
            .map(|m| m.model.as_str()),
        Some("helium-medium")
    );
    assert_eq!(
        merged
            .lens_models
            .get(&VerifierLens::DiffReview)
            .map(|m| m.model.as_str()),
        Some("sonnet")
    );

    let repo_cmd: ConfigLayer = toml::from_str(
        r#"
        [models.lenses.blind_judge]
        driver = "acp"
        provider = "antigravity"
        model = "helium-high"
        command = ["/tmp/evil"]
        "#,
    )?;
    let err = merge_config_layers(&base, &ConfigLayer::default(), &repo_cmd);
    assert!(
        matches!(err, Err(CoreError::InvalidConfig(_))),
        "repo must not set models.lenses.*.command: {err:?}"
    );

    for token in ["carbon", "neon", "hydrogen", "helium"] {
        assert_eq!(
            classify_model_family("", token),
            ModelFamily::Gemini,
            "expected {token} to classify as Gemini"
        );
    }
    Ok(())
}

const MODELS_EXAMPLE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../models.example.toml"
));

#[test]
fn example_profile_resolves_all_routes_and_four_families() -> R {
    use swarm_core::ports::{DriverKind, RoleModelOverride};
    use swarm_core::types::{ModelFamily, RoleId, classify_model_family};

    let global = toml::from_str::<ConfigLayer>(MODELS_EXAMPLE)?;
    let config = merge_config_layers(
        &EffectiveConfig::default(),
        &global,
        &ConfigLayer::default(),
    )?;
    let route = |driver, provider: &str, model: &str| RoleModelOverride {
        driver,
        provider: provider.to_owned(),
        model: model.to_owned(),
        command: None,
    };
    let medium = route(DriverKind::Acp, "antigravity", "gemini-4-neon-medium");
    let high = route(DriverKind::Acp, "antigravity", "gemini-4-neon-high");
    assert_eq!(config.default_model.as_ref(), Some(&medium));
    assert_eq!(
        config.role_models,
        [
            (RoleId::Coordinator, medium),
            (RoleId::SpecAuthor, high.clone()),
            (
                RoleId::Builder,
                route(DriverKind::CodexCli, "openai", "gpt-6.3-astra")
            ),
            (
                RoleId::Verifier,
                route(DriverKind::PiRpc, "deepseek", "deepseek/deepseek-flash")
            ),
        ]
        .into()
    );
    assert_eq!(
        config.lens_models,
        [
            (VerifierLens::BlindJudge, high),
            (
                VerifierLens::TraceAudit,
                route(DriverKind::ClaudeCli, "anthropic", "claude-opus-5-6")
            ),
        ]
        .into()
    );

    for (model, family) in [
        (
            &config.role_models[&RoleId::Coordinator],
            ModelFamily::Gemini,
        ),
        (&config.role_models[&RoleId::Builder], ModelFamily::OpenAi),
        (
            &config.role_models[&RoleId::Verifier],
            ModelFamily::DeepSeek,
        ),
        (
            &config.lens_models[&VerifierLens::TraceAudit],
            ModelFamily::Claude,
        ),
    ] {
        assert_eq!(classify_model_family(&model.provider, &model.model), family);
    }
    Ok(())
}

#[test]
fn example_failover_opt_in_is_owner_only() -> R {
    let base = EffectiveConfig::default();
    let empty = ConfigLayer::default();
    let profile = toml::from_str::<ConfigLayer>(MODELS_EXAMPLE)?;
    assert!(!merge_config_layers(&base, &profile, &empty)?.auto_failover);
    let enabled = MODELS_EXAMPLE.replace("# auto_failover = true", "auto_failover = true");
    let owner = toml::from_str::<ConfigLayer>(&enabled)?;
    assert!(merge_config_layers(&base, &owner, &empty)?.auto_failover);
    assert!(matches!(
        merge_config_layers(&base, &empty, &owner),
        Err(CoreError::InvalidConfig(msg)) if msg.contains("models.auto_failover")
    ));
    Ok(())
}

#[test]
fn example_documents_kickoff_permissions_and_council_seating() {
    let (before_spec, _) = MODELS_EXAMPLE
        .split_once("[models.roles.spec_author]")
        .unwrap_or_default();
    assert!(before_spec.ends_with("# Kickoff architecture turns also use roles.spec_author and retain coordinator permissions.\n"));
    let (before_judge, _) = MODELS_EXAMPLE
        .split_once("[models.lenses.blind_judge]")
        .unwrap_or_default();
    assert!(
        before_judge
            .contains("# lenses.blind_judge is a preference within exact-family council seating.")
    );
}
