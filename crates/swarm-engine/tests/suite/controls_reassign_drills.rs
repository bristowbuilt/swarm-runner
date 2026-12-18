//! Real-path engine drills for runtime model reassignment rules (real git, SQLite stores,
//! checks, and run loop): symmetric author/verifier checks, pre-council judge pins, and
//! `ModelTarget::Role(Verifier)` updating active council `expected_judges` and controls view.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use swarm_core::controls::Actor;

use swarm_checks::ProjectCheckRegistry;
use swarm_core::controls::ModelTarget;
use swarm_core::ids::MemberName;
use swarm_core::ports::{DriverKind, TurnRequest};
use swarm_core::scheduler::RunState;
use swarm_core::types::{ModelFamily, Rigour, RoleId};
use swarm_engine::{DecisionResolution, ReassignModelSpec};

use crate::common::{Harness, Res, Script, WAIT, respond, spec};
use crate::controls_drills::{jig, quota, wait_env_card};

struct ReleaseOnDrop(Arc<AtomicBool>);
impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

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
        reason: override_family_rule.then(|| "owner override".to_owned()),
        actor: Actor::Owner,
    }
}

async fn assert_symmetric_and_pre_council_rules(
    h: &Harness,
    run: &swarm_core::ids::RunId,
) -> Res<()> {
    let plan_rev = ModelTarget::Member(MemberName::parse("plan-review")?);
    let coord = ModelTarget::Member(MemberName::parse("coordinator")?);
    let j2 = ModelTarget::Member(MemberName::parse("judge-1-2")?);
    h.engine
        .reassign_model(
            run,
            owner_reassign(
                plan_rev,
                DriverKind::Acp,
                "antigravity",
                "gemini-2.5-flash",
                false,
            ),
        )
        .await?;
    let err = h
        .engine
        .reassign_model(
            run,
            owner_reassign(
                coord,
                DriverKind::Acp,
                "antigravity",
                "gemini-2.5-flash",
                false,
            ),
        )
        .await
        .err()
        .ok_or("expected symmetric author/verifier refusal")?;
    assert!(
        err.to_string()
            .contains("cross-family author/verifier rule"),
        "{err}"
    );
    let err = h
        .engine
        .reassign_model(
            run,
            owner_reassign(
                j2.clone(),
                DriverKind::ClaudeCli,
                "anthropic",
                "claude-opus",
                false,
            ),
        )
        .await
        .err()
        .ok_or("expected pre-council judge family conflict")?;
    assert!(
        err.to_string().contains("cross-family council judge rule"),
        "{err}"
    );
    let pre = h
        .engine
        .reassign_model(
            run,
            owner_reassign(j2, DriverKind::ClaudeCli, "anthropic", "claude-opus", true),
        )
        .await?;
    assert!(pre.family_rule_override.is_some());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reassign_validates_symmetric_authors_pre_council_judges_and_verifier_role() -> Res<()> {
    let dir = tempfile::tempdir()?;
    let hold_build = Arc::new(AtomicBool::new(false));
    let _release = ReleaseOnDrop(Arc::clone(&hold_build));
    let build_entered = Arc::new(AtomicBool::new(false));
    let (hold_c, entered_c) = (Arc::clone(&hold_build), Arc::clone(&build_entered));
    let j2_failed = Arc::new(AtomicUsize::new(0));
    let j2_c = Arc::clone(&j2_failed);
    let script = Script::default();
    let handler = move |req: &TurnRequest| {
        if req.member.as_str() == "build-t1" {
            entered_c.store(true, Ordering::SeqCst);
            tokio::task::block_in_place(|| {
                while !hold_c.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(20));
                }
            });
        }
        if req.member.as_str() == "judge-1-2"
            && req.model == "claude-opus"
            && j2_c.fetch_add(1, Ordering::SeqCst) < 2
        {
            return Ok(quota(req));
        }
        respond(req, &script)
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    jig(&h, dir.path(), "exit 0\n")?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "reassign-sym",
                "tickets: t1",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    h.wait_until(&run, |_| build_entered.load(Ordering::SeqCst))
        .await?;

    assert_symmetric_and_pre_council_rules(&h, &run).await?;
    hold_build.store(true, Ordering::SeqCst);

    let card = wait_env_card(&h, &run).await?;
    assert!(
        card.title.contains("@judge-1-2") && card.title.contains("claude-opus"),
        "{}",
        card.title
    );
    let j2 = ModelTarget::Member(MemberName::parse("judge-1-2")?);
    h.engine
        .reassign_model(
            &run,
            owner_reassign(
                j2,
                DriverKind::ClaudeCli,
                "anthropic",
                "claude-sonnet",
                true,
            ),
        )
        .await?;
    h.engine
        .resolve_decision(
            &run,
            &card.id,
            DecisionResolution {
                approved: true,
                choice: Some("Approve & Re-run".to_owned()),
                ..DecisionResolution::default()
            },
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    let round = h.engine.snapshot(&run).await?.council.ok_or("no council")?;
    assert!(
        round
            .expected_judges
            .iter()
            .all(|(_, f)| *f == ModelFamily::Claude),
        "{:?}",
        round.expected_judges
    );
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn verifier_role_reassignment_with_override_updates_expected_judges_and_completes() -> Res<()>
{
    let failed = Arc::new(AtomicUsize::new(0));
    let script = Script::default();
    let handler = move |req: &TurnRequest| {
        if req.member.as_str() == "judge-1-2"
            && req.model == "gemini-pro"
            && failed.fetch_add(1, Ordering::SeqCst) < 2
        {
            return Ok(quota(req));
        }
        respond(req, &script)
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "role-verifier",
                "tickets: v1",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    let card = wait_env_card(&h, &run).await?;
    assert!(card.title.contains("@judge-1-2"), "{}", card.title);

    // Without override, Role(Verifier) -> Claude collides judges and must be refused.
    let err = h
        .engine
        .reassign_model(
            &run,
            ReassignModelSpec {
                target: ModelTarget::Role(RoleId::Verifier),
                driver: Some(DriverKind::ClaudeCli),
                provider: "anthropic".to_owned(),
                model: "claude-sonnet".to_owned(),
                override_family_rule: false,
                reason: None,
                actor: Actor::Owner,
            },
        )
        .await
        .err()
        .ok_or("expected Role(Verifier) council judge refusal without override")?;
    assert!(
        err.to_string().contains("cross-family council judge rule"),
        "{err}"
    );

    // With owner override, Role(Verifier) -> Claude updates round.expected_judges AND
    // controls_view, and judge-1-2 runs on claude-sonnet and submits without RoleConflict!
    h.engine
        .reassign_model(
            &run,
            ReassignModelSpec {
                target: ModelTarget::Role(RoleId::Verifier),
                driver: Some(DriverKind::ClaudeCli),
                provider: "anthropic".to_owned(),
                model: "claude-sonnet".to_owned(),
                override_family_rule: true,
                reason: Some("gemini down".to_owned()),
                actor: Actor::Owner,
            },
        )
        .await?;
    let controls = h.engine.controls_view(&run).await?;
    assert_eq!(
        controls
            .member_models
            .get(&MemberName::parse("judge-1-2")?)
            .map(|e| e.model.as_str()),
        Some("claude-sonnet")
    );
    h.engine
        .resolve_decision(
            &run,
            &card.id,
            DecisionResolution {
                approved: true,
                choice: Some("Approve & Re-run".to_owned()),
                ..DecisionResolution::default()
            },
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    let last_j2 = h
        .mock
        .requests()
        .into_iter()
        .rev()
        .find(|r| r.member.as_str() == "judge-1-2")
        .ok_or("missing judge-1-2 rerun")?;
    assert_eq!(last_j2.model, "claude-sonnet");
    h.engine.shutdown().await;
    Ok(())
}
