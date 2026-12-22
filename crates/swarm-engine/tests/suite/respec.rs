//! `@coordinator` answers `ReviewRoundsExceeded` with `respec_ticket`: the defective spec is
//! superseded, the worktree goes back to the prior spec commit, both members are told, and
//! the ticket completes against the v2 spec.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use swarm_core::controls::Actor;

use swarm_checks::{FormalCheck, ProjectCheckRegistry};
use swarm_core::scheduler::RunState;
use swarm_core::spec::SpecState;
use swarm_core::ticket::TicketState;
use swarm_core::types::{Rigour, RoleId, UsageMetrics};
use swarm_drivers::MockDriverExecutor;
use swarm_engine::EngineManager;

use crate::common::{
    Harness, Res, Script, WAIT, commit_all, engine_options, git, respond, spec, write,
};

#[path = "fence_expansion.rs"]
mod fence_expansion;

fn init_respec_repo(tmp: &Path, jig: &str) -> Res<(PathBuf, PathBuf, PathBuf)> {
    let repo = tmp.join("repo");
    let home = tmp.join("hub");
    std::fs::create_dir_all(&repo)?;
    git(&repo, &["init", "-q", "-b", "main"])?;
    for (k, v) in [
        ("user.name", "Owner"),
        ("user.email", "owner@example.com"),
        ("commit.gpgsign", "false"),
    ] {
        git(&repo, &["config", k, v])?;
    }
    write(&repo, ".swarm.toml", "[project]\njigs = [\"sh\"]\n")?;
    write(&repo, ".swarm/jigs/sh/check", jig)?;
    write(&repo, ".swarm/formal/check", "#!/bin/sh\nexit 0\n")?;
    write(&repo, "src/base.txt", "base\n")?;
    commit_all(&repo, "initial")?;
    let cfg = home.join("owner-config.toml");
    write(
        &home,
        "owner-config.toml",
        "[sandbox]\nmode = \"off\"\n\n\
         [models.default]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"claude-sonnet\"\n\n\
         [models.roles.verifier]\ndriver = \"acp\"\nprovider = \"antigravity\"\nmodel = \"gemini-pro\"\n",
    )?;
    Ok((repo, home, cfg))
}

/// A file outside every ticket's fence, so the build trips `FenceExpansionRequested`.
fn stray(req: &swarm_core::ports::TurnRequest) -> Result<(), swarm_drivers::DriverError> {
    std::fs::write(Path::new(&req.workspace_path).join("stray.txt"), "stray\n")
        .map_err(|e| swarm_drivers::DriverError::Protocol(e.to_string()))
}

