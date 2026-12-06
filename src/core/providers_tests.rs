#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "unit tests assert invariants directly"
)]

use proptest::prelude::*;
use proptest::test_runner::RngSeed;

use super::*;

fn mk_model(provider: ProviderId, id: &str) -> DiscoveredModel {
    DiscoveredModel {
        id: id.to_owned(),
        label: id.to_owned(),
        provider: provider.as_str().to_owned(),
        driver: provider.default_driver().to_owned(),
        command: provider.default_command(),
        context_window: Some(200_000),
        note: None,
    }
}

fn mk_provider(id: ProviderId, ready: bool, model_ids: &[&str]) -> DiscoveredProvider {
    DiscoveredProvider {
        id,
        label: format!("{id:?}"),
        driver: id.default_driver().to_owned(),
        installed: ready,
        ready,
        detail: if ready { "ready" } else { "not installed" }.to_owned(),
        models: model_ids.iter().map(|m| mk_model(id, m)).collect(),
        accounts: Vec::new(),
    }
}

#[test]
fn parse_omp_models_handles_wrapped_array_map_and_malformed_inputs() {
    // Real omp wrapped shape
    let wrapped = r#"{
        "models": [
            {
                "provider": "deepseek",
                "kind": "chat",
                "id": "deepseek-flash",
                "selector": "deepseek/deepseek-flash",
                "name": "DeepSeek-V4.1-Flash",
                "contextWindow": 1000000
            },
            {
                "provider": "deepseek",
                "id": "deepseek-flash",
                "selector": "deepseek/deepseek-flash",
                "name": "Duplicate should be deduped"
            }
        ]
    }"#;
    let models = parse_omp_models_json(wrapped);
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "deepseek/deepseek-flash");
    assert_eq!(models[0].label, "DeepSeek-V4.1-Flash");
    assert_eq!(models[0].provider, "deepseek");
    assert_eq!(models[0].driver, "acp");
    assert_eq!(models[0].command, vec!["omp", "acp"]);
    assert_eq!(models[0].context_window, Some(1_000_000));
    assert_eq!(models[0].note.as_deref(), Some("chat"));

    // Plain array shape (objects + strings + garbage)
    let arr = r#"[
        {"id": "claude-sonnet-4-5", "name": "Sonnet 4.5", "provider": "anthropic", "context_window": 200000},
        "gpt-5.4",
        42,
        {"id": "   "}
    ]"#;
    let parsed_arr = parse_omp_models_json(arr);
    assert_eq!(parsed_arr.len(), 2);
    assert_eq!(parsed_arr[0].id, "claude-sonnet-4-5");
    assert_eq!(parsed_arr[0].context_window, Some(200_000));
    assert_eq!(parsed_arr[1].id, "gpt-5.4");
    assert_eq!(parsed_arr[1].provider, "omp");

    // Provider map shape
    let map = r#"{"openai": [{"id": "o3"}]}"#;
    let parsed_map = parse_omp_models_json(map);
    assert_eq!(parsed_map.len(), 1);
    assert_eq!(parsed_map[0].provider, "openai");
    assert_eq!(parsed_map[0].id, "o3");

    // Malformed / empty
    assert_eq!(parse_omp_models_json(""), Vec::new());
    assert_eq!(parse_omp_models_json("{not valid json"), Vec::new());
    assert_eq!(parse_omp_models_json("null"), Vec::new());
}

