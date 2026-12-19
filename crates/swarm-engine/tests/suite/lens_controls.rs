//! Integration tests for `ModelTarget::Lens` reassignment, blind-target checks,
//! `RunControlsView.lens_models` population, cross-family rules, and live
//! `Member > Lens > Role` routing precedence.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use swarm_checks::ProjectCheckRegistry;
use swarm_core::controls::Actor::Owner;
use swarm_core::controls::ModelTarget;
use swarm_core::ids::MemberName;
use swarm_core::ports::{DriverKind, TurnOutcome, TurnRequest};
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, RoleId, VerifierLens};
use swarm_engine::ReassignModelSpec;

use crate::common::{Harness, Res, Script, WAIT, respond, spec};
use crate::support::{ReleaseOnDrop, approve_card, quota, wait_env_card};

fn owner_reassign(
    target: ModelTarget,
    driver: DriverKind,
    provider: &str,
    model: &str,
    override_family_rule: bool,
) -> ReassignModelSpec {
    ReassignModelSpec {
        target,
        driver: Some(driver),
        provider: provider.to_owned(),
        model: model.to_owned(),
        override_family_rule,
        reason: Some("lens controls test".to_owned()),
        actor: Owner,
    }
}

async fn assign(
    h: &Harness,
    run: &swarm_core::ids::RunId,
    target: ModelTarget,
    driver: DriverKind,
    provider: &str,
    model: &str,
) -> Result<swarm_core::controls::ModelReassignment, swarm_engine::EngineError> {
    h.engine
        .reassign_model(run, owner_reassign(target, driver, provider, model, false))
        .await
}

async fn paused_three_driver_run() -> Res<(Harness, swarm_core::ids::RunId)> {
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
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |opts| {
        opts.available_drivers = Some(vec![
            DriverKind::ClaudeCli,
            DriverKind::Acp,
            DriverKind::CodexCli,
        ]);
    })
    .await?;
    let goal = spec(
        &h.repo_entry.id,
        "lens-blind",
        "tickets: l1",
        Rigour::Standard,
        None,
    );
    let run = h.engine.launch_run(goal, Owner).await?;
    h.wait_until(&run, |_| entered.load(Ordering::SeqCst))
        .await?;
    h.engine.pause_run(&run, Owner).await?;
    release.store(true, Ordering::SeqCst);
    h.wait_until(&run, |s| s.state == RunState::Paused).await?;
    Ok((h, run))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn blind_target_and_controls_view_cover_all_five_lenses() -> Res<()> {
    let (h, run) = paused_three_driver_run().await?;

    // BlindJudge lens refuses CodexCli (no shell-free tool mode).
    let blind_err = assign(
        &h,
        &run,
        ModelTarget::Lens(VerifierLens::BlindJudge),
        DriverKind::CodexCli,
        "openai",
        "gpt-5.4",
    )
    .await
    .err()
    .ok_or("expected BlindJudge CodexCli rejection")?;
    assert!(
        blind_err.to_string().contains("no shell-free tool mode"),
        "{blind_err}"
    );

    // Cross-family check refuses DiffReview matching Builder/Claude on Standard.
    let diff_err = assign(
        &h,
        &run,
        ModelTarget::Lens(VerifierLens::DiffReview),
        DriverKind::ClaudeCli,
        "anthropic",
        "sonnet",
    )
    .await
    .err()
    .ok_or("expected DiffReview cross-family conflict on Standard")?;
    assert!(diff_err.to_string().contains("cross-family"), "{diff_err}");

    // All non-blind lenses accept CodexCli; TraceAudit also allows matching author family.
    for lens in [
        VerifierLens::PlanReview,
        VerifierLens::SpecReview,
        VerifierLens::DiffReview,
    ] {
        assign(
            &h,
            &run,
            ModelTarget::Lens(lens),
            DriverKind::CodexCli,
            "openai",
            "gpt-5.4",
        )
        .await?;
    }
    assign(
        &h,
        &run,
        ModelTarget::Lens(VerifierLens::TraceAudit),
        DriverKind::ClaudeCli,
        "anthropic",
        "sonnet",
    )
    .await?;

    let view = h.engine.controls_view(&run).await?;
    assert_eq!(view.lens_models.len(), 5);
    for (lens, expected) in [
        (VerifierLens::PlanReview, ("gpt-5.4", true)),
        (VerifierLens::SpecReview, ("gpt-5.4", true)),
        (VerifierLens::DiffReview, ("gpt-5.4", true)),
        (VerifierLens::TraceAudit, ("sonnet", true)),
        (VerifierLens::BlindJudge, ("gemini-pro", false)),
    ] {
        let entry = &view.lens_models[&lens];
        assert_eq!((entry.model.as_str(), entry.reassigned), expected, "{lens}");
    }

    h.engine.cancel_run(&run, Owner).await?;
    h.engine.shutdown().await;
    Ok(())
}

