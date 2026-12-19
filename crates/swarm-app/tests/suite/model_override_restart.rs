//! Integration tests for restart persistence of `models_override` and live
//! `Member > Lens > Role` routing precedence across `AppService`.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use serde_json::json;
use swarm_core::controls::Actor;
use swarm_core::ids::{MemberName, RunId};
use swarm_core::scheduler::RunState;
use swarm_core::types::{RoleId, VerifierLens};

use crate::common::{Res, wait_snapshot, write};
use crate::model_overrides::{ModelHub, open_service};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restart_persists_models_override_and_honors_member_lens_role_precedence() -> Res<()> {
    let h = ModelHub::new().await?;
    h.hold.store(true, Ordering::SeqCst);
    let custom_cmd = vec!["/custom/builder-bin".to_owned(), "--mode=fast".to_owned()];
    let (st, launched) = h
        .post(
            "/api/runs",
            json!({
                "repo_id": h.repo_id,
                "goal": "persist and precedence",
                "rigour": "standard",
                "models": {
                    "default": {
                        "driver": "acp",
                        "provider": "antigravity",
                        "model": "gemini-default"
                    },
                    "roles": {
                        "builder": {
                            "driver": "claude_cli",
                            "provider": "anthropic",
                            "model": "claude-override-builder",
                            "command": custom_cmd
                        },
                        "verifier": {
                            "driver": "acp",
                            "provider": "antigravity",
                            "model": "gemini-role"
                        }
                    },
                    "lenses": {
                        "blind_judge": {
                            "driver": "acp",
                            "provider": "antigravity",
                            "model": "gemini-lens"
                        }
                    }
                }
            }),
            None,
        )
        .await?;
    assert_eq!(st, StatusCode::OK, "{launched}");
    let run = launched["run_id"].as_str().ok_or("no run_id")?.to_owned();
    let run_id = RunId::parse(&run)?;
    h.pause_after_kickoff(&run, Actor::Owner).await?;

    // Pin Member(judge-1-1) above Lens(blind_judge) above Role(verifier).
    let (st, _) = h
        .post(
            &format!("/api/runs/{run}/models/reassign"),
            json!({
                "target": { "kind": "member", "name": "judge-1-1" },
                "driver": "claude_cli",
                "provider": "anthropic",
                "model": "claude-member-j1"
            }),
            None,
        )
        .await?;
    assert_eq!(st, StatusCode::OK);
    h.shutdown().await;

    // Break base owner-config.toml to prove restart reads snapshot.models_override.
    write(
        &h.home,
        "owner-config.toml",
        "[sandbox]\nmode = \"off\"\n\n\
[models.default]\ndriver = \"pi_rpc\"\nprovider = \"anthropic\"\nmodel = \"unavailable\"\n",
    )?;
    let reqs2 = Arc::new(Mutex::new(Vec::new()));
    let svc2 = open_service(
        &h.home,
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        Arc::clone(&reqs2),
        true,
    )
    .await?;
    let pre = svc2.run_snapshot(&run_id).await?;
    assert_persisted_controls(&pre)?;

    svc2.resume_run(&run_id, Actor::Owner).await?;
    let done = wait_snapshot(&svc2, &run_id, |s| s.state.is_terminal()).await?;
    assert_eq!(done.snapshot.state, RunState::Completed);

    let log = reqs2.lock().map(|g| g.clone()).unwrap_or_default();
    assert_precedence_turns(&log, &custom_cmd)?;
    svc2.shutdown().await;
    Ok(())
}

fn assert_persisted_controls(pre: &swarm_app::RunSnapshotResponse) -> Res<()> {
    assert!(pre.snapshot.models_override.is_some());
    assert_eq!(
        pre.controls.role_models[&RoleId::Builder].model,
        "claude-override-builder"
    );
    assert_eq!(
        pre.controls.lens_models[&VerifierLens::BlindJudge].model,
        "gemini-lens"
    );
    assert_eq!(
        pre.controls.lens_models[&VerifierLens::DiffReview].model,
        "gemini-role"
    );
    assert_eq!(
        pre.controls
            .member_models
            .get(&MemberName::parse("judge-1-1")?)
            .map(|m| m.model.as_str()),
        Some("claude-member-j1")
    );
    Ok(())
}

fn assert_precedence_turns(
    log: &[swarm_core::ports::TurnRequest],
    custom_cmd: &[String],
) -> Res<()> {
    let builder = log
        .iter()
        .find(|r| r.role == RoleId::Builder)
        .ok_or("no builder turn")?;
    assert_eq!(builder.model, "claude-override-builder");
    assert_eq!(builder.command.as_deref(), Some(custom_cmd));
    let j1 = log
        .iter()
        .find(|r| r.member.as_str() == "judge-1-1")
        .ok_or("no judge-1-1")?;
    assert_eq!(
        j1.model, "claude-member-j1",
        "Member must beat Lens and Role"
    );
    let j2 = log
        .iter()
        .find(|r| r.member.as_str() == "judge-1-2")
        .ok_or("no judge-1-2")?;
    assert_eq!(j2.model, "gemini-lens", "Lens must beat Role");
    if let Some(diff) = log
        .iter()
        .find(|r| r.lens == Some(VerifierLens::DiffReview))
    {
        assert_eq!(
            diff.model, "gemini-role",
            "unpinned lens falls back to Role"
        );
    }
    Ok(())
}
