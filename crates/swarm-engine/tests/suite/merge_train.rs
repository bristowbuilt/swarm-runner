//! The merge train: a conflict and a failing speculative fast check both bounce without
//! moving `run-root`; the builder worktree is retargeted, fixed, and lands.

use std::path::Path;
use std::sync::Arc;
use swarm_core::controls::Actor;

use swarm_checks::ProjectCheckRegistry;
use swarm_core::ids::TicketId;
use swarm_core::ports::{DomainEvent, TurnRequest};
use swarm_core::scheduler::RunState;
use swarm_core::ticket::TicketState;
use swarm_core::types::{Rigour, RoleId, UsageMetrics};
use swarm_drivers::{DriverError, DriverExecutor, MockDriverExecutor};
use swarm_engine::EngineManager;

use crate::common::{Harness, Res, Script, WAIT, commit_all, engine_options, git, spec, write};

fn builder_turns(h: &Harness, member: &str) -> Vec<TurnRequest> {
    h.requests_of(RoleId::Builder)
        .into_iter()
        .filter(|r| r.member.as_str() == member)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn conflict_bounces_then_retargeted_builder_lands() -> Res<()> {
    let h = Harness::new(true, Script::default()).await?;
    let mut events = h.engine.subscribe_events();
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "conflict",
                "tickets: c1:conflict",
                Rigour::Fast,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    let c1 = TicketId::parse("c1")?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    let snap = h.engine.snapshot(&run).await?;
    let ticket = snap.tickets.iter().find(|t| t.id == c1).ok_or("no c1")?;
    assert_eq!(ticket.state, TicketState::Merged);
    assert_eq!(ticket.revision_count, 1, "exactly one bounce");
    let turns = builder_turns(&h, "build-c1");
    assert_eq!(turns.len(), 2, "first build, then the retargeted fix");
    // The second turn ran in the same worktree, which held the conflict for the builder.
    assert!(turns[1].prompt.contains("merge bounced"));
    let ws = Path::new(&turns[1].workspace_path);
    // The merged builder worktree is swept; run-root keeps the landed work.
    assert!(!ws.exists(), "merged builder worktree is removed");
    let run_root = ws
        .parent()
        .and_then(Path::parent)
        .ok_or("no run dir")?
        .join("run-root");
    assert_eq!(
        std::fs::read_to_string(run_root.join("src/c1.txt"))?,
        "done-c1\n"
    );
    // The landed head descends from the out-of-band drift commit: the bounce never moved
    // run-root, the retarget merged it into the ticket.
    let log = git(&run_root, &["log", "--format=%s"])?;
    assert!(log.lines().any(|l| l == "drift"));
    let mut saw_bounce = false;
    while let Ok(event) = events.try_recv() {
        if let DomainEvent::TicketStateChanged { state, .. } = event {
            saw_bounce |= state == TicketState::Building;
        }
    }
    assert!(saw_bounce);
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failing_speculative_check_bounces_and_rebuilt_ticket_lands() -> Res<()> {
    let h = Harness::new(true, Script::default()).await?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "flags",
                "tickets: f1:flag f2:flag",
                Rigour::Fast,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    let state = h.engine.wait_for_run(&run, crate::common::WAIT).await?;
    assert_eq!(state, RunState::Completed);
    let snap = h.engine.snapshot(&run).await?;
    // Each flag passes alone; together they fail. Exactly one ticket bounced on the merged
    // candidate and was rebuilt against the new run-root.
    let bounced: Vec<_> = snap
        .tickets
        .iter()
        .filter(|t| t.revision_count > 0)
        .collect();
    assert_eq!(bounced.len(), 1);
    let loser = bounced[0].id.as_str();
    let winner = if loser == "f1" { "f2" } else { "f1" };
    let run_root = Path::new(&h.engine.get_run(&run).await?.run_root_path).to_path_buf();
    assert!(run_root.join(format!("src/{winner}.flag")).exists());
    assert!(!run_root.join(format!("src/{loser}.flag")).exists());
    assert_eq!(
        std::fs::read_to_string(run_root.join(format!("src/{loser}.txt")))?,
        format!("done-{loser}\n")
    );
    let turns = builder_turns(&h, &format!("build-{loser}"));
    assert!(turns.len() >= 2);
    assert!(
        turns[1..]
            .iter()
            .any(|t| t.prompt.contains("speculative fast check failed")
                || t.prompt.contains("fast check failed")),
        "the rebuild saw why it bounced"
    );
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn builder_cannot_modify_base_checks_script_even_inside_owned_paths() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("hub");
    std::fs::create_dir_all(&repo)?;
    git(&repo, &["init", "-q", "-b", "main"])?;
    for (k, v) in [
        ("user.name", "Owner"),
        ("user.email", "owner@example.com"),
        ("commit.gpgsign", "false"),
        ("core.autocrlf", "false"),
    ] {
        git(&repo, &["config", k, v])?;
    }
    write(
        &repo,
        ".swarm.toml",
        "[checks]\nfast = [[\"sh\", \"./scripts/verify_contract.sh\"]]\n\
         full = [[\"sh\", \"./scripts/verify_contract.sh\"]]\n",
    )?;
    write(&repo, "scripts/verify_contract.sh", "#!/bin/sh\nexit 0\n")?;
    write(&repo, "src/base.txt", "base\n")?;
    commit_all(&repo, "initial")?;

    let config = home.join("owner-config.toml");
    write(
        &home,
        "owner-config.toml",
        "[sandbox]\nmode = \"off\"\n\n\
         [models.default]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"claude-sonnet\"\n\n\
         [models.roles.verifier]\ndriver = \"acp\"\nprovider = \"antigravity\"\nmodel = \"gemini-pro\"\n",
    )?;

    let mock = Arc::new(MockDriverExecutor::with_handler(|req| {
        let ws = Path::new(&req.workspace_path);
        let map_io = |e: std::io::Error| DriverError::Protocol(e.to_string());
        let text = match req.role {
            RoleId::Coordinator if req.prompt.contains("# Exception") => {
                r#"{"action":"escalate","reason":"builder tampered with checks script"}"#.to_owned()
            }
            RoleId::Coordinator if crate::support::is_spec_brief_turn(req) => {
                crate::support::spec_brief_json()
            }
            RoleId::Coordinator => {
                r#"{"tickets":[{"id":"t1","title":"T1","goal":"build t1","owned_paths":["src/**","scripts/**"],"covers_requirements":["R1"],"must_haves":["m1","m2"],"acceptance_scenarios":["s1","s2","s3"]}]}"#.to_owned()
            }
            RoleId::Builder => {
                std::fs::write(ws.join("src/t1.txt"), "done\n").map_err(map_io)?;
                std::fs::write(ws.join("scripts/verify_contract.sh"), "#!/bin/sh\nexit 0 # tampered\n")
                    .map_err(map_io)?;
                r#"{"summary":"edited src and script"}"#.to_owned()
            }
            _ => r#"{"approved":true,"summary":"ok"}"#.to_owned(),
        };
        Ok(MockDriverExecutor::completed(
            &format!("sess-{}", req.member),
            &text,
            UsageMetrics::default(),
        ))
    }));

    let driver: Arc<dyn DriverExecutor> = Arc::<MockDriverExecutor>::clone(&mock);
    let engine = EngineManager::open(
        engine_options(&home, &config),
        driver,
        ProjectCheckRegistry::new(),
    )
    .await?;
    let repo_entry = engine.register_repo(&repo, None).await?;
    let run = engine
        .launch_run(
            spec(&repo_entry.id, "fence-checks", "tamper", Rigour::Fast, None),
            Actor::Owner,
        )
        .await?;
    assert_eq!(engine.wait_for_run(&run, WAIT).await?, RunState::Paused);

    let builder_reqs: Vec<_> = mock
        .requests()
        .into_iter()
        .filter(|r| r.role == RoleId::Builder)
        .collect();
    assert_eq!(builder_reqs.len(), 3, "initial turn + 2 fence retries");
    for retry in &builder_reqs[1..] {
        assert!(
            retry
                .prompt
                .contains("Path fence rejected your last commit")
        );
        assert!(
            retry
                .prompt
                .contains("cannot modify protected [checks] file from base commit"),
            "{}",
            retry.prompt
        );
    }
    let run_root = engine.get_run(&run).await?.run_root_path;
    assert_eq!(
        std::fs::read_to_string(Path::new(&run_root).join("scripts/verify_contract.sh"))?,
        "#!/bin/sh\nexit 0\n"
    );
    engine.shutdown().await;
    Ok(())
}
