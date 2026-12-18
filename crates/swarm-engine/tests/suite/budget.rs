//! Budget pause: a `DecisionCard`; the turn that crossed the cap is kept (its follow-up work
//! waits for the pause to lift), so raising the cap finishes the run without re-running it.

use std::sync::Arc;
use swarm_core::controls::Actor;

use swarm_checks::ProjectCheckRegistry;
use swarm_core::gates::{DecisionKind, DecisionStatus};
use swarm_core::ids::MemberName;
use swarm_core::scheduler::{PauseReason, RunState};
use swarm_core::ticket::TicketState;
use swarm_core::types::{Rigour, RoleId};
use swarm_drivers::LiveDriverExecutor;
use swarm_engine::{DecisionResolution, EngineManager};
use swarm_store::RunStore;

use crate::common::{Harness, Res, Script, WAIT, commit_all, engine_options, git, spec, write};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn budget_pause_keeps_session_and_resumes_warm() -> Res<()> {
    let script = Script {
        cost_per_turn: 1.0,
        ..Script::default()
    };
    let h = Harness::new(true, script).await?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "budget",
                "tickets: a1",
                Rigour::Fast,
                Some(1.5),
            ),
            Actor::Owner,
        )
        .await?;
    // Kickoff spends 1.0, the builder's turn reaches 2.0 >= 1.5: paused mid-ticket.
    assert_eq!(h.engine.wait_for_run(&run, WAIT).await?, RunState::Paused);
    let snap = h.engine.snapshot(&run).await?;
    assert_eq!(snap.pause_reason, Some(PauseReason::BudgetExceeded));
    assert_eq!(snap.tickets[0].state, TicketState::Building);
    let card = snap.decisions.last().ok_or("no decision card")?;
    assert_eq!(card.kind, DecisionKind::BudgetPause);
    assert_eq!(card.status, DecisionStatus::Pending);
    let hub_cards = h.engine.list_decisions(Some(&run)).await?;
    assert_eq!(hub_cards.len(), 1);
    assert_eq!(hub_cards[0].card.status, DecisionStatus::Pending);
    assert_eq!(h.engine.get_run(&run).await?.state, RunState::Paused);

    let store = RunStore::open(h.home.join("runs").join(run.as_str()).join("run.db")).await?;
    let builder = MemberName::parse("build-a1")?;
    let row = store
        .get_member(&builder)
        .await?
        .ok_or("builder not persisted")?;
    assert_eq!(row.record.session_id.as_deref(), Some("sess-build-a1"));
    assert_eq!(row.session_cost_usd, 1.0);

    // An owner resume cannot bypass the budget card.
    assert!(h.engine.resume_run(&run, Actor::Owner).await.is_err());
    let raise = DecisionResolution {
        approved: true,
        choice: Some("Raise cap".to_owned()),
        new_max_cost_usd: Some(100.0),
        ..DecisionResolution::default()
    };
    h.engine
        .resolve_decision(&run, &card.id, raise, Actor::Owner)
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );

    let turns: Vec<_> = h
        .requests_of(RoleId::Builder)
        .into_iter()
        .filter(|r| r.member == builder)
        .collect();
    assert_eq!(
        turns.len(),
        1,
        "the turn that crossed the cap was kept, not re-run"
    );

    let final_row = store
        .get_member(&builder)
        .await?
        .ok_or("builder not persisted")?;
    assert_eq!(final_row.session_cost_usd, 1.0);
    let entry = h.engine.get_run(&run).await?;
    assert_eq!(entry.max_cost_usd, Some(100.0));
    let resolved = h.engine.list_decisions(Some(&run)).await?;
    assert_eq!(resolved[0].card.status, DecisionStatus::Approved);
    h.engine.shutdown().await;
    Ok(())
}