#[test]
fn parse_omp_usage_handles_reports_array_flat_and_malformed_inputs() {
    // Real omp reports shape
    let native = r#"{
        "generatedAt": 1796094718234,
        "reports": [
            {
                "provider": "openai-codex",
                "limits": [
                    {
                        "id": "openai-codex:primary",
                        "label": "30 days",
                        "window": { "id": "30d", "label": "30 days", "resetsAt": 1798686718000 },
                        "amount": { "used": 25, "limit": 100, "usedFraction": 0.25, "unit": "percent" },
                        "status": "ok"
                    }
                ],
                "metadata": { "email": "dev@example.com", "planType": "pro" }
            }
        ]
    }"#;
    let usages = parse_omp_usage_json(native);
    assert_eq!(usages.len(), 1);
    assert_eq!(usages[0].provider, "openai-codex");
    assert!(usages[0].label.contains("dev@example.com"));
    assert!(usages[0].label.contains("30 days"));
    assert_eq!(usages[0].used_percent, Some(25.0));
    assert_eq!(usages[0].reset_at.as_deref(), Some("1798686718000"));
    assert_eq!(usages[0].status.as_deref(), Some("ok"));

    // Wrapped accounts shape
    let accounts = r#"{"accounts": [{"label": "Pro Plan", "provider": "claude", "used_percent": 62.5, "reset_at": "2026-12-02T00:00:00Z", "status": "active"}]}"#;
    let parsed_acc = parse_omp_usage_json(accounts);
    assert_eq!(parsed_acc.len(), 1);
    assert_eq!(parsed_acc[0].label, "Pro Plan");
    assert_eq!(parsed_acc[0].used_percent, Some(62.5));

    // Ratio / zero-limit edge cases
    let ratio = r#"[{"label": "ZeroLimit", "provider": "x", "used": 10, "limit": 0}, {"label": "Half", "provider": "x", "used": 50, "limit": 200}]"#;
    let parsed_ratio = parse_omp_usage_json(ratio);
    assert_eq!(parsed_ratio.len(), 2);
    assert_eq!(parsed_ratio[0].used_percent, None);
    assert_eq!(parsed_ratio[1].used_percent, Some(25.0));

    // Malformed
    assert_eq!(parse_omp_usage_json(""), Vec::new());
    assert_eq!(parse_omp_usage_json("{{{broken"), Vec::new());
    assert_eq!(parse_omp_usage_json("12345"), Vec::new());
}

#[test]
fn recommend_models_config_zero_ready_returns_default() {
    let catalog = ProviderCatalog::from_providers(vec![
        mk_provider(ProviderId::Omp, false, &[]),
        mk_provider(ProviderId::Claude, false, &["opus"]),
    ]);
    assert!(!catalog.any_ready);
    assert_eq!(recommend_models_config(&catalog), ModelsConfig::default());
}

#[test]
fn recommend_models_config_single_ready_routes_all_roles_to_that_provider() {
    for pid in ProviderId::ALL {
        let catalog =
            ProviderCatalog::from_providers(vec![mk_provider(pid, true, &[pid.fallback_model()])]);
        assert!(catalog.any_ready);
        let rec = recommend_models_config(&catalog);
        assert!(rec.validate().is_ok());
        assert_eq!(rec.defaults.provider, pid.as_str());
        assert_eq!(rec.resolve_advisor().provider, pid.as_str());
        assert_eq!(rec.resolve(RoleId::Reviewer).provider, pid.as_str());
        assert_eq!(rec.resolve(RoleId::VisualCritic).provider, pid.as_str());
    }
}

#[test]
fn recommend_models_config_multi_ready_splits_builders_and_reviewers() {
    let catalog = ProviderCatalog::from_providers(vec![
        mk_provider(ProviderId::Omp, true, &["deepseek/deepseek-flash", "gpt-5"]),
        mk_provider(ProviderId::Claude, true, &["opus", "sonnet", "haiku"]),
        mk_provider(ProviderId::Codex, false, &["gpt-5.4"]),
    ]);
    assert!(catalog.any_ready);
    let rec = recommend_models_config(&catalog);
    assert!(rec.validate().is_ok());
    let reviewer = rec.resolve(RoleId::Reviewer);
    let critic = rec.resolve(RoleId::VisualCritic);
    let advisor = rec.resolve_advisor();
    assert_ne!(rec.defaults.provider, reviewer.provider);
    assert_ne!(rec.defaults.provider, critic.provider);
    assert!(advisor.provider == "omp" || advisor.provider == "claude");
    let unique: BTreeSet<&str> = rec.failover.chain.iter().map(String::as_str).collect();
    assert_eq!(unique.len(), rec.failover.chain.len());
    // Failover chain must ONLY contain models belonging to `defaults.provider` (`omp`), never Claude models.
    assert_eq!(rec.defaults.provider, "omp");
    assert_eq!(
        rec.failover.chain,
        vec!["gpt-5".to_owned(), "deepseek/deepseek-flash".to_owned()]
    );
    assert!(
        !rec.failover
            .chain
            .iter()
            .any(|m| m == "opus" || m == "sonnet" || m == "haiku")
    );
}

