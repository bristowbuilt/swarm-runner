//! End-to-end engine drills for `expand_ticket_fence` (`DF-1`).

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use swarm_checks::{FormalCheck, ProjectCheckRegistry};
use swarm_core::controls::Actor;
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, RoleId, UsageMetrics};
use swarm_drivers::MockDriverExecutor;
use swarm_engine::EngineManager;

use super::init_respec_repo;
use crate::common::{Res, Script, WAIT, commit_all, engine_options, git, respond, spec, write};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn expand_ticket_fence_keeps_worktree_and_lands_both_files() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, home, cfg) = init_respec_repo(tmp.path(), "#!/bin/sh\nexit 0\n")?;
    let script = Script::default();
    let expanded = Arc::new(AtomicBool::new(false));
    let expanded_c = Arc::clone(&expanded);
    let mock = Arc::new(MockDriverExecutor::with_handler(move |req| {
        if req.member.as_str() == "build-t1" && !expanded_c.load(Ordering::SeqCst) {
            let ws = Path::new(&req.workspace_path);
            std::fs::write(ws.join("src/seam.rs"), "pub fn seam() {}\n")
                .map_err(|e| swarm_drivers::DriverError::Protocol(e.to_string()))?;
        }
        if req.role == RoleId::Coordinator && req.prompt.contains("fence_expansion_requested") {
            assert!(
                req.prompt.contains("expand_ticket_fence"),
                "prompt should advertise expand_ticket_fence: {}",
                req.prompt
            );
            expanded_c.store(true, Ordering::SeqCst);
            let text = serde_json::json!({
                "action": "expand_ticket_fence",
                "ticket_id": "t1",
                "add_paths": ["src/seam.rs"],
                "reason": "needed compile seam",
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
                "expand-fence-ok",
                "tickets: t1",
                Rigour::Fast,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(engine.wait_for_run(&run, WAIT).await?, RunState::Completed);

    let snap = engine.snapshot(&run).await?;
    let t1 = snap
        .tickets
        .iter()
        .find(|t| t.id.as_str() == "t1")
        .ok_or("missing t1")?;
    assert!(
        t1.owned_paths.iter().any(|p| p == "src/seam.rs"),
        "{:?}",
        t1.owned_paths
    );
    let head = snap.run_root_head.ok_or("missing run_root_head")?;
    assert_eq!(
        git(&repo, &["show", &format!("{head}:src/t1.txt")])?,
        "done-t1"
    );
    assert_eq!(
        git(&repo, &["show", &format!("{head}:src/seam.rs")])?,
        "pub fn seam() {}"
    );
    let board = engine.list_messages(&run, Some("build-t1"), None).await?;
    assert!(
        board.iter().any(|m| m.body.contains("fence expanded")),
        "{board:?}"
    );
    engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn expand_ticket_fence_rejects_frozen_path_and_halts_run() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, home, cfg) = init_respec_repo(tmp.path(), "#!/bin/sh\nexit 0\n")?;
    write(
        &repo,
        ".swarm.toml",
        "[project]\njigs = [\"sh\"]\n\n[planning]\nfrozen_paths = [\"frozen/**\"]\n",
    )?;
    commit_all(&repo, "add frozen_paths")?;

    let script = Script::default();
    let mock = Arc::new(MockDriverExecutor::with_handler(move |req| {
        if req.member.as_str() == "build-t1" {
            let ws = Path::new(&req.workspace_path);
            let frozen_dir = ws.join("frozen");
            std::fs::create_dir_all(&frozen_dir)
                .map_err(|e| swarm_drivers::DriverError::Protocol(e.to_string()))?;
            std::fs::write(frozen_dir.join("x.rs"), "blocked\n")
                .map_err(|e| swarm_drivers::DriverError::Protocol(e.to_string()))?;
        }
        if req.role == RoleId::Coordinator && req.prompt.contains("fence_expansion_requested") {
            let text = serde_json::json!({
                "action": "expand_ticket_fence",
                "ticket_id": "t1",
                "add_paths": ["frozen/x.rs"],
                "reason": "attempting frozen path",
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
                "expand-fence-frozen",
                "tickets: t1",
                Rigour::Fast,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(engine.wait_for_run(&run, WAIT).await?, RunState::Paused);

    let snap = engine.snapshot(&run).await?;
    let t1 = snap
        .tickets
        .iter()
        .find(|t| t.id.as_str() == "t1")
        .ok_or("missing t1")?;
    assert!(
        t1.owned_paths.iter().all(|p| !p.contains("frozen")),
        "frozen path must never be added: {:?}",
        t1.owned_paths
    );
    let owner_board = engine.list_messages(&run, Some("owner"), None).await?;
    assert!(
        owner_board.iter().any(|m| m.body.contains("frozen_paths")),
        "expected frozen_paths rejection on owner board: {owner_board:?}"
    );
    engine.shutdown().await;
    Ok(())
}