const REASON: &str = "locked stub cannot be overridden";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn respec_ticket_resets_the_worktree_and_completes_on_a_new_spec() -> Res<()> {
    let script = Script {
        respec_reason: Some(REASON),
        ..Script::default()
    };
    let views = std::sync::Arc::clone(&script.spec_views);
    let h = Harness::new(true, script).await?;
    let goal = "tickets: t1";
    let run = h
        .engine
        .launch_run(
            spec(&h.repo_entry.id, "respec", goal, Rigour::Formal, None),
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );

    let seen = views.lock().map_err(|e| e.to_string())?.clone();
    assert_eq!(
        seen,
        vec![(false, false), (true, false)],
        "the respec turn sees the prior spec file but no builder edits"
    );
    let snap = h.engine.snapshot(&run).await?;
    let states: Vec<SpecState> = snap.specs.iter().map(|s| s.state).collect();
    assert_eq!(states, vec![SpecState::Superseded, SpecState::Locked]);
    let coordinator = h.requests_of(RoleId::Coordinator);
    let woken = coordinator
        .iter()
        .find(|r| r.prompt.contains("review_rounds_exceeded"))
        .ok_or("the exception never woke @coordinator")?;
    for told in ["## Last rejection\n~~~~~\n", "respec_ticket`): tests/t1.sh"] {
        assert!(woken.prompt.contains(told), "{told}: {}", woken.prompt);
    }

    let spec_board = h.engine.list_messages(&run, Some("spec-t1"), None).await?;
    assert!(
        spec_board
            .iter()
            .any(|m| m.body == format!("respec requested: {REASON}")),
        "{spec_board:?}"
    );
    let build_board = h.engine.list_messages(&run, Some("build-t1"), None).await?;
    assert!(
        build_board
            .iter()
            .any(|m| m.body.contains("ticket 't1' was re-specced")),
        "{build_board:?}"
    );

    let builder = h.requests_of(RoleId::Builder);
    let last = builder.last().ok_or("no builder turn")?;
    assert!(last.prompt.contains("was re-specced"), "{}", last.prompt);
    let head = snap.run_root_head.ok_or("no run-root head")?;
    let merged_spec = git(&h.repo, &["show", &format!("{head}:tests/t1.sh")])?;
    assert!(merged_spec.starts_with("# v2"), "{merged_spec}");
    let built = git(&h.repo, &["show", &format!("{head}:src/t1.txt")])?;
    assert_eq!(built, "done-t1");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn respec_from_building_after_real_builder_commit_discards_builder_code() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, home, cfg) = init_respec_repo(tmp.path(), "#!/bin/sh\nexit 0\n")?;
    let script = Script::default();
    let views = Arc::clone(&script.spec_views);
    let respecced = Arc::new(AtomicBool::new(false));
    let mock = Arc::new(MockDriverExecutor::with_handler(move |req| {
        // Until the respec, build-t1 commits real code plus a stray file outside its fence.
        if req.member.as_str() == "build-t1" && !respecced.load(Ordering::SeqCst) {
            stray(req)?;
        }
        if req.role == RoleId::Coordinator && req.prompt.contains("fence_expansion_requested") {
            respecced.store(true, Ordering::SeqCst);
            let text = serde_json::json!({
                "action": "respec_ticket",
                "ticket_id": "t1",
                "reason": REASON,
            })
            .to_string();
            return Ok(MockDriverExecutor::completed(
                "sess-coordinator",
                &text,
                UsageMetrics::default(),
            ));
        }
        respond(req, &script)
    }));
    let mut checks = ProjectCheckRegistry::new();
    checks.register(Arc::new(FormalCheck::default()))?;
    let engine =
        EngineManager::open(engine_options(&home, &cfg), Arc::clone(&mock) as _, checks).await?;
    let repo_entry = engine.register_repo(&repo, None).await?;
    let run = engine
        .launch_run(
            spec(
                &repo_entry.id,
                "respec-from-building",
                "tickets: t1",
                Rigour::Formal,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(engine.wait_for_run(&run, WAIT).await?, RunState::Completed);

    let seen = views.lock().map_err(|e| e.to_string())?.clone();
    assert_eq!(
        seen,
        vec![(false, false), (true, false)],
        "worktree reset discarded the real builder commit's src/t1.txt"
    );
    let snap = engine.snapshot(&run).await?;
    let states: Vec<SpecState> = snap.specs.iter().map(|s| s.state).collect();
    assert_eq!(states, vec![SpecState::Superseded, SpecState::Locked]);
    engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn respec_ticket_while_builder_is_mid_turn_is_rejected_before_mutating_state() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, home, cfg) = init_respec_repo(tmp.path(), "#!/bin/sh\nexit 0\n")?;
    let t2_building = Arc::new(AtomicBool::new(false));
    let release_t2 = Arc::new(AtomicBool::new(false));
    let t2_in = Arc::clone(&t2_building);
    let t2_out = Arc::clone(&release_t2);
    let script = Script::default();
    let mock = Arc::new(MockDriverExecutor::with_handler(move |req| {
        if req.role == RoleId::Builder && req.member.as_str() == "build-t2" {
            t2_in.store(true, Ordering::SeqCst);
            let start = Instant::now();
            while !t2_out.load(Ordering::SeqCst) && start.elapsed() < Duration::from_secs(15) {
                std::thread::sleep(Duration::from_millis(10));
            }
            return respond(req, &script);
        }
        if req.role == RoleId::Builder && req.member.as_str() == "build-t1" {
            let start = Instant::now();
            while !t2_in.load(Ordering::SeqCst) && start.elapsed() < Duration::from_secs(15) {
                std::thread::sleep(Duration::from_millis(10));
            }
            stray(req)?;
            return respond(req, &script);
        }
        if req.role == RoleId::Coordinator && req.prompt.contains("fence_expansion_requested") {
            let text =
                r#"{"action":"respec_ticket","ticket_id":"t2","reason":"mid-turn conflict"}"#;
            return Ok(MockDriverExecutor::completed(
                "sess-coordinator",
                text,
                UsageMetrics::default(),
            ));
        }
        respond(req, &script)
    }));
    let mut checks = ProjectCheckRegistry::new();
    checks.register(Arc::new(FormalCheck::default()))?;
    let engine =
        EngineManager::open(engine_options(&home, &cfg), Arc::clone(&mock) as _, checks).await?;
    let repo_entry = engine.register_repo(&repo, None).await?;
    let run = engine
        .launch_run(
            spec(
                &repo_entry.id,
                "busy-respec",
                "tickets: t1 t2",
                Rigour::Formal,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(engine.wait_for_run(&run, WAIT).await?, RunState::Paused);
    release_t2.store(true, Ordering::SeqCst);

    let snap = engine.snapshot(&run).await?;
    let t2 = snap
        .tickets
        .iter()
        .find(|t| t.id.as_str() == "t2")
        .ok_or("missing t2")?;
    assert_eq!(
        t2.state,
        TicketState::Building,
        "scheduler state must not advance when respec is rejected"
    );
    let t2_specs: Vec<SpecState> = snap
        .specs
        .iter()
        .filter(|s| s.ticket_id.as_str() == "t2")
        .map(|s| s.state)
        .collect();
    assert_eq!(
        t2_specs,
        vec![SpecState::Locked],
        "t2's locked spec must not be superseded while build-t2 is mid-turn"
    );
    let owner_board = engine.list_messages(&run, Some("owner"), None).await?;
    assert!(
        owner_board
            .iter()
            .any(|m| m.body.contains("ticket 't2' is busy")),
        "expected busy conflict on owner board, got {owner_board:?}"
    );
    engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spec_review_tracks_reviewed_files_and_follows_up_missing_files() -> Res<()> {
    use std::sync::atomic::AtomicUsize;
    use swarm_core::types::VerifierLens;

    let calls = Arc::new(AtomicUsize::new(0));
    let sr_c = Arc::clone(&calls);
    let script = Script::default();
    let handler = move |req: &swarm_core::ports::TurnRequest| {
        if req.role == RoleId::Verifier && req.lens == Some(VerifierLens::SpecReview) {
            let reviewed = if sr_c.fetch_add(1, Ordering::SeqCst) == 0 {
                Vec::new()
            } else {
                assert!(req.prompt.contains("follow-up for unreviewed files"));
                crate::common::manifest_review_files(&req.prompt)
            };
            return Ok(crate::support::ok_json(
                "sess-specrev",
                &serde_json::json!({
                    "correctness": "pass", "simplicity": "pass", "scope_fit": "pass",
                    "reviewed_files": reviewed,
                }),
            ));
        }
        respond(req, &script)
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "spec-cov",
                "tickets: s1",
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
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let turns = h.engine.list_turn_usage(&run, false).await?;
    let spec_turns: Vec<_> = turns
        .iter()
        .filter(|t| t.member.as_str().starts_with("specrev-"))
        .collect();
    assert_eq!(spec_turns.len(), 2);
    let last_cov = spec_turns[1]
        .review_coverage
        .as_ref()
        .ok_or("missing cov")?;
    assert!(last_cov.is_complete() && last_cov.reviewed_files.iter().any(|p| p == "tests/s1.sh"));
    h.engine.shutdown().await;
    Ok(())
}

/// A badly formatted spec test goes back to its author before it is locked: afterwards only the
/// builder's fast check would see it, and the builder may not edit it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_style_error_in_a_spec_test_is_fixed_by_its_author_before_the_lock() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, home, cfg) = init_respec_repo(tmp.path(), "#!/bin/sh\nexit 0\n")?;
    write(&repo, ".swarm.toml", "[project]\njigs = [\"rust\"]\n")?;
    write(
        &repo,
        "Cargo.toml",
        "[package]\nname = \"styled\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )?;
    write(&repo, "src/lib.rs", "//! Styled.\n")?;
    write(&repo, ".gitignore", "target\nCargo.lock\n")?;
    commit_all(&repo, "crate")?;

    let script = Script::default();
    let mock = Arc::new(MockDriverExecutor::with_handler(move |req| {
        let mut out = respond(req, &script)?;
        if req.role == RoleId::SpecAuthor {
            let told = req.prompt.contains("fix the style errors");
            let body = if told {
                "#[test]\nfn t1() {\n    assert_eq!(styled::t1(), 1);\n}\n"
            } else {
                "#[test]\nfn t1( ){\n    assert_eq!(styled::t1(), 1);\n}\n"
            };
            write(Path::new(&req.workspace_path), "src/t1.rs", body)
                .map_err(|e| swarm_drivers::DriverError::Protocol(e.to_string()))?;
            out.final_text = out
                .final_text
                .replace("\"tests/t1.sh\"]", "\"tests/t1.sh\",\"src/t1.rs\"]");
        }
        Ok(out)
    }));
    let mut checks = ProjectCheckRegistry::new();
    checks.register(Arc::new(FormalCheck::default()))?;
    let engine =
        EngineManager::open(engine_options(&home, &cfg), Arc::clone(&mock) as _, checks).await?;
    let entry = engine.register_repo(&repo, None).await?;
    let launch = spec(&entry.id, "style", "tickets: t1", Rigour::Formal, None);
    let run = engine.launch_run(launch, Actor::Owner).await?;
    assert_eq!(engine.wait_for_run(&run, WAIT).await?, RunState::Completed);

    let snap = engine.snapshot(&run).await?;
    let states: Vec<SpecState> = snap.specs.iter().map(|s| s.state).collect();
    assert_eq!(states, vec![SpecState::Superseded, SpecState::Locked]);
    engine.shutdown().await;
    Ok(())
}