#[test]
fn scouts_go_where_the_reviewers_go_not_the_builders() {
    // Built in: builders on Antigravity, scouts on Claude.
    let cfg = ModelsConfig::default();
    assert_eq!(cfg.defaults.provider, "antigravity");
    let scout = cfg.resolve(RoleId::Scout);
    assert_eq!(
        (scout.driver.as_str(), scout.model.as_str()),
        ("claude", "opus")
    );
    assert_eq!(
        cfg.effective_reasoning_effort(RoleId::Scout),
        ReasoningEffort::Medium
    );
    // Recommended from what is installed: the reviewers' provider.
    let rec = recommend_models_config(&ProviderCatalog::from_providers(vec![
        mk_provider(ProviderId::Antigravity, true, &["neon"]),
        mk_provider(ProviderId::Codex, true, &["gpt-5.4"]),
    ]));
    assert_eq!(rec.defaults.provider, "antigravity");
    assert_eq!(rec.resolve(RoleId::Scout).provider, "codex");
    assert_eq!(
        rec.effective_reasoning_effort(RoleId::Scout),
        ReasoningEffort::Medium
    );
    // The example file a project copies says the same.
    let example: ModelsConfig = toml::from_str(include_str!("../../models.example.toml")).unwrap();
    assert_eq!(example.resolve(RoleId::Scout).provider, "claude");
}

#[test]
fn recommend_models_config_failover_chain_never_mixes_harnesses() {
    let catalog = ProviderCatalog::from_providers(vec![
        mk_provider(ProviderId::Antigravity, true, &["neon"]),
        mk_provider(ProviderId::Claude, true, &["opus", "sonnet", "haiku"]),
        mk_provider(ProviderId::Codex, true, &["gpt-5.4", "o3"]),
    ]);
    let rec = recommend_models_config(&catalog);
    assert_eq!(rec.defaults.provider, "antigravity");
    assert_eq!(rec.resolve(RoleId::Reviewer).provider, "claude");
    assert_eq!(rec.failover.chain, vec!["neon".to_owned()]);
}

/// The shape of the owner's own `models.toml` before per-role fallbacks and billing existed.
const OWNER_FILE: &str = r#"
[defaults]
driver = "claude"
provider = "claude"
model = "opus"
effort = "medium"

[roles.advisor]
driver = "claude"
provider = "claude"
model = "opus"

[roles.coordinator]
driver = "pi"
provider = "pi"
model = "deepseek/deepseek-v4-flash"

[roles.reviewer]
driver = "claude"
provider = "claude"
model = "opus"
effort = "high"

[roles.scout]
driver = "pi"
provider = "pi"
model = "deepseek/deepseek-v4-pro"

[roles.visual-critic]
driver = "claude"
provider = "claude"
model = "sonnet"

[failover]
chain = ["neon", "opus", "sonnet"]
"#;

fn models(chain: &[RoleModelTarget]) -> Vec<(&str, &str)> {
    chain
        .iter()
        .map(|t| (t.driver.as_str(), t.model.as_str()))
        .collect()
}

