//! Integration tests for per-run `LaunchSpec.models` validation, authority enforcement,
//! driver inference, blind-incapable rejection, and owner-configured command inheritance.

use std::collections::BTreeMap;

use swarm_checks::ProjectCheckRegistry;
use swarm_core::config::{RunModelSpec, RunModelsConfig};
use swarm_core::controls::Actor;
use swarm_core::ports::DriverKind;
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, RoleId, VerifierLens};
use swarm_engine::EngineError;

use crate::common::{Harness, Res, Script, WAIT, respond, spec, write};

pub(crate) fn model(
    driver: Option<DriverKind>,
    provider: &str,
    model: &str,
    command: Option<Vec<&str>>,
) -> RunModelSpec {
    RunModelSpec {
        driver,
        provider: provider.to_owned(),
        model: model.to_owned(),
        command: command.map(|args| args.into_iter().map(str::to_owned).collect()),
    }
}

pub(crate) fn with_models(
    h: &Harness,
    title: &str,
    goal: &str,
    rigour: Rigour,
    models: Option<RunModelsConfig>,
) -> swarm_engine::LaunchSpec {
    let mut s = spec(&h.repo_entry.id, title, goal, rigour, None);
    s.models = models;
    s
}

async fn assert_invalid_specs_rejected(h: &Harness) -> Res<()> {
    let bad_specs = vec![
        RunModelsConfig {
            default: Some(model(None, "   ", "claude-sonnet", None)),
            ..RunModelsConfig::default()
        },
        RunModelsConfig {
            roles: BTreeMap::from([(RoleId::Builder, model(None, "anthropic", "", None))]),
            ..RunModelsConfig::default()
        },
        RunModelsConfig {
            lenses: BTreeMap::from([(
                VerifierLens::DiffReview,
                model(
                    Some(DriverKind::Acp),
                    "antigravity",
                    "gemini-pro",
                    Some(vec![]),
                ),
            )]),
            ..RunModelsConfig::default()
        },
        RunModelsConfig {
            default: Some(model(
                Some(DriverKind::ClaudeCli),
                "anthropic",
                "claude-sonnet",
                Some(vec!["claude\n"]),
            )),
            ..RunModelsConfig::default()
        },
    ];
    for cfg in bad_specs {
        let err = h
            .engine
            .launch_run(
                with_models(h, "bad", "tickets: v1", Rigour::Fast, Some(cfg)),
                Actor::Owner,
            )
            .await
            .err()
            .ok_or("expected InvalidInput")?;
        assert!(matches!(err, EngineError::InvalidInput(_)), "{err:?}");
    }
    Ok(())
}

async fn assert_agent_custom_commands_rejected(h: &Harness) -> Res<()> {
    let agent_custom = [
        RunModelsConfig {
            default: Some(model(
                None,
                "anthropic",
                "claude-sonnet",
                Some(vec!["/bin/c"]),
            )),
            ..RunModelsConfig::default()
        },
        RunModelsConfig {
            roles: BTreeMap::from([(
                RoleId::Builder,
                model(None, "anthropic", "claude-sonnet", Some(vec!["/bin/c"])),
            )]),
            ..RunModelsConfig::default()
        },
        RunModelsConfig {
            lenses: BTreeMap::from([(
                VerifierLens::DiffReview,
                model(None, "antigravity", "gemini-pro", Some(vec!["/bin/c"])),
            )]),
            ..RunModelsConfig::default()
        },
    ];
    for cfg in agent_custom {
        let err = h
            .engine
            .launch_run(
                with_models(h, "agent-cmd", "tickets: v2", Rigour::Fast, Some(cfg)),
                Actor::Agent,
            )
            .await
            .err()
            .ok_or("expected Conflict for agent custom command")?;
        assert!(matches!(err, EngineError::Conflict(_)), "{err:?}");
    }
    assert_eq!(h.engine.list_runs(None).await?.len(), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn validation_rejects_bad_specs_and_agent_custom_commands() -> Res<()> {
    let h = Harness::new(true, Script::default()).await?;
    assert_invalid_specs_rejected(&h).await?;
    assert_agent_custom_commands_rejected(&h).await?;

    // Empty RunModelsConfig succeeds and persists None.
    let empty_run = h
        .engine
        .launch_run(
            with_models(
                &h,
                "empty-models",
                "tickets: e1",
                Rigour::Fast,
                Some(RunModelsConfig::default()),
            ),
            Actor::Agent,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&empty_run, WAIT).await?,
        RunState::Completed
    );
    assert!(
        h.engine
            .snapshot(&empty_run)
            .await?
            .models_override
            .is_none()
    );

    // Non-owner without custom command succeeds.
    let agent_ok = h
        .engine
        .launch_run(
            with_models(
                &h,
                "agent-ok",
                "tickets: a1",
                Rigour::Fast,
                Some(RunModelsConfig {
                    default: Some(model(None, "anthropic", "claude-agent", None)),
                    ..RunModelsConfig::default()
                }),
            ),
            Actor::Agent,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&agent_ok, WAIT).await?,
        RunState::Completed
    );
    let snap = h.engine.snapshot(&agent_ok).await?;
    let resolved = snap.models_override.ok_or("expected models_override")?;
    let def = resolved.default.ok_or("expected default override")?;
    assert_eq!(def.driver, DriverKind::ClaudeCli);
    assert_eq!(def.model, "claude-agent");

    h.engine.shutdown().await;
    Ok(())
}