#[cfg(unix)]
fn write_cumulative_fake_claude(
    tmp: &std::path::Path,
) -> Res<(std::path::PathBuf, std::path::PathBuf, std::path::PathBuf)> {
    use std::os::unix::fs::PermissionsExt;

    let repo = tmp.join("repo");
    let home = tmp.join("hub");
    let state_dir = tmp.join("claude-state");
    std::fs::create_dir_all(&repo)?;
    std::fs::create_dir_all(&state_dir)?;
    git(&repo, &["init", "-q", "-b", "main"])?;
    for (k, v) in [
        ("user.name", "Owner"),
        ("user.email", "owner@example.com"),
        ("commit.gpgsign", "false"),
    ] {
        git(&repo, &["config", k, v])?;
    }
    write(&repo, ".swarm.toml", "[project]\njigs = [\"sh\"]\n")?;
    write(&repo, ".swarm/jigs/sh/check", "#!/bin/sh\nexit 0\n")?;
    write(&repo, "src/base.txt", "base\n")?;
    commit_all(&repo, "initial")?;

    let fake_claude = tmp.join("fake-claude.sh");
    let script_body = r##"#!/bin/sh
set -u
state_dir='__STATE_DIR__'
resume=""; prev=""; seq_file="$state_dir/seq"
for a in "$@"; do
  [ "$prev" = "--resume" ] && resume="$a"
  prev="$a"
done
prompt=$(cat)
if [ -n "$resume" ]; then
  sid="$resume"
else
  n=0
  [ -f "$seq_file" ] && n=$(cat "$seq_file")
  n=$((n + 1))
  printf '%s' "$n" > "$seq_file"
  sid="claude-live-$n"
fi
turns=0
[ -f "$state_dir/$sid" ] && turns=$(cat "$state_dir/$sid")
turns=$((turns + 1))
printf '%s' "$turns" > "$state_dir/$sid"
cost=$(awk -v t="$turns" 'BEGIN { printf "%.2f", t * 0.60 }')
case "$prompt" in
  *"# Kickoff"*)
    escaped='{\"tickets\":[{\"id\":\"c1\",\"title\":\"C1\",\"goal\":\"build c1\",\"owned_paths\":[\"src/c1.*\"]}]}'
    ;;
  *"Commit under review"*)
    if [ "$turns" -eq 1 ]; then
      escaped='{\"approved\":false,\"summary\":\"needs a second pass\",\"reviewed_files\":[\"src/c1.txt\"]}'
    else
      escaped='{\"approved\":true,\"summary\":\"ship it\",\"reviewed_files\":[\"src/c1.txt\"]}'
    fi
    ;;
  *)
    mkdir -p "$PWD/src"
    printf 'pass-%s\n' "$turns" > "$PWD/src/c1.txt"
    escaped='{\"summary\":\"built c1\"}'
    ;;