#[test]
fn an_old_file_loads_and_resolves_as_before() {
    let cfg: ModelsConfig = toml::from_str(OWNER_FILE).unwrap();
    cfg.validate().unwrap();
    assert!(cfg.tools.is_empty());
    let coordinator = cfg.resolve(RoleId::Coordinator);
    assert_eq!(
        (coordinator.driver.as_str(), coordinator.model.as_str()),
        ("pi", "deepseek/deepseek-v4-flash")
    );
    assert_eq!(coordinator.billing, None);
    assert_eq!(cfg.resolve(RoleId::Builder), cfg.defaults);
    assert_eq!(
        cfg.effective_reasoning_effort(RoleId::Builder),
        ReasoningEffort::Medium
    );

    // The legacy chain is every role's fallback list. `neon` is named by no target, so it keeps
    // the role's own tool; `opus` and `sonnet` run where a target names them.
    let builder_chain = cfg.fallback_chain(&cfg.resolve(RoleId::Builder));
    assert_eq!(
        models(&builder_chain),
        [("claude", "neon"), ("claude", "opus"), ("claude", "sonnet")]
    );
    // A coordinator on a model off the chain has nothing to fail over to (as before).
    let coordinator_chain = cfg.fallback_chain(&coordinator);
    assert!(
        !coordinator_chain
            .iter()
            .any(|t| t.model == coordinator.model)
    );

    // Saving it back writes no new keys.
    let saved = toml::to_string(&cfg).unwrap();
    assert!(!saved.contains("billing") && !saved.contains("fallbacks") && !saved.contains("tools"));
}

#[test]
fn per_role_billing_fallbacks_and_offered_models_load() {
    let cfg: ModelsConfig = toml::from_str(
        r#"
[defaults]
driver = "claude"
provider = "claude"
model = "opus"
billing = "subscription"
fallbacks = [
  { driver = "claude", provider = "claude", model = "opus", billing = "api_key" },
  { driver = "pi", provider = "pi", model = "deepseek/deepseek-v4-pro", effort = "low" },
]

[failover]
chain = ["neon", "opus"]

[tools.pi]
models = ["deepseek/deepseek-v4-pro", "deepseek/deepseek-v4-flash"]
"#,
    )
    .unwrap();
    cfg.validate().unwrap();
    assert_eq!(cfg.tools["pi"].models.len(), 2);
    let chain = cfg.fallback_chain(&cfg.resolve(RoleId::Builder));
    assert_eq!(
        models(&chain),
        [
            ("claude", "opus"),
            ("claude", "opus"),
            ("pi", "deepseek/deepseek-v4-pro")
        ]
    );
    assert_eq!(chain[0].billing, Some(Billing::Subscription));
    assert_eq!(chain[1].billing, Some(Billing::ApiKey));
    assert_eq!(chain[2].reasoning_effort, Some(ReasoningEffort::Low));

    let again: ModelsConfig = toml::from_str(&toml::to_string(&cfg).unwrap()).unwrap();
    assert_eq!(again, cfg);
}

#[test]
fn validation_rejects_a_model_its_tool_cannot_run() {
    let mut cfg: ModelsConfig = toml::from_str(OWNER_FILE).unwrap();
    let mut bad = cfg.defaults.clone();
    bad.model = "deepseek/deepseek-v4-pro".to_owned();
    cfg.roles.insert("reviewer".to_owned(), bad.clone());
    assert!(
        cfg.validate_for_save()
            .unwrap_err()
            .contains("roles.reviewer")
    );
    // Loading never refuses a file an older version accepted.
    assert!(cfg.validate().is_ok());
    let mut arn = cfg.defaults.clone();
    arn.model = "arn:aws:bedrock:us-east-1:1:inference-profile/claude".to_owned();
    assert!(crate::core::providers::model_fits_driver(&arn.driver, &arn.model).is_ok());

    cfg.roles.remove("reviewer");
    cfg.defaults.fallbacks = vec![bad];
    assert!(
        cfg.validate_for_save()
            .unwrap_err()
            .contains("defaults.fallbacks[0]")
    );

    let mut nested = cfg.defaults.clone();
    nested.fallbacks = vec![cfg.roles["coordinator"].clone()];
    cfg.defaults.fallbacks = vec![nested];
    assert!(
        cfg.validate_for_save()
            .unwrap_err()
            .contains("fallbacks of its own")
    );
}