async fn assert_availability_and_blind_routing(h: &Harness) -> Res<()> {
    let unavail = RunModelsConfig {
        default: Some(model(Some(DriverKind::PiRpc), "anthropic", "sonnet", None)),
        ..RunModelsConfig::default()
    };
    let err = h
        .engine
        .launch_run(
            with_models(h, "unavail", "tickets: u1", Rigour::Fast, Some(unavail)),
            Actor::Owner,
        )
        .await
        .err()
        .ok_or("expected Preflight for unavailable driver")?;
    assert!(matches!(err, EngineError::Preflight(_)), "{err:?}");

    for spec_blind in [
        model(Some(DriverKind::CodexCli), "openai", "gpt-5.4", None),
        model(None, "openai", "gpt-5.4", None),
    ] {
        let blind = RunModelsConfig {
            lenses: BTreeMap::from([(VerifierLens::BlindJudge, spec_blind)]),
            ..RunModelsConfig::default()
        };
        let run = h
            .engine
            .launch_run(
                with_models(
                    h,
                    "blind-codex",
                    "tickets: b1",
                    Rigour::Standard,
                    Some(blind),
                ),
                Actor::Owner,
            )
            .await?;
        let snap = h.engine.snapshot(&run).await?;
        assert_eq!(
            snap.models_override.ok_or("missing overrides")?.lenses[&VerifierLens::BlindJudge]
                .driver,
            DriverKind::CodexCli
        );
        assert_eq!(
            h.engine.wait_for_run(&run, WAIT).await?,
            RunState::Completed
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn driver_inference_unavailable_blind_check_and_command_inheritance() -> Res<()> {
    let script = Script::default();
    let h = Harness::with_handler(
        true,
        ProjectCheckRegistry::new(),
        move |req| respond(req, &script),
        |opts| {
            opts.available_drivers = Some(vec![
                DriverKind::ClaudeCli,
                DriverKind::Acp,
                DriverKind::CodexCli,
            ]);
        },
    )
    .await?;

    // Owner config with unique command for Acp and two distinct commands for ClaudeCli.
    let owner_cfg = "[sandbox]\nmode = \"off\"\n\n\
[models.default]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"c1\"\n\
command = [\"/opt/claude-1\"]\n\n\
[models.roles.coordinator]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"c2\"\n\
command = [\"/opt/claude-2\"]\n\n\
[models.roles.verifier]\ndriver = \"acp\"\nprovider = \"antigravity\"\nmodel = \"g1\"\n\
command = [\"/opt/agy\", \"acp\"]\n";
    write(&h.home, "owner-config.toml", owner_cfg)?;
    assert_availability_and_blind_routing(&h).await?;

    // Valid overrides across default, roles, and lenses:
    // - default omits driver (inferred CodexCli from openai/gpt-5.4)
    // - roles.builder omits driver (inferred ClaudeCli; ambiguous owner cmds -> command = None)
    // - roles.verifier omits driver (inferred Acp; unique owner cmd -> inherited)
    // - lenses.diff_review explicit CodexCli (allowed for non-blind lens)
    // - lenses.blind_judge omits driver (inferred Acp; unique owner cmd -> inherited)
    let models = RunModelsConfig {
        default: Some(model(None, "openai", "gpt-5.4", None)),
        roles: BTreeMap::from([
            (
                RoleId::Builder,
                model(None, "anthropic", "claude-new", None),
            ),
            (
                RoleId::Verifier,
                model(None, "antigravity", "gemini-v", None),
            ),
        ]),
        lenses: BTreeMap::from([
            (
                VerifierLens::DiffReview,
                model(Some(DriverKind::CodexCli), "openai", "gpt-diff", None),
            ),
            (
                VerifierLens::BlindJudge,
                model(None, "antigravity", "gemini-judge", None),
            ),
        ]),
    };
    let run = h
        .engine
        .launch_run(
            with_models(
                &h,
                "inferred",
                "tickets: i1",
                Rigour::Standard,
                Some(models),
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );

    assert_inferred_and_inherited(&h, &run).await?;
    h.engine.shutdown().await;
    Ok(())
}

async fn assert_inferred_and_inherited(h: &Harness, run: &swarm_core::ids::RunId) -> Res<()> {
    let snap = h.engine.snapshot(run).await?;
    let resolved = snap.models_override.ok_or("expected models_override")?;
    let def = resolved.default.ok_or("missing default")?;
    assert_eq!(
        (def.driver, def.model.as_str(), def.command.as_deref()),
        (DriverKind::CodexCli, "gpt-5.4", None)
    );
    let builder = &resolved.roles[&RoleId::Builder];
    assert_eq!(
        (
            builder.driver,
            builder.model.as_str(),
            builder.command.as_deref()
        ),
        (DriverKind::ClaudeCli, "claude-new", None)
    );
    let acp_cmd = vec!["/opt/agy".to_owned(), "acp".to_owned()];
    assert_eq!(resolved.roles[&RoleId::Verifier].driver, DriverKind::Acp);
    assert_eq!(
        resolved.roles[&RoleId::Verifier].command,
        Some(acp_cmd.clone())
    );
    assert_eq!(
        resolved.lenses[&VerifierLens::DiffReview].driver,
        DriverKind::CodexCli
    );
    assert_eq!(
        resolved.lenses[&VerifierLens::BlindJudge].driver,
        DriverKind::Acp
    );
    assert_eq!(
        resolved.lenses[&VerifierLens::BlindJudge].command,
        Some(acp_cmd.clone())
    );

    // Verify the Gemini-slot judge request received the inferred model and inherited command.
    let judge_req = h
        .requests_of(RoleId::Verifier)
        .into_iter()
        .find(|r| {
            r.run_id == *run
                && r.lens == Some(VerifierLens::BlindJudge)
                && r.driver == DriverKind::Acp
        })
        .ok_or("missing Acp BlindJudge request")?;
    assert_eq!(judge_req.model, "gemini-judge");
    assert_eq!(judge_req.command, Some(acp_cmd));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn kickoff_borrows_planner_through_revision_then_exception_uses_coordinator() -> Res<()> {
    let script = Script {
        revise_plan_feedback: Some("clarify the owned paths"),
        revise_plan_blocking: Some(false),
        respec_reason: Some("replace the impossible stub"),
        ..Script::default()
    };
    let h = Harness::new(true, script).await?;
    let models = RunModelsConfig {
        roles: BTreeMap::from([
            (
                RoleId::Coordinator,
                model(None, "anthropic", "claude-ops", None),
            ),
            (
                RoleId::SpecAuthor,
                model(None, "antigravity", "gemini-plan", None),
            ),
            (
                RoleId::Builder,
                model(None, "anthropic", "claude-build", None),
            ),
        ]),
        lenses: BTreeMap::from([(
            VerifierLens::PlanReview,
            model(None, "anthropic", "claude-review", None),
        )]),
        ..RunModelsConfig::default()
    };
    let run = h
        .engine
        .launch_run(
            with_models(&h, "routing", "tickets: t1", Rigour::Formal, Some(models)),
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    let turns = h.requests_of(RoleId::Coordinator);
    assert_eq!(turns.len(), 4);
    assert!(turns[0].prompt.contains("tool `submit_spec_brief`"));
    assert!(turns[1].prompt.contains("tool `submit_plan`"));
    assert!(turns[2].prompt.contains("clarify the owned paths"));
    for turn in &turns[..3] {
        assert_eq!(turn.model, "gemini-plan");
        assert_eq!(turn.member.as_str(), "coordinator");
        assert!(turn.sandbox.read_only && turn.sandbox.extra_writable_caches.is_empty());
        assert!(turn.prompt.contains("# Role: @coordinator"));
        assert!(!turn.prompt.contains("tool `submit_spec`"));
    }
    assert_eq!(turns[2].session_id.as_deref(), Some("sess-coordinator"));
    assert!(turns[3].prompt.contains("review_rounds_exceeded"));
    assert_eq!(turns[3].model, "claude-ops");
    assert!(turns[3].session_id.is_none());
    let members = h.engine.list_members(&run).await?;
    let coord = members
        .iter()
        .find(|m| m.name.as_str() == "coordinator")
        .ok_or("missing coordinator")?;
    assert_eq!(coord.role, RoleId::Coordinator);
    let reviews: Vec<_> = h
        .requests_of(RoleId::Verifier)
        .into_iter()
        .filter(|r| r.lens == Some(VerifierLens::PlanReview))
        .collect();
    assert_eq!(reviews.len(), 2);
    assert!(reviews.iter().all(|r| r.model == "claude-review"));
    let authors = h.requests_of(RoleId::SpecAuthor);
    assert_eq!(authors.len(), 2);
    assert!(authors[0].session_id.is_none());
    assert!(
        authors
            .iter()
            .all(|r| r.model == "gemini-plan" && !r.sandbox.read_only)
    );
    let builds = h.requests_of(RoleId::Builder);
    assert!(!builds.is_empty() && builds.iter().all(|r| r.model == "claude-build"));
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn formal_spec_avoids_builder_when_both_default_to_claude() -> Res<()> {
    let h = Harness::new(true, Script::default()).await?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "separate",
                "tickets: t1",
                Rigour::Formal,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    let authors = h.requests_of(RoleId::SpecAuthor);
    let builders = h.requests_of(RoleId::Builder);
    assert_eq!(authors.len(), 1);
    assert_eq!(builders.len(), 1);
    assert_eq!(authors[0].provider, "antigravity");
    assert_eq!(builders[0].provider, "anthropic");
    h.engine.shutdown().await;
    Ok(())
}