esac
printf '{"type":"system","subtype":"init","session_id":"%s"}\n' "$sid"
printf '{"type":"result","subtype":"success","is_error":false,"result":"%s","session_id":"%s","total_cost_usd":%s,"usage":{"input_tokens":10,"output_tokens":5}}\n' "$escaped" "$sid" "$cost"
"##
    .replace("__STATE_DIR__", &state_dir.to_string_lossy());
    std::fs::write(&fake_claude, script_body)?;
    std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755))?;

    let cfg = home.join("owner-config.toml");
    write(
        &home,
        "owner-config.toml",
        &format!(
            "[sandbox]\nmode = \"off\"\n\n\
             [models.default]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"claude-sonnet\"\ncommand = [\"{}\"]\n\n\
             [models.roles.verifier]\ndriver = \"claude_cli\"\nprovider = \"other\"\nmodel = \"gemini-via-claude\"\ncommand = [\"{}\"]\n",
            fake_claude.display(),
            fake_claude.display()
        ),
    )?;
    Ok((repo, home, cfg))
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_claude_cli_session_cost_is_not_inflated_across_turns_or_hub_restarts() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, home, cfg) = write_cumulative_fake_claude(tmp.path())?;

    // Cap at $1.00 so kickoff ($0.60) + first builder turn ($0.60 = $1.20) pauses mid-run.
    let opts = engine_options(&home, &cfg);
    let live1: Arc<dyn swarm_drivers::DriverExecutor> = Arc::new(LiveDriverExecutor::default());
    let engine = EngineManager::open(opts, live1, ProjectCheckRegistry::new()).await?;
    let repo_entry = engine.register_repo(&repo, None).await?;
    let run = engine
        .launch_run(
            spec(
                &repo_entry.id,
                "claude-dedup",
                "tickets: c1",
                Rigour::Fast,
                Some(1.0),
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(engine.wait_for_run(&run, WAIT).await?, RunState::Paused);
    let card = engine
        .snapshot(&run)
        .await?
        .decisions
        .last()
        .cloned()
        .ok_or("no budget card")?;
    engine.shutdown().await;

    // Reopen with a brand-new LiveDriverExecutor (empty in-memory cost map = simulated restart).
    let opts2 = engine_options(&home, &cfg);
    let live2: Arc<dyn swarm_drivers::DriverExecutor> = Arc::new(LiveDriverExecutor::default());
    let engine2 = EngineManager::open(opts2, live2, ProjectCheckRegistry::new()).await?;
    engine2
        .resolve_decision(
            &run,
            &card.id,
            DecisionResolution {
                approved: true,
                new_max_cost_usd: Some(20.0),
                ..DecisionResolution::default()
            },
            Actor::Owner,
        )
        .await?;
    assert_eq!(engine2.wait_for_run(&run, WAIT).await?, RunState::Completed);

    // 1 kickoff turn + 3 resumed builder turns + 2 resumed reviewer turns = 6 turns * $0.60 = $3.60
    // (un-deduplicated raw sum would have been $0.60 + ($0.60+$1.20+$1.80) + ($0.60+$1.20) = $6.00).
    let snap = engine2.snapshot(&run).await?;
    let snap_cost = snap.usage.cost_usd.ok_or("missing snapshot cost")?;
    assert!(
        (snap_cost - 3.60).abs() < 1e-6,
        "expected true $3.60 spend in snapshot, got {snap_cost}"
    );
    let hub_cost = engine2
        .get_run(&run)
        .await?
        .total_cost_usd
        .ok_or("missing hub cost")?;
    assert!(
        (hub_cost - 3.60).abs() < 1e-6,
        "expected true $3.60 spend in hub.db, got {hub_cost}"
    );
    engine2.shutdown().await;
    Ok(())
}

/// Real-path Seam 1 + Seam 3 drill: agent pauses a live run (`AgentRequested`), a builder turn
/// parks in `snapshot.held` without counting extra turns/cost, Hub restarts while paused on
/// `AgentRequested`, and agent resumes cleanly to completion.
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end agent pause, turn parking, and Hub restart drill"
)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agent_pause_parks_turn_survives_hub_restart_and_respects_actor_resume() -> Res<()> {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use swarm_core::scheduler::PauseReason;
    use swarm_core::types::{RoleId, UsageMetrics};
    use swarm_drivers::{DriverError, MockDriverExecutor};

    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo)?;
    crate::common::git(&repo, &["init", "-q", "-b", "main"])?;
    for (k, v) in [
        ("user.name", "Owner"),
        ("user.email", "owner@example.com"),
        ("commit.gpgsign", "false"),
    ] {
        crate::common::git(&repo, &["config", k, v])?;
    }
    write(&repo, ".swarm.toml", "[project]\njigs = [\"sh\"]\n")?;
    write(&repo, ".swarm/jigs/sh/check", "#!/bin/sh\nexit 0\n")?;
    write(&repo, "src/base.txt", "base\n")?;
    crate::common::commit_all(&repo, "initial")?;

    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home)?;
    let cfg = home.join("owner-config.toml");
    write(
        &home,
        "owner-config.toml",
        "[models.default]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"claude-sonnet\"\n\n\
         [models.roles.verifier]\ndriver = \"claude_cli\"\nprovider = \"antigravity\"\nmodel = \"gemini-pro\"\n",
    )?;

    let coord_in = Arc::new(AtomicBool::new(false));
    let coord_hold = Arc::new(AtomicBool::new(true));
    let builder_calls = Arc::new(AtomicUsize::new(0));
    let (ci, ch, bc) = (
        Arc::clone(&coord_in),
        Arc::clone(&coord_hold),
        Arc::clone(&builder_calls),
    );
    let script = crate::common::Script::default();
    let driver1 = Arc::new(MockDriverExecutor::with_handler(
        move |req: &swarm_core::ports::TurnRequest| -> Result<swarm_core::ports::TurnOutcome, DriverError> {
            if req.role == RoleId::Coordinator {
                ci.store(true, Ordering::SeqCst);
                tokio::task::block_in_place(|| {
                    while ch.load(Ordering::SeqCst) {
                        std::thread::sleep(std::time::Duration::from_millis(15));
                    }
                });
            }
            if req.role == RoleId::Builder {
                bc.fetch_add(1, Ordering::SeqCst);
            }
            let mut out = crate::common::respond(req, &script)?;
            out.usage = UsageMetrics {
                cost_usd: Some(0.25),
                ..UsageMetrics::default()
            };
            Ok(out)
        },
    ));
    let engine = EngineManager::open(
        engine_options(&home, &cfg),
        driver1,
        ProjectCheckRegistry::new(),
    )
    .await?;
    let repo_entry = engine.register_repo(&repo, None).await?;
    let run = engine
        .launch_run(
            spec(&repo_entry.id, "agent-park", "p1", Rigour::Fast, Some(5.0)),
            Actor::Owner,
        )
        .await?;
    let start = std::time::Instant::now();
    while !coord_in.load(Ordering::SeqCst) && start.elapsed() < WAIT {
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    }
    assert!(coord_in.load(Ordering::SeqCst));
    // Agent pauses while coordinator is mid-turn; when coordinator finishes, DispatchBuilder is held.
    engine.pause_run(&run, Actor::Agent).await?;
    coord_hold.store(false, Ordering::SeqCst);
    let wait_held = std::time::Instant::now();
    loop {
        let s = engine.snapshot(&run).await?;
        if !s.held.is_empty() {
            assert_eq!(s.state, RunState::Paused);
            assert_eq!(s.pause_reason, Some(PauseReason::AgentRequested));
            assert_eq!(builder_calls.load(Ordering::SeqCst), 0);
            break;
        }
        assert!(wait_held.elapsed() < WAIT, "expected held DispatchBuilder");
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    }
    engine.shutdown().await;

    // Hub restart preserves Paused(AgentRequested) and held action without running builder.
    let script2 = crate::common::Script::default();
    let driver2 = Arc::new(MockDriverExecutor::with_handler(move |req| {
        crate::common::respond(req, &script2)
    }));
    let engine2 = EngineManager::open(
        engine_options(&home, &cfg),
        driver2,
        ProjectCheckRegistry::new(),
    )
    .await?;
    let snap = engine2.snapshot(&run).await?;
    assert_eq!(snap.state, RunState::Paused);
    assert_eq!(snap.pause_reason, Some(PauseReason::AgentRequested));
    assert_ne!(snap.held.len(), 0);
    // Agent lifts its own AgentRequested pause -> held DispatchBuilder runs and completes.
    engine2.resume_run(&run, Actor::Agent).await?;
    assert_eq!(engine2.wait_for_run(&run, WAIT).await?, RunState::Completed);
    engine2.shutdown().await;
    Ok(())
}