#[test]
fn resolve_advisor_precedence_advisor_over_coordinator_over_defaults() {
    let mut cfg = ModelsConfig::default();
    assert_eq!(cfg.resolve_advisor(), cfg.defaults);

    let coord = RoleModelTarget {
        driver: "claude".to_owned(),
        provider: "claude".to_owned(),
        model: "sonnet".to_owned(),
        command: Vec::new(),
        reasoning_effort: None,
        billing: None,
        fallbacks: Vec::new(),
    };
    cfg.roles.insert("coordinator".to_owned(), coord.clone());
    assert_eq!(cfg.resolve_advisor(), coord);

    let advisor = RoleModelTarget {
        driver: "codex".to_owned(),
        provider: "codex".to_owned(),
        model: "gpt-5.4".to_owned(),
        command: vec!["codex-acp".to_owned()],
        reasoning_effort: None,
        billing: None,
        fallbacks: Vec::new(),
    };
    cfg.roles.insert("advisor".to_owned(), advisor.clone());
    assert_eq!(cfg.resolve_advisor(), advisor);
}

#[test]
fn models_config_validate_rejects_empty_driver_or_model() {
    let mut cfg = ModelsConfig::default();
    assert!(cfg.validate().is_ok());

    cfg.defaults.driver = "   ".to_owned();
    assert!(cfg.validate().is_err());

    cfg = ModelsConfig::default();
    cfg.defaults.model = String::new();
    assert!(cfg.validate().is_err());

    cfg = ModelsConfig::default();
    cfg.roles.insert(
        "advisor".to_owned(),
        RoleModelTarget {
            driver: "codex".to_owned(),
            provider: "codex".to_owned(),
            model: "\t".to_owned(),
            command: Vec::new(),
            reasoning_effort: None,
            billing: None,
            fallbacks: Vec::new(),
        },
    );
    assert!(cfg.validate().is_err());
}

#[test]
fn resolve_models_config_source_enforces_repo_over_global_over_auto() {
    assert_eq!(
        resolve_models_config_source(true, true),
        ModelsConfigSource::Repo
    );
    assert_eq!(
        resolve_models_config_source(true, false),
        ModelsConfigSource::Repo
    );
    assert_eq!(
        resolve_models_config_source(false, true),
        ModelsConfigSource::Global
    );
    assert_eq!(
        resolve_models_config_source(false, false),
        ModelsConfigSource::Auto
    );
}

