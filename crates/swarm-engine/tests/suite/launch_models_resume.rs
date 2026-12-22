//! Integration tests for preflight ordering, stored-run `effective_config_and_drivers()`
//! restoration, and restart persistence via `launch::resume()` for `LaunchSpec.models`.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use swarm_checks::ProjectCheckRegistry;
use swarm_core::config::RunModelsConfig;
use swarm_core::controls::{Actor, ModelTarget};
use swarm_core::ports::{DriverKind, TurnRequest};
use swarm_core::scheduler::RunState;
use swarm_core::types::{ModelFamily, Rigour, RoleId, VerifierLens};
use swarm_drivers::MockDriverExecutor;
use swarm_engine::{EngineError, EngineManager, EngineOptions, ReassignModelSpec};

use crate::common::{Harness, Res, Script, WAIT, engine_options, respond, spec, write};
use crate::launch_models::{model, with_models};
use crate::support::ReleaseOnDrop;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn overrides_apply_before_availability_and_healthy_family_checks() -> Res<()> {
    let script = Script::default();
    let h = Harness::with_handler(
        false,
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

    // Base config references only an unavailable driver (pi_rpc).
    write(
        &h.home,
        "owner-config.toml",
        "[sandbox]\nmode = \"off\"\n\n\
[models.default]\ndriver = \"pi_rpc\"\nprovider = \"anthropic\"\nmodel = \"claude-missing\"\n",
    )?;
    let base_err = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "base-fail",
                "tickets: p1",
                Rigour::Fast,
                None,
            ),
            Actor::Owner,
        )
        .await
        .err()
        .ok_or("expected Preflight without overrides")?;
    assert!(
        matches!(base_err, EngineError::Preflight(_)),
        "{base_err:?}"
    );

    // Codex alone staffs every Standard turn, blind judge included; the owner then accepts the
    // single-family review.
    let codex_only = RunModelsConfig {
        default: Some(model(Some(DriverKind::CodexCli), "openai", "gpt-5.4", None)),
        ..RunModelsConfig::default()
    };
    let codex_run = h
        .engine
        .launch_run(
            with_models(
                &h,
                "codex-only",
                "tickets: p2",
                Rigour::Standard,
                Some(codex_only),
            ),
            Actor::Owner,
        )
        .await?;
    let end = h.engine.wait_for_run(&codex_run, WAIT).await?;
    let snap = h.engine.snapshot(&codex_run).await?;
    assert_eq!(end, RunState::Paused);
    assert_eq!(
        snap.decisions[0].title,
        "Blind council passed with a single model family"
    );
    assert!(snap.healthy_families.contains(&ModelFamily::OpenAi));

    // Overriding default to ClaudeCli + verifier to Acp succeeds and populates healthy_families.
    let recovered = RunModelsConfig {
        default: Some(model(
            Some(DriverKind::ClaudeCli),
            "anthropic",
            "claude-ok",
            None,
        )),
        roles: BTreeMap::from([(
            RoleId::Verifier,
            model(Some(DriverKind::Acp), "antigravity", "gemini-ok", None),
        )]),
        ..RunModelsConfig::default()
    };
    let run = h
        .engine
        .launch_run(
            with_models(&h, "ok", "tickets: p3", Rigour::Standard, Some(recovered)),
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    let snap = h.engine.snapshot(&run).await?;
    assert!(snap.healthy_families.contains(&ModelFamily::Claude));
    assert!(snap.healthy_families.contains(&ModelFamily::Gemini));

    h.engine.shutdown().await;
    Ok(())
}