fn j2_quota_handler()
-> impl Fn(&TurnRequest) -> Result<TurnOutcome, swarm_drivers::DriverError> + Send + Sync {
    let failed = Arc::new(AtomicUsize::new(0));
    let script = Script::default();
    move |req: &TurnRequest| {
        if req.member.as_str() == "judge-1-2"
            && req.model == "gemini-pro"
            && failed.fetch_add(1, Ordering::SeqCst) < 2
        {
            return Ok(quota(req));
        }
        respond(req, &script)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_routing_honors_member_over_lens_over_role_for_judge() -> Res<()> {
    let h = Harness::with_handler(
        true,
        ProjectCheckRegistry::new(),
        j2_quota_handler(),
        |_| {},
    )
    .await?;
    let goal = spec(
        &h.repo_entry.id,
        "lens-precedence",
        "tickets: p1",
        Rigour::Standard,
        None,
    );
    let run = h.engine.launch_run(goal, Owner).await?;
    let card = wait_env_card(&h, &run).await?;
    let j1 = MemberName::parse("judge-1-1")?;
    let j2 = MemberName::parse("judge-1-2")?;

    // Pin judge-1-1 to keep cross-family council separation intact without override.
    assign(
        &h,
        &run,
        ModelTarget::Member(j1.clone()),
        DriverKind::ClaudeCli,
        "anthropic",
        "claude-j1",
    )
    .await?;
    assign(
        &h,
        &run,
        ModelTarget::Role(RoleId::Verifier),
        DriverKind::Acp,
        "antigravity",
        "gemini-role",
    )
    .await?;
    assign(
        &h,
        &run,
        ModelTarget::Member(j2.clone()),
        DriverKind::Acp,
        "antigravity",
        "gemini-member",
    )
    .await?;
    // Reassigning Lens(BlindJudge) after Member(judge-1-2) must not override the member pin.
    assign(
        &h,
        &run,
        ModelTarget::Lens(VerifierLens::BlindJudge),
        DriverKind::Acp,
        "antigravity",
        "gemini-lens",
    )
    .await?;

    let view = h.engine.controls_view(&run).await?;
    assert_eq!(view.lens_models.len(), 5);
    assert_eq!(
        view.lens_models[&VerifierLens::BlindJudge].model,
        "gemini-lens"
    );
    assert_eq!(
        view.lens_models[&VerifierLens::DiffReview].model,
        "gemini-role"
    );
    assert_eq!(view.member_models[&j1].model, "claude-j1");
    assert_eq!(view.member_models[&j2].model, "gemini-member");

    approve_card(&h.engine, &run, &card, Some("Approve & Re-run")).await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );

    let last_j2 = h
        .mock
        .requests()
        .into_iter()
        .rev()
        .find(|r| r.member == j2)
        .ok_or("missing judge-1-2 rerun")?;
    assert_eq!(last_j2.model, "gemini-member");

    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_routing_honors_lens_over_role_for_judge() -> Res<()> {
    let h = Harness::with_handler(
        true,
        ProjectCheckRegistry::new(),
        j2_quota_handler(),
        |_| {},
    )
    .await?;
    let goal = spec(
        &h.repo_entry.id,
        "lens-over-role",
        "tickets: p2",
        Rigour::Standard,
        None,
    );
    let run = h.engine.launch_run(goal, Owner).await?;
    let card = wait_env_card(&h, &run).await?;
    let j1 = MemberName::parse("judge-1-1")?;
    let j2 = MemberName::parse("judge-1-2")?;

    assign(
        &h,
        &run,
        ModelTarget::Member(j1),
        DriverKind::ClaudeCli,
        "anthropic",
        "claude-j1",
    )
    .await?;
    // Pin Lens(BlindJudge) before Role(Verifier): Lens must still beat Role for unpinned judge-1-2.
    assign(
        &h,
        &run,
        ModelTarget::Lens(VerifierLens::BlindJudge),
        DriverKind::Acp,
        "antigravity",
        "gemini-lens",
    )
    .await?;
    assign(
        &h,
        &run,
        ModelTarget::Role(RoleId::Verifier),
        DriverKind::Acp,
        "antigravity",
        "gemini-role",
    )
    .await?;

    let view = h.engine.controls_view(&run).await?;
    assert_eq!(view.member_models[&j2].model, "gemini-lens");
    approve_card(&h.engine, &run, &card, Some("Approve & Re-run")).await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );

    let last_j2 = h
        .mock
        .requests()
        .into_iter()
        .rev()
        .find(|r| r.member == j2)
        .ok_or("missing judge-1-2 rerun")?;
    assert_eq!(last_j2.model, "gemini-lens");

    h.engine.shutdown().await;
    Ok(())
}