#[test]
fn nullable_fields_serialize_explicit_null_keys() {
    let m = DiscoveredModel {
        id: "neon".to_owned(),
        label: "Neon".to_owned(),
        provider: "antigravity".to_owned(),
        driver: "acp".to_owned(),
        command: Vec::new(),
        context_window: None,
        note: None,
    };
    let mv = serde_json::to_value(&m).expect("serialize model");
    assert_eq!(mv.get("context_window"), Some(&Value::Null));
    assert_eq!(mv.get("note"), Some(&Value::Null));

    let u = SubscriptionUsage {
        label: "acct".to_owned(),
        provider: "omp".to_owned(),
        used_percent: None,
        reset_at: None,
        status: None,
    };
    let uv = serde_json::to_value(&u).expect("serialize usage");
    assert_eq!(uv.get("used_percent"), Some(&Value::Null));
    assert_eq!(uv.get("reset_at"), Some(&Value::Null));
    assert_eq!(uv.get("status"), Some(&Value::Null));
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 120,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0xC0DE_0001),
        .. ProptestConfig::default()
    })]

    #[test]
    fn parsers_never_panic_on_arbitrary_input(raw in ".*") {
        let _ = parse_omp_models_json(&raw);
        let _ = parse_omp_usage_json(&raw);
    }

    #[test]
    fn recommend_models_config_respects_provider_separation_and_dedup(
        mask in 0u8..64u8,
        with_models in any::<bool>(),
    ) {
        let mut providers = Vec::new();
        let mut ready_names = BTreeSet::new();
        for (idx, pid) in ProviderId::ALL.iter().copied().enumerate() {
            let is_ready = (mask & (1u8 << idx)) != 0;
            if is_ready {
                ready_names.insert(pid.as_str().to_owned());
            }
            let alt_name = format!("{}-alt", pid.as_str());
            let models: Vec<&str> = if with_models {
                vec![pid.fallback_model(), alt_name.as_str()]
            } else {
                Vec::new()
            };
            providers.push(mk_provider(pid, is_ready, &models));
        }

        let catalog = ProviderCatalog::from_providers(providers);
        prop_assert_eq!(catalog.any_ready, !ready_names.is_empty());

        let rec = recommend_models_config(&catalog);
        prop_assert!(rec.validate().is_ok());

        let unique_chain: BTreeSet<&str> =
            rec.failover.chain.iter().map(String::as_str).collect();
        prop_assert_eq!(unique_chain.len(), rec.failover.chain.len());

        if ready_names.is_empty() {
            prop_assert_eq!(rec, ModelsConfig::default());
        } else {
            // Every model ID in `failover.chain` MUST belong strictly to `defaults.provider`.
            let defaults_prov = catalog
                .providers
                .iter()
                .find(|p| p.id.as_str() == rec.defaults.provider)
                .expect("defaults provider must exist in catalog");
            let mut allowed_models: BTreeSet<&str> = defaults_prov
                .models
                .iter()
                .map(|m| m.id.as_str())
                .collect();
            if allowed_models.is_empty() {
                allowed_models.insert(defaults_prov.id.fallback_model());
            }
            prop_assert!(!rec.failover.chain.is_empty());
            prop_assert_eq!(rec.failover.chain[0].as_str(), rec.defaults.model.as_str());
            for model_id in &rec.failover.chain {
                prop_assert!(
                    allowed_models.contains(model_id.as_str()),
                    "failover model '{}' does not belong to defaults.provider '{}' (allowed: {:?})",
                    model_id,
                    rec.defaults.provider,
                    allowed_models
                );
            }

            if ready_names.len() == 1 {
                let only = ready_names.iter().next().expect("single ready");
                prop_assert_eq!(&rec.defaults.provider, only);
                prop_assert_eq!(&rec.resolve_advisor().provider, only);
                prop_assert_eq!(&rec.resolve(RoleId::Reviewer).provider, only);
                prop_assert_eq!(&rec.resolve(RoleId::VisualCritic).provider, only);
            } else {
                let reviewer = rec.resolve(RoleId::Reviewer);
                let critic = rec.resolve(RoleId::VisualCritic);
                let advisor = rec.resolve_advisor();
                prop_assert!(ready_names.contains(&rec.defaults.provider));
                prop_assert!(ready_names.contains(&reviewer.provider));
                prop_assert!(ready_names.contains(&critic.provider));
                prop_assert!(ready_names.contains(&advisor.provider));
                prop_assert_ne!(&rec.defaults.provider, &reviewer.provider);
                prop_assert_ne!(&rec.defaults.provider, &critic.provider);
            }
        }
    }
}

#[test]
fn the_legacy_chain_never_moves_a_subscription_role_onto_a_key() {
    let mut cfg = ModelsConfig::default();
    cfg.defaults.model = "sonnet".to_owned();
    cfg.defaults.billing = Some(Billing::ApiKey);
    let mut builder = cfg.defaults.clone();
    builder.model = "opus".to_owned();
    builder.billing = Some(Billing::Subscription);
    cfg.failover.chain = vec!["opus".to_owned(), "sonnet".to_owned()];
    let chain = cfg.fallback_chain(&builder);
    assert_eq!(chain[1].model, "sonnet");
    assert_eq!(chain[1].billing, Some(Billing::Subscription));
}