async fn reopen_engine(
    home: &Path,
    resume_runs: bool,
    mock: Arc<MockDriverExecutor>,
) -> Res<EngineManager> {
    let config = home.join("owner-config.toml");
    let mut opts: EngineOptions = engine_options(home, &config);
    opts.resume_runs = resume_runs;
    opts.available_drivers = Some(vec![DriverKind::ClaudeCli, DriverKind::Acp]);
    Ok(EngineManager::open(opts, mock, ProjectCheckRegistry::new()).await?)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn overrides_persist_across_stored_read_and_restart_resume() -> Res<()> {
    let entered = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let _rel = ReleaseOnDrop::set_true(Arc::clone(&release));
    let (ent_c, rel_c) = (Arc::clone(&entered), Arc::clone(&release));
    let script = Script::default();
    let handler = move |req: &TurnRequest| {
        if req.role == RoleId::Coordinator {
            ent_c.store(true, Ordering::SeqCst);
            tokio::task::block_in_place(|| {
                while !rel_c.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(20));
                }
            });
        }
        respond(req, &script)
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    let custom_cmd = vec!["/custom/claude-wrapper", "--flag"];
    let models = RunModelsConfig {
        default: Some(model(
            Some(DriverKind::Acp),
            "antigravity",
            "gemini-override-default",
            None,
        )),
        roles: BTreeMap::from([(
            RoleId::Builder,
            model(
                Some(DriverKind::ClaudeCli),
                "anthropic",
                "claude-override-builder",
                Some(custom_cmd.clone()),
            ),
        )]),
        lenses: BTreeMap::from([(
            VerifierLens::BlindJudge,
            model(
                Some(DriverKind::Acp),
                "antigravity",
                "gemini-override-judge",
                None,
            ),
        )]),
    };
    let run = h
        .engine
        .launch_run(
            with_models(&h, "restart", "tickets: r1", Rigour::Standard, Some(models)),
            Actor::Owner,
        )
        .await?;
    h.wait_until(&run, |_| entered.load(Ordering::SeqCst))
        .await?;
    h.engine.pause_run(&run, Actor::Owner).await?;
    release.store(true, Ordering::SeqCst);
    h.wait_until(&run, |s| s.state == RunState::Paused).await?;
    h.engine.shutdown().await;

    // Break base config to prove stored reads and resume() both rely on snapshot.models_override.
    write(
        &h.home,
        "owner-config.toml",
        "[sandbox]\nmode = \"off\"\n\n\
[models.default]\ndriver = \"pi_rpc\"\nprovider = \"anthropic\"\nmodel = \"base-unavailable\"\n",
    )?;

    // 1. Reopen with resume_runs = false (stored run, not live).
    verify_stored_controls_and_reassign(&h.home, &run).await?;

    // 2. Reopen with resume_runs = true; launch::resume() must re-apply snapshot.models_override.
    let resumed_mock = Arc::new(MockDriverExecutor::with_handler(|req| {
        respond(req, &Script::default())
    }));
    let resumed_engine = reopen_engine(&h.home, true, Arc::clone(&resumed_mock)).await?;
    resumed_engine.resume_run(&run, Actor::Owner).await?;
    assert_eq!(
        resumed_engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );

    let builder_req = resumed_mock
        .requests()
        .into_iter()
        .find(|r| r.role == RoleId::Builder)
        .ok_or("missing Builder request after resume")?;
    assert_eq!(builder_req.driver, DriverKind::ClaudeCli);
    assert_eq!(builder_req.model, "claude-override-builder");
    assert_eq!(
        builder_req.command,
        Some(custom_cmd.into_iter().map(str::to_owned).collect())
    );
    let judge_req = resumed_mock
        .requests()
        .into_iter()
        .find(|r| r.lens == Some(VerifierLens::BlindJudge) && r.driver == DriverKind::Acp)
        .ok_or("missing Acp BlindJudge request after resume")?;
    assert_eq!(judge_req.model, "gemini-override-judge");

    resumed_engine.shutdown().await;
    Ok(())
}

async fn verify_stored_controls_and_reassign(home: &Path, run: &swarm_core::ids::RunId) -> Res<()> {
    let stored_mock = Arc::new(MockDriverExecutor::with_handler(|req| {
        respond(req, &Script::default())
    }));
    let stored_engine = reopen_engine(home, false, stored_mock).await?;
    let view = stored_engine.controls_view(run).await?;
    assert_eq!(
        view.role_models[&RoleId::Builder].model,
        "claude-override-builder"
    );
    assert_eq!(
        view.role_models[&RoleId::Coordinator].model,
        "gemini-override-default"
    );
    assert_eq!(
        view.lens_models[&VerifierLens::BlindJudge].model,
        "gemini-override-judge"
    );

    // Cross-family check on stored reassign_model must see overridden Builder family (Claude).
    let conflict = stored_engine
        .reassign_model(
            run,
            ReassignModelSpec {
                target: ModelTarget::Lens(VerifierLens::DiffReview),
                driver: Some(DriverKind::ClaudeCli),
                provider: "anthropic".to_owned(),
                model: "claude-same-family".to_owned(),
                override_family_rule: false,
                reason: Some("stored conflict check".to_owned()),
                actor: Actor::Owner,
            },
        )
        .await
        .err()
        .ok_or("expected cross-family conflict against overridden Builder family")?;
    assert!(matches!(conflict, EngineError::Conflict(_)), "{conflict:?}");

    // Valid stored reassignment (cross-family from Coordinator's overridden Gemini default)
    // preserves non-reassigned per-run overrides.
    stored_engine
        .reassign_model(
            run,
            ReassignModelSpec {
                target: ModelTarget::Lens(VerifierLens::PlanReview),
                driver: Some(DriverKind::ClaudeCli),
                provider: "anthropic".to_owned(),
                model: "claude-plan-pin".to_owned(),
                override_family_rule: false,
                reason: Some("stored pin".to_owned()),
                actor: Actor::Owner,
            },
        )
        .await?;
    let view_after = stored_engine.controls_view(run).await?;
    assert_eq!(
        view_after.lens_models[&VerifierLens::PlanReview].model,
        "claude-plan-pin"
    );
    assert_eq!(
        view_after.lens_models[&VerifierLens::BlindJudge].model,
        "gemini-override-judge"
    );
    assert_eq!(
        view_after.role_models[&RoleId::Builder].model,
        "claude-override-builder"
    );
    stored_engine.shutdown().await;
    Ok(())
}