/// Real-path engine drill: a builder turn reaching `max_turns_per_worker` during an agent pause
/// still opens a `budget_turn_cap` card, blocks `resume_run_as_actor("agent")`, refuses agent
/// rejection, and resumes only after raising `max_turns_per_worker` within the 3x ceiling.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turn_cap_crossed_during_agent_pause_blocks_resume_and_refuses_agent_reject() -> Res<()> {
    use std::sync::atomic::{AtomicBool, Ordering};
    use swarm_core::gates::BUDGET_TURN_CAP_GATE_ID;
    use swarm_drivers::MockDriverExecutor;

    let tmp = tempfile::tempdir()?;
    let (repo, home) = (tmp.path().join("repo"), tmp.path().join("hub"));
    let cfg = tmp.path().join("owner.toml");
    std::fs::create_dir_all(&repo)?;
    git(&repo, &["init", "-q", "-b", "main"])?;
    for (k, v) in [
        ("user.name", "Owner"),
        ("user.email", "o@e"),
        ("commit.gpgsign", "false"),
    ] {
        git(&repo, &["config", k, v])?;
    }
    write(
        &repo,
        ".swarm.toml",
        "[project]\njigs = [\"sh\"]\n[budget]\nmax_turns_per_worker = 1\n",
    )?;
    write(&repo, ".swarm/jigs/sh/check", "#!/bin/sh\nexit 0\n")?;
    write(&repo, "src/base.txt", "base\n")?;
    commit_all(&repo, "init")?;

    let entered = Arc::new(AtomicBool::new(false));
    let hold = Arc::new(AtomicBool::new(true));
    let (e_in, e_hold) = (Arc::clone(&entered), Arc::clone(&hold));
    let script = crate::common::Script::default();
    let driver = Arc::new(MockDriverExecutor::with_handler(move |req| {
        if req.role == RoleId::Builder && !e_in.swap(true, Ordering::SeqCst) {
            while e_hold.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
        }
        crate::common::respond(req, &script)
    }));
    let engine = EngineManager::open(
        engine_options(&home, &cfg),
        driver,
        ProjectCheckRegistry::new(),
    )
    .await?;
    let repo_entry = engine.register_repo(&repo, None).await?;
    let run = engine
        .launch_run(
            spec(
                &repo_entry.id,
                "cap-pause",
                "tickets: p1",
                Rigour::Tweak,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    let start = std::time::Instant::now();
    while !entered.load(Ordering::SeqCst) && start.elapsed() < WAIT {
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    }
    assert!(entered.load(Ordering::SeqCst));
    engine.pause_run(&run, Actor::Agent).await?;
    hold.store(false, Ordering::SeqCst);

    let snap = loop {
        let s = engine.snapshot(&run).await?;
        if s.peak_member_turns >= 1 {
            break s;
        }
        assert!(start.elapsed() < WAIT, "builder turn never recorded usage");
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    };
    let card = snap
        .pending_card()
        .filter(|c| c.gate_id.as_deref() == Some(BUDGET_TURN_CAP_GATE_ID))
        .ok_or("expected budget_turn_cap card during pause")?
        .clone();
    assert_eq!(snap.pause_reason, Some(PauseReason::BudgetExceeded));
    assert!(engine.resume_run(&run, Actor::Agent).await.is_err());
    let rej = DecisionResolution {
        approved: false,
        ..DecisionResolution::default()
    };
    let rej_err = engine
        .resolve_decision(&run, &card.id, rej, Actor::Agent)
        .await
        .err()
        .ok_or("agent reject must fail")?;
    assert!(rej_err.to_string().contains("owner-only"), "{rej_err}");
    let raise = DecisionResolution {
        approved: true,
        new_max_turns_per_worker: Some(3),
        ..DecisionResolution::default()
    };
    engine
        .resolve_decision(&run, &card.id, raise, Actor::Agent)
        .await?;
    assert_eq!(engine.wait_for_run(&run, WAIT).await?, RunState::Completed);
    engine.shutdown().await;
    Ok(())
}
